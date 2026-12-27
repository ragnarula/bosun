//! The tokens that let a program call one team's routes as the user who made
//! them, with `Authorization: Bearer`. The store keeps only each token's
//! SHA-256 hash, so a token is readable only when it is made.

use anyhow::Context;
use tokio_postgres::Row;

use crate::auth_token::token_hash;
use crate::invitation::random_base32;
use crate::store::StoreError;
use crate::team_store::Directory;
use crate::team_store::TeamId;

/// The start of every API token, so a person, or a tool that looks for
/// leaked secrets, can tell what it is.
pub const API_TOKEN_PREFIX: &str = "bosun_";

/// The most tokens one user can have in one team. Expired tokens count until
/// they are deleted.
pub const MAX_API_TOKENS_PER_USER: i64 = 20;

/// A token's `last_used_at_secs` is written at most this often, so most
/// requests only read the token's row.
pub const API_TOKEN_TOUCH_INTERVAL_SECS: i64 = 60;

/// An API token: the prefix, then 256 random bits in base32 without padding.
pub struct ApiToken(String);

impl ApiToken {
    fn generate() -> Result<Self, anyhow::Error> {
        let random = random_base32::<32>().context("failed to make an API token")?;
        Ok(Self(format!("{API_TOKEN_PREFIX}{random}")))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A token as its team's list shows it, without the token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiTokenInfo {
    pub id: String,
    pub user_id: String,
    pub name: String,
    pub created_at_secs: i64,
    pub expires_at_secs: i64,
    pub last_used_at_secs: Option<i64>,
}

/// Who a valid token acts as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiTokenUse {
    pub token_id: String,
    pub team_id: TeamId,
    pub user_id: String,
}

/// How making a token ended.
pub enum CreatedApiToken {
    Created {
        info: ApiTokenInfo,
        token: ApiToken,
    },
    /// The user has `MAX_API_TOKENS_PER_USER` tokens in the team already.
    TooMany,
}

impl Directory {
    /// Writes a token named `name` for `user_id` in `team_id`, valid until
    /// `expires_at_secs`, and returns it. The count and the insert are one
    /// statement, so two requests at once cannot pass the limit.
    pub async fn create_api_token(
        &self,
        team_id: &TeamId,
        user_id: &str,
        name: &str,
        now_secs: i64,
        expires_at_secs: i64,
    ) -> Result<CreatedApiToken, StoreError> {
        let token = ApiToken::generate()?;
        let id = random_base32::<10>().context("failed to make an API token id")?;
        let client = self
            .pool()
            .get()
            .await
            .context("failed to take a database connection")?;
        let written = client
            .execute(
                "INSERT INTO api_tokens
                   (id, token_hash, team_id, user_id, name, created_at_secs, expires_at_secs)
                 SELECT $1, $2, $3, $4, $5, $6, $7
                 WHERE (SELECT count(*) FROM api_tokens WHERE team_id = $3 AND user_id = $4) < $8",
                &[
                    &id,
                    &token_hash(token.as_str()),
                    &team_id.as_str(),
                    &user_id,
                    &name,
                    &now_secs,
                    &expires_at_secs,
                    &MAX_API_TOKENS_PER_USER,
                ],
            )
            .await
            .context("failed to write the API token")?;
        if written == 0 {
            return Ok(CreatedApiToken::TooMany);
        }
        Ok(CreatedApiToken::Created {
            info: ApiTokenInfo {
                id,
                user_id: user_id.to_string(),
                name: name.to_string(),
                created_at_secs: now_secs,
                expires_at_secs,
                last_used_at_secs: None,
            },
            token,
        })
    }

