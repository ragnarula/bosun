//! The machines each team enrols. An administrator makes a single-use
//! enrolment token; a node exchanges it for a node token, which it sends on
//! every request. The store keeps only the SHA-256 hash of each token.

use anyhow::Context;

use crate::auth_token::token_hash;
use crate::invitation::random_base32;
use crate::store::StoreError;
use crate::team_store::Directory;
use crate::team_store::TeamId;

/// How long a new enrolment token is valid.
pub const ENROLMENT_TOKEN_SECS: i64 = 60 * 60;

/// An enrolment token: 128 random bits in base32 without padding.
pub struct EnrolmentToken(String);

impl EnrolmentToken {
    fn generate() -> Result<Self, anyhow::Error> {
        Ok(Self(
            random_base32::<16>().context("failed to make an enrolment token")?,
        ))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A node token: 256 random bits in base32 without padding.
pub struct NodeToken(String);

impl NodeToken {
    fn generate() -> Result<Self, anyhow::Error> {
        Ok(Self(
            random_base32::<32>().context("failed to make a node token")?,
        ))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// How an enrolment ended.
pub enum Enrolment {
    Enrolled {
        team_id: TeamId,
        node_token: NodeToken,
        /// Whether the node is a sandbox: its enrolment token was made for
        /// one.
        sandbox: bool,
    },
    /// The token is unknown, used or expired.
    TokenInvalid,
    /// The token's team has a node with the name already.
    NameTaken,
}

/// The node a node token belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnrolledNode {
    pub team_id: TeamId,
    pub name: String,
}

/// A node of a team, as the team's list shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamNode {
    pub name: String,
    pub enrolled_at_secs: i64,
    /// The sandbox the node is, or None for a machine an administrator
    /// enrolled.
    pub sandbox_id: Option<String>,
}

impl Directory {
    /// Writes an enrolment token for `team_id`, made by `user_id` and valid
    /// until `expires_at_secs`, and returns it.
    pub async fn create_enrolment_token(
        &self,
        team_id: &TeamId,
        user_id: &str,
        expires_at_secs: i64,
    ) -> Result<EnrolmentToken, StoreError> {
        self.create_enrolment_token_for(team_id, user_id, None, expires_at_secs)
            .await
    }

    /// `create_enrolment_token` for the node of sandbox `sandbox_id`, when
    /// one is given: the node that enrols with the token is that sandbox.
    pub async fn create_enrolment_token_for(
        &self,
        team_id: &TeamId,
        user_id: &str,
        sandbox_id: Option<&str>,
        expires_at_secs: i64,
    ) -> Result<EnrolmentToken, StoreError> {
        let token = EnrolmentToken::generate()?;
        let client = self
            .pool()
            .get()
            .await
            .context("failed to take a database connection")?;
        client
            .execute(
                "INSERT INTO enrolment_tokens
                   (token_hash, team_id, created_by, expires_at_secs, sandbox_id)
                 VALUES ($1, $2, $3, $4, $5)",
                &[
                    &token_hash(token.as_str()),
                    &team_id.as_str(),
                    &user_id,
                    &expires_at_secs,
                    &sandbox_id,
                ],
            )
            .await
            .context("failed to write the enrolment token")?;
        Ok(token)
    }

    /// Uses the enrolment token `token` at `now_secs` to enrol a node named
    /// `name` in the token's team, with a new node token, in one transaction.
    /// A refusal writes nothing, so the token stays usable after a name that
    /// is taken.
    pub async fn enrol(
        &self,
        token: &str,
        name: &str,
        now_secs: i64,
    ) -> Result<Enrolment, StoreError> {
        let node_token = NodeToken::generate()?;
        let mut client = self
            .pool()
            .get()
            .await
            .context("failed to take a database connection")?;
        let tx = client
            .transaction()
            .await
            .context("failed to begin transaction")?;
        // One statement checks and uses the token, so a second enrolment with
        // the same token waits for this one's row lock and then finds it used.
        let used = tx
            .query_opt(
                "UPDATE enrolment_tokens SET used_at_secs = $2
                 WHERE token_hash = $1 AND used_at_secs IS NULL AND expires_at_secs > $2
                 RETURNING team_id, sandbox_id",
                &[&token_hash(token), &now_secs],
            )
            .await
            .context("failed to use the enrolment token")?;
        let Some(used) = used else {
            return Ok(Enrolment::TokenInvalid);
        };
        let team_id: String = used
            .try_get("team_id")
            .context("failed to read the enrolment token's team")?;
        let sandbox_id: Option<String> = used
            .try_get("sandbox_id")
            .context("failed to read the enrolment token's sandbox")?;
        let inserted = tx
            .execute(
                "INSERT INTO nodes (team_id, name, token_hash, enrolled_at_secs, sandbox_id)
                 VALUES ($1, $2, $3, $4, $5)
                 ON CONFLICT (team_id, name) DO NOTHING",
                &[
                    &team_id,
                    &name,
                    &token_hash(node_token.as_str()),
                    &now_secs,
                    &sandbox_id,
                ],
            )
            .await
            .context("failed to add the node")?;
        if inserted == 0 {
            // Dropping `tx` rolls back the token's use.
            return Ok(Enrolment::NameTaken);
        }
        tx.commit()
            .await
            .context("failed to commit the enrolment")?;
        Ok(Enrolment::Enrolled {
            team_id: TeamId::trusted(team_id).context("an enrolment token has an empty team")?,
            node_token,
            sandbox: sandbox_id.is_some(),
        })
    }

    /// The node whose node token has the hash `token_hash`, if any.
    pub async fn node_by_token_hash(
        &self,
        token_hash: &[u8],
    ) -> Result<Option<EnrolledNode>, StoreError> {
        let client = self
            .pool()
            .get()
            .await
            .context("failed to take a database connection")?;
        let row = client
            .query_opt(
                "SELECT team_id, name FROM nodes WHERE token_hash = $1",
                &[&token_hash],
            )
            .await
            .context("failed to read the node")?;
        let Some(row) = row else {
            return Ok(None);
        };
        let team_id: String = row
            .try_get("team_id")
            .context("failed to read the node's team")?;
        Ok(Some(EnrolledNode {
            team_id: TeamId::trusted(team_id).context("a node has an empty team")?,
            name: row
                .try_get("name")
                .context("failed to read the node's name")?,
        }))
    }

    /// Whether the team has a node named `name`.
    pub async fn has_node(&self, team_id: &TeamId, name: &str) -> Result<bool, StoreError> {
        let client = self
            .pool()
            .get()
            .await
            .context("failed to take a database connection")?;
        let row = client
            .query_opt(
                "SELECT 1 FROM nodes WHERE team_id = $1 AND name = $2",
                &[&team_id.as_str(), &name],
            )
            .await
            .context("failed to read the node")?;
        Ok(row.is_some())
    }

    /// Removes the team's node named `name`, so its token no longer works.
    /// False when the team has no node with the name.
    pub async fn delete_node(&self, team_id: &TeamId, name: &str) -> Result<bool, StoreError> {
        let client = self
            .pool()
            .get()
            .await
            .context("failed to take a database connection")?;
        let removed = client
            .execute(
                "DELETE FROM nodes WHERE team_id = $1 AND name = $2",
                &[&team_id.as_str(), &name],
            )
            .await
            .context("failed to remove the node")?;
        Ok(removed > 0)
    }

    /// The team's enrolled nodes, ordered by name.
    pub async fn team_nodes(&self, team_id: &TeamId) -> Result<Vec<TeamNode>, StoreError> {
        let client = self
            .pool()
            .get()
            .await
            .context("failed to take a database connection")?;
        let rows = client
            .query(
                "SELECT name, enrolled_at_secs, sandbox_id FROM nodes WHERE team_id = $1
                 ORDER BY name COLLATE \"C\"",
                &[&team_id.as_str()],
            )
            .await
            .context("failed to read the team's nodes")?;
        let mut nodes = Vec::with_capacity(rows.len());
        for row in rows {
            nodes.push(TeamNode {
                name: row
                    .try_get("name")
                    .context("failed to read a node's name")?,
                enrolled_at_secs: row
                    .try_get("enrolled_at_secs")
                    .context("failed to read when a node was enrolled")?,
                sandbox_id: row
                    .try_get("sandbox_id")
                    .context("failed to read a node's sandbox")?,
            });
        }
        Ok(nodes)
    }
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use super::*;
    use crate::testing::MigratedDatabase;
    use crate::testing::migrated_database;
    use crate::testing::signed_in_user;

    fn now() -> i64 {
        bosun_common::time::unix_secs(SystemTime::now())
    }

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

    async fn enrolled(directory: &Directory, team_id: &TeamId, name: &str) -> NodeToken {
        let token = directory
            .create_enrolment_token(team_id, "user-a", now() + ENROLMENT_TOKEN_SECS)
            .await
            .unwrap();
        match directory.enrol(token.as_str(), name, now()).await.unwrap() {
            Enrolment::Enrolled { node_token, .. } => node_token,
            _ => panic!("the enrolment of {name} must succeed"),
        }
    }

    #[tokio::test]
    async fn an_enrolment_uses_the_token_and_keeps_only_hashes() {
        let (database, directory) = two_teams().await;
        let token = directory
            .create_enrolment_token(&team("team-a"), "user-a", now() + ENROLMENT_TOKEN_SECS)
            .await
            .unwrap();
        assert_eq!(token.as_str().len(), 26);

        let Enrolment::Enrolled {
            team_id,
            node_token,
            sandbox,
        } = directory
            .enrol(token.as_str(), "alpha", now())
            .await
            .unwrap()
        else {
            panic!("the enrolment must succeed");
        };

        assert_eq!(team_id, team("team-a"));
        assert!(!sandbox, "a token an admin made is not a sandbox's");
        assert_eq!(node_token.as_str().len(), 52);
        assert_eq!(
            directory
                .node_by_token_hash(&token_hash(node_token.as_str()))
                .await
                .unwrap(),
            Some(EnrolledNode {
                team_id: team("team-a"),
                name: "alpha".into(),
            })
        );
        let stored = database
            .app
            .query_one("SELECT token_hash, used_at_secs FROM enrolment_tokens", &[])
            .await
            .unwrap();
        assert_eq!(stored.get::<_, Vec<u8>>(0), token_hash(token.as_str()));
        assert!(stored.get::<_, Option<i64>>(1).is_some());
        let names: Vec<String> = directory
            .team_nodes(&team("team-a"))
            .await
            .unwrap()
            .into_iter()
            .map(|node| node.name)
            .collect();
        assert_eq!(names, ["alpha"]);
        assert!(
            directory
                .team_nodes(&team("team-b"))
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_used_an_expired_or_an_unknown_token_is_refused() {
        let (_database, directory) = two_teams().await;
        let used = directory
            .create_enrolment_token(&team("team-a"), "user-a", now() + ENROLMENT_TOKEN_SECS)
            .await
            .unwrap();
        assert!(matches!(
            directory
                .enrol(used.as_str(), "alpha", now())
                .await
                .unwrap(),
            Enrolment::Enrolled { .. }
        ));
        let expired = directory
            .create_enrolment_token(&team("team-a"), "user-a", now() - 1)
            .await
            .unwrap();

        for token in [used.as_str(), expired.as_str(), "unknown-token"] {
            assert!(
                matches!(
                    directory.enrol(token, "beta", now()).await.unwrap(),
                    Enrolment::TokenInvalid
                ),
                "{token}"
            );
        }
        let names: Vec<String> = directory
            .team_nodes(&team("team-a"))
            .await
            .unwrap()
            .into_iter()
            .map(|node| node.name)
            .collect();
        assert_eq!(names, ["alpha"]);
    }

    #[tokio::test]
    async fn a_name_taken_in_the_team_is_refused_and_leaves_the_token_usable() {
        let (_database, directory) = two_teams().await;
        enrolled(&directory, &team("team-a"), "alpha").await;
        let token = directory
            .create_enrolment_token(&team("team-a"), "user-a", now() + ENROLMENT_TOKEN_SECS)
            .await
            .unwrap();

        assert!(matches!(
            directory
                .enrol(token.as_str(), "alpha", now())
                .await
                .unwrap(),
            Enrolment::NameTaken
        ));
        assert!(matches!(
            directory
                .enrol(token.as_str(), "beta", now())
                .await
                .unwrap(),
            Enrolment::Enrolled { .. }
        ));
    }

    #[tokio::test]
    async fn two_teams_may_each_have_a_node_with_the_same_name() {
        let (_database, directory) = two_teams().await;
        let a = enrolled(&directory, &team("team-a"), "alpha").await;
        let b = enrolled(&directory, &team("team-b"), "alpha").await;

        let found = directory
            .node_by_token_hash(&token_hash(b.as_str()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.team_id, team("team-b"));
        assert_ne!(a.as_str(), b.as_str());
    }

    #[tokio::test]
    async fn a_deleted_node_token_finds_no_node() {
        let (_database, directory) = two_teams().await;
        let token = enrolled(&directory, &team("team-a"), "alpha").await;
        assert!(directory.has_node(&team("team-a"), "alpha").await.unwrap());
        assert!(!directory.has_node(&team("team-b"), "alpha").await.unwrap());

        assert!(
            !directory
                .delete_node(&team("team-b"), "alpha")
                .await
                .unwrap()
        );
        assert!(
            directory
                .delete_node(&team("team-a"), "alpha")
                .await
                .unwrap()
        );
        assert!(
            !directory
                .delete_node(&team("team-a"), "alpha")
                .await
                .unwrap()
        );

        assert_eq!(
            directory
                .node_by_token_hash(&token_hash(token.as_str()))
                .await
                .unwrap(),
            None
        );
        assert!(!directory.has_node(&team("team-a"), "alpha").await.unwrap());
        assert!(
            directory
                .team_nodes(&team("team-a"))
                .await
                .unwrap()
                .is_empty()
        );
    }
}