    /// The team and user of the token whose hash is `token_hash`, when the
    /// token exists and has not expired at `now_secs`. Records the use at
    /// most once a minute.
    pub async fn use_api_token(
        &self,
        token_hash: &[u8],
        now_secs: i64,
    ) -> Result<Option<ApiTokenUse>, StoreError> {
        let client = self
            .pool()
            .get()
            .await
            .context("failed to take a database connection")?;
        let row = client
            .query_opt(
                "SELECT id, team_id, user_id, expires_at_secs, last_used_at_secs
                 FROM api_tokens WHERE token_hash = $1",
                &[&token_hash],
            )
            .await
            .context("failed to read the API token")?;
        let Some(row) = row else {
            return Ok(None);
        };
        let expires_at_secs: i64 = row
            .try_get("expires_at_secs")
            .context("failed to read when the API token expires")?;
        if now_secs >= expires_at_secs {
            return Ok(None);
        }
        let last_used_at_secs: Option<i64> = row
            .try_get("last_used_at_secs")
            .context("failed to read when the API token was last used")?;
        let token_id: String = row
            .try_get("id")
            .context("failed to read the API token's id")?;
        if last_used_at_secs.is_none_or(|last| now_secs - last >= API_TOKEN_TOUCH_INTERVAL_SECS) {
            // The condition keeps a request that read the row earlier from
            // moving the time back.
            client
                .execute(
                    "UPDATE api_tokens SET last_used_at_secs = $2
                     WHERE id = $1 AND (last_used_at_secs IS NULL OR last_used_at_secs < $2)",
                    &[&token_id, &now_secs],
                )
                .await
                .context("failed to record the API token's use")?;
        }
        let team_id: String = row
            .try_get("team_id")
            .context("failed to read the API token's team")?;
        Ok(Some(ApiTokenUse {
            token_id,
            team_id: TeamId::trusted(team_id).context("an API token has an empty team")?,
            user_id: row
                .try_get("user_id")
                .context("failed to read the API token's user")?,
        }))
    }

    /// The team's tokens, newest first: every user's when `user_id` is None,
    /// else only that user's.
    pub async fn api_tokens(
        &self,
        team_id: &TeamId,
        user_id: Option<&str>,
    ) -> Result<Vec<ApiTokenInfo>, StoreError> {
        let client = self
            .pool()
            .get()
            .await
            .context("failed to take a database connection")?;
        let rows = client
            .query(
                "SELECT id, user_id, name, created_at_secs, expires_at_secs, last_used_at_secs
                 FROM api_tokens WHERE team_id = $1 AND ($2::TEXT IS NULL OR user_id = $2)
                 ORDER BY created_at_secs DESC, id",
                &[&team_id.as_str(), &user_id],
            )
            .await
            .context("failed to read the team's API tokens")?;
        rows.iter()
            .map(|row| api_token_info(row).map_err(StoreError::from))
            .collect()
    }

    /// Deletes the team's token `id`, when `user_id` is None or the token is
    /// that user's. Answers whether a token was deleted.
    pub async fn delete_api_token(
        &self,
        team_id: &TeamId,
        id: &str,
        user_id: Option<&str>,
    ) -> Result<bool, StoreError> {
        let client = self
            .pool()
            .get()
            .await
            .context("failed to take a database connection")?;
        let deleted = client
            .execute(
                "DELETE FROM api_tokens
                 WHERE team_id = $1 AND id = $2 AND ($3::TEXT IS NULL OR user_id = $3)",
                &[&team_id.as_str(), &id, &user_id],
            )
            .await
            .context("failed to delete the API token")?;
        Ok(deleted > 0)
    }
}

fn api_token_info(row: &Row) -> Result<ApiTokenInfo, anyhow::Error> {
    Ok(ApiTokenInfo {
        id: row
            .try_get("id")
            .context("failed to read an API token's id")?,
        user_id: row
            .try_get("user_id")
            .context("failed to read an API token's user")?,
        name: row
            .try_get("name")
            .context("failed to read an API token's name")?,
        created_at_secs: row
            .try_get("created_at_secs")
            .context("failed to read when an API token was made")?,
        expires_at_secs: row
            .try_get("expires_at_secs")
            .context("failed to read when an API token expires")?,
        last_used_at_secs: row
            .try_get("last_used_at_secs")
            .context("failed to read when an API token was last used")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::MigratedDatabase;
    use crate::testing::migrated_database;
    use crate::testing::signed_in_user;

    const NOW: i64 = 1_000_000;
    const DAY: i64 = 24 * 60 * 60;

    fn team(id: &str) -> TeamId {
        TeamId::trusted(id.to_string()).unwrap()
    }

    /// A migrated database with the admin `user-a` of `team-a` and the admin
    /// `user-b` of `team-b`.
    async fn two_teams() -> (MigratedDatabase, Directory) {
        let database = migrated_database().await;
        signed_in_user(&database.pool, "user-a", "team-a", "token-a").await;
        signed_in_user(&database.pool, "user-b", "team-b", "token-b").await;
        let directory = Directory::new(database.pool.clone());
        (database, directory)
    }

    async fn created(
        directory: &Directory,
        team_id: &str,
        user_id: &str,
    ) -> (ApiTokenInfo, ApiToken) {
        match directory
            .create_api_token(&team(team_id), user_id, "ci", NOW, NOW + DAY)
            .await
            .unwrap()
        {
            CreatedApiToken::Created { info, token } => (info, token),
            CreatedApiToken::TooMany => panic!("the token must be made"),
        }
    }

    #[tokio::test]
    async fn a_token_acts_as_its_user_in_its_team_and_the_store_keeps_only_its_hash() {
        let (database, directory) = two_teams().await;
        let (info, token) = created(&directory, "team-a", "user-a").await;
        assert!(token.as_str().starts_with(API_TOKEN_PREFIX));
        assert_eq!(token.as_str().len(), API_TOKEN_PREFIX.len() + 52);

        let used = directory
            .use_api_token(&token_hash(token.as_str()), NOW + 1)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            used,
            ApiTokenUse {
                token_id: info.id.clone(),
                team_id: team("team-a"),
                user_id: "user-a".to_string(),
            }
        );

        let client = database.pool.get().await.unwrap();
        let stored: Vec<u8> = client
            .query_one(
                "SELECT token_hash FROM api_tokens WHERE id = $1",
                &[&info.id],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(stored, token_hash(token.as_str()));
        assert!(
            directory
                .use_api_token(&token_hash("bosun_unknown"), NOW)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn an_expired_token_is_refused() {
        let (_database, directory) = two_teams().await;
        let (_, token) = created(&directory, "team-a", "user-a").await;
        let hash = token_hash(token.as_str());
        assert!(
            directory
                .use_api_token(&hash, NOW + DAY - 1)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            directory
                .use_api_token(&hash, NOW + DAY)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_use_is_recorded_at_most_once_a_minute() {
        let (_database, directory) = two_teams().await;
        let (_, token) = created(&directory, "team-a", "user-a").await;
        let hash = token_hash(token.as_str());
        let last_used = || async {
            directory.api_tokens(&team("team-a"), None).await.unwrap()[0].last_used_at_secs
        };
        assert_eq!(last_used().await, None);
        directory.use_api_token(&hash, NOW + 10).await.unwrap();
        assert_eq!(last_used().await, Some(NOW + 10));
        directory.use_api_token(&hash, NOW + 30).await.unwrap();
        assert_eq!(last_used().await, Some(NOW + 10));
        directory
            .use_api_token(&hash, NOW + 10 + API_TOKEN_TOUCH_INTERVAL_SECS)
            .await
            .unwrap();
        assert_eq!(
            last_used().await,
            Some(NOW + 10 + API_TOKEN_TOUCH_INTERVAL_SECS)
        );
    }

    #[tokio::test]
    async fn a_list_and_a_delete_keep_to_the_team_and_to_the_user_when_one_is_given() {
        let (database, directory) = two_teams().await;
        signed_in_user(&database.pool, "user-c", "team-a", "token-c").await;
        let (mine, _) = created(&directory, "team-a", "user-a").await;
        let (theirs, _) = created(&directory, "team-a", "user-c").await;
        let (other_team, _) = created(&directory, "team-b", "user-b").await;

        let ids = |tokens: Vec<ApiTokenInfo>| tokens.into_iter().map(|t| t.id).collect::<Vec<_>>();
        let mut all = ids(directory.api_tokens(&team("team-a"), None).await.unwrap());
        all.sort();
        let mut expected = vec![mine.id.clone(), theirs.id.clone()];
        expected.sort();
        assert_eq!(all, expected);
        assert_eq!(
            ids(directory
                .api_tokens(&team("team-a"), Some("user-a"))
                .await
                .unwrap()),
            vec![mine.id.clone()]
        );

        // Another team's token, and another user's token for a user, are not
        // deleted.
        assert!(
            !directory
                .delete_api_token(&team("team-a"), &other_team.id, None)
                .await
                .unwrap()
        );
        assert!(
            !directory
                .delete_api_token(&team("team-a"), &theirs.id, Some("user-a"))
                .await
                .unwrap()
        );
        assert!(
            directory
                .delete_api_token(&team("team-a"), &mine.id, Some("user-a"))
                .await
                .unwrap()
        );
        assert!(
            directory
                .delete_api_token(&team("team-a"), &theirs.id, None)
                .await
                .unwrap()
        );
        assert!(
            directory
                .api_tokens(&team("team-a"), None)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            directory
                .api_tokens(&team("team-b"), None)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn a_user_has_at_most_the_limit_of_tokens_in_a_team() {
        let (_database, directory) = two_teams().await;
        for _ in 0..MAX_API_TOKENS_PER_USER {
            created(&directory, "team-a", "user-a").await;
        }
        assert!(matches!(
            directory
                .create_api_token(&team("team-a"), "user-a", "one more", NOW, NOW + DAY)
                .await
                .unwrap(),
            CreatedApiToken::TooMany
        ));
        // The limit is per user and team.
        created(&directory, "team-b", "user-b").await;
    }
}
