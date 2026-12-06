//! The control plane's Postgres store. A `TeamStore` reads and writes one
//! team's rows; `Directory` reads and writes the service tables, which belong
//! to no team.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Mutex;
use std::time::SystemTime;

use anyhow::Context;
use bosun_common::ask::Ask;
use bosun_common::crew::FileChange;
use bosun_common::crew::FileOp;
use bosun_common::crew::MAX_FILES;
use bosun_common::crew::record_file;
use bosun_common::decision::Decision;
use bosun_common::decision::DecisionMade;
use bosun_common::decision::DecisionMoves;
use bosun_common::decision::DecisionState;
use bosun_common::decision::MAX_TITLE_CHARS;
use bosun_common::decision::MAX_TREE_DECISIONS;
use bosun_common::decision::NewDecision;
use bosun_common::decision::change_message;
use bosun_common::decision::chat_instructions;
use bosun_common::decision::chat_window;
use bosun_common::error::ErrorExt;
use bosun_common::mcp::McpAuth;
use bosun_common::mcp::McpServer;
use bosun_common::mcp::McpServerSecret;
use bosun_common::seal::MasterKey;
use bosun_common::seal::SealError;
use bosun_common::seal::Sealed;
use bosun_common::seal::SealedAt;
use bosun_common::seal::TeamKey;
use bosun_common::secrets::Redactor;
use bosun_common::secrets::SecretEnv;
use bosun_common::secrets::SecretInfo;
use bosun_common::session::ActivityAt;
use bosun_common::session::Block;
use bosun_common::session::Event;
use bosun_common::session::InterruptCause;
use bosun_common::session::Message;
use bosun_common::session::ModelCost;
use bosun_common::session::Permission;
use bosun_common::session::Role;
use bosun_common::session::Session;
use bosun_common::session::SessionOverview;
use bosun_common::session::SessionState;
use bosun_common::session::TaskCounts;
use bosun_common::skills::SkillAd;
use bosun_common::skills::SkillPackage;
use bosun_common::skills::SkillRepo;
use deadpool_postgres::Pool;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use tokio_postgres::Row;
use tokio_postgres::Transaction;
use tokio_postgres::types::ToSql;
use tracing::debug;
use tracing::warn;

use crate::auth_token::TOKEN_TOUCH_INTERVAL_SECS;
use crate::auth_token::UNUSED_TOKEN_LIMIT_SECS;
use crate::import::ClaimError;
use crate::import::claim_imported_team;
use crate::invitation::InvitationCode;
use crate::invitation::insert_service_invitation;
use crate::invitation::invitation_hash;
use crate::store::DecisionChatOpen;
use crate::store::DecisionChatSource;
use crate::store::DecisionStateChange;
use crate::store::EventScope;
use crate::store::EventsPage;
use crate::store::ForkSource;
use crate::store::ModelCall;
use crate::store::PendingAsk;
use crate::store::PushSubscription;
use crate::store::RouteAnswer;
use crate::store::ScopedEvent;
use crate::store::ScopedEvents;
use crate::store::ScopedEventsPage;
use crate::store::StoreError;
use crate::store::ToolCall;

type Params<'a> = &'a [&'a (dyn ToSql + Sync)];

const PERSONAL_TEAM_NAME: &str = "Personal";

/// The id of a team. It is never empty, so a transaction that sets it as
/// `app.team_id` always selects one team.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TeamId(String);

impl TeamId {
    /// A team id the caller has already checked: only the control plane's
    /// boot code, with an id from `Directory::teams`, and the `Caller`
    /// extractor, after it checks the caller's membership, may call this.
    /// None for the empty string.
    pub fn trusted(id: String) -> Option<Self> {
        if id.is_empty() { None } else { Some(Self(id)) }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A browser's push subscription and the user who added it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserPushSubscription {
    pub user_id: String,
    pub subscription: PushSubscription,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Access {
    Read,
    Write,
}

/// One team's rows. Every method runs in one transaction that sets
/// `app.team_id`, so row-level security hides every other team's rows, and
/// every insert writes `team_id` from the store. A team's writes run one at
/// a time. Secret values and MCP server tokens are sealed with the team's
/// key before they are written and opened after they are read.
#[derive(Clone)]
pub struct TeamStore {
    pool: Pool,
    team_id: TeamId,
    pub(crate) key: TeamKey,
}

/// The service tables: users, teams, what signs them in, and the push
/// signing key.
#[derive(Clone)]
pub struct Directory {
    pool: Pool,
}

impl Directory {
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }

    /// The pool, for the control plane's boot code to build a `TeamStore`
    /// for each team.
    pub fn pool(&self) -> &Pool {
        &self.pool
    }

    /// Every team's id, ordered by id.
    pub async fn teams(&self) -> Result<Vec<TeamId>, StoreError> {
        let client = self
            .pool
            .get()
            .await
            .context("failed to take a database connection")?;
        let rows = client
            .query("SELECT id FROM teams ORDER BY id COLLATE \"C\"", &[])
            .await
            .context("failed to query the teams")?;
        let mut teams = Vec::with_capacity(rows.len());
        for row in rows {
            let id: String = row.try_get(0).context("failed to read a team id")?;
            teams.push(TeamId::trusted(id).context("a team has an empty id")?);
        }
        Ok(teams)
    }

    /// Adds the team unless a team with its id exists. An existing team
    /// keeps its name.
    pub async fn ensure_team(&self, id: &TeamId, name: &str) -> Result<(), StoreError> {
        let client = self
            .pool
            .get()
            .await
            .context("failed to take a database connection")?;
        client
            .execute(
                "INSERT INTO teams (id, name) VALUES ($1, $2) ON CONFLICT (id) DO NOTHING",
                &[&id.as_str(), &name],
            )
            .await
            .context("failed to add the team")?;
        Ok(())
    }

    /// Stores `candidate` as the control plane's push signing key unless a key
    /// is stored already, and returns the stored key. Two callers racing on an
    /// empty store both get the key that won.
    pub async fn keep_push_key(&self, candidate: Vec<u8>) -> Result<Vec<u8>, StoreError> {
        let client = self
            .pool
            .get()
            .await
            .context("failed to take a database connection")?;
        // A second insert waits for the first to commit and then does nothing,
        // so the read after it sees the key that won.
        client
            .execute(
                "INSERT INTO push_key (id, pkcs8) VALUES (1, $1) ON CONFLICT (id) DO NOTHING",
                &[&candidate],
            )
            .await
            .context("failed to store the push key")?;
        let key = client
            .query_one("SELECT pkcs8 FROM push_key WHERE id = 1", &[])
            .await
            .context("failed to read the push key")?
            .try_get(0)
            .context("failed to read the push key")?;
        Ok(key)
    }

    /// The id of the user `(provider, subject)` signs in, if any.
    pub async fn user_by_identity(
        &self,
        provider: &str,
        subject: &str,
    ) -> Result<Option<String>, StoreError> {
        let mut client = self
            .pool
            .get()
            .await
            .context("failed to take a database connection")?;
        let tx = client
            .transaction()
            .await
            .context("failed to begin transaction")?;
        Ok(user_by_identity(&tx, provider, subject).await?)
    }

    /// Keeps a sign-in token for `user_id`, used now.
    pub async fn create_auth_token(
        &self,
        token_hash: &[u8],
        user_id: &str,
    ) -> Result<(), StoreError> {
        let mut client = self
            .pool
            .get()
            .await
            .context("failed to take a database connection")?;
        let tx = client
            .transaction()
            .await
            .context("failed to begin transaction")?;
        insert_auth_token(&tx, token_hash, user_id).await?;
        tx.commit()
            .await
            .context("failed to commit the sign-in token")?;
        Ok(())
    }

    /// Removes a sign-in token. False when no token has the hash.
    pub async fn delete_auth_token(&self, token_hash: &[u8]) -> Result<bool, StoreError> {
        let client = self
            .pool
            .get()
            .await
            .context("failed to take a database connection")?;
        let removed = client
            .execute(
                "DELETE FROM auth_tokens WHERE token_hash = $1",
                &[&token_hash],
            )
            .await
            .context("failed to remove the sign-in token")?;
        Ok(removed > 0)
    }

    /// The sign-in token with the hash, if it is kept.
    pub async fn auth_token(&self, token_hash: &[u8]) -> Result<Option<AuthTokenRow>, StoreError> {
        let client = self
            .pool
            .get()
            .await
            .context("failed to take a database connection")?;
        let row = client
            .query_opt(
                "SELECT user_id, created_at_secs, last_used_at_secs
                 FROM auth_tokens WHERE token_hash = $1",
                &[&token_hash],
            )
            .await
            .context("failed to read the sign-in token")?;
        let Some(row) = row else {
            return Ok(None);
        };
        Ok(Some(
            auth_token_row(&row).context("failed to read the sign-in token's row")?,
        ))
    }

    /// The user the sign-in token with the hash signs in, at `now_secs`. A
    /// token unused for `UNUSED_TOKEN_LIMIT_SECS` is deleted and signs in no
    /// one. A token's last use is written only when it is at least
    /// `TOKEN_TOUCH_INTERVAL_SECS` old.
    pub async fn use_auth_token(
        &self,
        token_hash: &[u8],
        now_secs: i64,
    ) -> Result<Option<TokenUse>, StoreError> {
        let client = self
            .pool
            .get()
            .await
            .context("failed to take a database connection")?;
        let row = client
            .query_opt(
                "SELECT user_id, created_at_secs, last_used_at_secs
                 FROM auth_tokens WHERE token_hash = $1",
                &[&token_hash],
            )
            .await
            .context("failed to read the sign-in token")?;
        let Some(row) = row else {
            return Ok(None);
        };
        let token = auth_token_row(&row).context("failed to read the sign-in token's row")?;
        let unused_secs = now_secs - token.last_used_at_secs;
        if unused_secs >= UNUSED_TOKEN_LIMIT_SECS {
            client
                .execute(
                    "DELETE FROM auth_tokens WHERE token_hash = $1",
                    &[&token_hash],
                )
                .await
                .context("failed to remove the sign-in token")?;
            return Ok(None);
        }
        let mut recorded = false;
        if unused_secs >= TOKEN_TOUCH_INTERVAL_SECS {
            // The condition keeps a request that read the row earlier from
            // moving the time back.
            recorded = client
                .execute(
                    "UPDATE auth_tokens SET last_used_at_secs = $2
                     WHERE token_hash = $1 AND last_used_at_secs < $2",
                    &[&token_hash, &now_secs],
                )
                .await
                .context("failed to record the sign-in token's use")?
                > 0;
        }
        Ok(Some(TokenUse {
            user_id: token.user_id,
            recorded,
        }))
    }

    /// The role of the user in the team, or None when the user is not a
    /// member or the team does not exist.
    pub async fn member_role(
        &self,
        team_id: &str,
        user_id: &str,
    ) -> Result<Option<MemberRole>, StoreError> {
        let client = self
            .pool
            .get()
            .await
            .context("failed to take a database connection")?;
        let row = client
            .query_opt(
                "SELECT role FROM members WHERE team_id = $1 AND user_id = $2",
                &[&team_id, &user_id],
            )
            .await
            .context("failed to read the member's role")?;
        let Some(row) = row else {
            return Ok(None);
        };
        let role: String = row
            .try_get("role")
            .context("failed to read a member's role")?;
        Ok(Some(MemberRole::parse(&role).with_context(|| {
            format!("a member has the unknown role {role}")
        })?))
    }

    /// The user with the id, if any.
    pub async fn user(&self, user_id: &str) -> Result<Option<User>, StoreError> {
        let client = self
            .pool
            .get()
            .await
            .context("failed to take a database connection")?;
        let row = client
            .query_opt("SELECT id, email FROM users WHERE id = $1", &[&user_id])
            .await
            .context("failed to read the user")?;
        let Some(row) = row else {
            return Ok(None);
        };
        Ok(Some(User {
            id: row.try_get("id").context("failed to read the user's id")?,
            email: row
                .try_get("email")
                .context("failed to read the user's email")?,
        }))
    }

    /// The provider accounts that sign the user in, ordered by provider.
    pub async fn identities(&self, user_id: &str) -> Result<Vec<UserIdentity>, StoreError> {
        let client = self
            .pool
            .get()
            .await
            .context("failed to take a database connection")?;
        let rows = client
            .query(
                "SELECT provider, email FROM identities WHERE user_id = $1
                 ORDER BY provider COLLATE \"C\", subject COLLATE \"C\"",
                &[&user_id],
            )
            .await
            .context("failed to read the user's identities")?;
        let mut identities = Vec::with_capacity(rows.len());
        for row in rows {
            identities.push(UserIdentity {
                provider: row
                    .try_get("provider")
                    .context("failed to read an identity's provider")?,
                email: row
                    .try_get("email")
                    .context("failed to read an identity's email")?,
            });
        }
        Ok(identities)
    }

    /// The teams the user is a member of: their personal team first, then
    /// the others by name.
    pub async fn user_teams(&self, user_id: &str) -> Result<Vec<UserTeam>, StoreError> {
        let client = self
            .pool
            .get()
            .await
            .context("failed to take a database connection")?;
        let rows = client
            .query(
                "SELECT teams.id, teams.name, teams.personal_of IS NOT DISTINCT FROM $1 AS personal, members.role
                 FROM members JOIN teams ON teams.id = members.team_id
                 WHERE members.user_id = $1
                 ORDER BY personal DESC, teams.name COLLATE \"C\", teams.id COLLATE \"C\"",
                &[&user_id],
            )
            .await
            .context("failed to read the user's teams")?;
        let mut teams = Vec::with_capacity(rows.len());
        for row in rows {
            let role: String = row
                .try_get("role")
                .context("failed to read a member's role")?;
            teams.push(UserTeam {
                id: row.try_get("id").context("failed to read a team's id")?,
                name: row
                    .try_get("name")
                    .context("failed to read a team's name")?,
                personal: row
                    .try_get("personal")
                    .context("failed to read whether a team is personal")?,
                role: MemberRole::parse(&role)
                    .with_context(|| format!("a member has the unknown role {role}"))?,
            });
        }
        Ok(teams)
    }

    /// Signs in the user `identity` belongs to and keeps the token with
    /// `token_hash` for them, in one transaction. An identity no user has
    /// goes to `first_sign_in`.
    pub async fn sign_in(
        &self,
        identity: &ProviderIdentity,
        invitation: Option<&str>,
        token_hash: &[u8],
    ) -> Result<SignInOutcome, StoreError> {
        let mut client = self
            .pool
            .get()
            .await
            .context("failed to take a database connection")?;
        let tx = client
            .transaction()
            .await
            .context("failed to begin transaction")?;
        let user_id = match user_by_identity(&tx, &identity.provider, &identity.subject).await? {
            Some(user_id) => user_id,
            None => match first_sign_in(&tx, identity, invitation).await? {
                SignInOutcome::SignedIn { user_id } => user_id,
                // Dropping `tx` rolls back what the first sign-in wrote.
                refused => return Ok(refused),
            },
        };
        insert_auth_token(&tx, token_hash, &user_id).await?;
        tx.commit().await.context("failed to commit the sign-in")?;
        Ok(SignInOutcome::SignedIn { user_id })
    }

    /// Writes a service invitation that makes a personal team, valid for
    /// `days`, and returns its code.
    pub async fn create_service_invitation(&self, days: i64) -> Result<InvitationCode, StoreError> {
        let mut client = self
            .pool
            .get()
            .await
            .context("failed to take a database connection")?;
        let tx = client
            .transaction()
            .await
            .context("failed to begin transaction")?;
        let code = insert_service_invitation(&tx, None, days).await?;
        tx.commit()
            .await
            .context("failed to commit the invitation")?;
        Ok(code)
    }

    /// Whether `code` is an invitation that is unused and unexpired.
    pub async fn invitation_valid(&self, code: &str) -> Result<bool, StoreError> {
        let client = self
            .pool
            .get()
            .await
            .context("failed to take a database connection")?;
        let row = client
            .query_opt(
                "SELECT 1 FROM invitations
                 WHERE code_hash = $1 AND used_at_secs IS NULL AND expires_at_secs > $2",
                &[
                    &invitation_hash(code),
                    &bosun_common::time::unix_secs(SystemTime::now()),
                ],
            )
            .await
            .context("failed to read the invitation")?;
        Ok(row.is_some())
    }
}

/// Creates the user for a first sign-in by `identity`, in `tx`. It needs an
/// unused, unexpired invitation, which it marks used by the new user. An
/// invitation for an imported team makes the user its owner; any other makes
/// the user a personal team. The caller rolls `tx` back on a refusal.
async fn first_sign_in(
    tx: &Transaction<'_>,
    identity: &ProviderIdentity,
    invitation: Option<&str>,
) -> Result<SignInOutcome, anyhow::Error> {
    let Some(invitation) = invitation else {
        return Ok(SignInOutcome::InvitationRequired);
    };
    let now = bosun_common::time::unix_secs(SystemTime::now());
    let user_id = uuid::Uuid::new_v4().to_string();
    // `used_by` names the user, so the user's row comes first.
    tx.execute(
        "INSERT INTO users (id, email, created_at_secs) VALUES ($1, $2, $3)",
        &[&user_id, &identity.email, &now],
    )
    .await
    .context("failed to add the user")?;
    // One statement checks and uses the code, so a second sign-in with the
    // same code waits for this one's row lock and then finds it used.
    let used = tx
        .query_opt(
            "UPDATE invitations SET used_at_secs = $2, used_by = $3
             WHERE code_hash = $1 AND used_at_secs IS NULL AND expires_at_secs > $2
             RETURNING team_id",
            &[&invitation_hash(invitation), &now, &user_id],
        )
        .await
        .context("failed to use the invitation")?;
    let Some(used) = used else {
        return Ok(SignInOutcome::InvitationInvalid);
    };
    let imported_team: Option<String> = used
        .try_get("team_id")
        .context("failed to read the invitation's team")?;
    tx.execute(
        "INSERT INTO identities (user_id, provider, subject, email) VALUES ($1, $2, $3, $4)",
        &[
            &user_id,
            &identity.provider,
            &identity.subject,
            &identity.email,
        ],
    )
    .await
    .context("failed to add the identity")?;
    let team_id = match imported_team {
        Some(team_id) => {
            let team_id = TeamId::trusted(team_id).context("an invitation has an empty team")?;
            match claim_imported_team(tx, &team_id, &user_id).await {
                Ok(()) => {}
                Err(ClaimError::NotClaimable { .. }) => {
                    return Ok(SignInOutcome::InvitationInvalid);
                }
                Err(ClaimError::Internal(error)) => return Err(error),
            }
            team_id.as_str().to_string()
        }
        None => {
            let team_id = uuid::Uuid::new_v4().to_string();
            tx.execute(
                "INSERT INTO teams (id, name, personal_of) VALUES ($1, $2, $3)",
                &[&team_id, &PERSONAL_TEAM_NAME, &user_id],
            )
            .await
            .context("failed to add the personal team")?;
            team_id
        }
    };
    tx.execute(
        "INSERT INTO members (team_id, user_id, role) VALUES ($1, $2, 'admin')",
        &[&team_id, &user_id],
    )
    .await
    .context("failed to add the team's member")?;
    Ok(SignInOutcome::SignedIn { user_id })
}

fn auth_token_row(row: &Row) -> Result<AuthTokenRow, tokio_postgres::Error> {
    Ok(AuthTokenRow {
        user_id: row.try_get("user_id")?,
        created_at_secs: row.try_get("created_at_secs")?,
        last_used_at_secs: row.try_get("last_used_at_secs")?,
    })
}

async fn user_by_identity(
    tx: &Transaction<'_>,
    provider: &str,
    subject: &str,
) -> Result<Option<String>, anyhow::Error> {
    let row = tx
        .query_opt(
            "SELECT user_id FROM identities WHERE provider = $1 AND subject = $2",
            &[&provider, &subject],
        )
        .await
        .context("failed to look up the identity")?;
    Ok(match row {
        Some(row) => Some(
            row.try_get(0)
                .context("failed to read the identity's user")?,
        ),
        None => None,
    })
}

async fn insert_auth_token(
    tx: &Transaction<'_>,
    token_hash: &[u8],
    user_id: &str,
) -> Result<(), anyhow::Error> {
    let now = bosun_common::time::unix_secs(SystemTime::now());
    tx.execute(
        "INSERT INTO auth_tokens (token_hash, user_id, created_at_secs, last_used_at_secs)
             VALUES ($1, $2, $3, $3)",
        &[&token_hash, &user_id, &now],
    )
    .await
    .context("failed to keep the sign-in token")?;
    Ok(())
}

/// A person's account at an identity provider, as a sign-in found it.
/// `email` is for display only: the account is `(provider, subject)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderIdentity {
    pub provider: String,
    pub subject: String,
    pub email: Option<String>,
}

/// How a sign-in ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignInOutcome {
    SignedIn {
        user_id: String,
    },
    /// No user has the identity, and the sign-in carried no invitation.
    InvitationRequired,
    /// No user has the identity, and the sign-in's invitation is unknown,
    /// used or expired.
    InvitationInvalid,
}

/// A use of a kept sign-in token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenUse {
    pub user_id: String,
    /// True when this use was written as the token's last use, which
    /// happens at most once a minute.
    pub recorded: bool,
}

/// A kept sign-in token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthTokenRow {
    pub user_id: String,
    pub created_at_secs: i64,
    pub last_used_at_secs: i64,
}

/// A user of the control plane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct User {
    pub id: String,
    /// The email of the identity the user first signed in with, for display.
    pub email: Option<String>,
}

/// A provider account that signs a user in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UserIdentity {
    pub provider: String,
    /// The email the provider gave, for display.
    pub email: Option<String>,
}

/// What a member may do in a team.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum MemberRole {
    Admin,
    Member,
}

impl MemberRole {
    /// The role `members.role` holds. None for any other text.
    pub fn parse(role: &str) -> Option<Self> {
        match role {
            "admin" => Some(Self::Admin),
            "member" => Some(Self::Member),
            _ => None,
        }
    }
}

/// A team a user is a member of.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UserTeam {
    pub id: String,
    pub name: String,
    /// True for the team the user's first sign-in made or claimed.
    pub personal: bool,
    pub role: MemberRole,
}

/// One of a team's model API keys as a client sees it. The value is never
/// part of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderKeyInfo {
    pub provider: String,
    pub label: String,
    pub created_at_secs: i64,
    /// When a model call last used the key, if one has.
    pub last_used_at_secs: Option<i64>,
    /// The ids of the users whose trees have made model calls with this
    /// provider, in order.
    pub users: Vec<String>,
}

impl TeamStore {
    pub fn for_team(pool: Pool, master_key: &MasterKey, team_id: TeamId) -> Self {
        let key = TeamKey::derive(master_key, team_id.as_str());
        Self { pool, team_id, key }
    }

    pub fn team_id(&self) -> &TeamId {
        &self.team_id
    }

    /// Runs `f` in a read transaction of its own that sets `app.team_id`,
    /// and commits when `f` succeeds. A `StoreError` that `f` returns inside
    /// its error is returned as it is, not as `Internal`.
    pub(crate) async fn in_team<T, F>(&self, f: F) -> Result<T, StoreError>
    where
        F: AsyncFnOnce(&Transaction<'_>) -> Result<T, anyhow::Error>,
    {
        self.transaction(Access::Read, f).await
    }

    /// `in_team` for a method that writes: it runs after every other write
    /// transaction of the team.
    pub(crate) async fn in_team_write<T, F>(&self, f: F) -> Result<T, StoreError>
    where
        F: AsyncFnOnce(&Transaction<'_>) -> Result<T, anyhow::Error>,
    {
        self.transaction(Access::Write, f).await
    }

    /// `in_team` after checking the session exists.
    async fn in_session<T, F>(&self, session_id: &str, f: F) -> Result<T, StoreError>
    where
        F: AsyncFnOnce(&Transaction<'_>, &str) -> Result<T, anyhow::Error>,
    {
        self.session_transaction(Access::Read, session_id, f).await
    }

    /// `in_team_write` after checking the session exists, so writes to
    /// dependent tables fail with `SessionNotFound` instead of inserting
    /// orphan rows.
    async fn in_session_write<T, F>(&self, session_id: &str, f: F) -> Result<T, StoreError>
    where
        F: AsyncFnOnce(&Transaction<'_>, &str) -> Result<T, anyhow::Error>,
    {
        self.session_transaction(Access::Write, session_id, f).await
    }

    /// `in_team_write` after checking the skill repo exists, so repo writes
    /// fail with `RepoNotFound` instead of succeeding without effect or
    /// inserting orphan packages.
    async fn in_skill_repo_write<T, F>(&self, repo: &str, f: F) -> Result<T, StoreError>
    where
        F: AsyncFnOnce(&Transaction<'_>, &str) -> Result<T, anyhow::Error>,
    {
        self.in_team_write(async |tx| {
            ensure_skill_repo_exists(tx, repo).await?;
            f(tx, repo).await
        })
        .await
    }

    /// `in_team_write` after checking the MCP server exists, so server writes
    /// fail with `McpServerNotFound` instead of succeeding without effect.
    async fn in_mcp_server_write<T, F>(&self, name: &str, f: F) -> Result<T, StoreError>
    where
        F: AsyncFnOnce(&Transaction<'_>, &str) -> Result<T, anyhow::Error>,
    {
        self.in_team_write(async |tx| {
            ensure_mcp_server_exists(tx, name).await?;
            f(tx, name).await
        })
        .await
    }

    async fn session_transaction<T, F>(
        &self,
        access: Access,
        session_id: &str,
        f: F,
    ) -> Result<T, StoreError>
    where
        F: AsyncFnOnce(&Transaction<'_>, &str) -> Result<T, anyhow::Error>,
    {
        self.transaction(access, async |tx| {
            ensure_session_exists(tx, session_id).await?;
            f(tx, session_id).await
        })
        .await
    }

    async fn transaction<T, F>(&self, access: Access, f: F) -> Result<T, StoreError>
    where
        F: AsyncFnOnce(&Transaction<'_>) -> Result<T, anyhow::Error>,
    {
        let result = async {
            let mut client = self
                .pool
                .get()
                .await
                .context("failed to take a database connection")?;
            let tx = client
                .transaction()
                .await
                .context("failed to begin transaction")?;
            tx.execute(
                "SELECT set_config('app.team_id', $1, true)",
                &[&self.team_id.as_str()],
            )
            .await
            .context("failed to set the transaction's team")?;
            // A team's writes take turns: a reader moves its cursor past
            // every seq it reads, so seqs must commit in the order they were
            // taken, and a body that reads and then writes must run alone.
            // Readers read one team's events only, so the order within a team
            // is enough although events.seq is one sequence for every team.
            // Two teams whose ids hash alike only share a lock.
            if access == Access::Write {
                tx.execute(
                    "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
                    &[&self.team_id.as_str()],
                )
                .await
                .context("failed to take the team's write lock")?;
            }
            let value = f(&tx).await?;
            tx.commit().await.context("failed to commit transaction")?;
            Ok::<T, anyhow::Error>(value)
        }
        .await;
        result.map_err(|error| match error.downcast::<StoreError>() {
            Ok(store_error) => store_error,
            Err(error) => StoreError::Internal(error),
        })
    }

    pub(crate) fn team(&self) -> &str {
        self.team_id.as_str()
    }

    /// Writes the session's row. `created_by` is the user who started it.
    pub async fn create_session(
        &self,
        session: &Session,
        created_by: &str,
    ) -> Result<(), StoreError> {
        self.in_team_write(async |tx| insert_session(tx, self.team(), session, created_by).await)
            .await
    }

    /// Writes a child session's row. Its `created_by` is its parent's, read
    /// in the same transaction.
    pub async fn create_child_session(&self, child: &Session) -> Result<(), StoreError> {
        let parent_id = child
            .parent_id
            .as_deref()
            .context("a child session must name its parent")?;
        self.in_team_write(async |tx| {
            let Some(parent) = tx
                .query_opt(
                    "SELECT created_by FROM sessions WHERE id = $1",
                    &[&parent_id],
                )
                .await
                .context("failed to query the parent's creator")?
            else {
                return Err(anyhow::Error::new(StoreError::SessionNotFound {
                    id: parent_id.to_string(),
                }));
            };
            let created_by: String = parent
                .try_get(0)
                .context("failed to read the parent's creator")?;
            insert_session(tx, self.team(), child, &created_by).await
        })
        .await
    }

    /// The two answers a fork needs, from one moment: the session's row and its
    /// window's messages. The caller holds those and copies exactly them, so what
    /// the fork carries is what the state check saw — not whatever the original
    /// appended while the clone ran, and not a row another writer rewrote in
    /// place in the meantime.
    pub async fn fork_source(&self, session_id: &str) -> Result<Option<ForkSource>, StoreError> {
        self.in_team(async |tx| {
            let Some(session) = read_session(tx, session_id).await? else {
                return Ok(None);
            };
            let window = read_window(tx, session_id).await?;
            Ok(Some(ForkSource { session, window }))
        })
        .await
    }

    /// Forks a session's thread into `fork`, in one transaction: the fork's own
    /// row, the rows `window` names, and the tool-call rows those messages carry.
    /// The original is not written to — it keeps its thread, its events and no
    /// note that it was forked — so the two sessions are independent from here
    /// on. The fork's `created_by` is `created_by`, the user who forked it.
    ///
    /// The rows are the caller's, taken from a [`TeamStore::fork_source`] read:
    /// the copy is that snapshot and nothing newer. The transaction re-checks
    /// that the session is still waiting for input, because a session that
    /// stopped, or was interrupted, while the fork's clone ran is no longer
    /// forkable and must not be copied silently. The copied messages land as
    /// the fork's own message events, so the fork's readers replay the thread
    /// it started from: the original's active thread, which for a compacted
    /// session is its kept rows with the summary that closed them. Returns how
    /// many messages were copied.
    pub async fn fork_session(
        &self,
        fork: &Session,
        created_by: &str,
        original_id: &str,
        window: &[(i64, Message)],
    ) -> Result<usize, StoreError> {
        self.in_team_write(async |tx| {
            let source = tx
                .query_opt("SELECT state FROM sessions WHERE id = $1", &[&original_id])
                .await
                .context("failed to query the source state")?;
            // A source that vanished while the clone ran is gone rather than
            // unforkable: the caller reports it the way the first check does.
            let Some(source) = source else {
                return Err(anyhow::Error::new(StoreError::SessionNotFound {
                    id: original_id.to_string(),
                }));
            };
            let state: String = source
                .try_get(0)
                .context("failed to read the source state")?;
            let state: SessionState =
                serde_json::from_str(&state).context("failed to parse the source state")?;
            if state != SessionState::WaitingForInput {
                return Err(anyhow::Error::new(StoreError::ForkSourceChanged {
                    id: original_id.to_string(),
                    state: state.as_str().to_string(),
                }));
            }
            insert_session(tx, self.team(), fork, created_by).await?;
            for (_, message) in window {
                insert_message(tx, self.team(), &self.key, &fork.id, message).await?;
            }
            copy_tool_calls(tx, self.team(), &fork.id, original_id, window).await?;
            Ok(window.len())
        })
        .await
    }

    pub async fn get_session(&self, id: &str) -> Result<Option<Session>, StoreError> {
        self.in_team(async |tx| read_session(tx, id).await).await
    }

    /// Every session, the chats about decisions included.
    pub async fn list_sessions(&self) -> Result<Vec<Session>, StoreError> {
        self.in_team(async |tx| read_sessions(tx, "TRUE", &[]).await)
            .await
    }

    /// Every session the reader works with: every session but the chats
    /// about decisions, which belong to their decisions.
    pub async fn list_work_sessions(&self) -> Result<Vec<Session>, StoreError> {
        self.in_team(async |tx| read_sessions(tx, NOT_A_DECISION_CHAT, &[]).await)
            .await
    }

    /// The sessions of the tree `root_id`, the root included, ordered by id.
    pub async fn tree_sessions(&self, root_id: &str) -> Result<Vec<Session>, StoreError> {
        self.in_team(async |tx| read_sessions(tx, "owner_id = $1", &[&root_id]).await)
            .await
    }

    /// The sessions `parent_id` spawned, ordered by id. The loop reads this
    /// per wake to build the parent's manifest of live children.
    pub async fn child_sessions(&self, parent_id: &str) -> Result<Vec<Session>, StoreError> {
        self.in_team(async |tx| read_sessions(tx, "parent_id = $1", &[&parent_id]).await)
            .await
    }

    /// Updates the session state and emits the matching `Event::State` in one
    /// transaction, so the SSE stream and the sessions table never diverge.
    /// Callers must not append the event separately.
    pub async fn set_state(&self, id: &str, state: SessionState) -> Result<(), StoreError> {
        self.in_session_write(id, async |tx, session_id| {
            set_state_tx(tx, self.team(), session_id, state).await
        })
        .await
    }

    /// Marks the session interrupted, recording why, and emits the matching
    /// `Event::State` in one transaction, so the SSE stream, the sessions
    /// table and the recorded cause never diverge. Callers must not append
    /// the event separately. A later `set_state` keeps the recorded cause,
    /// which is why the session was last interrupted.
    pub async fn mark_interrupted(
        &self,
        id: &str,
        cause: InterruptCause,
    ) -> Result<(), StoreError> {
        self.in_session_write(id, async |tx, session_id| {
            tx.execute(
                "UPDATE sessions SET state = $1, interrupt_cause = $2 WHERE id = $3",
                &[
                    &serde_json::to_string(&SessionState::Interrupted)?,
                    &serde_json::to_string(&cause)?,
                    &session_id,
                ],
            )
            .await
            .context("failed to mark the session interrupted")?;
            append_event(
                tx,
                self.team(),
                session_id,
                "state",
                &Event::State {
                    at_ms: Some(now_ms()),
                    state: SessionState::Interrupted,
                    interrupt_cause: Some(cause),
                },
            )
            .await?;
            Ok(())
        })
        .await
    }

    /// Updates the session permission and emits the matching
    /// `Event::Permission` in one transaction. Callers must not append the
    /// event separately.
    pub async fn set_permission(&self, id: &str, permission: Permission) -> Result<(), StoreError> {
        self.in_session_write(id, async |tx, session_id| {
            tx.execute(
                "UPDATE sessions SET permission = $1 WHERE id = $2",
                &[&serde_json::to_string(&permission)?, &session_id],
            )
            .await
            .context("failed to update session permission")?;
            append_event(
                tx,
                self.team(),
                session_id,
                "permission",
                &Event::Permission {
                    at_ms: Some(now_ms()),
                    permission,
                },
            )
            .await?;
            Ok(())
        })
        .await
    }

    /// Applies a persona switch: the session's persona, model, permission and
    /// allowed-tools spec are replaced in one transaction, so the event
    /// stream and the sessions table never diverge. The `persona` event is
    /// always emitted; when the new permission differs from the stored one,
    /// the matching `Event::Permission` is emitted in the same transaction.
    /// Callers must not append either event separately.
    pub async fn switch_persona(
        &self,
        id: &str,
        persona: &str,
        model: &str,
        permission: Permission,
        allowed_tools: &str,
    ) -> Result<(), StoreError> {
        self.in_session_write(id, async |tx, session_id| {
            let permission_json = serde_json::to_string(&permission)?;
            let previous: String = tx
                .query_one(
                    "SELECT permission FROM sessions WHERE id = $1",
                    &[&session_id],
                )
                .await
                .context("failed to read the stored permission")?
                .try_get(0)
                .context("failed to read the stored permission")?;
            tx.execute(
                "UPDATE sessions SET persona = $1, model = $2, permission = $3, allowed_tools = $4
                 WHERE id = $5",
                &[
                    &persona,
                    &model,
                    &permission_json,
                    &allowed_tools,
                    &session_id,
                ],
            )
            .await
            .context("failed to update the session persona")?;
            append_event(
                tx,
                self.team(),
                session_id,
                "persona",
                &Event::Persona {
                    at_ms: Some(now_ms()),
                    persona: persona.to_string(),
                },
            )
            .await?;
            if previous != permission_json {
                append_event(
                    tx,
                    self.team(),
                    session_id,
                    "permission",
                    &Event::Permission {
                        at_ms: Some(now_ms()),
                        permission,
                    },
                )
                .await?;
            }
            Ok(())
        })
        .await
    }

    /// Records the model's description of the session: what it is for and
    /// what it is doing now. It is a field of the session row, not a
    /// transcript message, so the thread and the model's context are
    /// untouched. No event is written: a client reads the summary from the
    /// session list it already fetches.
    pub async fn set_summary(&self, id: &str, summary: &str) -> Result<(), StoreError> {
        self.in_session_write(id, async |tx, session_id| {
            tx.execute(
                "UPDATE sessions SET summary = $1 WHERE id = $2",
                &[&summary, &session_id],
            )
            .await
            .context("failed to update the session summary")?;
            Ok(())
        })
        .await
    }

    /// Replaces the session's task list and appends the matching
    /// `Event::Todos` in one transaction, so a client following the stream and
    /// a loop reading the row back after a restart see the same list.
    pub async fn set_todos(&self, id: &str, items: &[Value]) -> Result<(), StoreError> {
        self.in_session_write(id, async |tx, session_id| {
            tx.execute(
                "UPDATE sessions SET todos = $1 WHERE id = $2",
                &[&serde_json::to_string(items)?, &session_id],
            )
            .await
            .context("failed to update the session task list")?;
            append_event(
                tx,
                self.team(),
                session_id,
                "todos",
                &Event::Todos {
                    at_ms: Some(now_ms()),
                    items: items.to_vec(),
                },
            )
            .await?;
            Ok(())
        })
        .await
    }

    /// The session's task list as `todowrite` last replaced it; empty when it
    /// never wrote one.
    pub async fn todos(&self, id: &str) -> Result<Vec<Value>, StoreError> {
        self.in_session(id, async |tx, session_id| read_todos(tx, session_id).await)
            .await
    }

    /// Appends the message and the matching `Event::Message` in one
    /// transaction, so the SSE stream and the transcript never diverge.
    pub async fn append_message(
        &self,
        session_id: &str,
        role: Role,
        block: &Block,
    ) -> Result<i64, StoreError> {
        Ok(self
            .append_message_as_stored(session_id, role, block)
            .await?
            .0)
    }

    /// `append_message`, returning the message as stored as well: a tool
    /// result comes back with its secret values replaced.
    pub async fn append_message_as_stored(
        &self,
        session_id: &str,
        role: Role,
        block: &Block,
    ) -> Result<(i64, Message), StoreError> {
        self.in_session_write(session_id, async |tx, session_id| {
            let message = Message {
                role,
                block: block.clone(),
            };
            insert_stored_message(tx, self.team(), &self.key, session_id, message).await
        })
        .await
    }

    /// Appends a tool result and merges each path it changed into its tree's
    /// file list, in one transaction. The tree is the session's owner. A path
    /// written again gets a new row id, so the ids order the list newest
    /// first, and only the newest `MAX_FILES` paths of a tree are kept.
    /// Returns the row's id and the message as stored, with its secret values
    /// replaced.
    pub async fn append_tool_result(
        &self,
        session_id: &str,
        message: &Message,
        files: Vec<FileChange>,
    ) -> Result<(i64, Message), StoreError> {
        self.in_session_write(session_id, async |tx, session_id| {
            if !files.is_empty() {
                let root_id: String = tx
                    .query_one(
                        "SELECT owner_id FROM sessions WHERE id = $1",
                        &[&session_id],
                    )
                    .await
                    .context("failed to read the session's tree")?
                    .try_get(0)
                    .context("failed to read the session's tree")?;
                for file in files {
                    merge_tree_file(tx, self.team(), &root_id, file).await?;
                }
                tx.execute(
                    "DELETE FROM tree_files WHERE root_id = $1 AND id NOT IN
                     (SELECT id FROM tree_files WHERE root_id = $1 ORDER BY id DESC LIMIT $2)",
                    &[&root_id, &(MAX_FILES as i64)],
                )
                .await
                .context("failed to trim the tree's files")?;
            }
            insert_stored_message(tx, self.team(), &self.key, session_id, message.clone()).await
        })
        .await
    }

    /// The files the tree `root_id` changed, newest first.
    pub async fn tree_files(&self, root_id: &str) -> Result<Vec<FileChange>, StoreError> {
        self.in_team(async |tx| {
            let rows = tx
                .query(
                    "SELECT path, op, added, removed, by_session, at_ms, diff
                     FROM tree_files WHERE root_id = $1 ORDER BY id DESC",
                    &[&root_id],
                )
                .await
                .context("failed to query the tree's files")?;
            rows.iter().map(tree_file_from_row).collect()
        })
        .await
    }

    /// Appends an arbitrary event. The store's own write methods emit their
    /// matching events, so this is only for events they do not produce.
    pub async fn append_event(&self, session_id: &str, event: &Event) -> Result<i64, StoreError> {
        self.in_session_write(session_id, async |tx, session_id| {
            append_event(tx, self.team(), session_id, "event", event).await
        })
        .await
    }

    pub async fn events_after(
        &self,
        session_id: &str,
        after: i64,
    ) -> Result<Vec<(i64, Event)>, StoreError> {
        let events = self
            .scoped_events_after(EventScope::Session(session_id.to_string()), after)
            .await?;
        Ok(events
            .events
            .into_iter()
            .map(|event| (event.seq, event.event))
            .collect())
    }

    /// The events `scope` covers past `after`, in seq order, each with the
    /// session that wrote it. Seqs are global across sessions, so one cursor
    /// orders a whole tree.
    pub async fn scoped_events_after(
        &self,
        scope: EventScope,
        after: i64,
    ) -> Result<ScopedEvents, StoreError> {
        let read = self
            .in_team(async |tx| {
                let rows = tx
                    .query(
                        &format!(
                            "SELECT seq, session_id, payload FROM events
                             WHERE {} AND seq > $2 ORDER BY seq",
                            scope_filter(&scope)
                        ),
                        &[&scope_key(&scope), &after],
                    )
                    .await
                    .context("failed to query events")?;
                read_event_rows(&rows)
            })
            .await?;
        read.log_skipped();
        Ok(ScopedEvents {
            events: read.events,
            last_seq: read.last_seq,
        })
    }

    /// The newest message event of session `id`, with its seq.
    pub async fn newest_message_event(&self, id: &str) -> Result<Option<ScopedEvent>, StoreError> {
        let read = self
            .in_team(async |tx| {
                let rows = tx
                    .query(
                        "SELECT seq, session_id, payload FROM events
                         WHERE session_id = $1 AND (payload::jsonb ->> 'kind') = 'message'
                         ORDER BY seq DESC LIMIT 1",
                        &[&id],
                    )
                    .await
                    .context("failed to query the newest message")?;
                read_event_rows(&rows)
            })
            .await?;
        read.log_skipped();
        Ok(read.events.into_iter().next())
    }

    /// The last `messages` message events before `before`, and every other
    /// event between the first of them and `before`, in seq order. With no
    /// `before` the page ends at the session's newest event. Counting message
    /// events, not all events, keeps the page the same size to a reader
    /// whatever the loop's activity and metering add between messages.
    /// `more` says whether the session has events older than the page. A page
    /// holds at least one message: an empty page would say `more` without
    /// moving back, and a reader that follows `more` would never stop.
    pub async fn events_page(
        &self,
        session_id: &str,
        before: Option<i64>,
        messages: usize,
    ) -> Result<EventsPage, StoreError> {
        let page = self
            .scoped_events_page(
                EventScope::Session(session_id.to_string()),
                before,
                messages,
            )
            .await?;
        Ok(EventsPage {
            events: page
                .events
                .into_iter()
                .map(|event| (event.seq, event.event))
                .collect(),
            more: page.more,
        })
    }

    /// `events_page` over the events `scope` covers: for a tree, the messages
    /// counted are every member's, so a page of a crew holds the newest
    /// `messages` messages whoever wrote them.
    pub async fn scoped_events_page(
        &self,
        scope: EventScope,
        before: Option<i64>,
        messages: usize,
    ) -> Result<ScopedEventsPage, StoreError> {
        let before = before.unwrap_or(i64::MAX);
        let offset = i64::try_from(messages.max(1) - 1).unwrap_or(i64::MAX);
        let (read, more) = self
            .in_team(async |tx| {
                let filter = scope_filter(&scope);
                let key = scope_key(&scope);
                // The page starts at the oldest message it holds. When the scope
                // has fewer messages than the page, it starts at the first event.
                let start: i64 = match tx
                    .query_opt(
                        &format!(
                            "SELECT seq FROM events
                             WHERE {filter} AND seq < $2
                               AND (payload::jsonb ->> 'kind') = 'message'
                             ORDER BY seq DESC LIMIT 1 OFFSET $3"
                        ),
                        &[&key, &before, &offset],
                    )
                    .await
                    .context("failed to find the page's first message")?
                {
                    Some(row) => row
                        .try_get(0)
                        .context("failed to read the page's first message")?,
                    None => 0,
                };
                let more: bool = tx
                    .query_one(
                        &format!("SELECT EXISTS(SELECT 1 FROM events WHERE {filter} AND seq < $2)"),
                        &[&key, &start],
                    )
                    .await
                    .context("failed to check for older events")?
                    .try_get(0)
                    .context("failed to check for older events")?;
                let rows = tx
                    .query(
                        &format!(
                            "SELECT seq, session_id, payload FROM events
                             WHERE {filter} AND seq >= $2 AND seq < $3 ORDER BY seq"
                        ),
                        &[&key, &start, &before],
                    )
                    .await
                    .context("failed to query event page")?;
                Ok((read_event_rows(&rows)?, more))
            })
            .await?;
        read.log_skipped();
        Ok(ScopedEventsPage {
            events: read.events,
            more,
            last_seq: read.last_seq,
        })
    }

    /// Returns the session's messages with their row ids, in insertion order.
    /// The id lets compaction compute the archive boundary after a restart.
    pub async fn messages(
        &self,
        session_id: &str,
        include_archived: bool,
    ) -> Result<Vec<(i64, Message)>, StoreError> {
        self.in_team(async |tx| {
            let sql = if include_archived {
                "SELECT id, role, block FROM messages WHERE session_id = $1 ORDER BY id"
            } else {
                "SELECT id, role, block FROM messages WHERE session_id = $1 AND archived = 0 ORDER BY id"
            };
            let rows = tx
                .query(sql, &[&session_id])
                .await
                .context("failed to query messages")?;
            rows.iter().map(message_from_row).collect()
        })
        .await
    }

    pub async fn mark_archived(
        &self,
        session_id: &str,
        upto_message_id: i64,
    ) -> Result<(), StoreError> {
        self.in_session_write(session_id, async |tx, session_id| {
            tx.execute(
                "UPDATE messages SET archived = 1 WHERE session_id = $1 AND id <= $2",
                &[&session_id, &upto_message_id],
            )
            .await
            .context("failed to archive messages")?;
            Ok(())
        })
        .await
    }

    /// Clears a session's context: the marker row, the archive cut at it, the
    /// rows another writer appended while the turn that cleared was running
    /// (which the cut would otherwise swallow), and the fresh instructions —
    /// all in one transaction. No row can land between the steps and be lost,
    /// and a restart mid-clear leaves the thread as it was rather than
    /// half-cut.
    ///
    /// `own` names the rows the turn itself wrote, which the boundary retires
    /// with the history. Every other row that was in the model's window goes
    /// back into it: the session has not read those, and a clear is the
    /// session's own act, not theirs. A row that was already archived before
    /// the clear stays archived, so a clear never resurrects history.
    ///
    /// Returns the marker's id and the instructions row's id.
    pub async fn clear_context(
        &self,
        session_id: &str,
        own: &[i64],
        reason: &str,
        instructions: &str,
    ) -> Result<(i64, i64), StoreError> {
        self.in_session_write(session_id, async |tx, session_id| {
            let marker_id = cut_context_tx(
                tx,
                self.team(),
                &self.key,
                session_id,
                Some(own),
                reason,
                instructions,
            )
            .await?;
            let instructions_id = insert_message(
                tx,
                self.team(),
                &self.key,
                session_id,
                &Message {
                    role: Role::User,
                    block: Block::Text {
                        text: instructions.to_string(),
                    },
                },
            )
            .await?;
            Ok((marker_id, instructions_id))
        })
        .await
    }

    /// Clears a session's context for its reader: the marker row and the
    /// archive cut at it, in one transaction, and no instructions row — the
    /// session waits for the reader's next message, which starts the new
    /// thread. The marker records an empty `instructions` field, because the
    /// reader gives none.
    ///
    /// The cut retires every active row and restores none. Unlike the agent's
    /// clear this runs outside a turn: there is no row the session has not
    /// read to put back, and the reader's next message is a new row, above the
    /// boundary and active like any other.
    ///
    /// Returns the marker row's id.
    pub async fn clear_context_by_reader(
        &self,
        session_id: &str,
        reason: &str,
    ) -> Result<i64, StoreError> {
        self.in_session_write(session_id, async |tx, session_id| {
            cut_context_tx(tx, self.team(), &self.key, session_id, None, reason, "").await
        })
        .await
    }

    /// Records the tool call row only; the agent loop emits the tool-call
    /// transcript message itself via `append_message`, so no event is written
    /// here or in `complete_tool_call`. A call the thread already holds is left
    /// as it is, and its row's id is returned: a resumed session re-runs it,
    /// and an attempt that stopped between its message and its row leaves the
    /// row missing, which the completion below updates rather than inserts.
    pub async fn append_tool_call(
        &self,
        session_id: &str,
        call_id: &str,
        name: &str,
        args: &Value,
    ) -> Result<i64, StoreError> {
        self.in_session_write(session_id, async |tx, session_id| {
            let inserted = tx
                .query_opt(
                    "INSERT INTO tool_calls (team_id, session_id, call_id, name, args)
                     VALUES ($1, $2, $3, $4, $5)
                     ON CONFLICT (team_id, session_id, call_id) DO NOTHING
                     RETURNING id",
                    &[
                        &self.team(),
                        &session_id,
                        &call_id,
                        &name,
                        &serde_json::to_string(args)?,
                    ],
                )
                .await
                .context("failed to insert tool call")?;
            let row = match inserted {
                Some(row) => row,
                None => tx
                    .query_one(
                        "SELECT id FROM tool_calls WHERE session_id = $1 AND call_id = $2",
                        &[&session_id, &call_id],
                    )
                    .await
                    .context("failed to read the existing tool call")?,
            };
            row.try_get(0).context("failed to read the tool call id")
        })
        .await
    }

    /// Fills in the result of the tool call identified by the session and the
    /// call id; the unique `(team_id, session_id, call_id)` key keeps the
    /// update scoped to that one row. See `append_tool_call` for why no event
    /// is written.
    pub async fn complete_tool_call(
        &self,
        session_id: &str,
        call_id: &str,
        result: &Value,
        is_error: bool,
    ) -> Result<(), StoreError> {
        self.in_session_write(session_id, async |tx, session_id| {
            let mut result = result.clone();
            stored_redactor(tx, self.team(), &self.key)
                .await?
                .redact_value(&mut result);
            tx.execute(
                "UPDATE tool_calls SET result = $1, is_error = $2
                 WHERE session_id = $3 AND call_id = $4",
                &[
                    &serde_json::to_string(&result)?,
                    &i64::from(is_error),
                    &session_id,
                    &call_id,
                ],
            )
            .await
            .context("failed to complete tool call")?;
            Ok(())
        })
        .await
    }

    pub async fn tool_calls(&self, session_id: &str) -> Result<Vec<ToolCall>, StoreError> {
        self.in_team(async |tx| {
            let rows = tx
                .query(
                    "SELECT id, session_id, call_id, name, args, result, is_error
                     FROM tool_calls WHERE session_id = $1 ORDER BY id",
                    &[&session_id],
                )
                .await
                .context("failed to query tool calls")?;
            rows.iter().map(tool_call_from_row).collect()
        })
        .await
    }

    /// Records one model call of `model`, the slot, sent as `model_name` to
    /// `provider`. A call through team connection `connection` records that
    /// connection's use; a call with no connection went through the slot's
    /// default and records the use of the team's key for `provider`.
    // The argument count is fixed by the store API: one value per column.
    #[allow(clippy::too_many_arguments)]
    pub async fn append_model_call(
        &self,
        session_id: &str,
        model: &str,
        model_name: &str,
        provider: &str,
        connection: Option<&str>,
        kind: &str,
        input_tokens: Option<u64>,
        cached_input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        cost: Option<f64>,
    ) -> Result<i64, StoreError> {
        self.in_session_write(session_id, async |tx, session_id| {
            // The row's own column and the event's stamp describe the same
            // moment, so one clock reading fills both.
            let at_ms = now_ms();
            let started_at_secs = (at_ms / 1000) as i64;
            // The call is the tree's user's: a session row carries its tree's
            // `created_by`.
            let model_call_id: i64 = tx
                .query_one(
                    "INSERT INTO model_calls (team_id, session_id, model, provider, kind,
                       input_tokens, cached_input_tokens, output_tokens, cost, started_at_secs,
                       user_id, model_name, connection)
                     SELECT $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, created_by, $11, $12
                     FROM sessions WHERE id = $2
                     RETURNING id",
                    &[
                        &self.team(),
                        &session_id,
                        &model,
                        &provider,
                        &kind,
                        &input_tokens.map(|n| n as i64),
                        &cached_input_tokens.map(|n| n as i64),
                        &output_tokens.map(|n| n as i64),
                        &cost,
                        &started_at_secs,
                        &model_name,
                        &connection,
                    ],
                )
                .await
                .context("failed to insert model call")?
                .try_get(0)
                .context("failed to read the model call id")?;
            // A minute is close enough for Setup, and it keeps the calls of a
            // busy team from writing the key's or connection's row every time.
            let (table, column, name) = match connection {
                Some(connection) => ("model_connections", "name", connection),
                None => ("provider_keys", "provider", provider),
            };
            tx.execute(
                &format!(
                    "UPDATE {table} SET last_used_at_secs = $1
                     WHERE {column} = $2
                       AND (last_used_at_secs IS NULL OR last_used_at_secs <= $3)"
                ),
                &[&started_at_secs, &name, &(started_at_secs - 60)],
            )
            .await
            .context("failed to record the key's use")?;
            append_event(
                tx,
                self.team(),
                session_id,
                "model call",
                &Event::ModelCall {
                    at_ms: Some(at_ms),
                    model: model.to_string(),
                    provider: provider.to_string(),
                    kind: kind.to_string(),
                    input_tokens,
                    cached_input_tokens,
                    output_tokens,
                    cost,
                },
            )
            .await?;
            Ok(model_call_id)
        })
        .await
    }

    pub async fn model_calls(&self, session_id: &str) -> Result<Vec<ModelCall>, StoreError> {
        self.in_team(async |tx| {
            let rows = tx
                .query(
                    "SELECT id, session_id, model, model_name, provider, connection, kind,
                       input_tokens, cached_input_tokens, output_tokens, cost, started_at_secs
                     FROM model_calls WHERE session_id = $1 ORDER BY id",
                    &[&session_id],
                )
                .await
                .context("failed to query model calls")?;
            rows.iter().map(model_call_from_row).collect()
        })
        .await
    }

    /// The append time of the session's newest stamped event, in unix
    /// seconds: the store's record of when the session last did anything.
    /// None when the session has no stamped event. The stamp lives inside the
    /// event payload, so the newest row that carries one is read and its stamp
    /// taken; a row without one — an MCP warning, or an event appended before
    /// events were stamped — is skipped rather than reported as no activity.
    pub async fn last_activity_secs(&self, session_id: &str) -> Result<Option<i64>, StoreError> {
        self.in_session(session_id, async |tx, session_id| {
            let row = tx
                .query_opt(
                    "SELECT payload FROM events
                     WHERE session_id = $1 AND (payload::jsonb ->> 'at_ms') IS NOT NULL
                     ORDER BY seq DESC LIMIT 1",
                    &[&session_id],
                )
                .await
                .context("failed to read the newest stamped event")?;
            let Some(row) = row else {
                return Ok(None);
            };
            let payload: String = row.try_get(0).context("failed to read event payload")?;
            let event: Event =
                serde_json::from_str(&payload).context("failed to parse event payload")?;
            Ok(event.at_ms().map(|at_ms| (at_ms / 1000) as i64))
        })
        .await
    }

    /// What the session is doing, for the session list: its summed model-call
    /// cost, its newest activity, whether its newest message is an unanswered
    /// question, and its task list counted by status. Each part reads one row
    /// or one aggregate, so a list of sessions costs a few small queries each.
    pub async fn session_overview(&self, id: &str) -> Result<SessionOverview, StoreError> {
        self.in_session(id, async |tx, session_id| {
            let row = tx
                .query_one(
                    "SELECT COALESCE(SUM(cost), 0), COUNT(*) FILTER (WHERE cost IS NULL)
                     FROM model_calls WHERE session_id = $1",
                    &[&session_id],
                )
                .await
                .context("failed to sum the session's cost")?;
            let cost = model_cost(&row).context("failed to sum the session's cost")?;
            let activity: Option<String> = tx
                .query_opt(
                    "SELECT payload FROM events
                     WHERE session_id = $1 AND (payload::jsonb ->> 'kind') = 'activity'
                     ORDER BY seq DESC LIMIT 1",
                    &[&session_id],
                )
                .await
                .context("failed to read the newest activity")?
                .map(|row| row.try_get(0))
                .transpose()
                .context("failed to read the newest activity")?;
            let activity = match activity.map(|payload| serde_json::from_str(&payload)) {
                Some(Ok(Event::Activity { at_ms, phase })) => Some(ActivityAt { at_ms, phase }),
                Some(Err(error)) => {
                    warn!(
                        session_id = %session_id,
                        error = %error,
                        "skipped an activity whose payload does not parse"
                    );
                    None
                }
                _ => None,
            };
            let active_at_ms: Option<i64> = tx
                .query_opt(
                    "SELECT (payload::jsonb ->> 'at_ms')::bigint FROM events
                     WHERE session_id = $1 AND (payload::jsonb ->> 'kind') = 'activity'
                       AND (payload::jsonb ->> 'phase') <> 'wake_dropped'
                     ORDER BY seq DESC LIMIT 1",
                    &[&session_id],
                )
                .await
                .context("failed to read the newest work")?
                .map(|row| row.try_get::<_, Option<i64>>(0))
                .transpose()
                .context("failed to read the newest work")?
                .flatten();
            let newest: Option<String> = tx
                .query_opt(
                    "SELECT block FROM messages WHERE session_id = $1 ORDER BY id DESC LIMIT 1",
                    &[&session_id],
                )
                .await
                .context("failed to read the newest message")?
                .map(|row| row.try_get(0))
                .transpose()
                .context("failed to read the newest message")?;
            let asking = match newest {
                Some(block) => matches!(
                    serde_json::from_str(&block).context("failed to parse a block")?,
                    Block::Ask(Ask { answer: None, .. })
                ),
                None => false,
            };
            let items = read_todos(tx, session_id).await?;
            let status =
                |wanted: &str| items.iter().filter(|item| item["status"] == wanted).count();
            Ok(SessionOverview {
                cost: cost.cost,
                unknown_cost_calls: cost.unknown_cost_calls,
                activity,
                active_at_ms: active_at_ms.map(|ms| ms as u64),
                asking,
                tasks: TaskCounts {
                    total: items.len(),
                    done: status("done"),
                    in_progress: status("in_progress"),
                },
            })
        })
        .await
    }

    /// The session's pending raised ask — the direct child whose question it
    /// surfaced, that question's origin leaf, and the surfaced Ask block's
    /// row — when one is.
    pub async fn get_pending_ask(
        &self,
        session_id: &str,
    ) -> Result<Option<PendingAsk>, StoreError> {
        self.in_session(session_id, async |tx, session_id| {
            read_pending_ask(tx, session_id).await
        })
        .await
    }

    /// Records that the session raised `question` as an Ask block in its own
    /// thread at `ask_message_id`, bound to the direct child `child_id` whose
    /// question it raised and to that question's `origin_leaf`. There is one
    /// raised ask per session, so recording again replaces the earlier one.
    pub async fn set_pending_ask(
        &self,
        session_id: &str,
        child_id: &str,
        origin_leaf: &str,
        question: &str,
        ask_message_id: i64,
    ) -> Result<(), StoreError> {
        self.in_session_write(session_id, async |tx, session_id| {
            tx.execute(
                "INSERT INTO pending_asks (team_id, session_id, child_id, origin_leaf, question,
                   ask_message_id)
                 VALUES ($1, $2, $3, $4, $5, $6)
                 ON CONFLICT (team_id, session_id) DO UPDATE SET
                   child_id = excluded.child_id,
                   origin_leaf = excluded.origin_leaf,
                   question = excluded.question,
                   ask_message_id = excluded.ask_message_id",
                &[
                    &self.team(),
                    &session_id,
                    &child_id,
                    &origin_leaf,
                    &question,
                    &ask_message_id,
                ],
            )
            .await
            .context("failed to store the pending ask")?;
            Ok(())
        })
        .await
    }

    /// Drops the session's pending raised ask, when one is. Called when the
    /// ask is answered, when the raised child's next authored event proves
    /// its question closed, or when the session's model takes the raised ask
    /// over by messaging its raised child.
    pub async fn clear_pending_ask(&self, session_id: &str) -> Result<(), StoreError> {
        self.in_session_write(session_id, async |tx, session_id| {
            delete_pending_ask(tx, session_id).await
        })
        .await
    }

    /// Routes a user's answer to the origin leaf whose raised ask is pending
    /// for this session, in one transaction: the text is appended verbatim to
    /// the leaf's thread, the answer is recorded on the surfaced Ask block,
    /// and the binding is cleared. Routing and clearing in one transaction
    /// means a crash cannot route the answer twice. Waking the leaf's loop is
    /// the caller's to do after a [`RouteAnswer::Routed`]. The row's direct
    /// child — the session the raiser messages to cancel — is not the answer
    /// target when the question was re-raised up a chain, so routing follows
    /// the row's origin leaf.
    pub async fn route_answer(
        &self,
        session_id: &str,
        answer: &str,
        answers: &[String],
    ) -> Result<RouteAnswer, StoreError> {
        self.in_session_write(session_id, async |tx, session_id| {
            let Some(binding) = read_pending_ask(tx, session_id).await? else {
                return Ok(RouteAnswer::NoBinding);
            };
            let leaf_id = binding.origin_leaf;
            let leaf_exists: bool = tx
                .query_one(
                    "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = $1)",
                    &[&leaf_id],
                )
                .await
                .context("failed to check the origin leaf session")?
                .try_get(0)
                .context("failed to check the origin leaf session")?;
            if !leaf_exists {
                delete_pending_ask(tx, session_id).await?;
                return Ok(RouteAnswer::LeafGone { leaf_id });
            }
            insert_message(
                tx,
                self.team(),
                &self.key,
                &leaf_id,
                &Message {
                    role: Role::User,
                    block: Block::Text {
                        text: answer.to_string(),
                    },
                },
            )
            .await?;
            // The answer resolves a raised ask on the raising session's own
            // stream: the surfaced Ask block the user saw is now answered, so a
            // client that replays from the start (or is connected and polls)
            // sees the resolved form and stops offering the live question.
            record_ask_answer(
                tx,
                self.team(),
                session_id,
                binding.ask_message_id,
                answer,
                answers,
            )
            .await?;
            delete_pending_ask(tx, session_id).await?;
            Ok(RouteAnswer::Routed { leaf_id })
        })
        .await
    }

    /// The ask the session's thread ends in, while it has no answer.
    pub async fn open_ask(&self, session_id: &str) -> Result<Option<Ask>, StoreError> {
        self.in_session(session_id, async |tx, session_id| {
            Ok(read_open_ask(tx, session_id).await?.map(|(_, ask)| ask))
        })
        .await
    }

    /// Answers the ask the session's thread ends in, in one transaction: the
    /// answer's text is appended to the thread for the session's model to
    /// read, and the answer to each question is recorded on the ask. Returns
    /// false when the thread does not end in an unanswered ask.
    pub async fn answer_open_ask(
        &self,
        session_id: &str,
        answer: &str,
        answers: &[String],
    ) -> Result<bool, StoreError> {
        self.in_session_write(session_id, async |tx, session_id| {
            let Some((ask_id, _)) = read_open_ask(tx, session_id).await? else {
                return Ok(false);
            };
            insert_message(
                tx,
                self.team(),
                &self.key,
                session_id,
                &Message {
                    role: Role::User,
                    block: Block::Text {
                        text: answer.to_string(),
                    },
                },
            )
            .await?;
            record_ask_answer(tx, self.team(), session_id, ask_id, answer, answers).await?;
            Ok(true)
        })
        .await
    }

    /// Records that the user rejected the question on screen instead of
    /// answering it, in one transaction: the durable rejection marker is
    /// appended to the session's own thread and, when the ask is a raised
    /// child question, its binding is cleared so the user's next message is
    /// not routed to that child as an answer. The marker is a user message so
    /// the session's model reads it when the user's next message wakes it.
    /// No wake is issued here; the session keeps waiting until the user gives
    /// further input. Returns false when the session's thread does not end in
    /// an unanswered question, which the caller reports as a conflict.
    pub async fn reject_ask(&self, session_id: &str, marker: &str) -> Result<bool, StoreError> {
        self.in_session_write(session_id, async |tx, session_id| {
            if read_open_ask(tx, session_id).await?.is_none() {
                return Ok(false);
            }
            // A raised question binds this session to its direct child; the
            // rejection ends that raise, so the user's next message is a new
            // instruction, not a routed answer to the raised child.
            delete_pending_ask(tx, session_id).await?;
            insert_message(
                tx,
                self.team(),
                &self.key,
                session_id,
                &Message {
                    role: Role::User,
                    block: Block::Text {
                        text: marker.to_string(),
                    },
                },
            )
            .await?;
            Ok(true)
        })
        .await
    }

    /// Deletes the session and its messages, events, tool calls and model
    /// calls in one transaction, and the tree's files when it is a root.
    /// Returns the chats about the decisions it deleted, whose sessions are
    /// the caller's to remove.
    pub async fn remove_session(&self, id: &str) -> Result<Vec<String>, StoreError> {
        self.in_team_write(async |tx| {
            let chats = tx
                .query(
                    "SELECT chat_session_id FROM decisions
                     WHERE (session_id = $1 OR root_id = $1) AND chat_session_id IS NOT NULL",
                    &[&id],
                )
                .await
                .context("failed to query the chats")?
                .iter()
                .map(|row| row.try_get(0))
                .collect::<Result<Vec<String>, _>>()
                .context("failed to read the chats")?;
            let deletes: [(&str, &str); 9] = [
                (
                    "DELETE FROM events WHERE session_id = $1",
                    "failed to delete session events",
                ),
                (
                    "DELETE FROM messages WHERE session_id = $1",
                    "failed to delete session messages",
                ),
                (
                    "DELETE FROM tool_calls WHERE session_id = $1",
                    "failed to delete session tool calls",
                ),
                (
                    "DELETE FROM model_calls WHERE session_id = $1",
                    "failed to delete session model calls",
                ),
                (
                    "DELETE FROM pending_asks
                     WHERE session_id = $1 OR child_id = $1 OR origin_leaf = $1",
                    "failed to delete the session's pending asks",
                ),
                (
                    "DELETE FROM tree_files WHERE root_id = $1",
                    "failed to delete the tree's files",
                ),
                (
                    "DELETE FROM decisions WHERE session_id = $1 OR root_id = $1",
                    "failed to delete the session's decisions",
                ),
                (
                    "UPDATE decisions SET chat_session_id = NULL WHERE chat_session_id = $1",
                    "failed to forget the removed chat",
                ),
                (
                    "DELETE FROM sessions WHERE id = $1",
                    "failed to delete session",
                ),
            ];
            for (sql, failure) in deletes {
                tx.execute(sql, &[&id]).await.context(failure)?;
            }
            Ok(chats)
        })
        .await
    }

    /// Records a decision session `session_id` made with the `decide` call
    /// `call_id`, in its tree, with the event that carries it, in one
    /// transaction. A decision made alone starts open. The call's row in the
    /// thread is where a chat about the decision cuts the thread.
    pub async fn record_decision(
        &self,
        session_id: &str,
        decision: &NewDecision,
        call_id: &str,
    ) -> Result<Decision, StoreError> {
        self.in_session_write(session_id, async |tx, session_id| {
            let call_row: Option<i64> = tx
                .query_one(
                    "SELECT MAX(id) FROM messages WHERE session_id = $1
                     AND (block::jsonb ->> 'kind') = 'tool_call'
                     AND (block::jsonb ->> 'id') = $2",
                    &[&session_id, &call_id],
                )
                .await
                .context("failed to read the decide call's row")?
                .try_get(0)
                .context("failed to read the decide call's row")?;
            insert_decision(tx, self.team(), session_id, decision, call_row).await
        })
        .await
    }

    /// The decisions of the tree rooted at `root_id`, newest first, at most
    /// `MAX_TREE_DECISIONS`.
    pub async fn tree_decisions(&self, root_id: &str) -> Result<Vec<Decision>, StoreError> {
        self.in_team(async |tx| {
            let rows = tx
                .query(
                    &format!(
                        "SELECT {DECISION_COLUMNS} FROM decisions WHERE root_id = $1
                         ORDER BY id DESC LIMIT {MAX_TREE_DECISIONS}"
                    ),
                    &[&root_id],
                )
                .await
                .context("failed to query the tree's decisions")?;
            rows.iter().map(decision_from_row).collect()
        })
        .await
    }

    pub async fn get_decision(&self, id: i64) -> Result<Option<Decision>, StoreError> {
        self.in_team(async |tx| read_decision(tx, id).await).await
    }

    /// Moves decision `id` to `to` when its state allows it, and appends the
    /// event that carries the changed decision, in one transaction.
    pub async fn set_decision_state(
        &self,
        id: i64,
        to: DecisionState,
    ) -> Result<DecisionStateChange, StoreError> {
        self.in_team_write(async |tx| {
            let Some(decision) = read_decision(tx, id).await? else {
                return Ok(DecisionStateChange::NotFound);
            };
            if !decision.state.can_become(to) {
                return Ok(DecisionStateChange::Refused {
                    from: decision.state,
                });
            }
            tx.execute(
                "UPDATE decisions SET state = $1 WHERE id = $2",
                &[&to.as_str(), &id],
            )
            .await
            .context("failed to store the decision's state")?;
            let changed = decision.in_state(to);
            append_decision_event(tx, self.team(), &changed).await?;
            Ok(DecisionStateChange::Changed(changed))
        })
        .await
    }

    /// Changes decision `id` for the reader, in one transaction: the
    /// decision becomes changed, the event that carries it is appended, and
    /// the tree's root receives `instruction` with the decision named, as a
    /// message from the reader. When the decision has a chat, the message
    /// carries the chat's text and the chat session stops; its rows stay for
    /// the reader. Waking the root, and stopping the chat's loop and
    /// executor, are the caller's to do.
    pub async fn change_decision(
        &self,
        id: i64,
        instruction: &str,
    ) -> Result<DecisionStateChange, StoreError> {
        self.in_team_write(async |tx| {
            let Some(decision) = read_decision(tx, id).await? else {
                return Ok(DecisionStateChange::NotFound);
            };
            if !decision.state.can_become(DecisionState::Changed) {
                return Ok(DecisionStateChange::Refused {
                    from: decision.state,
                });
            }
            tx.execute(
                "UPDATE decisions SET state = $1 WHERE id = $2",
                &[&DecisionState::Changed.as_str(), &id],
            )
            .await
            .context("failed to store the decision's state")?;
            let changed = decision.in_state(DecisionState::Changed);
            append_decision_event(tx, self.team(), &changed).await?;
            let chat = match &changed.chat_session_id {
                Some(chat_id) => {
                    set_state_tx(tx, self.team(), chat_id, SessionState::Stopped).await?;
                    chat_messages(tx, chat_id).await?
                }
                None => Vec::new(),
            };
            insert_message(
                tx,
                self.team(),
                &self.key,
                &changed.root_id,
                &Message {
                    role: Role::User,
                    block: Block::Text {
                        text: change_message(&changed, instruction, &chat),
                    },
                },
            )
            .await?;
            Ok(DecisionStateChange::Changed(changed))
        })
        .await
    }

    /// What a chat about decision `id` starts from. None when the decision
    /// or the session that made it is gone.
    pub async fn decision_chat_source(
        &self,
        id: i64,
    ) -> Result<Option<DecisionChatSource>, StoreError> {
        self.in_team(async |tx| {
            let Some(decision) = read_decision(tx, id).await? else {
                return Ok(None);
            };
            let at: Option<i64> = tx
                .query_one("SELECT at_message_id FROM decisions WHERE id = $1", &[&id])
                .await
                .context("failed to read the decision's row")?
                .try_get(0)
                .context("failed to read the decision's row")?;
            let Some(maker) = read_session(tx, &decision.session_id).await? else {
                return Ok(None);
            };
            let window = read_window(tx, &maker.id).await?;
            Ok(Some(DecisionChatSource {
                decision,
                maker,
                window: chat_window(window, at),
            }))
        })
        .await
    }

    /// Opens the chat about decision `id` in session `chat`, in one
    /// transaction: the chat's row, `window` copied from the maker as rows
    /// with no events, so the reader's view of the chat starts with the
    /// chat, the tool-call rows those messages name, the chat's instructions
    /// as a row the reader does not see, and the reader's `content` as the
    /// chat's first message. The decision then names the chat, and its event
    /// carries that. A decision that has a chat already, or that the reader
    /// changed, gets no second one. The chat's `created_by` is `created_by`,
    /// the user who opened it.
    /// Starting the chat's loop is the caller's to do.
    pub async fn open_decision_chat(
        &self,
        id: i64,
        chat: &Session,
        created_by: &str,
        window: &[(i64, Message)],
        content: &str,
    ) -> Result<DecisionChatOpen, StoreError> {
        self.in_team_write(async |tx| {
            let Some(decision) = read_decision(tx, id).await? else {
                return Ok(DecisionChatOpen::NotFound);
            };
            if decision.state == DecisionState::Changed {
                return Ok(DecisionChatOpen::Changed);
            }
            if let Some(chat_id) = decision.chat_session_id {
                return Ok(DecisionChatOpen::Exists { chat_id });
            }
            insert_session(tx, self.team(), chat, created_by).await?;
            for (_, message) in window {
                insert_message_row(tx, self.team(), &chat.id, message).await?;
            }
            copy_tool_calls(tx, self.team(), &chat.id, &decision.session_id, window).await?;
            insert_message_row(
                tx,
                self.team(),
                &chat.id,
                &Message {
                    role: Role::User,
                    block: Block::Text {
                        text: chat_instructions(&decision),
                    },
                },
            )
            .await?;
            insert_message(
                tx,
                self.team(),
                &self.key,
                &chat.id,
                &Message {
                    role: Role::User,
                    block: Block::Text {
                        text: content.to_string(),
                    },
                },
            )
            .await?;
            tx.execute(
                "UPDATE decisions SET chat_session_id = $1 WHERE id = $2",
                &[&chat.id, &id],
            )
            .await
            .context("failed to name the decision's chat")?;
            let opened = Decision {
                chat_session_id: Some(chat.id.clone()),
                ..decision
            };
            append_decision_event(tx, self.team(), &opened).await?;
            Ok(DecisionChatOpen::Opened(opened))
        })
        .await
    }

    /// Every decision of every tree, newest first.
    pub async fn all_decisions(&self) -> Result<Vec<Decision>, StoreError> {
        self.in_team(async |tx| {
            let rows = tx
                .query(
                    &format!("SELECT {DECISION_COLUMNS} FROM decisions ORDER BY id DESC"),
                    &[],
                )
                .await
                .context("failed to query the decisions")?;
            rows.iter().map(decision_from_row).collect()
        })
        .await
    }

    /// How many decisions were made alone after `since_ms`.
    pub async fn decisions_alone_since_ms(&self, since_ms: u64) -> Result<usize, StoreError> {
        self.in_team(async |tx| {
            let count: i64 = tx
                .query_one(
                    "SELECT COUNT(*) FROM decisions WHERE made = 'alone' AND created_at_ms > $1",
                    &[&(since_ms as i64)],
                )
                .await
                .context("failed to count the decisions made alone")?
                .try_get(0)
                .context("failed to count the decisions made alone")?;
            Ok(count as usize)
        })
        .await
    }

    /// Stores when user `user_id` last left the Work list, in unix
    /// milliseconds.
    pub async fn set_reader_seen_at_ms(
        &self,
        user_id: &str,
        seen_at_ms: u64,
    ) -> Result<(), StoreError> {
        self.in_team_write(async |tx| {
            tx.execute(
                "INSERT INTO reader (team_id, user_id, seen_at_ms) VALUES ($1, $2, $3)
                 ON CONFLICT (team_id, user_id) DO UPDATE SET seen_at_ms = excluded.seen_at_ms",
                &[&self.team(), &user_id, &(seen_at_ms as i64)],
            )
            .await
            .context("failed to store when the reader left")?;
            Ok(())
        })
        .await
    }

    /// When user `user_id` last left the Work list, in unix milliseconds.
    /// None until it is first set.
    pub async fn reader_seen_at_ms(&self, user_id: &str) -> Result<Option<u64>, StoreError> {
        self.in_team(async |tx| {
            let seen: Option<i64> = tx
                .query_opt(
                    "SELECT seen_at_ms FROM reader WHERE user_id = $1",
                    &[&user_id],
                )
                .await
                .context("failed to read when the reader left")?
                .map(|row| row.try_get(0))
                .transpose()
                .context("failed to read when the reader left")?;
            Ok(seen.map(|ms| ms as u64))
        })
        .await
    }

    /// The cost of every model call recorded after `since_ms`. A call's time
    /// is stored in whole seconds when its response is recorded, so a call in
    /// the same second as `since_ms` counts only when that second begins
    /// after it.
    pub async fn cost_since_ms(&self, since_ms: u64) -> Result<ModelCost, StoreError> {
        self.in_team(async |tx| {
            let row = tx
                .query_one(
                    "SELECT COALESCE(SUM(cost), 0), COUNT(*) FILTER (WHERE cost IS NULL)
                     FROM model_calls WHERE started_at_secs * 1000 > $1",
                    &[&(since_ms as i64)],
                )
                .await
                .context("failed to sum the cost since a time")?;
            model_cost(&row).context("failed to sum the cost since a time")
        })
        .await
    }

    /// Adds the subscription of a browser of user `user_id`, or replaces the
    /// row already stored for the same endpoint, its user included.
    pub async fn add_push_subscription(
        &self,
        user_id: &str,
        subscription: &PushSubscription,
    ) -> Result<(), StoreError> {
        self.in_team_write(async |tx| {
            tx.execute(
                "INSERT INTO push_subscriptions
                   (team_id, user_id, endpoint, p256dh, auth, origin, added_at_secs)
                 VALUES ($1, $2, $3, $4, $5, $6, $7)
                 ON CONFLICT (team_id, endpoint) DO UPDATE SET
                   user_id = excluded.user_id,
                   p256dh = excluded.p256dh,
                   auth = excluded.auth,
                   origin = excluded.origin,
                   added_at_secs = excluded.added_at_secs",
                &[
                    &self.team(),
                    &user_id,
                    &subscription.endpoint,
                    &subscription.p256dh,
                    &subscription.auth,
                    &subscription.origin,
                    &bosun_common::time::unix_secs(SystemTime::now()),
                ],
            )
            .await
            .context("failed to store the push subscription")?;
            Ok(())
        })
        .await
    }

    /// Removes user `user_id`'s subscription for `endpoint`. Returns whether
    /// that user had one stored.
    pub async fn remove_push_subscription(
        &self,
        user_id: &str,
        endpoint: &str,
    ) -> Result<bool, StoreError> {
        self.in_team_write(async |tx| {
            let removed = tx
                .execute(
                    "DELETE FROM push_subscriptions WHERE user_id = $1 AND endpoint = $2",
                    &[&user_id, &endpoint],
                )
                .await
                .context("failed to remove the push subscription")?;
            Ok(removed > 0)
        })
        .await
    }

    /// Every stored subscription with the user who added it, oldest first.
    pub async fn push_subscriptions(&self) -> Result<Vec<UserPushSubscription>, StoreError> {
        self.in_team(async |tx| {
            let rows = tx
                .query(
                    "SELECT user_id, endpoint, p256dh, auth, origin FROM push_subscriptions
                     ORDER BY added_at_secs, endpoint COLLATE \"C\"",
                    &[],
                )
                .await
                .context("failed to query push subscriptions")?;
            rows.iter()
                .map(|row| {
                    Ok(UserPushSubscription {
                        user_id: row.try_get("user_id")?,
                        subscription: PushSubscription {
                            endpoint: row.try_get("endpoint")?,
                            p256dh: row.try_get("p256dh")?,
                            auth: row.try_get("auth")?,
                            origin: row.try_get("origin")?,
                        },
                    })
                })
                .collect()
        })
        .await
    }

    /// Records a skill repo with `ref` NULL meaning the host's default
    /// branch. Errors when the repo is already tracked, so the add route can
    /// answer 409 without guessing from the database error.
    pub async fn insert_skill_repo(
        &self,
        repo: &str,
        host: &str,
        r#ref: Option<&str>,
    ) -> Result<(), StoreError> {
        self.in_team_write(async |tx| {
            let exists: bool = tx
                .query_one(
                    "SELECT EXISTS(SELECT 1 FROM skill_repos WHERE repo = $1)",
                    &[&repo],
                )
                .await
                .context("failed to check skill repo existence")?
                .try_get(0)
                .context("failed to check skill repo existence")?;
            if exists {
                return Err(anyhow::Error::new(StoreError::RepoAlreadyExists {
                    repo: repo.to_string(),
                }));
            }
            tx.execute(
                "INSERT INTO skill_repos (team_id, repo, host, ref, added_at_secs)
                 VALUES ($1, $2, $3, $4, $5)",
                &[
                    &self.team(),
                    &repo,
                    &host,
                    &r#ref,
                    &bosun_common::time::unix_secs(SystemTime::now()),
                ],
            )
            .await
            .context("failed to insert skill repo")?;
            Ok(())
        })
        .await
    }

    pub async fn set_skill_repo_enabled(
        &self,
        repo: &str,
        enabled: bool,
    ) -> Result<(), StoreError> {
        self.in_skill_repo_write(repo, async |tx, repo| {
            tx.execute(
                "UPDATE skill_repos SET enabled = $1 WHERE repo = $2",
                &[&i64::from(enabled), &repo],
            )
            .await
            .context("failed to update the skill repo enabled flag")?;
            Ok(())
        })
        .await
    }

    /// Replaces a repo's packages and references in one transaction: the old
    /// rows are deleted, the new packages and their reference rows are
    /// inserted, and the repo row is refreshed with the indexed SHA — all or
    /// nothing, so a failed insert leaves the previous index in place. Every
    /// package must name the replaced repo; one that names another would be
    /// stored under that repo, so the call fails before any write.
    pub async fn replace_skill_repo(
        &self,
        repo: &str,
        sha: &str,
        packages: &[SkillPackage],
    ) -> Result<(), StoreError> {
        self.in_skill_repo_write(repo, async |tx, repo| {
            if let Some(package) = packages.iter().find(|package| package.repo != repo) {
                return Err(anyhow::Error::new(StoreError::PackageRepoMismatch {
                    repo: repo.to_string(),
                    address: package.address.clone(),
                    package_repo: package.repo.clone(),
                }));
            }
            delete_skill_packages(tx, repo).await?;
            let indexed_at_secs = bosun_common::time::unix_secs(SystemTime::now());
            for package in packages {
                tx.execute(
                    "INSERT INTO skill_packages (team_id, address, repo, name, description,
                       when_to_use, license, author, instructions, sha, updated_at_secs)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
                    &[
                        &self.team(),
                        &package.address,
                        &package.repo,
                        &package.name,
                        &package.description,
                        &package.when_to_use,
                        &package.license,
                        &package.author,
                        &package.instructions,
                        &package.sha,
                        &indexed_at_secs,
                    ],
                )
                .await
                .with_context(|| format!("failed to insert skill package {}", package.address))?;
                for reference in &package.references {
                    tx.execute(
                        "INSERT INTO skill_references (team_id, package, path, content)
                         VALUES ($1, $2, $3, $4)",
                        &[
                            &self.team(),
                            &package.address,
                            &reference.path,
                            &reference.content,
                        ],
                    )
                    .await
                    .with_context(|| {
                        format!(
                            "failed to insert skill reference {}#{}",
                            package.address, reference.path
                        )
                    })?;
                }
            }
            tx.execute(
                "UPDATE skill_repos SET sha = $1, updated_at_secs = $2, last_error = NULL
                 WHERE repo = $3",
                &[&sha, &indexed_at_secs, &repo],
            )
            .await
            .context("failed to update the skill repo after replace")?;
            Ok(())
        })
        .await
    }

    /// Records a failed fetch on the repo row without touching its stored
    /// packages.
    pub async fn set_skill_repo_error(
        &self,
        repo: &str,
        last_error: &str,
    ) -> Result<(), StoreError> {
        self.in_skill_repo_write(repo, async |tx, repo| {
            tx.execute(
                "UPDATE skill_repos SET last_error = $1 WHERE repo = $2",
                &[&last_error, &repo],
            )
            .await
            .context("failed to record the skill repo error")?;
            Ok(())
        })
        .await
    }

    /// Clears a repo's recorded fetch error without touching its packages: a
    /// fresh resolve that names the commit already indexed is a success.
    pub async fn clear_skill_repo_error(&self, repo: &str) -> Result<(), StoreError> {
        self.in_skill_repo_write(repo, async |tx, repo| {
            tx.execute(
                "UPDATE skill_repos SET last_error = NULL WHERE repo = $1",
                &[&repo],
            )
            .await
            .context("failed to clear the skill repo error")?;
            Ok(())
        })
        .await
    }

    /// Removes the repo row, its packages, and their references in one
    /// transaction.
    pub async fn remove_skill_repo(&self, repo: &str) -> Result<(), StoreError> {
        self.in_skill_repo_write(repo, async |tx, repo| {
            delete_skill_packages(tx, repo).await?;
            tx.execute("DELETE FROM skill_repos WHERE repo = $1", &[&repo])
                .await
                .context("failed to delete the skill repo")?;
            Ok(())
        })
        .await
    }

    /// Lists the skill repos sorted by repo, each with the count of its
    /// packages folded into the same query, so the management route needs one
    /// read.
    pub async fn list_skill_repos(&self) -> Result<Vec<SkillRepo>, StoreError> {
        self.in_team(async |tx| {
            let rows = tx
                .query(
                    &format!(
                        "SELECT {SKILL_REPO_COLUMNS} FROM skill_repos r ORDER BY r.repo COLLATE \"C\""
                    ),
                    &[],
                )
                .await
                .context("failed to query skill repos")?;
            rows.iter().map(skill_repo_from_row).collect()
        })
        .await
    }

    /// One tracked skill repo row, or None when the repo is not tracked.
    pub async fn get_skill_repo(&self, repo: &str) -> Result<Option<SkillRepo>, StoreError> {
        self.in_team(async |tx| {
            tx.query_opt(
                &format!("SELECT {SKILL_REPO_COLUMNS} FROM skill_repos r WHERE r.repo = $1"),
                &[&repo],
            )
            .await
            .context("failed to query skill repo")?
            .map(|row| skill_repo_from_row(&row))
            .transpose()
        })
        .await
    }

    /// The packages of enabled repos, sorted by address: the loop's
    /// advertisement source.
    pub async fn advertised_skill_packages(&self) -> Result<Vec<SkillAd>, StoreError> {
        self.in_team(async |tx| {
            let rows = tx
                .query(
                    "SELECT p.address, p.name, p.description
                     FROM skill_packages p
                     JOIN skill_repos r ON r.repo = p.repo
                     WHERE r.enabled = 1
                     ORDER BY p.address COLLATE \"C\"",
                    &[],
                )
                .await
                .context("failed to query advertised skill packages")?;
            rows.iter().map(skill_ad_from_row).collect()
        })
        .await
    }

    /// Every package with the short `name`, across all repos. The caller
    /// decides enabled filtering and what ambiguity means.
    pub async fn skill_packages_by_name(&self, name: &str) -> Result<Vec<SkillAd>, StoreError> {
        self.in_team(async |tx| {
            let rows = tx
                .query(
                    "SELECT address, name, description FROM skill_packages
                     WHERE name = $1 ORDER BY address COLLATE \"C\"",
                    &[&name],
                )
                .await
                .context("failed to query skill packages")?;
            rows.iter().map(skill_ad_from_row).collect()
        })
        .await
    }

    /// The package's instructions and the sorted paths of its reference
    /// chunks, when the package exists.
    pub async fn load_skill_package(
        &self,
        address: &str,
    ) -> Result<Option<(String, Vec<String>)>, StoreError> {
        self.in_team(async |tx| {
            let Some(row) = tx
                .query_opt(
                    "SELECT instructions FROM skill_packages WHERE address = $1",
                    &[&address],
                )
                .await
                .context("failed to query the skill package")?
            else {
                return Ok(None);
            };
            let instructions: String =
                row.try_get(0).context("failed to read the skill package")?;
            let paths = tx
                .query(
                    "SELECT path FROM skill_references WHERE package = $1
                     ORDER BY path COLLATE \"C\"",
                    &[&address],
                )
                .await
                .context("failed to query skill reference paths")?
                .iter()
                .map(|row| row.try_get(0))
                .collect::<Result<Vec<String>, _>>()
                .context("failed to read a skill reference path")?;
            Ok(Some((instructions, paths)))
        })
        .await
    }

    /// One reference chunk's content, addressed by package and path.
    pub async fn read_skill_reference(
        &self,
        address: &str,
        path: &str,
    ) -> Result<Option<String>, StoreError> {
        self.in_team(async |tx| {
            tx.query_opt(
                "SELECT content FROM skill_references WHERE package = $1 AND path = $2",
                &[&address, &path],
            )
            .await
            .context("failed to query the skill reference")?
            .map(|row| row.try_get(0))
            .transpose()
            .context("failed to read the skill reference")
        })
        .await
    }

    /// Lists MCP servers by name, with the secret columns omitted. This is
    /// the only shape the registry routes and web pane see.
    pub async fn list_mcp_servers(&self) -> Result<Vec<McpServer>, StoreError> {
        self.in_team(async |tx| {
            let rows = tx
                .query(
                    &format!(
                        "SELECT {MCP_SERVER_COLUMNS} FROM mcp_servers ORDER BY name COLLATE \"C\""
                    ),
                    &[],
                )
                .await
                .context("failed to query MCP servers")?;
            rows.iter().map(mcp_server_from_row).collect()
        })
        .await
    }

    /// One MCP server's public row, or None when the server is unknown.
    pub async fn get_mcp_server(&self, name: &str) -> Result<Option<McpServer>, StoreError> {
        self.in_team(async |tx| {
            tx.query_opt(
                &format!("SELECT {MCP_SERVER_COLUMNS} FROM mcp_servers WHERE name = $1"),
                &[&name],
            )
            .await
            .context("failed to query MCP server")?
            .map(|row| mcp_server_from_row(&row))
            .transpose()
        })
        .await
    }

    /// One MCP server's full row including secrets. The connection manager
    /// and the OAuth flow read this; it is never returned by a route.
    pub async fn load_mcp_server(&self, name: &str) -> Result<Option<McpServerSecret>, StoreError> {
        self.in_team(async |tx| {
            tx.query_opt(
                &format!("SELECT {MCP_SERVER_SECRET_COLUMNS} FROM mcp_servers WHERE name = $1"),
                &[&name],
            )
            .await
            .context("failed to load MCP server")?
            .map(|row| mcp_server_secret_from_row(&self.key, &row))
            .transpose()
        })
        .await
    }

    /// Loads every enabled server with its secrets, for the connection
    /// manager to connect at boot. A server with a token that does not open
    /// is left out and logged.
    pub async fn enabled_mcp_servers(&self) -> Result<Vec<McpServerSecret>, StoreError> {
        self.in_team(async |tx| {
            let rows = tx
                .query(
                    &format!(
                        "SELECT {MCP_SERVER_SECRET_COLUMNS} FROM mcp_servers WHERE enabled = 1
                         ORDER BY name COLLATE \"C\""
                    ),
                    &[],
                )
                .await
                .context("failed to query enabled MCP servers")?;
            let mut servers = Vec::with_capacity(rows.len());
            for row in &rows {
                match mcp_server_secret_from_row(&self.key, row) {
                    Ok(server) => servers.push(server),
                    // One server whose token does not open does not stop the
                    // others from connecting.
                    Err(error) if is_unopened(&error) => {
                        let name: &str = row.try_get("name")?;
                        log_left_out(self.team(), "MCP server", name, &error);
                    }
                    Err(error) => return Err(error),
                }
            }
            Ok(servers)
        })
        .await
    }

    /// Inserts a new MCP server, refusing a duplicate name before writing.
    pub async fn insert_mcp_server(&self, server: &McpServerSecret) -> Result<(), StoreError> {
        let bearer_token = seal_optional(
            &self.key,
            mcp_token_at("bearer_token", &server.name),
            server.bearer_token.as_deref(),
        )?;
        let client_secret = seal_optional(
            &self.key,
            mcp_token_at("oauth_client_secret", &server.name),
            server.oauth_client_secret.as_deref(),
        )?;
        let access_token = seal_optional(
            &self.key,
            mcp_token_at("oauth_access_token", &server.name),
            server.oauth_access_token.as_deref(),
        )?;
        let refresh_token = seal_optional(
            &self.key,
            mcp_token_at("oauth_refresh_token", &server.name),
            server.oauth_refresh_token.as_deref(),
        )?;
        self.in_team_write(async |tx| {
            let exists: bool = tx
                .query_one(
                    "SELECT EXISTS(SELECT 1 FROM mcp_servers WHERE name = $1)",
                    &[&server.name],
                )
                .await
                .context("failed to check MCP server existence")?
                .try_get(0)
                .context("failed to check MCP server existence")?;
            if exists {
                return Err(anyhow::Error::new(StoreError::McpServerAlreadyExists {
                    name: server.name.clone(),
                }));
            }
            tx.execute(
                "INSERT INTO mcp_servers (team_id, name, url, enabled, auth, bearer_token,
                   oauth_client_id, oauth_client_secret, oauth_access_token,
                   oauth_refresh_token, oauth_expires_at_secs, oauth_scope, added_at_secs)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)",
                &[
                    &self.team(),
                    &server.name,
                    &server.url,
                    &i64::from(server.enabled),
                    &server.auth.as_str(),
                    &bearer_token,
                    &server.oauth_client_id,
                    &client_secret,
                    &access_token,
                    &refresh_token,
                    &server.oauth_expires_at_secs,
                    &server.oauth_scope,
                    &server.added_at_secs,
                ],
            )
            .await
            .context("failed to insert MCP server")?;
            Ok(())
        })
        .await
    }

    /// Replaces one server's editable fields and secrets, leaving the name,
    /// added time, and OAuth tokens untouched unless new values are supplied.
    /// An unknown name fails with `McpServerNotFound`; a failed update leaves
    /// the old row unchanged.
    pub async fn update_mcp_server(
        &self,
        name: &str,
        url: &str,
        auth: McpAuth,
        bearer_token: Option<&str>,
        oauth_client_id: Option<&str>,
        oauth_client_secret: Option<&str>,
    ) -> Result<(), StoreError> {
        let bearer_token =
            seal_optional(&self.key, mcp_token_at("bearer_token", name), bearer_token)?;
        let oauth_client_secret = seal_optional(
            &self.key,
            mcp_token_at("oauth_client_secret", name),
            oauth_client_secret,
        )?;
        self.in_mcp_server_write(name, async |tx, name| {
            tx.execute(
                "UPDATE mcp_servers SET url = $1, auth = $2, bearer_token = $3,
                   oauth_client_id = $4, oauth_client_secret = $5, updated_at_secs = $6
                 WHERE name = $7",
                &[
                    &url,
                    &auth.as_str(),
                    &bearer_token,
                    &oauth_client_id,
                    &oauth_client_secret,
                    &bosun_common::time::unix_secs(SystemTime::now()),
                    &name,
                ],
            )
            .await
            .context("failed to update MCP server")?;
            Ok(())
        })
        .await
    }

    /// Flips a server's enabled flag.
    pub async fn set_mcp_server_enabled(
        &self,
        name: &str,
        enabled: bool,
    ) -> Result<(), StoreError> {
        self.in_mcp_server_write(name, async |tx, name| {
            tx.execute(
                "UPDATE mcp_servers SET enabled = $1 WHERE name = $2",
                &[&i64::from(enabled), &name],
            )
            .await
            .context("failed to update the MCP server enabled flag")?;
            Ok(())
        })
        .await
    }

    /// Deletes a server row.
    pub async fn remove_mcp_server(&self, name: &str) -> Result<(), StoreError> {
        self.in_mcp_server_write(name, async |tx, name| {
            tx.execute("DELETE FROM mcp_servers WHERE name = $1", &[&name])
                .await
                .context("failed to delete MCP server")?;
            Ok(())
        })
        .await
    }

    /// Replaces a server's OAuth tokens in one write: the access token, the
    /// refresh token when present, the expiry, and the scopes the token was
    /// granted. `scope` is the granted set, or None when the server named
    /// none.
    pub async fn set_mcp_oauth_tokens(
        &self,
        name: &str,
        access_token: &str,
        refresh_token: Option<&str>,
        expires_at_secs: Option<i64>,
        scope: Option<&str>,
    ) -> Result<(), StoreError> {
        let access_token = seal_value(
            &self.key,
            mcp_token_at("oauth_access_token", name),
            access_token,
        )?;
        let refresh_token = seal_optional(
            &self.key,
            mcp_token_at("oauth_refresh_token", name),
            refresh_token,
        )?;
        self.in_mcp_server_write(name, async |tx, name| {
            tx.execute(
                "UPDATE mcp_servers SET oauth_access_token = $1, oauth_refresh_token = $2,
                   oauth_expires_at_secs = $3, oauth_scope = $4, updated_at_secs = $5
                 WHERE name = $6",
                &[
                    &access_token,
                    &refresh_token,
                    &expires_at_secs,
                    &scope,
                    &bosun_common::time::unix_secs(SystemTime::now()),
                    &name,
                ],
            )
            .await
            .context("failed to store the MCP OAuth tokens")?;
            Ok(())
        })
        .await
    }

    /// Records a connection failure on the server row.
    pub async fn set_mcp_server_error(
        &self,
        name: &str,
        last_error: &str,
    ) -> Result<(), StoreError> {
        self.in_mcp_server_write(name, async |tx, name| {
            tx.execute(
                "UPDATE mcp_servers SET last_error = $1 WHERE name = $2",
                &[&last_error, &name],
            )
            .await
            .context("failed to record the MCP server error")?;
            Ok(())
        })
        .await
    }

    /// Clears a server's recorded connection error.
    pub async fn clear_mcp_server_error(&self, name: &str) -> Result<(), StoreError> {
        self.in_mcp_server_write(name, async |tx, name| {
            tx.execute(
                "UPDATE mcp_servers SET last_error = NULL WHERE name = $1",
                &[&name],
            )
            .await
            .context("failed to clear the MCP server error")?;
            Ok(())
        })
        .await
    }

    /// Clears the recorded error only when it still starts with `prefix`, so a
    /// different failure recorded since the caller read the row survives. One
    /// statement, so no write can slip between a read and a clear.
    pub async fn clear_mcp_server_error_with_prefix(
        &self,
        name: &str,
        prefix: &str,
    ) -> Result<(), StoreError> {
        self.in_team_write(async |tx| {
            tx.execute(
                "UPDATE mcp_servers SET last_error = NULL
                 WHERE name = $1 AND starts_with(last_error, $2)",
                &[&name, &prefix],
            )
            .await
            .context("failed to clear the MCP server error")?;
            Ok(())
        })
        .await
    }

    /// Stores a secret's value, or replaces the value of one that exists.
    /// A replaced secret keeps its creation time and its uses.
    pub async fn set_secret(
        &self,
        name: &str,
        value: &str,
        now_secs: i64,
    ) -> Result<(), StoreError> {
        let sealed = seal_value(&self.key, secret_value_at(name), value)?;
        self.in_team_write(async |tx| {
            tx.execute(
                "INSERT INTO secrets (team_id, name, value, created_at_secs, updated_at_secs)
                 VALUES ($1, $2, $3, $4, $4)
                 ON CONFLICT (team_id, name) DO UPDATE SET
                   value = excluded.value,
                   updated_at_secs = excluded.updated_at_secs",
                &[&self.team(), &name, &sealed, &now_secs],
            )
            .await
            .context("failed to store the secret")?;
            Ok(())
        })
        .await
    }

    /// Every secret by name, without its value.
    pub async fn list_secrets(&self) -> Result<Vec<SecretInfo>, StoreError> {
        self.in_team(async |tx| {
            let rows = tx
                .query(
                    "SELECT name, created_at_secs, updated_at_secs, last_used_at_secs, uses
                     FROM secrets ORDER BY name COLLATE \"C\"",
                    &[],
                )
                .await
                .context("failed to query the secrets")?;
            rows.iter()
                .map(|row| {
                    Ok(SecretInfo {
                        name: row.try_get("name")?,
                        created_at_secs: row.try_get("created_at_secs")?,
                        updated_at_secs: row.try_get("updated_at_secs")?,
                        last_used_at_secs: row.try_get("last_used_at_secs")?,
                        uses: row.try_get("uses")?,
                    })
                })
                .collect()
        })
        .await
    }

    pub async fn secret_names(&self) -> Result<Vec<String>, StoreError> {
        Ok(self
            .list_secrets()
            .await?
            .into_iter()
            .map(|secret| secret.name)
            .collect())
    }

    pub async fn delete_secret(&self, name: &str) -> Result<(), StoreError> {
        self.in_team_write(async |tx| {
            let deleted = tx
                .execute("DELETE FROM secrets WHERE name = $1", &[&name])
                .await
                .context("failed to delete the secret")?;
            if deleted == 0 {
                return Err(anyhow::Error::new(StoreError::SecretNotFound {
                    name: name.to_string(),
                }));
            }
            Ok(())
        })
        .await
    }

    /// Stores the team's key for `provider`, or replaces the key it has, and
    /// returns it as a client sees it. A replaced key is a new key: it takes
    /// the new creator and creation time and has no use yet.
    pub async fn set_provider_key(
        &self,
        provider: &str,
        label: &str,
        value: &str,
        created_by: &str,
        now_secs: i64,
    ) -> Result<ProviderKeyInfo, StoreError> {
        let sealed = seal_value(&self.key, provider_key_at(provider), value)?;
        self.in_team_write(async |tx| {
            let row = tx
                .query_one(
                    &format!(
                        "WITH stored AS (
                           INSERT INTO provider_keys
                             (team_id, provider, label, value, created_by, created_at_secs)
                           VALUES ($1, $2, $3, $4, $5, $6)
                           ON CONFLICT (team_id, provider) DO UPDATE SET
                             label = excluded.label,
                             value = excluded.value,
                             created_by = excluded.created_by,
                             created_at_secs = excluded.created_at_secs,
                             last_used_at_secs = NULL
                           RETURNING team_id, provider, label, created_at_secs, last_used_at_secs
                         )
                         {}",
                        provider_key_info_query("stored")
                    ),
                    &[
                        &self.team(),
                        &provider,
                        &label,
                        &sealed,
                        &created_by,
                        &now_secs,
                    ],
                )
                .await
                .context("failed to store the provider key")?;
            provider_key_info_from_row(&row)
        })
        .await
    }

    pub async fn delete_provider_key(&self, provider: &str) -> Result<(), StoreError> {
        self.in_team_write(async |tx| {
            let deleted = tx
                .execute(
                    "DELETE FROM provider_keys WHERE provider = $1",
                    &[&provider],
                )
                .await
                .context("failed to delete the provider key")?;
            if deleted == 0 {
                return Err(anyhow::Error::new(StoreError::ProviderKeyNotFound {
                    provider: provider.to_string(),
                }));
            }
            Ok(())
        })
        .await
    }

    /// Every key of the team by provider, without its value.
    pub async fn list_provider_keys(&self) -> Result<Vec<ProviderKeyInfo>, StoreError> {
        self.in_team(async |tx| {
            let rows = tx
                .query(
                    &format!(
                        "{} ORDER BY k.provider COLLATE \"C\"",
                        provider_key_info_query("provider_keys")
                    ),
                    &[],
                )
                .await
                .context("failed to query the provider keys")?;
            rows.iter().map(provider_key_info_from_row).collect()
        })
        .await
    }

    /// The value of the team's key for `provider`, or None when the team
    /// has none.
    pub async fn provider_key(&self, provider: &str) -> Result<Option<String>, StoreError> {
        self.in_team(async |tx| {
            let sealed: Option<Vec<u8>> = tx
                .query_opt(
                    "SELECT value FROM provider_keys WHERE provider = $1",
                    &[&provider],
                )
                .await
                .context("failed to query the provider key")?
                .map(|row| row.try_get(0))
                .transpose()
                .context("failed to read the provider key")?;
            open_optional(&self.key, provider_key_at(provider), sealed)
        })
        .await
    }

    /// The value of secret `name`, without counting a use: for a read the
    /// control plane makes for the reader, such as a pull request's state.
    pub async fn secret_value(&self, name: &str) -> Result<Option<String>, StoreError> {
        self.in_team(async |tx| read_secret_value(tx, &self.key, name).await)
            .await
    }

    /// The values of the named secrets, for one tool call, and a use counted
    /// on each. An unknown name fails the whole call with `SecretNotFound`
    /// and counts nothing.
    pub async fn use_secrets(
        &self,
        names: &[String],
        now_secs: i64,
    ) -> Result<SecretEnv, StoreError> {
        self.in_team_write(async |tx| {
            let mut env = BTreeMap::new();
            for name in names {
                if env.contains_key(name) {
                    continue;
                }
                let Some(value) = read_secret_value(tx, &self.key, name).await? else {
                    return Err(anyhow::Error::new(StoreError::SecretNotFound {
                        name: name.clone(),
                    }));
                };
                tx.execute(
                    "UPDATE secrets SET uses = uses + 1, last_used_at_secs = $1 WHERE name = $2",
                    &[&now_secs, name],
                )
                .await
                .context("failed to count the secret's use")?;
                env.insert(name.clone(), value);
            }
            Ok(SecretEnv(env))
        })
        .await
    }

    /// A redactor over every stored value.
    pub async fn redactor(&self) -> Result<Redactor, StoreError> {
        self.in_team(async |tx| stored_redactor(tx, self.team(), &self.key).await)
            .await
    }
}

/// A decision's columns, in the order `decision_from_row` reads them.
const DECISION_COLUMNS: &str = "id, root_id, session_id, title, why, options_considered, files, made, state, created_at_ms, chat_session_id";

/// The decisions the reader made by answering `questions`: one for each
/// question when the reader answered them one by one, else one for the whole
/// ask with the answer's text.
fn answered_decisions(
    questions: &[bosun_common::ask::Question],
    answer: &str,
    answers: &[String],
) -> Vec<NewDecision> {
    let decision = |questions: &[&bosun_common::ask::Question], why: &str| NewDecision {
        title: bosun_common::crew::clip(
            &questions
                .iter()
                .map(|question| question.message.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
            MAX_TITLE_CHARS,
        ),
        why: why.to_string(),
        options_considered: questions
            .iter()
            .flat_map(|question| question.options.iter().map(|option| option.label.clone()))
            .collect(),
        files: Vec::new(),
        made: DecisionMade::WithReader,
    };
    if answers.len() == questions.len() {
        questions
            .iter()
            .zip(answers)
            .map(|(question, answer)| decision(&[question], answer))
            .collect()
    } else {
        vec![decision(&questions.iter().collect::<Vec<_>>(), answer)]
    }
}

/// A session's columns, in the order `session_from_row` reads them: one place
/// names them, so a query cannot drift from the row it builds.
const SESSION_COLUMNS: &str = "id, node, repo_url, git_ref, dir, model, persona, permission, allowed_tools, mcp_servers, state, created_at_secs, prompt, parent_id, owner_id, interrupt_cause, summary";

/// The condition on `sessions` that leaves out the chats about decisions.
const NOT_A_DECISION_CHAT: &str =
    "id NOT IN (SELECT chat_session_id FROM decisions WHERE chat_session_id IS NOT NULL)";

/// Event rows as `read_event_rows` read them.
struct EventRows {
    events: Vec<ScopedEvent>,
    last_seq: Option<i64>,
    /// The rows whose payload does not parse: seq, session and the error.
    skipped: Vec<(i64, String, String)>,
}

impl EventRows {
    /// Logs the skipped rows. It runs after the read returns, so the lines
    /// carry the caller's span.
    fn log_skipped(&self) {
        for (seq, session_id, error) in &self.skipped {
            warn!(
                session_id = %session_id,
                seq,
                error = %error,
                "skipped an event whose payload does not parse"
            );
        }
    }
}

fn now_ms() -> u64 {
    bosun_common::time::unix_ms(SystemTime::now())
}

/// The SQL condition on `events` that selects the scope, with the scope's key
/// bound as `$1`.
fn scope_filter(scope: &EventScope) -> &'static str {
    match scope {
        EventScope::Session(_) => "session_id = $1",
        EventScope::Tree(_) => "session_id IN (SELECT id FROM sessions WHERE owner_id = $1)",
    }
}

fn scope_key(scope: &EventScope) -> &str {
    match scope {
        EventScope::Session(id) | EventScope::Tree(id) => id,
    }
}

/// Checks that the session row exists, so writes to dependent tables fail
/// with `SessionNotFound` instead of silently inserting orphan rows.
async fn ensure_session_exists(tx: &Transaction<'_>, id: &str) -> Result<(), anyhow::Error> {
    let exists: bool = tx
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = $1)",
            &[&id],
        )
        .await
        .context("failed to check session existence")?
        .try_get(0)
        .context("failed to check session existence")?;
    if exists {
        Ok(())
    } else {
        Err(anyhow::Error::new(StoreError::SessionNotFound {
            id: id.to_string(),
        }))
    }
}

async fn ensure_skill_repo_exists(tx: &Transaction<'_>, repo: &str) -> Result<(), anyhow::Error> {
    let exists: bool = tx
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM skill_repos WHERE repo = $1)",
            &[&repo],
        )
        .await
        .context("failed to check skill repo existence")?
        .try_get(0)
        .context("failed to check skill repo existence")?;
    if exists {
        Ok(())
    } else {
        Err(anyhow::Error::new(StoreError::RepoNotFound {
            repo: repo.to_string(),
        }))
    }
}

async fn ensure_mcp_server_exists(tx: &Transaction<'_>, name: &str) -> Result<(), anyhow::Error> {
    let exists: bool = tx
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM mcp_servers WHERE name = $1)",
            &[&name],
        )
        .await
        .context("failed to check MCP server existence")?
        .try_get(0)
        .context("failed to check MCP server existence")?;
    if exists {
        Ok(())
    } else {
        Err(anyhow::Error::new(StoreError::McpServerNotFound {
            name: name.to_string(),
        }))
    }
}

/// Deletes the packages of `repo` and their references.
async fn delete_skill_packages(tx: &Transaction<'_>, repo: &str) -> Result<(), anyhow::Error> {
    tx.execute(
        "DELETE FROM skill_references WHERE package IN
           (SELECT address FROM skill_packages WHERE repo = $1)",
        &[&repo],
    )
    .await
    .context("failed to delete the repo's skill references")?;
    tx.execute("DELETE FROM skill_packages WHERE repo = $1", &[&repo])
        .await
        .context("failed to delete the repo's skill packages")?;
    Ok(())
}

async fn read_secret_value(
    tx: &Transaction<'_>,
    key: &TeamKey,
    name: &str,
) -> Result<Option<String>, anyhow::Error> {
    let sealed: Option<Vec<u8>> = tx
        .query_opt("SELECT value FROM secrets WHERE name = $1", &[&name])
        .await
        .context("failed to query the secret")?
        .map(|row| row.try_get(0))
        .transpose()
        .context("failed to read the secret")?;
    open_optional(key, secret_value_at(name), sealed)
}

/// A redactor over every stored value that opens. A value that does not
/// open is left out instead of failing every tool result of the team:
/// `use_secrets` cannot give it to a command either.
async fn stored_redactor(
    tx: &Transaction<'_>,
    team: &str,
    key: &TeamKey,
) -> Result<Redactor, anyhow::Error> {
    let rows = tx
        .query("SELECT name, value FROM secrets", &[])
        .await
        .context("failed to query the secret values")?;
    let mut secrets = Vec::with_capacity(rows.len());
    for row in &rows {
        let name: String = row.try_get(0).context("failed to read a secret name")?;
        let sealed: Vec<u8> = row.try_get(1).context("failed to read a secret value")?;
        match open_value(key, secret_value_at(&name), sealed) {
            Ok(value) => secrets.push((name, value)),
            Err(error) => log_left_out(team, "secret", &name, &error),
        }
    }
    Ok(Redactor::new(secrets))
}

/// The most rows `log_left_out` remembers having warned about.
const LEFT_OUT_WARNINGS: usize = 1024;

/// The (team, kind, name) of each row `log_left_out` has warned about in
/// this process.
static LEFT_OUT_WARNED: Mutex<BTreeSet<(String, &str, String)>> = Mutex::new(BTreeSet::new());

/// Logs that the row `name` of `kind` was left out because a sealed value in
/// it does not open. The first time for a row it warns; after that, and once
/// `LEFT_OUT_WARNINGS` rows are remembered, it logs at debug. A changed
/// master key leaves every row unreadable, and the redactor reads them all
/// for each tool result.
fn log_left_out(team: &str, kind: &'static str, name: &str, error: &anyhow::Error) {
    let first = {
        let mut warned = LEFT_OUT_WARNED
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        warned.len() < LEFT_OUT_WARNINGS
            && warned.insert((team.to_string(), kind, name.to_string()))
    };
    let error = error.display_chain();
    if first {
        warn!(team, kind, name, %error, "a sealed value does not open, so the row is left out");
    } else {
        debug!(team, kind, name, %error, "a sealed value does not open, so the row is left out");
    }
}

/// Whether `error` comes from a sealed value that does not open.
fn is_unopened(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.is::<SealError>())
}

/// Where a secret's value is sealed.
fn secret_value_at(name: &str) -> SealedAt<'_> {
    SealedAt {
        table: "secrets",
        column: "value",
        row: name,
    }
}

/// Where a team's key for a model provider is sealed.
fn provider_key_at(provider: &str) -> SealedAt<'_> {
    SealedAt {
        table: "provider_keys",
        column: "value",
        row: provider,
    }
}

/// Where one of an MCP server's tokens is sealed.
fn mcp_token_at<'a>(column: &'static str, server: &'a str) -> SealedAt<'a> {
    SealedAt {
        table: "mcp_servers",
        column,
        row: server,
    }
}

pub(crate) fn seal_value(
    key: &TeamKey,
    at: SealedAt<'_>,
    value: &str,
) -> Result<Vec<u8>, anyhow::Error> {
    Ok(bosun_common::seal::seal(key, at, value)?.into_bytes())
}

fn seal_optional(
    key: &TeamKey,
    at: SealedAt<'_>,
    value: Option<&str>,
) -> Result<Option<Vec<u8>>, anyhow::Error> {
    value.map(|value| seal_value(key, at, value)).transpose()
}

pub(crate) fn open_value(
    key: &TeamKey,
    at: SealedAt<'_>,
    sealed: Vec<u8>,
) -> Result<String, anyhow::Error> {
    let value = bosun_common::seal::open(key, at, &Sealed::from_bytes(sealed))
        .with_context(|| format!("failed to open {}.{} of {}", at.table, at.column, at.row))?;
    Ok(value.as_str().to_string())
}

fn open_optional(
    key: &TeamKey,
    at: SealedAt<'_>,
    sealed: Option<Vec<u8>>,
) -> Result<Option<String>, anyhow::Error> {
    sealed.map(|sealed| open_value(key, at, sealed)).transpose()
}

async fn append_event(
    tx: &Transaction<'_>,
    team: &str,
    session_id: &str,
    label: &str,
    event: &Event,
) -> Result<i64, anyhow::Error> {
    let seq = tx
        .query_one(
            "INSERT INTO events (team_id, session_id, payload) VALUES ($1, $2, $3) RETURNING seq",
            &[&team, &session_id, &serde_json::to_string(event)?],
        )
        .await
        .with_context(|| format!("failed to append {label} event"))?
        .try_get(0)
        .with_context(|| format!("failed to read the {label} event's seq"))?;
    Ok(seq)
}

/// Inserts a decision of `session_id` in its session's tree, and appends the
/// event that carries it. A decision made with the reader is settled when it
/// is made, so it starts kept.
///
/// `at_message_id` is the row of the session's thread the decision was made
/// at, where a chat about it cuts the thread.
async fn insert_decision(
    tx: &Transaction<'_>,
    team: &str,
    session_id: &str,
    decision: &NewDecision,
    at_message_id: Option<i64>,
) -> Result<Decision, anyhow::Error> {
    let root_id: String = tx
        .query_one(
            "SELECT owner_id FROM sessions WHERE id = $1",
            &[&session_id],
        )
        .await
        .context("failed to read the decision's tree")?
        .try_get(0)
        .context("failed to read the decision's tree")?;
    let state = match decision.made {
        DecisionMade::Alone => DecisionState::Open,
        DecisionMade::WithReader => DecisionState::Kept,
    };
    let created_at_ms = now_ms();
    let id: i64 = tx
        .query_one(
            "INSERT INTO decisions (team_id, root_id, session_id, title, why, options_considered,
               files, made, state, created_at_ms, at_message_id)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
             RETURNING id",
            &[
                &team,
                &root_id,
                &session_id,
                &decision.title,
                &decision.why,
                &serde_json::to_string(&decision.options_considered)?,
                &serde_json::to_string(&decision.files)?,
                &decision.made.as_str(),
                &state.as_str(),
                &(created_at_ms as i64),
                &at_message_id,
            ],
        )
        .await
        .context("failed to insert the decision")?
        .try_get(0)
        .context("failed to read the decision's id")?;
    let recorded = Decision {
        id,
        root_id,
        session_id: session_id.to_string(),
        title: decision.title.clone(),
        why: decision.why.clone(),
        options_considered: decision.options_considered.clone(),
        files: decision.files.clone(),
        made: decision.made,
        state,
        created_at_ms,
        chat_session_id: None,
        moves: DecisionMoves::of(decision.made, state),
    };
    append_decision_event(tx, team, &recorded).await?;
    Ok(recorded)
}

async fn append_decision_event(
    tx: &Transaction<'_>,
    team: &str,
    decision: &Decision,
) -> Result<i64, anyhow::Error> {
    append_event(
        tx,
        team,
        &decision.session_id,
        "decision",
        &Event::Decision {
            at_ms: Some(now_ms()),
            decision: decision.clone(),
        },
    )
    .await
}

async fn read_decision(tx: &Transaction<'_>, id: i64) -> Result<Option<Decision>, anyhow::Error> {
    tx.query_opt(
        &format!("SELECT {DECISION_COLUMNS} FROM decisions WHERE id = $1"),
        &[&id],
    )
    .await
    .context("failed to query the decision")?
    .map(|row| decision_from_row(&row))
    .transpose()
}

/// The messages the session's events carry, oldest first: for a chat about
/// a decision, the chat itself and not the thread it copied.
async fn chat_messages(
    tx: &Transaction<'_>,
    session_id: &str,
) -> Result<Vec<Message>, anyhow::Error> {
    let rows = tx
        .query(
            "SELECT seq, session_id, payload FROM events WHERE session_id = $1 ORDER BY seq",
            &[&session_id],
        )
        .await
        .context("failed to query the chat's events")?;
    Ok(read_event_rows(&rows)?
        .events
        .into_iter()
        .filter_map(|scoped| match scoped.event {
            Event::Message { message, .. } => Some(message),
            _ => None,
        })
        .collect())
}

/// The sessions that meet `filter`, a condition on `sessions` with its
/// parameters in `params`, ordered by id.
async fn read_sessions(
    tx: &Transaction<'_>,
    filter: &str,
    params: Params<'_>,
) -> Result<Vec<Session>, anyhow::Error> {
    let rows = tx
        .query(
            &format!(
                "SELECT {SESSION_COLUMNS} FROM sessions WHERE {filter} ORDER BY id COLLATE \"C\""
            ),
            params,
        )
        .await
        .context("failed to query sessions")?;
    rows.iter().map(session_from_row).collect()
}

async fn read_session(tx: &Transaction<'_>, id: &str) -> Result<Option<Session>, anyhow::Error> {
    Ok(read_sessions(tx, "id = $1", &[&id])
        .await?
        .into_iter()
        .next())
}

async fn read_todos(tx: &Transaction<'_>, session_id: &str) -> Result<Vec<Value>, anyhow::Error> {
    let todos: Option<String> = tx
        .query_one("SELECT todos FROM sessions WHERE id = $1", &[&session_id])
        .await
        .context("failed to read the session task list")?
        .try_get(0)
        .context("failed to read the session task list")?;
    match todos {
        Some(text) => Ok(serde_json::from_str(&text).context("failed to parse the task list")?),
        None => Ok(Vec::new()),
    }
}

/// The session's window: its active messages with their row ids, oldest
/// first.
async fn read_window(
    tx: &Transaction<'_>,
    session_id: &str,
) -> Result<Vec<(i64, Message)>, anyhow::Error> {
    let rows = tx
        .query(
            "SELECT id, role, block FROM messages WHERE session_id = $1 AND archived = 0 ORDER BY id",
            &[&session_id],
        )
        .await
        .context("failed to query the window")?;
    rows.iter().map(message_from_row).collect()
}

/// Copies the tool-call rows of session `from` that `messages` name into
/// session `to`, so the copy's own tool-call records match the thread it
/// copied.
async fn copy_tool_calls(
    tx: &Transaction<'_>,
    team: &str,
    to: &str,
    from: &str,
    messages: &[(i64, Message)],
) -> Result<(), anyhow::Error> {
    for (_, message) in messages {
        let Block::ToolCall { id: call_id, .. } = &message.block else {
            continue;
        };
        tx.execute(
            "INSERT INTO tool_calls (team_id, session_id, call_id, name, args, result, is_error)
             SELECT $1, $2, call_id, name, args, result, is_error FROM tool_calls
             WHERE session_id = $3 AND call_id = $4
             ON CONFLICT (team_id, session_id, call_id) DO NOTHING",
            &[&team, &to, &from, call_id],
        )
        .await
        .context("failed to copy a tool call row")?;
    }
    Ok(())
}

/// Sets the session's state and appends the `Event::State` that carries it,
/// in the caller's transaction.
async fn set_state_tx(
    tx: &Transaction<'_>,
    team: &str,
    session_id: &str,
    state: SessionState,
) -> Result<(), anyhow::Error> {
    tx.execute(
        "UPDATE sessions SET state = $1 WHERE id = $2",
        &[&serde_json::to_string(&state)?, &session_id],
    )
    .await
    .context("failed to update session state")?;
    append_event(
        tx,
        team,
        session_id,
        "state",
        &Event::State {
            at_ms: Some(now_ms()),
            state,
            interrupt_cause: None,
        },
    )
    .await?;
    Ok(())
}

/// Writes one session row, in whatever transaction the caller holds: a fork
/// writes its row inside the transaction that copies the thread it started from.
async fn insert_session(
    tx: &Transaction<'_>,
    team: &str,
    session: &Session,
    created_by: &str,
) -> Result<(), anyhow::Error> {
    let permission = serde_json::to_string(&session.permission)?;
    let state = serde_json::to_string(&session.state)?;
    let interrupt_cause = session
        .interrupt_cause
        .map(|cause| serde_json::to_string(&cause))
        .transpose()?;
    tx.execute(
        "INSERT INTO sessions (team_id, id, node, repo_url, git_ref, dir, model, persona,
           permission, allowed_tools, mcp_servers, state, created_at_secs, prompt, parent_id,
           owner_id, created_by, interrupt_cause, summary)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17,
           $18, $19)",
        &[
            &team,
            &session.id,
            &session.node,
            &session.repo_url,
            &session.git_ref,
            &session.dir,
            &session.model,
            &session.persona,
            &permission,
            &session.allowed_tools,
            &session.mcp_servers,
            &state,
            &session.created_at_secs,
            &session.prompt,
            &session.parent_id,
            &session.owner_id,
            &created_by,
            &interrupt_cause,
            &session.summary,
        ],
    )
    .await
    .context("failed to insert session")?;
    Ok(())
}

/// Appends one message row for a session, and the `message` event that carries
/// it to the session's readers, so a stored line and a replayed one are the same
/// line. Returns the row's id.
async fn insert_message(
    tx: &Transaction<'_>,
    team: &str,
    key: &TeamKey,
    session_id: &str,
    message: &Message,
) -> Result<i64, anyhow::Error> {
    Ok(
        insert_stored_message(tx, team, key, session_id, message.clone())
            .await?
            .0,
    )
}

/// Appends one message row and its event, and returns the row's id with the
/// message as stored. A tool result is stored with each secret value
/// replaced, so neither the transcript, its events nor the model's requests
/// hold a value.
async fn insert_stored_message(
    tx: &Transaction<'_>,
    team: &str,
    key: &TeamKey,
    session_id: &str,
    mut message: Message,
) -> Result<(i64, Message), anyhow::Error> {
    if let Block::ToolResult { content, .. } = &mut message.block {
        stored_redactor(tx, team, key).await?.redact_value(content);
    }
    let message_id = insert_message_row(tx, team, session_id, &message).await?;
    append_event(
        tx,
        team,
        session_id,
        "message",
        &Event::Message {
            at_ms: Some(now_ms()),
            message: message.clone(),
        },
    )
    .await?;
    Ok((message_id, message))
}

/// Writes one message row with no event: a row the session's model reads
/// and its readers do not see.
async fn insert_message_row(
    tx: &Transaction<'_>,
    team: &str,
    session_id: &str,
    message: &Message,
) -> Result<i64, anyhow::Error> {
    let message_id = tx
        .query_one(
            "INSERT INTO messages (team_id, session_id, role, block) VALUES ($1, $2, $3, $4)
             RETURNING id",
            &[
                &team,
                &session_id,
                &serde_json::to_string(&message.role)?,
                &serde_json::to_string(&message.block)?,
            ],
        )
        .await
        .context("failed to insert message")?
        .try_get(0)
        .context("failed to read the message id")?;
    Ok(message_id)
}

/// The one clear cut both callers run in their transaction: the marker row, the
/// archive cut at it, and the rows the cut would otherwise swallow put back in
/// the window.
///
/// `own` names the rows a clearing turn wrote itself, which the boundary
/// retires with the history; every other row that was active when the cut ran
/// is put back, because the session has not read it. `None` is the reader's
/// clear: it retires every active row and restores none.
///
/// `instructions` is what the marker records. It is the empty string when the
/// caller writes no instructions row, which is the reader's clear: the caller
/// appends that row itself, inside the same transaction, when it has one.
///
/// Returns the marker's id.
async fn cut_context_tx(
    tx: &Transaction<'_>,
    team: &str,
    key: &TeamKey,
    session_id: &str,
    own: Option<&[i64]>,
    reason: &str,
    instructions: &str,
) -> Result<i64, anyhow::Error> {
    let unread: Vec<i64> = match own {
        // The window as it stands inside the transaction: what the model could
        // read, which is what the boundary is about.
        Some(own) => tx
            .query(
                "SELECT id FROM messages WHERE session_id = $1 AND archived = 0 ORDER BY id",
                &[&session_id],
            )
            .await
            .context("failed to query the window")?
            .iter()
            .map(|row| row.try_get(0))
            .collect::<Result<Vec<i64>, _>>()
            .context("failed to read the window")?
            .into_iter()
            .filter(|id| !own.contains(id))
            .collect(),
        None => Vec::new(),
    };
    let marker_id = insert_message(
        tx,
        team,
        key,
        session_id,
        &Message {
            role: Role::Assistant,
            block: Block::ContextCleared {
                reason: reason.to_string(),
                instructions: instructions.to_string(),
            },
        },
    )
    .await?;
    tx.execute(
        "UPDATE messages SET archived = 1 WHERE session_id = $1 AND id <= $2",
        &[&session_id, &marker_id],
    )
    .await
    .context("failed to archive the cleared history")?;
    if !unread.is_empty() {
        tx.execute(
            "UPDATE messages SET archived = 0 WHERE session_id = $1 AND id = ANY($2)",
            &[&session_id, &unread],
        )
        .await
        .context("failed to keep the unread messages in the window")?;
    }
    Ok(marker_id)
}

/// Writes `file` as the tree's newest row for its path, summed with the row
/// the path already has. The earlier row is deleted and a new one inserted,
/// so the path takes a new, highest id.
async fn merge_tree_file(
    tx: &Transaction<'_>,
    team: &str,
    root_id: &str,
    file: FileChange,
) -> Result<(), anyhow::Error> {
    let earlier = tx
        .query_opt(
            "DELETE FROM tree_files WHERE root_id = $1 AND path = $2
             RETURNING path, op, added, removed, by_session, at_ms, diff",
            &[&root_id, &file.path],
        )
        .await
        .context("failed to take the path's tree file row")?
        .map(|row| tree_file_from_row(&row))
        .transpose()?;
    let file = match earlier {
        Some(earlier) => record_file(earlier, file),
        None => file,
    };
    let (added, removed) = file.lines.unzip();
    tx.execute(
        "INSERT INTO tree_files (team_id, root_id, path, op, added, removed, by_session, at_ms,
           diff)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        &[
            &team,
            &root_id,
            &file.path,
            &serde_json::to_string(&file.op)?,
            &added.map(|n| n as i64),
            &removed.map(|n| n as i64),
            &file.by,
            &file.at_ms.map(|at| at as i64),
            &serde_json::to_string(&file.diff)?,
        ],
    )
    .await
    .context("failed to write the tree file row")?;
    Ok(())
}

/// The session's pending raised ask row, when it has one.
async fn read_pending_ask(
    tx: &Transaction<'_>,
    session_id: &str,
) -> Result<Option<PendingAsk>, anyhow::Error> {
    let row = tx
        .query_opt(
            "SELECT session_id, child_id, origin_leaf, question, ask_message_id
             FROM pending_asks WHERE session_id = $1",
            &[&session_id],
        )
        .await
        .context("failed to query the pending ask")?;
    let Some(row) = row else {
        return Ok(None);
    };
    Ok(Some(PendingAsk {
        session_id: row.try_get(0)?,
        child_id: row.try_get(1)?,
        origin_leaf: row.try_get(2)?,
        question: row.try_get(3)?,
        ask_message_id: row.try_get(4)?,
    }))
}

async fn delete_pending_ask(tx: &Transaction<'_>, session_id: &str) -> Result<(), anyhow::Error> {
    tx.execute(
        "DELETE FROM pending_asks WHERE session_id = $1",
        &[&session_id],
    )
    .await
    .context("failed to clear the pending ask")?;
    Ok(())
}

/// Records the user's answer on the Ask block in row `message_id`, and appends
/// the answered ask as a durable event, which replays as the ask's resolved
/// form on the session's stream. Compaction archives the block's row but never
/// deletes it, so the update always finds it; a block that is no longer an
/// ask, or one that already carries an answer, is left alone.
async fn record_ask_answer(
    tx: &Transaction<'_>,
    team: &str,
    session_id: &str,
    message_id: i64,
    answer: &str,
    answers: &[String],
) -> Result<(), anyhow::Error> {
    let row = tx
        .query_opt(
            "SELECT block FROM messages WHERE id = $1 AND session_id = $2",
            &[&message_id, &session_id],
        )
        .await
        .context("failed to query the asked message")?;
    let Some(row) = row else {
        return Ok(());
    };
    let raw: String = row.try_get(0).context("failed to read message block")?;
    let block: Block = serde_json::from_str(&raw).context("failed to parse message block")?;
    let Block::Ask(ask @ Ask { answer: None, .. }) = block else {
        return Ok(());
    };
    for decision in answered_decisions(&ask.questions, answer, answers) {
        insert_decision(tx, team, session_id, &decision, Some(message_id)).await?;
    }
    let answered = Block::Ask(Ask {
        answer: Some(answer.to_string()),
        answers: answers.to_vec(),
        ..ask
    });
    tx.execute(
        "UPDATE messages SET block = $1 WHERE id = $2 AND session_id = $3",
        &[
            &serde_json::to_string(&answered).context("failed to serialize the answered ask")?,
            &message_id,
            &session_id,
        ],
    )
    .await
    .context("failed to record the ask answer")?;
    append_event(
        tx,
        team,
        session_id,
        "answered ask",
        &Event::Message {
            at_ms: Some(now_ms()),
            message: Message {
                role: Role::Assistant,
                block: answered,
            },
        },
    )
    .await?;
    Ok(())
}

/// The ask the session's thread ends in, with its row id, while it has no
/// answer.
async fn read_open_ask(
    tx: &Transaction<'_>,
    session_id: &str,
) -> Result<Option<(i64, Ask)>, anyhow::Error> {
    let last = tx
        .query_opt(
            "SELECT id, block FROM messages WHERE session_id = $1 AND archived = 0
             ORDER BY id DESC LIMIT 1",
            &[&session_id],
        )
        .await
        .context("failed to query the last message")?;
    let Some(last) = last else {
        return Ok(None);
    };
    let id: i64 = last.try_get(0).context("failed to read the last message")?;
    let raw: String = last.try_get(1).context("failed to read the last message")?;
    let block: Block =
        serde_json::from_str(&raw).context("failed to parse the last message block")?;
    Ok(match block {
        Block::Ask(ask @ Ask { answer: None, .. }) => Some((id, ask)),
        _ => None,
    })
}

/// Reads event rows in order. A row whose payload does not parse is skipped,
/// so one bad row does not stop every later read of its scope, and its seq
/// still counts in `last_seq`, so a cursor moves past it.
fn read_event_rows(rows: &[Row]) -> Result<EventRows, anyhow::Error> {
    let mut read = EventRows {
        events: Vec::with_capacity(rows.len()),
        last_seq: None,
        skipped: Vec::new(),
    };
    for row in rows {
        let seq: i64 = row.try_get("seq").context("failed to read event row")?;
        let session_id: String = row
            .try_get("session_id")
            .context("failed to read event row")?;
        let payload: &str = row.try_get("payload").context("failed to read event row")?;
        read.last_seq = Some(seq);
        match serde_json::from_str(payload) {
            Ok(event) => read.events.push(ScopedEvent {
                seq,
                session_id,
                event,
            }),
            Err(error) => read.skipped.push((seq, session_id, error.to_string())),
        }
    }
    Ok(read)
}

fn message_from_row(row: &Row) -> Result<(i64, Message), anyhow::Error> {
    let id: i64 = row.try_get("id").context("failed to read message row")?;
    let role: &str = row.try_get("role").context("failed to read message row")?;
    let block: &str = row.try_get("block").context("failed to read message row")?;
    Ok((
        id,
        Message {
            role: serde_json::from_str(role).context("failed to parse role")?,
            block: serde_json::from_str(block).context("failed to parse block")?,
        },
    ))
}

fn tool_call_from_row(row: &Row) -> Result<ToolCall, anyhow::Error> {
    let args: &str = row.try_get("args")?;
    let result: Option<&str> = row.try_get("result")?;
    Ok(ToolCall {
        id: row.try_get("id")?,
        session_id: row.try_get("session_id")?,
        call_id: row.try_get("call_id")?,
        name: row.try_get("name")?,
        args: serde_json::from_str(args).context("failed to parse tool call args")?,
        result: result
            .map(|raw| serde_json::from_str(raw).context("failed to parse tool call result"))
            .transpose()?,
        is_error: row.try_get::<_, i64>("is_error")? != 0,
    })
}

/// Selects `ProviderKeyInfo` rows from the keys in `keys`, a table or a
/// query name with the columns of `provider_keys`.
fn provider_key_info_query(keys: &str) -> String {
    format!(
        "SELECT k.provider, k.label, k.created_at_secs, k.last_used_at_secs,
           COALESCE(
             array_agg(DISTINCT m.user_id ORDER BY m.user_id)
               FILTER (WHERE m.user_id IS NOT NULL),
             '{{}}'
           ) AS users
         FROM {keys} k
         LEFT JOIN model_calls m ON m.team_id = k.team_id AND m.provider = k.provider
           AND m.connection IS NULL
         GROUP BY k.provider, k.label, k.created_at_secs, k.last_used_at_secs"
    )
}

fn provider_key_info_from_row(row: &Row) -> Result<ProviderKeyInfo, anyhow::Error> {
    Ok(ProviderKeyInfo {
        provider: row.try_get("provider")?,
        label: row.try_get("label")?,
        created_at_secs: row.try_get("created_at_secs")?,
        last_used_at_secs: row.try_get("last_used_at_secs")?,
        users: row.try_get("users")?,
    })
}

/// A row of `SUM(cost)` then `COUNT(*) FILTER (WHERE cost IS NULL)`.
fn model_cost(row: &Row) -> Result<ModelCost, tokio_postgres::Error> {
    Ok(ModelCost {
        cost: row.try_get(0)?,
        unknown_cost_calls: row.try_get::<_, i64>(1)? as u64,
    })
}

fn model_call_from_row(row: &Row) -> Result<ModelCall, anyhow::Error> {
    let count = |column: &str| -> Result<Option<u64>, tokio_postgres::Error> {
        Ok(row.try_get::<_, Option<i64>>(column)?.map(|n| n as u64))
    };
    Ok(ModelCall {
        id: row.try_get("id")?,
        session_id: row.try_get("session_id")?,
        model: row.try_get("model")?,
        model_name: row.try_get("model_name")?,
        provider: row.try_get("provider")?,
        connection: row.try_get("connection")?,
        kind: row.try_get("kind")?,
        input_tokens: count("input_tokens")?,
        cached_input_tokens: count("cached_input_tokens")?,
        output_tokens: count("output_tokens")?,
        cost: row.try_get("cost")?,
        started_at_secs: row.try_get("started_at_secs")?,
    })
}

fn tree_file_from_row(row: &Row) -> Result<FileChange, anyhow::Error> {
    let op: &str = row.try_get("op")?;
    let added: Option<i64> = row.try_get("added")?;
    let removed: Option<i64> = row.try_get("removed")?;
    let at_ms: Option<i64> = row.try_get("at_ms")?;
    let diff: &str = row.try_get("diff")?;
    Ok(FileChange {
        path: row.try_get("path")?,
        op: serde_json::from_str::<FileOp>(op).context("failed to parse the file op")?,
        lines: added.zip(removed).map(|(a, r)| (a as u64, r as u64)),
        by: row.try_get("by_session")?,
        at_ms: at_ms.map(|at| at as u64),
        diff: serde_json::from_str(diff).context("failed to parse the file diff")?,
    })
}

fn session_from_row(row: &Row) -> Result<Session, anyhow::Error> {
    let permission: &str = row.try_get("permission")?;
    let state: &str = row.try_get("state")?;
    let interrupt_cause: Option<&str> = row.try_get("interrupt_cause")?;
    Ok(Session {
        id: row.try_get("id")?,
        node: row.try_get("node")?,
        repo_url: row.try_get("repo_url")?,
        git_ref: row.try_get("git_ref")?,
        dir: row.try_get("dir")?,
        model: row.try_get("model")?,
        persona: row.try_get("persona")?,
        parent_id: row.try_get("parent_id")?,
        owner_id: row.try_get("owner_id")?,
        permission: serde_json::from_str(permission).context("failed to parse permission")?,
        allowed_tools: row.try_get("allowed_tools")?,
        mcp_servers: row.try_get("mcp_servers")?,
        state: serde_json::from_str(state).context("failed to parse state")?,
        interrupt_cause: interrupt_cause
            .map(|raw| serde_json::from_str(raw).context("failed to parse interrupt cause"))
            .transpose()?,
        created_at_secs: row.try_get("created_at_secs")?,
        prompt: row.try_get("prompt")?,
        summary: row.try_get("summary")?,
    })
}

fn decision_from_row(row: &Row) -> Result<Decision, anyhow::Error> {
    let list = |column: &str| -> Result<Vec<String>, anyhow::Error> {
        let text: &str = row.try_get(column)?;
        serde_json::from_str(text).context("failed to parse a decision's list")
    };
    let made: DecisionMade = serde_json::from_value(Value::String(row.try_get("made")?))
        .context("failed to parse a decision's maker")?;
    let state: DecisionState = serde_json::from_value(Value::String(row.try_get("state")?))
        .context("failed to parse a decision's state")?;
    Ok(Decision {
        id: row.try_get("id")?,
        root_id: row.try_get("root_id")?,
        session_id: row.try_get("session_id")?,
        title: row.try_get("title")?,
        why: row.try_get("why")?,
        options_considered: list("options_considered")?,
        files: list("files")?,
        made,
        state,
        created_at_ms: row.try_get::<_, i64>("created_at_ms")? as u64,
        chat_session_id: row.try_get("chat_session_id")?,
        moves: DecisionMoves::of(made, state),
    })
}

/// A skill repo's columns with the count of its packages, from `skill_repos`
/// as `r`, in the shape `skill_repo_from_row` reads.
const SKILL_REPO_COLUMNS: &str = "r.repo, r.host, r.ref, r.sha, r.enabled, r.added_at_secs,
    r.updated_at_secs, r.last_error,
    (SELECT COUNT(*) FROM skill_packages p WHERE p.repo = r.repo) AS package_count";

fn skill_repo_from_row(row: &Row) -> Result<SkillRepo, anyhow::Error> {
    Ok(SkillRepo {
        repo: row.try_get("repo")?,
        host: row.try_get("host")?,
        r#ref: row.try_get("ref")?,
        sha: row.try_get("sha")?,
        enabled: row.try_get::<_, i64>("enabled")? != 0,
        added_at_secs: row.try_get("added_at_secs")?,
        updated_at_secs: row.try_get("updated_at_secs")?,
        last_error: row.try_get("last_error")?,
        package_count: row.try_get("package_count")?,
    })
}

fn skill_ad_from_row(row: &Row) -> Result<SkillAd, anyhow::Error> {
    Ok(SkillAd {
        address: row.try_get("address")?,
        name: row.try_get("name")?,
        description: row.try_get("description")?,
    })
}

/// The columns `mcp_server_from_row` reads. Of the secret columns only
/// `oauth_access_token` is selected, to derive `oauth_authorized`.
const MCP_SERVER_COLUMNS: &str = "name, url, enabled, auth, oauth_access_token,
    oauth_expires_at_secs, added_at_secs, updated_at_secs, last_error";

/// The columns `mcp_server_secret_from_row` reads, the secrets included.
const MCP_SERVER_SECRET_COLUMNS: &str = "name, url, enabled, auth, bearer_token,
    oauth_client_id, oauth_client_secret, oauth_access_token, oauth_refresh_token,
    oauth_expires_at_secs, oauth_scope, added_at_secs, updated_at_secs, last_error";

fn mcp_auth_from_row(row: &Row) -> Result<McpAuth, anyhow::Error> {
    match row.try_get::<_, &str>("auth")? {
        "none" => Ok(McpAuth::None),
        "bearer" => Ok(McpAuth::Bearer),
        "oauth" => Ok(McpAuth::OAuth),
        other => anyhow::bail!("unknown MCP auth kind {other}"),
    }
}

fn mcp_server_from_row(row: &Row) -> Result<McpServer, anyhow::Error> {
    let oauth_access_token: Option<&[u8]> = row.try_get("oauth_access_token")?;
    Ok(McpServer {
        name: row.try_get("name")?,
        url: row.try_get("url")?,
        enabled: row.try_get::<_, i64>("enabled")? != 0,
        auth: mcp_auth_from_row(row)?,
        oauth_authorized: oauth_access_token.is_some(),
        oauth_expires_at_secs: row.try_get("oauth_expires_at_secs")?,
        // Only the connection manager knows a pending step-up URL, so a row
        // read straight from the store never carries one.
        reauthorize_url: None,
        added_at_secs: row.try_get("added_at_secs")?,
        updated_at_secs: row.try_get("updated_at_secs")?,
        last_error: row.try_get("last_error")?,
    })
}

fn mcp_server_secret_from_row(key: &TeamKey, row: &Row) -> Result<McpServerSecret, anyhow::Error> {
    let name: String = row.try_get("name")?;
    let open = |column: &'static str| -> Result<Option<String>, anyhow::Error> {
        open_optional(key, mcp_token_at(column, &name), row.try_get(column)?)
    };
    Ok(McpServerSecret {
        bearer_token: open("bearer_token")?,
        oauth_client_secret: open("oauth_client_secret")?,
        oauth_access_token: open("oauth_access_token")?,
        oauth_refresh_token: open("oauth_refresh_token")?,
        name,
        url: row.try_get("url")?,
        enabled: row.try_get::<_, i64>("enabled")? != 0,
        auth: mcp_auth_from_row(row)?,
        oauth_client_id: row.try_get("oauth_client_id")?,
        oauth_expires_at_secs: row.try_get("oauth_expires_at_secs")?,
        oauth_scope: row.try_get("oauth_scope")?,
        added_at_secs: row.try_get("added_at_secs")?,
        updated_at_secs: row.try_get("updated_at_secs")?,
        last_error: row.try_get("last_error")?,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    use std::time::UNIX_EPOCH;

    use bosun_common::ask::Question;
    use bosun_common::session::ActivityPhase;
    use deadpool_postgres::Manager;
    use serde_json::json;
    use tokio_postgres::NoTls;

    use super::*;
    use crate::testing::MigratedDatabase;
    use crate::testing::TEST_TEAM;
    use crate::testing::TEST_USER;
    use crate::testing::TestStore;
    use crate::testing::app_pool;
    use crate::testing::connect_as_server;
    use crate::testing::migrated_database;
    use crate::testing::test_master_key;
    use crate::testing::test_store;

    const TEAM_A: &str = TEST_TEAM;
    const TEAM_B: &str = "team-b";
    const USER: &str = TEST_USER;

    fn team(id: &str) -> TeamId {
        TeamId::trusted(id.to_string()).unwrap()
    }

    impl TestStore {
        /// Runs `sql` in a transaction of the store's team.
        async fn run(&self, sql: &str) {
            self.store
                .in_team_write(async |tx| Ok(tx.batch_execute(sql).await?))
                .await
                .unwrap();
        }

        /// The number of the team's rows in `table`.
        async fn count(&self, table: &str) -> i64 {
            self.store
                .in_team(async |tx| {
                    Ok(tx
                        .query_one(&format!("SELECT COUNT(*) FROM {table}"), &[])
                        .await?
                        .try_get(0)?)
                })
                .await
                .unwrap()
        }
    }

    /// A pool of new connections to the database, as a restarted control
    /// plane makes.
    fn new_pool(database: &MigratedDatabase) -> Pool {
        app_pool(&database.database)
    }

    #[test]
    fn a_team_id_is_never_empty() {
        assert_eq!(TeamId::trusted(String::new()), None);
        assert_eq!(team("t").as_str(), "t");
    }

    #[tokio::test]
    async fn two_teams_with_the_same_session_id_each_see_only_their_own() {
        let database = migrated_database().await;
        let a = TeamStore::for_team(database.pool.clone(), &test_master_key(), team(TEAM_A));
        let b = TeamStore::for_team(database.pool.clone(), &test_master_key(), team(TEAM_B));
        let session_b = Session {
            prompt: Some("team b's work".to_string()),
            ..session("s1")
        };
        a.create_session(&session("s1"), USER).await.unwrap();
        b.create_session(&session_b, USER).await.unwrap();
        a.append_message("s1", Role::User, &Block::Text { text: "a".into() })
            .await
            .unwrap();

        assert_eq!(a.list_sessions().await.unwrap().len(), 1);
        assert_eq!(b.list_sessions().await.unwrap().len(), 1);
        assert_session_eq(&a.get_session("s1").await.unwrap().unwrap(), &session("s1"));
        assert_session_eq(&b.get_session("s1").await.unwrap().unwrap(), &session_b);
        assert_eq!(a.messages("s1", true).await.unwrap().len(), 1);
        assert!(b.messages("s1", true).await.unwrap().is_empty());
        assert!(b.events_after("s1", 0).await.unwrap().is_empty());
        b.remove_session("s1").await.unwrap();
        assert!(a.get_session("s1").await.unwrap().is_some());
        assert_eq!(a.messages("s1", true).await.unwrap().len(), 1);
        assert!(!a.events_after("s1", 0).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn two_answers_routed_at_once_route_one() {
        let store = test_store().await;
        store
            .create_session(&session("root-1"), USER)
            .await
            .unwrap();
        store
            .create_session(&child_session("leaf-1", "root-1"), USER)
            .await
            .unwrap();
        let ask_id = store
            .append_message(
                "root-1",
                Role::Assistant,
                &surfaced_ask("leaf-1", "may I push?"),
            )
            .await
            .unwrap();
        store
            .set_pending_ask("root-1", "leaf-1", "leaf-1", "may I push?", ask_id)
            .await
            .unwrap();
        let other = store.store.clone();

        let (first, second) = tokio::join!(
            store.route_answer("root-1", "yes", &[]),
            other.route_answer("root-1", "yes", &[]),
        );

        let routed = [first.unwrap(), second.unwrap()]
            .into_iter()
            .filter(|outcome| matches!(outcome, RouteAnswer::Routed { .. }))
            .count();
        assert_eq!(routed, 1);
        assert_eq!(store.messages("leaf-1", true).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_reader_polling_four_writers_sees_every_event() {
        const PER_WRITER: usize = 100;
        let store = test_store().await;
        store.create_session(&session("a"), USER).await.unwrap();
        let writer = |text: &'static str| {
            let store = store.store.clone();
            async move {
                for _ in 0..PER_WRITER {
                    store
                        .append_message("a", Role::User, &Block::Text { text: text.into() })
                        .await
                        .unwrap();
                }
            }
        };
        let writers_done = AtomicBool::new(false);
        let writers = async {
            tokio::join!(
                writer("one"),
                writer("two"),
                writer("three"),
                writer("four")
            );
            writers_done.store(true, Ordering::SeqCst);
        };
        // The reader moves its cursor as a client does. After the writers
        // finish it polls once more, so it stops whether or not it skipped a
        // seq.
        let reader = async {
            let mut cursor = 0;
            let mut seen = Vec::new();
            loop {
                let done = writers_done.load(Ordering::SeqCst);
                for (seq, _) in store.events_after("a", cursor).await.unwrap() {
                    seen.push(seq);
                    cursor = seq;
                }
                if done {
                    return seen;
                }
            }
        };

        let ((), seen) = tokio::join!(writers, reader);

        let all: Vec<i64> = store
            .events_after("a", 0)
            .await
            .unwrap()
            .into_iter()
            .map(|(seq, _)| seq)
            .collect();
        assert_eq!(seen, all);
    }

    #[tokio::test]
    async fn a_tool_call_appended_twice_keeps_its_first_id() {
        let store = test_store().await;
        store.create_session(&session("a"), USER).await.unwrap();
        let args = json!({"command": "ls"});
        let first = store
            .append_tool_call("a", "call-1", "shell", &args)
            .await
            .unwrap();
        store
            .append_tool_call("a", "call-2", "shell", &args)
            .await
            .unwrap();
        let second = store
            .append_tool_call("a", "call-1", "shell", &args)
            .await
            .unwrap();
        assert_eq!(first, second);
        assert_eq!(store.tool_calls("a").await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn the_directory_lists_every_team() {
        let database = migrated_database().await;
        database
            .app
            .batch_execute("INSERT INTO teams (id, name) VALUES ('team-b', 'B'), ('team-a', 'A')")
            .await
            .unwrap();
        let teams = Directory::new(database.pool.clone()).teams().await.unwrap();
        assert_eq!(teams, [team(TEAM_A), team(TEAM_B)]);
    }

    #[tokio::test]
    async fn ensuring_a_team_adds_it_once_and_keeps_its_name() {
        let database = migrated_database().await;
        let directory = Directory::new(database.pool.clone());
        directory.ensure_team(&team(TEAM_A), "A").await.unwrap();
        directory
            .ensure_team(&team(TEAM_A), "renamed")
            .await
            .unwrap();

        assert_eq!(directory.teams().await.unwrap(), [team(TEAM_A)]);
        let name: String = database
            .app
            .query_one("SELECT name FROM teams WHERE id = 'team-a'", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(name, "A");
    }

    #[test]
    fn a_store_future_can_move_between_threads() {
        fn assert_send<T: Send>(_: &T) {}
        let config: tokio_postgres::Config = "postgres://127.0.0.1/none".parse().unwrap();
        let pool = Pool::builder(Manager::new(config, NoTls)).build().unwrap();
        let store = TeamStore::for_team(pool, &test_master_key(), team(TEAM_A));
        assert_send(&store.get_session("s1"));
        assert_send(&store.append_tool_result("s1", &tool_result("shell"), Vec::new()));
        assert_send(&store.route_answer("s1", "yes", &[]));
    }

    async fn creator(store: &TeamStore, id: &str) -> String {
        store
            .in_team(async |tx| {
                Ok(tx
                    .query_one("SELECT created_by FROM sessions WHERE id = $1", &[&id])
                    .await?
                    .try_get(0)?)
            })
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_child_session_is_created_by_its_parents_creator() {
        let store = test_store().await;
        store
            .create_session(&session("root"), "user-2")
            .await
            .unwrap();
        store
            .create_child_session(&child_session("child", "root"))
            .await
            .unwrap();
        assert_eq!(creator(&store, "child").await, "user-2");

        let error = store
            .create_child_session(&child_session("orphan", "gone"))
            .await
            .expect_err("a child of a missing parent is refused");
        assert!(
            matches!(&error, StoreError::SessionNotFound { id } if id == "gone"),
            "{error:?}"
        );
    }

    fn session(id: &str) -> Session {
        Session {
            id: id.to_string(),
            node: "node-1".to_string(),
            repo_url: Some("https://github.com/example/repo".to_string()),
            git_ref: Some("main".to_string()),
            dir: "/work/repo".to_string(),
            model: "claude".to_string(),
            persona: Some("coder".to_string()),
            parent_id: None,
            owner_id: id.to_string(),
            permission: Permission::ReadWrite,
            allowed_tools: "shell, file_read".to_string(),
            mcp_servers: "srv-a,srv-b".to_string(),
            state: SessionState::Running,
            interrupt_cause: None,
            created_at_secs: 1_700_000_000,
            prompt: Some("finish the feature".to_string()),
            summary: None,
        }
    }

    /// A child of `session(owner)`: born on the parent's node and directory.
    fn child_session(id: &str, owner: &str) -> Session {
        let parent = session(owner);
        Session {
            id: id.to_string(),
            repo_url: None,
            git_ref: None,
            dir: parent.dir.clone(),
            persona: Some("reviewer".to_string()),
            parent_id: Some(parent.id),
            owner_id: owner.to_string(),
            permission: Permission::ReadOnly,
            allowed_tools: "file_read, grep".to_string(),
            mcp_servers: "".to_string(),
            state: SessionState::Creating,
            prompt: Some("review the change".to_string()),
            ..session(id)
        }
    }

    fn assert_session_eq(actual: &Session, expected: &Session) {
        assert_eq!(actual.id, expected.id);
        assert_eq!(actual.node, expected.node);
        assert_eq!(actual.repo_url, expected.repo_url);
        assert_eq!(actual.git_ref, expected.git_ref);
        assert_eq!(actual.dir, expected.dir);
        assert_eq!(actual.model, expected.model);
        assert_eq!(actual.persona, expected.persona);
        assert_eq!(actual.parent_id, expected.parent_id);
        assert_eq!(actual.owner_id, expected.owner_id);
        assert_eq!(actual.permission, expected.permission);
        assert_eq!(actual.allowed_tools, expected.allowed_tools);
        assert_eq!(actual.mcp_servers, expected.mcp_servers);
        assert_eq!(actual.state, expected.state);
        assert_eq!(actual.interrupt_cause, expected.interrupt_cause);
        assert_eq!(actual.created_at_secs, expected.created_at_secs);
        assert_eq!(actual.prompt, expected.prompt);
        assert_eq!(actual.summary, expected.summary);
    }

    #[tokio::test]
    async fn a_summary_written_at_creation_reads_back() {
        let store = test_store().await;
        let created = Session {
            summary: Some("port the harness contract".to_string()),
            ..session("a")
        };
        let child = Session {
            parent_id: Some("a".to_string()),
            summary: Some("review the change".to_string()),
            ..session("b")
        };

        store.create_session(&created, USER).await.unwrap();
        store.create_session(&child, USER).await.unwrap();

        assert_session_eq(&store.get_session("a").await.unwrap().unwrap(), &created);
        // The list, and the child query the loop reads for its manifest, both
        // carry the summary too.
        assert_session_eq(&store.list_sessions().await.unwrap()[0], &created);
        assert_session_eq(&store.child_sessions("a").await.unwrap()[0], &child);
    }

    #[tokio::test]
    async fn sessions_round_trip_and_list_is_sorted_by_id() {
        let store = test_store().await;

        store.create_session(&session("b"), USER).await.unwrap();
        store.create_session(&session("a"), USER).await.unwrap();
        store.create_session(&session("c"), USER).await.unwrap();

        assert_session_eq(
            &store.get_session("a").await.unwrap().unwrap(),
            &session("a"),
        );
        assert!(store.get_session("missing").await.unwrap().is_none());

        let listed = store.list_sessions().await.unwrap();
        let ids: Vec<&str> = listed.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "c"]);
        for s in &listed {
            assert_session_eq(s, &session(&s.id));
        }
    }

    #[tokio::test]
    async fn set_state_and_set_permission_persist() {
        let store = test_store().await;

        store.create_session(&session("a"), USER).await.unwrap();

        store
            .set_state("a", SessionState::WaitingForInput)
            .await
            .unwrap();
        store
            .set_permission("a", Permission::ReadOnly)
            .await
            .unwrap();

        let s = store.get_session("a").await.unwrap().unwrap();
        assert_eq!(s.state, SessionState::WaitingForInput);
        assert_eq!(s.permission, Permission::ReadOnly);

        let events = store.events_after("a", 0).await.unwrap();
        assert_eq!(events.len(), 2);
        assert!(
            matches!(&events[0].1, Event::State { state, .. } if *state == SessionState::WaitingForInput)
        );
        assert!(
            matches!(&events[1].1, Event::Permission { permission, .. } if *permission == Permission::ReadOnly)
        );
        for (_, event) in &events {
            assert!(event.at_ms().is_some(), "{event:?} is unstamped");
        }
    }

    #[tokio::test]
    async fn set_summary_persists_without_touching_the_transcript() {
        let store = test_store().await;
        store.create_session(&session("a"), USER).await.unwrap();

        store
            .set_summary("a", "port the loop to the control plane")
            .await
            .unwrap();

        let stored = store.get_session("a").await.unwrap().unwrap();
        assert_eq!(
            stored.summary.as_deref(),
            Some("port the loop to the control plane")
        );
        assert!(
            store.messages("a", true).await.unwrap().is_empty(),
            "the summary is a session field, never a transcript message"
        );
        assert!(
            store.events_after("a", 0).await.unwrap().is_empty(),
            "a client reads the summary from the session list, so no event is written"
        );
    }

    #[tokio::test]
    async fn switch_persona_replaces_the_persona_fields_in_one_row() {
        let store = test_store().await;
        store.create_session(&session("a"), USER).await.unwrap();

        store
            .switch_persona(
                "a",
                "reviewer",
                "cheap",
                Permission::ReadOnly,
                "file_read, grep",
            )
            .await
            .unwrap();

        let stored = store.get_session("a").await.unwrap().unwrap();
        assert_eq!(stored.persona.as_deref(), Some("reviewer"));
        assert_eq!(stored.model, "cheap");
        assert_eq!(stored.permission, Permission::ReadOnly);
        assert_eq!(stored.allowed_tools, "file_read, grep");
        assert_eq!(
            stored.state,
            session("a").state,
            "a switch touches only the persona fields"
        );
    }

    #[tokio::test]
    async fn switch_persona_emits_a_persona_event_and_a_permission_event_on_change() {
        let store = test_store().await;
        store.create_session(&session("a"), USER).await.unwrap();

        store
            .switch_persona("a", "reviewer", "cheap", Permission::ReadOnly, "file_read")
            .await
            .unwrap();

        let events = store.events_after("a", 0).await.unwrap();
        assert_eq!(events.len(), 2);
        assert!(matches!(
            &events[0].1,
            Event::Persona { persona, .. } if persona == "reviewer"
        ));
        assert!(matches!(
            &events[1].1,
            Event::Permission { permission, .. } if *permission == Permission::ReadOnly
        ));
    }

    #[tokio::test]
    async fn switch_persona_with_the_same_permission_emits_no_permission_event() {
        let store = test_store().await;
        store.create_session(&session("a"), USER).await.unwrap();

        store
            .switch_persona("a", "architect", "claude", Permission::ReadWrite, "*")
            .await
            .unwrap();

        let stored = store.get_session("a").await.unwrap().unwrap();
        assert_eq!(stored.persona.as_deref(), Some("architect"));
        assert_eq!(stored.permission, Permission::ReadWrite);

        let events = store.events_after("a", 0).await.unwrap();
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0].1,
            Event::Persona { persona, .. } if persona == "architect"
        ));
    }

    #[tokio::test]
    async fn switch_persona_on_a_missing_session_is_session_not_found() {
        let store = test_store().await;

        let error = store
            .switch_persona("ghost", "reviewer", "cheap", Permission::ReadOnly, "*")
            .await
            .unwrap_err();
        assert!(matches!(error, StoreError::SessionNotFound { id } if id == "ghost"));
    }

    #[tokio::test]
    async fn append_message_inserts_message_and_event() {
        let store = test_store().await;
        store.create_session(&session("a"), USER).await.unwrap();

        let first = store
            .append_message(
                "a",
                Role::User,
                &Block::Text {
                    text: "hello".into(),
                },
            )
            .await
            .unwrap();
        let second = store
            .append_message(
                "a",
                Role::Assistant,
                &Block::ToolCall {
                    id: "call-1".into(),
                    name: "shell".into(),
                    args: json!({"command": "ls"}),
                    continues_completion: false,
                },
            )
            .await
            .unwrap();
        assert!(second > first);

        let events = store.events_after("a", 0).await.unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!((events[0].0, events[1].0), (1, 2));
        assert!(
            matches!(&events[0].1, Event::Message { message, .. } if message.role == Role::User)
        );
        assert!(
            matches!(&events[1].1, Event::Message { message, .. } if message.role == Role::Assistant)
        );

        let messages = store.messages("a", true).await.unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!((messages[0].0, messages[1].0), (first, second));
        assert_eq!(messages[0].1.role, Role::User);
        assert!(matches!(&messages[0].1.block, Block::Text { text } if text == "hello"));
        assert_eq!(messages[1].1.role, Role::Assistant);
    }

    #[tokio::test]
    async fn events_after_replays_only_newer_events() {
        let store = test_store().await;
        store.create_session(&session("a"), USER).await.unwrap();

        for text in ["one", "two", "three"] {
            store
                .append_message("a", Role::User, &Block::Text { text: text.into() })
                .await
                .unwrap();
        }

        let events = store.events_after("a", 1).await.unwrap();
        let seqs: Vec<i64> = events.iter().map(|(seq, _)| *seq).collect();
        assert_eq!(seqs, [2, 3]);
        assert!(store.events_after("a", 3).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn events_page_counts_messages_and_keeps_the_events_between_them() {
        let store = test_store().await;
        store.create_session(&session("a"), USER).await.unwrap();

        // seq 1..=6: message, state, message, state, message, state.
        for text in ["one", "two", "three"] {
            store
                .append_message("a", Role::User, &Block::Text { text: text.into() })
                .await
                .unwrap();
            store
                .set_state("a", SessionState::WaitingForInput)
                .await
                .unwrap();
        }

        let tail = store.events_page("a", None, 2).await.unwrap();
        let seqs: Vec<i64> = tail.events.iter().map(|(seq, _)| *seq).collect();
        assert_eq!(seqs, [3, 4, 5, 6], "the page starts at its oldest message");
        assert!(tail.more);

        let older = store.events_page("a", Some(3), 2).await.unwrap();
        let seqs: Vec<i64> = older.events.iter().map(|(seq, _)| *seq).collect();
        assert_eq!(
            seqs,
            [1, 2],
            "fewer messages than the page: from the first event"
        );
        assert!(!older.more);

        let whole = store.events_page("a", None, 10).await.unwrap();
        assert_eq!(whole.events.len(), 6);
        assert!(!whole.more);

        // A page of no messages is read as a page of one, so `more` always
        // comes with a page that moves back.
        let zero = store.events_page("a", None, 0).await.unwrap();
        let seqs: Vec<i64> = zero.events.iter().map(|(seq, _)| *seq).collect();
        assert_eq!(seqs, [5, 6]);
        assert!(zero.more);

        // A cut before a state event still starts at a message.
        let from_state = store.events_page("a", Some(4), 1).await.unwrap();
        let seqs: Vec<i64> = from_state.events.iter().map(|(seq, _)| *seq).collect();
        assert_eq!(seqs, [3]);
    }

    #[tokio::test]
    async fn events_page_of_a_session_with_no_messages_holds_its_other_events() {
        let store = test_store().await;
        store.create_session(&session("a"), USER).await.unwrap();
        assert!(
            store
                .events_page("a", None, 5)
                .await
                .unwrap()
                .events
                .is_empty()
        );

        store
            .set_state("a", SessionState::WaitingForInput)
            .await
            .unwrap();
        let page = store.events_page("a", None, 5).await.unwrap();
        assert_eq!(page.events.len(), 1);
        assert!(!page.more);
    }

    #[tokio::test]
    async fn a_tree_scope_reads_every_members_events_and_no_other_trees() {
        let store = test_store().await;
        store.create_session(&session("root"), USER).await.unwrap();
        store
            .create_session(&child_session("kid", "root"), USER)
            .await
            .unwrap();
        store.create_session(&session("other"), USER).await.unwrap();
        for (id, text) in [("root", "go"), ("other", "elsewhere"), ("kid", "done")] {
            store
                .append_message(id, Role::User, &Block::Text { text: text.into() })
                .await
                .unwrap();
        }

        let events = store
            .scoped_events_after(EventScope::Tree("root".into()), 0)
            .await
            .unwrap()
            .events;
        let read: Vec<(i64, &str)> = events
            .iter()
            .map(|event| (event.seq, event.session_id.as_str()))
            .collect();
        assert_eq!(read, [(1, "root"), (3, "kid")]);

        let after = store
            .scoped_events_after(EventScope::Tree("root".into()), 1)
            .await
            .unwrap()
            .events;
        assert_eq!(after.len(), 1, "the cursor is the global seq");
        assert_eq!(after[0].session_id, "kid");
    }

    #[tokio::test]
    async fn an_event_that_does_not_parse_is_skipped_and_the_rest_are_read() {
        let store = test_store().await;
        store.create_session(&session("root"), USER).await.unwrap();
        store
            .run(
                "INSERT INTO events (team_id, session_id, payload)
                 VALUES (current_setting('app.team_id'), 'root', '{\"kind\":\"nope\"}')",
            )
            .await;
        store
            .append_message("root", Role::User, &Block::Text { text: "go".into() })
            .await
            .unwrap();

        let scope = EventScope::Tree("root".into());
        let after = store.scoped_events_after(scope.clone(), 0).await.unwrap();
        let seqs: Vec<i64> = after.events.iter().map(|event| event.seq).collect();
        assert_eq!(seqs, [2]);
        let page = store.scoped_events_page(scope, None, 5).await.unwrap();
        let seqs: Vec<i64> = page.events.iter().map(|event| event.seq).collect();
        assert_eq!(seqs, [2]);
    }

    /// Writes a payload that is not an event.
    async fn write_bad_event(store: &TestStore, session_id: &str) {
        store
            .run(&format!(
                "INSERT INTO events (team_id, session_id, payload)
                 VALUES (current_setting('app.team_id'), '{session_id}', '{{\"kind\":\"nope\"}}')"
            ))
            .await;
    }

    /// A writer the log subscriber shares with the test that reads it.
    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Captured {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_bad_newest_event_moves_the_cursor_past_it_and_is_logged_once() {
        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let store = test_store().await;
        store.create_session(&session("root"), USER).await.unwrap();
        store
            .append_message("root", Role::User, &Block::Text { text: "go".into() })
            .await
            .unwrap();
        write_bad_event(&store, "root").await;
        let scope = EventScope::Tree("root".into());

        let page = store
            .scoped_events_page(scope.clone(), None, 5)
            .await
            .unwrap();
        assert_eq!((page.events.len(), page.last_seq), (1, Some(2)));
        let read = store.scoped_events_after(scope.clone(), 1).await.unwrap();
        assert_eq!((read.events.len(), read.last_seq), (0, Some(2)));
        let read = store.scoped_events_after(scope.clone(), 2).await.unwrap();
        assert_eq!((read.events.len(), read.last_seq), (0, None));
        store
            .append_message(
                "root",
                Role::User,
                &Block::Text {
                    text: "more".into(),
                },
            )
            .await
            .unwrap();
        let read = store.scoped_events_after(scope, 2).await.unwrap();
        let seqs: Vec<i64> = read.events.iter().map(|event| event.seq).collect();
        assert_eq!((seqs, read.last_seq), (vec![3], Some(3)));

        let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        let warnings: Vec<&str> = log.lines().filter(|line| line.contains(" WARN ")).collect();
        assert_eq!(
            warnings.len(),
            2,
            "one for the page, one for the poll: {log}"
        );
        assert!(
            warnings[0].contains("seq=2") && warnings[0].contains("session_id=root"),
            "{log}"
        );
    }

    #[tokio::test]
    async fn a_tree_lists_its_own_sessions_only() {
        let store = test_store().await;
        store.create_session(&session("root"), USER).await.unwrap();
        store
            .create_session(&child_session("kid", "root"), USER)
            .await
            .unwrap();
        store.create_session(&session("other"), USER).await.unwrap();
        let ids: Vec<String> = store
            .tree_sessions("root")
            .await
            .unwrap()
            .into_iter()
            .map(|session| session.id)
            .collect();
        assert_eq!(ids, ["kid", "root"]);
    }

    #[tokio::test]
    async fn the_newest_message_event_is_read_with_its_seq() {
        let store = test_store().await;
        store.create_session(&session("root"), USER).await.unwrap();
        assert!(store.newest_message_event("root").await.unwrap().is_none());
        for text in ["one", "two"] {
            store
                .append_message("root", Role::User, &Block::Text { text: text.into() })
                .await
                .unwrap();
        }
        store
            .set_todos("root", &[json!({ "content": "a", "status": "todo" })])
            .await
            .unwrap();
        let newest = store.newest_message_event("root").await.unwrap().unwrap();
        assert_eq!(newest.seq, 2);
        assert!(matches!(
            newest.event,
            Event::Message { message: Message { block: Block::Text { text }, .. }, .. } if text == "two"
        ));
    }

    #[tokio::test]
    async fn an_overview_skips_an_activity_that_does_not_parse() {
        let store = test_store().await;
        store.create_session(&session("root"), USER).await.unwrap();
        store
            .run(
                "INSERT INTO events (team_id, session_id, payload)
                 VALUES (current_setting('app.team_id'), 'root',
                   '{\"kind\":\"activity\",\"at_ms\":\"x\"}')",
            )
            .await;
        let overview = store.session_overview("root").await.unwrap();
        assert_eq!(overview.activity, None);
    }

    #[tokio::test]
    async fn a_tree_page_counts_every_members_messages() {
        let store = test_store().await;
        store.create_session(&session("root"), USER).await.unwrap();
        store
            .create_session(&child_session("kid", "root"), USER)
            .await
            .unwrap();
        for id in ["root", "kid", "root", "kid"] {
            store
                .append_message(id, Role::User, &Block::Text { text: id.into() })
                .await
                .unwrap();
        }

        let page = store
            .scoped_events_page(EventScope::Tree("root".into()), None, 3)
            .await
            .unwrap();
        let read: Vec<(i64, &str)> = page
            .events
            .iter()
            .map(|event| (event.seq, event.session_id.as_str()))
            .collect();
        assert_eq!(read, [(2, "kid"), (3, "root"), (4, "kid")]);
        assert!(page.more, "the root's first message is older than the page");
    }

    #[tokio::test]
    async fn a_task_list_is_kept_on_the_row_and_announced_on_the_stream() {
        let store = test_store().await;
        store.create_session(&session("s1"), USER).await.unwrap();
        assert!(store.todos("s1").await.unwrap().is_empty());

        let items =
            [json!({ "id": "1", "content": "write it", "status": "todo", "kind": "build" })];
        store.set_todos("s1", &items).await.unwrap();

        assert_eq!(store.todos("s1").await.unwrap(), items);
        let events = store.events_after("s1", 0).await.unwrap();
        assert!(matches!(
            &events[0].1,
            Event::Todos { at_ms: Some(_), items: written } if written.as_slice() == items
        ));
    }

    #[tokio::test]
    async fn an_overviews_active_time_skips_a_dropped_wake() {
        let store = test_store().await;
        store.create_session(&session("s1"), USER).await.unwrap();
        for (at_ms, phase) in [
            (1_000, ActivityPhase::WakeStarted),
            (
                2_000,
                ActivityPhase::WakeDropped {
                    reason: "blocked".into(),
                },
            ),
        ] {
            store
                .append_event("s1", &Event::Activity { at_ms, phase })
                .await
                .unwrap();
        }
        let overview = store.session_overview("s1").await.unwrap();
        assert_eq!(overview.active_at_ms, Some(1_000));
        assert_eq!(
            overview.activity.map(|activity| activity.at_ms),
            Some(2_000)
        );
    }

    #[tokio::test]
    async fn an_overview_says_what_a_session_is_doing() {
        let store = test_store().await;
        store.create_session(&session("s1"), USER).await.unwrap();
        assert_eq!(
            store.session_overview("s1").await.unwrap(),
            SessionOverview::default(),
            "a new session has done nothing"
        );

        for cost in [Some(0.25), Some(0.5), None] {
            store
                .append_model_call(
                    "s1",
                    "m",
                    "model-name",
                    "p",
                    None,
                    "completion",
                    Some(1),
                    None,
                    Some(1),
                    cost,
                )
                .await
                .unwrap();
        }
        let started = ActivityPhase::ToolStarted {
            name: "edit".into(),
            target: Some("src/winsw.ts".into()),
        };
        store
            .append_event(
                "s1",
                &Event::Activity {
                    at_ms: 42,
                    phase: started.clone(),
                },
            )
            .await
            .unwrap();
        store
            .set_todos(
                "s1",
                &[
                    json!({ "id": "1", "content": "a", "status": "done" }),
                    json!({ "id": "2", "content": "b", "status": "in_progress" }),
                    json!({ "id": "3", "content": "c", "status": "todo" }),
                ],
            )
            .await
            .unwrap();
        store
            .append_message(
                "s1",
                Role::Assistant,
                &Block::Ask(Ask {
                    child_id: None,
                    answer: None,
                    origin: None,
                    ..Ask::new(vec![Question::plain("which?", vec![])])
                }),
            )
            .await
            .unwrap();

        let overview = store.session_overview("s1").await.unwrap();
        assert_eq!(overview.cost, 0.75);
        assert_eq!(
            overview.unknown_cost_calls, 1,
            "a call without a cost is counted, not summed"
        );
        assert_eq!(
            overview.activity,
            Some(ActivityAt {
                at_ms: 42,
                phase: started
            })
        );
        assert!(
            overview.asking,
            "the newest message is an unanswered question"
        );
        assert_eq!(
            overview.tasks,
            TaskCounts {
                total: 3,
                done: 1,
                in_progress: 1
            }
        );
    }

    #[tokio::test]
    async fn events_page_keeps_to_its_own_session() {
        let store = test_store().await;
        store.create_session(&session("a"), USER).await.unwrap();
        store.create_session(&session("b"), USER).await.unwrap();
        store
            .append_message("b", Role::User, &Block::Text { text: "b".into() })
            .await
            .unwrap();
        store
            .append_message("a", Role::User, &Block::Text { text: "a".into() })
            .await
            .unwrap();

        let page = store.events_page("a", None, 5).await.unwrap();
        let seqs: Vec<i64> = page.events.iter().map(|(seq, _)| *seq).collect();
        assert_eq!(seqs, [2]);
        assert!(
            !page.more,
            "another session's older events are not this one's"
        );
    }

    #[tokio::test]
    async fn appended_events_replay_with_a_stamp_near_now() {
        let store = test_store().await;
        store.create_session(&session("a"), USER).await.unwrap();

        let before = bosun_common::time::unix_ms(SystemTime::now());
        store
            .set_state("a", SessionState::WaitingForInput)
            .await
            .unwrap();
        store
            .append_message(
                "a",
                Role::User,
                &Block::Text {
                    text: "hello".into(),
                },
            )
            .await
            .unwrap();
        store
            .append_model_call(
                "a",
                "claude",
                "model-name",
                "anthropic",
                None,
                "completion",
                Some(100),
                None,
                Some(50),
                None,
            )
            .await
            .unwrap();
        let after = bosun_common::time::unix_ms(SystemTime::now());

        let events = store.events_after("a", 0).await.unwrap();
        assert_eq!(events.len(), 3);
        for (_, event) in &events {
            let at_ms = event
                .at_ms()
                .expect("the store stamps the events it appends");
            assert!(
                (before..=after).contains(&at_ms),
                "{event:?} carries {at_ms}, which is outside the append window {before}..={after}"
            );
        }
    }

    #[tokio::test]
    async fn a_row_stored_without_a_stamp_replays_unstamped() {
        let store = test_store().await;
        store.create_session(&session("a"), USER).await.unwrap();

        // A payload the store wrote before it stamped events: the current
        // build must still replay it, with no time to show.
        store
            .run(
                r#"INSERT INTO events (team_id, session_id, payload)
                   VALUES (current_setting('app.team_id'), 'a', '{"kind":"state","state":"running"}')"#,
            )
            .await;

        let events = store.events_after("a", 0).await.unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].1.at_ms(), None);
    }

    #[tokio::test]
    async fn one_write_stamps_its_events_close_together() {
        let store = test_store().await;
        store.create_session(&session("a"), USER).await.unwrap();

        let before = bosun_common::time::unix_ms(SystemTime::now());
        store
            .switch_persona("a", "reviewer", "cheap", Permission::ReadOnly, "file_read")
            .await
            .unwrap();
        let after = bosun_common::time::unix_ms(SystemTime::now());

        // One write appends the persona event and the permission event in one
        // transaction, stamping each as it is appended, so the two stamps sit
        // in the write's own window, in the order they were appended.
        let events = store.events_after("a", 0).await.unwrap();
        assert_eq!(events.len(), 2);
        let persona = events[0].1.at_ms().unwrap();
        let permission = events[1].1.at_ms().unwrap();
        for stamp in [persona, permission] {
            assert!(
                (before..=after).contains(&stamp),
                "one write stamped an event {stamp}, which is outside {before}..={after}"
            );
        }
        assert!(
            persona <= permission,
            "one write stamped its events {persona} and {permission} out of order"
        );
    }

    #[tokio::test]
    async fn fork_session_copies_the_thread_and_leaves_the_original_alone() {
        let store = test_store().await;
        store
            .create_session(&session("original"), USER)
            .await
            .unwrap();

        // A thread with a tool call and its result, then a fork point, then rows
        // the fork must not carry.
        store
            .append_message(
                "original",
                Role::User,
                &Block::Text {
                    text: "first".into(),
                },
            )
            .await
            .unwrap();
        store
            .append_message(
                "original",
                Role::Assistant,
                &Block::Text {
                    text: "second".into(),
                },
            )
            .await
            .unwrap();
        store
            .append_message(
                "original",
                Role::Assistant,
                &Block::ToolCall {
                    id: "call-1".into(),
                    name: "shell".into(),
                    args: json!({ "command": "make" }),
                    continues_completion: false,
                },
            )
            .await
            .unwrap();
        store
            .append_message(
                "original",
                Role::User,
                &Block::ToolResult {
                    id: "call-1".into(),
                    name: "shell".into(),
                    is_error: false,
                    content: json!("built"),
                },
            )
            .await
            .unwrap();
        store
            .append_tool_call("original", "call-1", "shell", &json!({ "command": "make" }))
            .await
            .unwrap();
        store
            .complete_tool_call("original", "call-1", &json!("built"), false)
            .await
            .unwrap();
        // The source waits for input, which is when a fork is allowed.
        store
            .set_state("original", SessionState::WaitingForInput)
            .await
            .unwrap();
        let source = store.fork_source("original").await.unwrap().unwrap();
        assert_eq!(
            source.window.len(),
            4,
            "the source read carries the window the state check saw"
        );
        // A turn the original takes after the source read is not the fork's: the
        // copy is the rows that read named.
        store
            .append_message(
                "original",
                Role::User,
                &Block::Text {
                    text: "a newer turn".into(),
                },
            )
            .await
            .unwrap();
        let original_events = store.events_after("original", 0).await.unwrap().len();
        let mut fork = session("fork");
        fork.repo_url = Some("https://example.com/repo".into());
        let copied = store
            .fork_session(&fork, "user-2", "original", &source.window)
            .await
            .unwrap();

        assert_eq!(copied, 4, "the fork copies the thread up to the fork point");
        let label = |(_, message): (i64, Message)| serde_json::to_string(&message.block).unwrap();
        let original_thread: Vec<String> = store
            .messages("original", true)
            .await
            .unwrap()
            .into_iter()
            .map(label)
            .collect();
        assert_eq!(
            original_thread.len(),
            5,
            "the original ran on after the read"
        );
        let fork_thread: Vec<String> = store
            .messages("fork", true)
            .await
            .unwrap()
            .into_iter()
            .map(label)
            .collect();
        assert_eq!(
            fork_thread,
            original_thread[..4].to_vec(),
            "the fork's thread is the original's prefix"
        );
        assert_eq!(
            store.tool_calls("fork").await.unwrap().len(),
            1,
            "and the call rows it names came with it"
        );
        let forked = store.get_session("fork").await.unwrap().unwrap();
        assert_eq!(
            forked.repo_url.as_deref(),
            Some("https://example.com/repo"),
            "the fork's own row is written in the same transaction"
        );
        assert_eq!(forked.parent_id, None, "and it is a root of its own");
        assert_eq!(
            creator(&store, "fork").await,
            "user-2",
            "the fork is created by the user who forked it"
        );

        // The original is untouched: its rows, its events, and no note of the
        // fork anywhere in it.
        assert_eq!(store.messages("original", true).await.unwrap().len(), 5);
        assert_eq!(
            store.events_after("original", 0).await.unwrap().len(),
            original_events,
            "the original's stream gains nothing"
        );
        assert_eq!(
            store.events_after("fork", 0).await.unwrap().len(),
            4,
            "and the fork's own stream carries the thread it started from"
        );
    }

    #[tokio::test]
    async fn fork_session_copies_the_active_thread_of_a_compacted_source() {
        let store = test_store().await;
        store
            .create_session(&session("original"), USER)
            .await
            .unwrap();
        let old = store
            .append_message(
                "original",
                Role::User,
                &Block::Text {
                    text: "before the compaction".into(),
                },
            )
            .await
            .unwrap();
        // A compaction retired that row and closed the window with its summary.
        store.mark_archived("original", old).await.unwrap();
        store
            .append_message(
                "original",
                Role::Assistant,
                &Block::Summary {
                    text: "the thread so far".into(),
                },
            )
            .await
            .unwrap();
        store
            .append_message(
                "original",
                Role::User,
                &Block::Text {
                    text: "after the compaction".into(),
                },
            )
            .await
            .unwrap();

        store
            .set_state("original", SessionState::WaitingForInput)
            .await
            .unwrap();
        let source = store.fork_source("original").await.unwrap().unwrap();
        let fork = session("fork");
        let copied = store
            .fork_session(&fork, USER, "original", &source.window)
            .await
            .unwrap();

        assert_eq!(copied, 2, "the retired row is not copied");
        let fork_thread: Vec<String> = store
            .messages("fork", true)
            .await
            .unwrap()
            .into_iter()
            .map(|(_, message)| match &message.block {
                Block::Summary { text } => text.clone(),
                Block::Text { text } => text.clone(),
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(
            fork_thread,
            ["the thread so far", "after the compaction"],
            "the fork's window is the original's: the summary and what followed it"
        );
    }

    #[tokio::test]
    async fn fork_session_refuses_a_source_that_is_no_longer_forkable() {
        let store = test_store().await;
        store
            .create_session(&session("original"), USER)
            .await
            .unwrap();
        store
            .append_message(
                "original",
                Role::User,
                &Block::Text {
                    text: "the task".into(),
                },
            )
            .await
            .unwrap();
        let source = store.fork_source("original").await.unwrap().unwrap();

        // The original took a turn between the read and the copy.
        store
            .set_state("original", SessionState::Running)
            .await
            .unwrap();
        let error = store
            .fork_session(&session("fork"), USER, "original", &source.window)
            .await
            .expect_err("a source that moved on is refused");
        assert!(
            matches!(&error, StoreError::ForkSourceChanged { id, state } if id == "original" && state == "running"),
            "{error:?}"
        );
        assert!(
            store.get_session("fork").await.unwrap().is_none(),
            "and no fork row is written"
        );
    }

    #[tokio::test]
    async fn fork_session_refuses_a_source_that_vanished() {
        let store = test_store().await;
        store
            .create_session(&session("original"), USER)
            .await
            .unwrap();
        store
            .append_message(
                "original",
                Role::User,
                &Block::Text {
                    text: "the task".into(),
                },
            )
            .await
            .unwrap();
        store
            .set_state("original", SessionState::WaitingForInput)
            .await
            .unwrap();
        let source = store.fork_source("original").await.unwrap().unwrap();

        // The session was removed while the fork's clone ran.
        store.remove_session("original").await.unwrap();
        let error = store
            .fork_session(&session("fork"), USER, "original", &source.window)
            .await
            .expect_err("a source that is gone is refused");
        assert!(
            matches!(&error, StoreError::SessionNotFound { id } if id == "original"),
            "a vanished source is missing, not unforkable: {error:?}"
        );
        assert!(
            store.get_session("fork").await.unwrap().is_none(),
            "and no fork row is written"
        );
    }

    #[tokio::test]
    async fn fork_session_copies_a_held_row_that_was_archived_after_the_read() {
        let store = test_store().await;
        store
            .create_session(&session("original"), USER)
            .await
            .unwrap();
        let first = store
            .append_message(
                "original",
                Role::User,
                &Block::Text {
                    text: "first".into(),
                },
            )
            .await
            .unwrap();
        store
            .append_message(
                "original",
                Role::Assistant,
                &Block::Text {
                    text: "second".into(),
                },
            )
            .await
            .unwrap();
        store
            .set_state("original", SessionState::WaitingForInput)
            .await
            .unwrap();
        let source = store.fork_source("original").await.unwrap().unwrap();

        // A compaction retires the first row after the read: the snapshot is
        // still what the fork copies, archived or not.
        store.mark_archived("original", first).await.unwrap();
        let copied = store
            .fork_session(&session("fork"), USER, "original", &source.window)
            .await
            .unwrap();

        assert_eq!(copied, 2, "the held rows are copied");
        let fork_thread: Vec<String> = store
            .messages("fork", true)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|(_, message)| match &message.block {
                Block::Text { text } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            fork_thread,
            ["first", "second"],
            "including the row the original has since retired"
        );
    }

    #[tokio::test]
    async fn fork_session_copies_the_ask_an_answer_rewrote_after_the_read() {
        let store = test_store().await;
        store
            .create_session(&session("original"), USER)
            .await
            .unwrap();
        store
            .create_session(&session("child-1"), USER)
            .await
            .unwrap();
        // A question the session raised, with no answer yet.
        let ask = store
            .append_message(
                "original",
                Role::Assistant,
                &Block::Ask(Ask {
                    child_id: None,
                    answer: None,
                    origin: None,
                    ..Ask::new(vec![Question::plain(
                        "which branch?",
                        vec!["main".into(), "pane".into()],
                    )])
                }),
            )
            .await
            .unwrap();
        store
            .set_pending_ask("original", "child-1", "original", "which branch?", ask)
            .await
            .unwrap();
        store
            .set_state("original", SessionState::WaitingForInput)
            .await
            .unwrap();
        let source = store.fork_source("original").await.unwrap().unwrap();

        // The answer lands while the fork's clone runs, and the store rewrites
        // the block in place: the fork must carry the block the read saw, not
        // the row as it stands at copy time.
        store.route_answer("original", "main", &[]).await.unwrap();

        let copied = store
            .fork_session(&session("fork"), USER, "original", &source.window)
            .await
            .unwrap();
        assert_eq!(copied, 1);
        let answer_in = |session: &str| {
            let store = store.clone();
            let session = session.to_string();
            async move {
                store
                    .messages(&session, true)
                    .await
                    .unwrap()
                    .into_iter()
                    .find_map(|(_, message)| match message.block {
                        Block::Ask(Ask { answer, .. }) => Some(answer),
                        _ => None,
                    })
                    .expect("the session holds the question")
            }
        };
        assert_eq!(
            answer_in("fork").await,
            None,
            "the fork's question carries no answer: its copy is the read's snapshot"
        );
        assert_eq!(
            answer_in("original").await.as_deref(),
            Some("main"),
            "and the original carries the answer that landed after the read"
        );
    }

    #[tokio::test]
    async fn mark_archived_hides_archived_messages() {
        let store = test_store().await;
        store.create_session(&session("a"), USER).await.unwrap();

        let old = store
            .append_message("a", Role::User, &Block::Text { text: "old".into() })
            .await
            .unwrap();
        store
            .append_message("a", Role::Assistant, &Block::Text { text: "new".into() })
            .await
            .unwrap();

        store.mark_archived("a", old).await.unwrap();

        let active = store.messages("a", false).await.unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].0, old + 1);
        assert!(matches!(&active[0].1.block, Block::Text { text } if text == "new"));

        let all = store.messages("a", true).await.unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!((all[0].0, all[1].0), (old, old + 1));
    }

    #[tokio::test]
    async fn clear_context_cuts_the_window_and_keeps_rows_the_turn_never_read() {
        let store = test_store().await;
        store.create_session(&session("a"), USER).await.unwrap();

        let first = store
            .append_message("a", Role::User, &Block::Text { text: "old".into() })
            .await
            .unwrap();
        let second = store
            .append_message(
                "a",
                Role::Assistant,
                &Block::Text {
                    text: "older".into(),
                },
            )
            .await
            .unwrap();
        // A row another writer lands after the turn read its window.
        let unread = store
            .append_message(
                "a",
                Role::User,
                &Block::Text {
                    text: "wait".into(),
                },
            )
            .await
            .unwrap();

        let (marker, instructions) = store
            .clear_context("a", &[first, second], "a fresh start", "carry on")
            .await
            .unwrap();

        let active = store.messages("a", false).await.unwrap();
        assert_eq!(
            active.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            [unread, instructions],
            "the unread row and the fresh prompt are the window: nothing the boundary retired is"
        );
        assert!(
            matches!(&active[0].1.block, Block::Text { text } if text == "wait"),
            "a row the session has not read stays in the window"
        );
        assert!(
            instructions > marker,
            "the fresh prompt comes after the marker"
        );

        let all = store.messages("a", true).await.unwrap();
        assert!(
            all.iter().any(|(id, message)| *id == marker
                && matches!(&message.block, Block::ContextCleared { reason, instructions }
                    if reason == "a fresh start" && instructions == "carry on")),
            "the marker is stored with the reason and the prompt it continued from"
        );
        assert!(
            !active.iter().any(|(id, _)| [first, second].contains(id)),
            "the rows the turn itself wrote are retired with the history, the marker above them"
        );
    }

    #[tokio::test]
    async fn clear_context_never_resurrects_rows_archived_before_it() {
        let store = test_store().await;
        store.create_session(&session("a"), USER).await.unwrap();

        let retired = store
            .append_message("a", Role::User, &Block::Text { text: "old".into() })
            .await
            .unwrap();
        let read = store
            .append_message(
                "a",
                Role::User,
                &Block::Text {
                    text: "read".into(),
                },
            )
            .await
            .unwrap();
        // A compaction retired the first row before the clear ran.
        store.mark_archived("a", retired).await.unwrap();

        let (_, instructions) = store
            .clear_context("a", &[read], "a fresh start", "carry on")
            .await
            .unwrap();

        let active = store.messages("a", false).await.unwrap();
        assert_eq!(
            active.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            [instructions],
            "only the fresh prompt is left: the retired row stays retired"
        );
    }

    #[tokio::test]
    async fn clear_context_by_reader_retires_the_window_and_writes_no_prompt() {
        let store = test_store().await;
        store.create_session(&session("a"), USER).await.unwrap();

        let first = store
            .append_message("a", Role::User, &Block::Text { text: "old".into() })
            .await
            .unwrap();
        let second = store
            .append_message(
                "a",
                Role::Assistant,
                &Block::Text {
                    text: "older".into(),
                },
            )
            .await
            .unwrap();

        let marker = store
            .clear_context_by_reader("a", "the reader started fresh")
            .await
            .unwrap();

        assert!(
            store.messages("a", false).await.unwrap().is_empty(),
            "the reader's clear retires every active row and starts from nothing"
        );
        let all = store.messages("a", true).await.unwrap();
        assert_eq!(
            all.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            [first, second, marker],
            "the marker is the newest row: no instructions row follows it"
        );
        assert!(
            matches!(&all[2].1.block, Block::ContextCleared { reason, instructions }
                if reason == "the reader started fresh" && instructions.is_empty()),
            "the marker carries the reason and no instructions"
        );
    }

    #[tokio::test]
    async fn clear_context_by_reader_appends_the_marker_as_the_newest_event() {
        let store = test_store().await;
        store.create_session(&session("a"), USER).await.unwrap();
        store
            .append_message("a", Role::User, &Block::Text { text: "old".into() })
            .await
            .unwrap();

        store
            .clear_context_by_reader("a", "the reader started fresh")
            .await
            .unwrap();

        let events = store.events_after("a", 0).await.unwrap();
        assert_eq!(events.len(), 2, "the message and the marker's own event");
        assert!(
            matches!(&events[1].1, Event::Message { message, .. }
                if matches!(&message.block, Block::ContextCleared { reason, .. }
                    if reason == "the reader started fresh")),
            "the divider both clients draw arrives as the marker's message event"
        );
    }

    #[tokio::test]
    async fn a_row_appended_after_the_readers_clear_stays_active() {
        let store = test_store().await;
        store.create_session(&session("a"), USER).await.unwrap();
        store
            .append_message("a", Role::User, &Block::Text { text: "old".into() })
            .await
            .unwrap();
        let marker = store
            .clear_context_by_reader("a", "the reader started fresh")
            .await
            .unwrap();

        let next = store
            .append_message(
                "a",
                Role::User,
                &Block::Text {
                    text: "carry on".into(),
                },
            )
            .await
            .unwrap();

        let active = store.messages("a", false).await.unwrap();
        assert_eq!(
            active.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            [next],
            "the row the reader sent after the clear is above the boundary"
        );
        assert!(next > marker, "it was written after the marker");
    }

    #[tokio::test]
    async fn clearing_an_empty_thread_writes_only_the_marker() {
        let store = test_store().await;
        store.create_session(&session("a"), USER).await.unwrap();

        let marker = store
            .clear_context_by_reader("a", "the reader started fresh")
            .await
            .unwrap();

        let all = store.messages("a", true).await.unwrap();
        assert_eq!(
            all.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            [marker],
            "there was nothing to retire, so the marker is the whole thread"
        );
        assert!(
            matches!(&all[0].1.block, Block::ContextCleared { reason, instructions }
                if reason == "the reader started fresh" && instructions.is_empty()),
            "and it records the same reason and no instructions"
        );
    }

    #[tokio::test]
    async fn tool_calls_append_and_complete_round_trip() {
        let store = test_store().await;
        store.create_session(&session("a"), USER).await.unwrap();

        let id = store
            .append_tool_call("a", "call-1", "shell", &json!({"command": "ls"}))
            .await
            .unwrap();
        store
            .complete_tool_call("a", "call-1", &json!({"exit": 0}), false)
            .await
            .unwrap();

        let calls = store.tool_calls("a").await.unwrap();
        assert_eq!(calls.len(), 1);
        let call = &calls[0];
        assert_eq!(call.id, id);
        assert_eq!(call.session_id, "a");
        assert_eq!(call.call_id, "call-1");
        assert_eq!(call.name, "shell");
        assert_eq!(call.args, json!({"command": "ls"}));
        assert_eq!(call.result, Some(json!({"exit": 0})));
        assert!(!call.is_error);

        // Tool calls stay row-only: no transcript events are written.
        assert!(store.events_after("a", 0).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn model_calls_append_and_list_round_trip() {
        let store = test_store().await;
        store.create_session(&session("a"), USER).await.unwrap();

        let before = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let id = store
            .append_model_call(
                "a",
                "claude",
                "model-name",
                "anthropic",
                None,
                "completion",
                Some(100),
                Some(80),
                Some(50),
                Some(0.001),
            )
            .await
            .unwrap();

        let calls = store.model_calls("a").await.unwrap();
        assert_eq!(calls.len(), 1);
        let call = &calls[0];
        assert_eq!(call.id, id);
        assert_eq!(call.session_id, "a");
        assert_eq!(call.model, "claude");
        assert_eq!(call.provider, "anthropic");
        assert_eq!(call.kind, "completion");
        assert_eq!(call.input_tokens, Some(100));
        assert_eq!(call.cached_input_tokens, Some(80));
        assert_eq!(call.output_tokens, Some(50));
        assert_eq!(call.cost, Some(0.001));
        assert!(call.started_at_secs >= before);

        let events = store.events_after("a", 0).await.unwrap();
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0].1,
            Event::ModelCall {
                model,
                provider,
                kind,
                input_tokens,
                cached_input_tokens,
                output_tokens,
                cost,
                ..
            } if model == "claude"
                && provider == "anthropic"
                && kind == "completion"
                && *input_tokens == Some(100)
                && *cached_input_tokens == Some(80)
                && *output_tokens == Some(50)
                && *cost == Some(0.001)
        ));
    }

    #[tokio::test]
    async fn remove_session_deletes_session_and_dependent_rows() {
        let store = test_store().await;
        store.create_session(&session("a"), USER).await.unwrap();
        store.create_session(&session("b"), USER).await.unwrap();

        store
            .append_message(
                "a",
                Role::User,
                &Block::Text {
                    text: "hello".into(),
                },
            )
            .await
            .unwrap();
        store.set_state("a", SessionState::Running).await.unwrap();
        store
            .append_tool_call("a", "call-1", "shell", &json!({"command": "ls"}))
            .await
            .unwrap();
        store
            .append_model_call(
                "a",
                "claude",
                "model-name",
                "anthropic",
                None,
                "completion",
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        store.remove_session("a").await.unwrap();

        assert!(store.get_session("a").await.unwrap().is_none());
        assert!(store.messages("a", true).await.unwrap().is_empty());
        assert!(store.events_after("a", 0).await.unwrap().is_empty());
        assert!(store.model_calls("a").await.unwrap().is_empty());
        assert!(store.get_session("b").await.unwrap().is_some());

        assert_eq!(store.count("tool_calls").await, 0);
    }

    #[tokio::test]
    async fn data_survives_reopen() {
        let database = migrated_database().await;

        {
            let store =
                TeamStore::for_team(database.pool.clone(), &test_master_key(), team(TEAM_A));
            store.create_session(&session("a"), USER).await.unwrap();
            store
                .append_message(
                    "a",
                    Role::User,
                    &Block::Text {
                        text: "hello".into(),
                    },
                )
                .await
                .unwrap();
            store
                .append_model_call(
                    "a",
                    "claude",
                    "model-name",
                    "anthropic",
                    None,
                    "completion",
                    Some(1),
                    None,
                    Some(2),
                    None,
                )
                .await
                .unwrap();
        }

        let store = TeamStore::for_team(new_pool(&database), &test_master_key(), team(TEAM_A));
        assert_session_eq(
            &store.get_session("a").await.unwrap().unwrap(),
            &session("a"),
        );
        assert_eq!(store.messages("a", true).await.unwrap().len(), 1);
        assert_eq!(store.events_after("a", 0).await.unwrap().len(), 2);
        assert_eq!(store.model_calls("a").await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn writes_to_missing_session_return_session_not_found() {
        let store = test_store().await;

        let err = store
            .append_message("missing", Role::User, &Block::Text { text: "hi".into() })
            .await
            .unwrap_err();
        assert!(
            matches!(&err, StoreError::SessionNotFound { id } if id == "missing"),
            "unexpected error: {err}"
        );

        let err = store
            .set_state("missing", SessionState::Running)
            .await
            .unwrap_err();
        assert!(matches!(err, StoreError::SessionNotFound { ref id } if id == "missing"));

        let err = store
            .set_permission("missing", Permission::ReadOnly)
            .await
            .unwrap_err();
        assert!(matches!(err, StoreError::SessionNotFound { ref id } if id == "missing"));

        let err = store
            .append_event(
                "missing",
                &Event::State {
                    at_ms: None,
                    state: SessionState::Running,
                    interrupt_cause: None,
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, StoreError::SessionNotFound { ref id } if id == "missing"));

        let err = store
            .append_tool_call("missing", "call-1", "shell", &json!({"command": "ls"}))
            .await
            .unwrap_err();
        assert!(matches!(err, StoreError::SessionNotFound { ref id } if id == "missing"));

        let err = store
            .complete_tool_call("missing", "call-1", &json!({"exit": 0}), false)
            .await
            .unwrap_err();
        assert!(matches!(err, StoreError::SessionNotFound { ref id } if id == "missing"));

        let err = store
            .append_model_call(
                "missing",
                "claude",
                "model-name",
                "anthropic",
                None,
                "completion",
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, StoreError::SessionNotFound { ref id } if id == "missing"));

        let err = store.mark_archived("missing", 1).await.unwrap_err();
        assert!(matches!(err, StoreError::SessionNotFound { ref id } if id == "missing"));

        // A failed write must not leave any rows behind.
        assert!(store.messages("missing", true).await.unwrap().is_empty());
        assert!(store.events_after("missing", 0).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_child_session_round_trips_with_its_tree_fields() {
        let store = test_store().await;

        store
            .create_session(&session("root-1"), USER)
            .await
            .unwrap();
        store
            .create_session(&child_session("child-1", "root-1"), USER)
            .await
            .unwrap();

        let root = store.get_session("root-1").await.unwrap().unwrap();
        assert_eq!(root.parent_id, None);
        assert_eq!(root.owner_id, "root-1", "a root session owns itself");

        let child = store.get_session("child-1").await.unwrap().unwrap();
        assert_eq!(child.parent_id.as_deref(), Some("root-1"));
        assert_eq!(child.owner_id, "root-1");
        assert_eq!(
            child.node, root.node,
            "a child is born on its parent's node"
        );
        assert_eq!(
            child.dir, root.dir,
            "a child is born on its parent's directory"
        );
        assert_eq!(child.state, SessionState::Creating);

        let listed = store.list_sessions().await.unwrap();
        let fields: Vec<(&str, Option<&str>, &str)> = listed
            .iter()
            .map(|s| (s.id.as_str(), s.parent_id.as_deref(), s.owner_id.as_str()))
            .collect();
        assert_eq!(
            fields,
            [
                ("child-1", Some("root-1"), "root-1"),
                ("root-1", None, "root-1")
            ]
        );
    }

    #[tokio::test]
    async fn mark_interrupted_records_the_cause_and_emits_one_state_event() {
        let store = test_store().await;
        store.create_session(&session("a"), USER).await.unwrap();

        store
            .mark_interrupted("a", InterruptCause::User)
            .await
            .unwrap();

        let stored = store.get_session("a").await.unwrap().unwrap();
        assert_eq!(stored.state, SessionState::Interrupted);
        assert_eq!(stored.interrupt_cause, Some(InterruptCause::User));

        let events = store.events_after("a", 0).await.unwrap();
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0].1,
            Event::State {
                state: SessionState::Interrupted,
                interrupt_cause: Some(InterruptCause::User),
                ..
            }
        ));
        assert!(
            events[0].1.at_ms().is_some(),
            "the interrupt's state event is unstamped"
        );

        // A later interruption replaces the cause; leaving the state keeps it.
        store
            .mark_interrupted("a", InterruptCause::Crash)
            .await
            .unwrap();
        let stored = store.get_session("a").await.unwrap().unwrap();
        assert_eq!(stored.interrupt_cause, Some(InterruptCause::Crash));

        store
            .set_state("a", SessionState::WaitingForInput)
            .await
            .unwrap();
        let stored = store.get_session("a").await.unwrap().unwrap();
        assert_eq!(stored.state, SessionState::WaitingForInput);
        assert_eq!(
            stored.interrupt_cause,
            Some(InterruptCause::Crash),
            "the recorded cause survives until the next interruption"
        );
    }

    #[tokio::test]
    async fn mark_interrupted_on_a_missing_session_is_session_not_found() {
        let store = test_store().await;

        let error = store
            .mark_interrupted("ghost", InterruptCause::User)
            .await
            .unwrap_err();
        assert!(matches!(error, StoreError::SessionNotFound { id } if id == "ghost"));
    }

    #[tokio::test]
    async fn events_after_returns_only_the_sessions_own_events() {
        let store = test_store().await;
        store.create_session(&session("a"), USER).await.unwrap();
        store.create_session(&session("b"), USER).await.unwrap();

        store
            .append_message("a", Role::User, &Block::Text { text: "a1".into() })
            .await
            .unwrap();
        store
            .append_message("b", Role::User, &Block::Text { text: "b1".into() })
            .await
            .unwrap();
        store
            .append_message("a", Role::User, &Block::Text { text: "a2".into() })
            .await
            .unwrap();
        store
            .append_message("b", Role::User, &Block::Text { text: "b2".into() })
            .await
            .unwrap();

        // Global seq values are interleaved, but each session sees only its
        // own events, in seq order.
        let events = store.events_after("a", 0).await.unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!((events[0].0, events[1].0), (1, 3));
        assert!(
            matches!(&events[0].1, Event::Message { message, .. } if matches!(&message.block, Block::Text { text } if text == "a1"))
        );
        assert!(
            matches!(&events[1].1, Event::Message { message, .. } if matches!(&message.block, Block::Text { text } if text == "a2"))
        );

        let events = store.events_after("b", 0).await.unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!((events[0].0, events[1].0), (2, 4));

        // A session's cursor never sees another session's events, even at the
        // boundary between them.
        assert!(store.events_after("a", 3).await.unwrap().is_empty());
    }

    /// The surfaced Ask block a root records when it passes a child's
    /// question to the user.
    fn surfaced_ask(child_id: &str, question: &str) -> Block {
        Block::Ask(Ask {
            child_id: Some(child_id.into()),
            answer: None,
            origin: None,
            ..Ask::new(vec![Question::plain(
                question,
                vec!["yes".into(), "no".into()],
            )])
        })
    }

    #[tokio::test]
    async fn pending_ask_round_trips_and_setting_replaces() {
        let store = test_store().await;
        store
            .create_session(&session("root-1"), USER)
            .await
            .unwrap();
        store
            .create_session(&child_session("mid-1", "root-1"), USER)
            .await
            .unwrap();
        let mut leaf = child_session("leaf-1", "mid-1");
        leaf.owner_id = "root-1".into();
        store.create_session(&leaf, USER).await.unwrap();
        let first = store
            .append_message(
                "root-1",
                Role::Assistant,
                &surfaced_ask("mid-1", "may I push?"),
            )
            .await
            .unwrap();
        let second = store
            .append_message(
                "root-1",
                Role::Assistant,
                &surfaced_ask("mid-1", "may I merge?"),
            )
            .await
            .unwrap();

        assert!(store.get_pending_ask("root-1").await.unwrap().is_none());

        store
            .set_pending_ask("root-1", "mid-1", "leaf-1", "may I push?", first)
            .await
            .unwrap();
        let pending = store.get_pending_ask("root-1").await.unwrap().unwrap();
        assert_eq!(pending.session_id, "root-1");
        assert_eq!(
            pending.child_id, "mid-1",
            "the row names the direct child the raiser can message"
        );
        assert_eq!(
            pending.origin_leaf, "leaf-1",
            "the row names the origin leaf the answer routes to"
        );
        assert_eq!(pending.question, "may I push?");
        assert_eq!(pending.ask_message_id, first);

        // A root surfaces one question at a time: a second surface replaces
        // the first binding.
        store
            .set_pending_ask("root-1", "mid-1", "leaf-1", "may I merge?", second)
            .await
            .unwrap();
        let pending = store.get_pending_ask("root-1").await.unwrap().unwrap();
        assert_eq!(pending.question, "may I merge?");
        assert_eq!(pending.ask_message_id, second);

        store.clear_pending_ask("root-1").await.unwrap();
        assert!(store.get_pending_ask("root-1").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn route_answer_appends_the_answer_to_the_origin_leaf_records_it_on_the_ask_and_clears_the_binding()
     {
        let store = test_store().await;
        store
            .create_session(&session("root-1"), USER)
            .await
            .unwrap();
        store
            .create_session(&child_session("mid-1", "root-1"), USER)
            .await
            .unwrap();
        let mut leaf = child_session("leaf-1", "mid-1");
        leaf.owner_id = "root-1".into();
        store.create_session(&leaf, USER).await.unwrap();
        store
            .append_message(
                "leaf-1",
                Role::User,
                &Block::Text {
                    text: "implement the change".into(),
                },
            )
            .await
            .unwrap();
        // The root surfaced the question of its direct child mid-1, which had
        // re-raised the leaf's own question, so the row names mid-1 as the
        // child the root can message and leaf-1 as the origin the answer
        // routes to.
        let ask_id = store
            .append_message(
                "root-1",
                Role::Assistant,
                &Block::Ask(Ask {
                    child_id: Some("mid-1".into()),
                    answer: None,
                    origin: Some("leaf-1".into()),
                    ..Ask::new(vec![Question::plain(
                        "may I push?",
                        vec!["yes".into(), "no".into()],
                    )])
                }),
            )
            .await
            .unwrap();
        store
            .set_pending_ask("root-1", "mid-1", "leaf-1", "may I push?", ask_id)
            .await
            .unwrap();

        let routed = store
            .route_answer("root-1", "yes, push to main", &[])
            .await
            .unwrap();
        assert_eq!(
            routed,
            RouteAnswer::Routed {
                leaf_id: "leaf-1".into()
            }
        );

        // The answer lands verbatim in the origin leaf's thread as its next
        // user message, exactly as a `message_child` message would; the
        // mid-level session's thread is untouched.
        let leaf_messages = store.messages("leaf-1", false).await.unwrap();
        let (_, last) = leaf_messages.last().unwrap();
        assert_eq!(last.role, Role::User);
        assert!(
            matches!(&last.block, Block::Text { text } if text == "yes, push to main"),
            "the answer is the leaf's next message: {leaf_messages:?}"
        );
        assert!(
            !store
                .messages("mid-1", false)
                .await
                .unwrap()
                .iter()
                .any(|(_, message)| matches!(&message.block, Block::Text { text } if text == "yes, push to main")),
            "the answer bypasses the mid-level session that re-raised it"
        );

        // The answer is recorded on the surfaced Ask block and the binding is
        // gone, so a retry cannot route the answer twice.
        let root_messages = store.messages("root-1", false).await.unwrap();
        let ask = root_messages
            .iter()
            .find_map(|(_, message)| match &message.block {
                Block::Ask(Ask {
                    child_id: Some(child_id),
                    answer,
                    origin,
                    ..
                }) if child_id == "mid-1" => Some((answer, origin)),
                _ => None,
            })
            .expect("the surfaced ask block exists");
        assert_eq!(
            (ask.0.as_deref(), ask.1.as_deref()),
            (Some("yes, push to main"), Some("leaf-1")),
            "the answered ask keeps its origin"
        );
        assert!(store.get_pending_ask("root-1").await.unwrap().is_none());
        assert_eq!(
            store.route_answer("root-1", "again", &[]).await.unwrap(),
            RouteAnswer::NoBinding,
            "a second answer routes nowhere"
        );

        // The resolution reaches the raising session's stream durably: a
        // client that replays from the start sees the surfaced ask followed by
        // its answered form, so it never re-offers the resolved question.
        let events = store.events_after("root-1", 0).await.unwrap();
        let ask_events: Vec<&Block> = events
            .iter()
            .filter_map(|(_, event)| match event {
                Event::Message { message, .. } => match &message.block {
                    block @ Block::Ask { .. } => Some(block),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        assert_eq!(
            ask_events.len(),
            2,
            "the raised ask replays as its surface and its answered form"
        );
        let Block::Ask(Ask {
            answer: second,
            origin,
            ..
        }) = ask_events[1]
        else {
            unreachable!("a filtered ask block");
        };
        assert_eq!(second.as_deref(), Some("yes, push to main"));
        assert_eq!(origin.as_deref(), Some("leaf-1"));
        let answered = events
            .iter()
            .filter(|(_, event)| matches!(event, Event::Message { .. }))
            .map(|(_, event)| event.at_ms())
            .collect::<Vec<_>>();
        assert!(
            answered.iter().all(Option::is_some),
            "the routed answer's message events replay unstamped: {answered:?}"
        );
    }

    #[tokio::test]
    async fn route_answer_without_a_binding_appends_nothing() {
        let store = test_store().await;
        store
            .create_session(&session("root-1"), USER)
            .await
            .unwrap();

        assert_eq!(
            store.route_answer("root-1", "hello", &[]).await.unwrap(),
            RouteAnswer::NoBinding
        );
        assert!(store.messages("root-1", false).await.unwrap().is_empty());
    }

    fn two_questions() -> Vec<Question> {
        vec![
            Question::plain("Which database?", vec!["Postgres".into(), "SQLite".into()]),
            Question::plain("Ship today?", vec!["Yes".into(), "No".into()]),
        ]
    }

    #[tokio::test]
    async fn answering_an_open_ask_appends_its_text_and_records_each_answer() {
        let store = test_store().await;
        store
            .create_session(&session("root-1"), USER)
            .await
            .unwrap();
        assert!(
            !store.answer_open_ask("root-1", "x", &[]).await.unwrap(),
            "a thread with no ask has nothing to answer"
        );
        store
            .append_message(
                "root-1",
                Role::Assistant,
                &Block::Ask(Ask::new(two_questions())),
            )
            .await
            .unwrap();
        let open = store
            .open_ask("root-1")
            .await
            .unwrap()
            .expect("an open ask");
        assert_eq!(open.questions, two_questions());

        let answers = vec!["Postgres".to_string(), "No".to_string()];
        assert!(
            store
                .answer_open_ask("root-1", "both answers", &answers)
                .await
                .unwrap()
        );

        assert!(store.open_ask("root-1").await.unwrap().is_none());
        let messages = store.messages("root-1", false).await.unwrap();
        let Block::Ask(ask) = &messages[0].1.block else {
            panic!("the ask stays first");
        };
        assert_eq!(ask.answer.as_deref(), Some("both answers"));
        assert_eq!(ask.answers, answers);
        assert!(
            matches!(&messages[1].1.block, Block::Text { text } if text == "both answers"),
            "the session's model reads the answer as its next message"
        );
        let events = store.events_after("root-1", 0).await.unwrap();
        let answered = events.iter().rev().find_map(|(_, event)| match event {
            Event::Message { message, .. } => Some(&message.block),
            _ => None,
        });
        assert!(
            matches!(answered, Some(Block::Ask(ask)) if ask.answers == answers),
            "the answered ask replays after the answer's text: {events:?}"
        );
    }

    #[tokio::test]
    async fn a_routed_answer_records_each_answer_on_the_surfaced_ask() {
        let store = test_store().await;
        store
            .create_session(&session("root-1"), USER)
            .await
            .unwrap();
        store
            .create_session(&child_session("leaf-1", "root-1"), USER)
            .await
            .unwrap();
        let ask_id = store
            .append_message(
                "root-1",
                Role::Assistant,
                &Block::Ask(Ask {
                    child_id: Some("leaf-1".into()),
                    ..Ask::new(two_questions())
                }),
            )
            .await
            .unwrap();
        store
            .set_pending_ask("root-1", "leaf-1", "leaf-1", "Which database?", ask_id)
            .await
            .unwrap();
        let answers = vec!["SQLite".to_string(), "Yes".to_string()];
        store
            .route_answer("root-1", "both answers", &answers)
            .await
            .unwrap();
        let messages = store.messages("root-1", false).await.unwrap();
        assert!(
            matches!(&messages[0].1.block, Block::Ask(ask) if ask.answers == answers),
            "{messages:?}"
        );
    }

    #[tokio::test]
    async fn route_answer_to_a_gone_origin_leaf_clears_the_stale_binding() {
        let store = test_store().await;
        store
            .create_session(&session("root-1"), USER)
            .await
            .unwrap();
        store
            .create_session(&child_session("mid-1", "root-1"), USER)
            .await
            .unwrap();
        let ask_id = store
            .append_message(
                "root-1",
                Role::Assistant,
                &surfaced_ask("mid-1", "may I push?"),
            )
            .await
            .unwrap();
        // The origin leaf was stopped between the surface and the answer, so
        // the binding routes to a session that no longer exists while the
        // direct child it names is still there.
        store
            .set_pending_ask("root-1", "mid-1", "gone-leaf", "may I push?", ask_id)
            .await
            .unwrap();

        assert_eq!(
            store.route_answer("root-1", "yes", &[]).await.unwrap(),
            RouteAnswer::LeafGone {
                leaf_id: "gone-leaf".into()
            }
        );
        assert!(
            store.get_pending_ask("root-1").await.unwrap().is_none(),
            "a stale binding is cleared"
        );
        let root_messages = store.messages("root-1", false).await.unwrap();
        assert_eq!(
            root_messages.len(),
            1,
            "the answer is not appended to the root: {root_messages:?}"
        );
        assert!(
            matches!(
                &root_messages[0].1.block,
                Block::Ask(Ask { answer: None, .. })
            ),
            "the surfaced ask of a gone leaf keeps no answer"
        );
        assert!(
            !store.messages("mid-1", false).await.unwrap().iter().any(
                |(_, message)| matches!(&message.block, Block::Text { text } if text == "yes")
            ),
            "the answer is not routed to the direct child as a substitute"
        );
    }

    #[tokio::test]
    async fn rejecting_a_raised_ask_appends_the_marker_and_clears_the_binding() {
        let store = test_store().await;
        store
            .create_session(&session("root-1"), USER)
            .await
            .unwrap();
        store
            .create_session(&child_session("mid-1", "root-1"), USER)
            .await
            .unwrap();
        let ask_id = store
            .append_message(
                "root-1",
                Role::Assistant,
                &surfaced_ask("mid-1", "may I push?"),
            )
            .await
            .unwrap();
        store
            .set_pending_ask("root-1", "mid-1", "leaf-1", "may I push?", ask_id)
            .await
            .unwrap();

        assert!(
            store
                .reject_ask("root-1", "user rejected the question")
                .await
                .unwrap(),
            "a question on screen is rejected"
        );

        // The marker is the thread's last message, so a client replay never
        // re-offers the ask, and no later user message routes to the leaf as
        // an answer to it.
        let messages = store.messages("root-1", false).await.unwrap();
        assert_eq!(messages.len(), 2, "the ask plus the rejection marker");
        let (_, last) = messages.last().unwrap();
        assert_eq!(last.role, Role::User);
        assert!(
            matches!(&last.block, Block::Text { text } if text == "user rejected the question"),
            "the marker reads as a rejection: {messages:?}"
        );
        assert!(
            store.get_pending_ask("root-1").await.unwrap().is_none(),
            "the rejection clears the raise so the next message is not routed"
        );
        assert_eq!(
            store.route_answer("root-1", "yes", &[]).await.unwrap(),
            RouteAnswer::NoBinding,
            "after a rejection the next message is a new instruction, not an answer"
        );
    }

    #[tokio::test]
    async fn rejecting_an_own_ask_appends_the_marker_without_a_binding() {
        let store = test_store().await;
        store
            .create_session(&session("root-1"), USER)
            .await
            .unwrap();
        store
            .append_message(
                "root-1",
                Role::Assistant,
                &Block::Ask(Ask {
                    child_id: None,
                    answer: None,
                    origin: None,
                    ..Ask::new(vec![Question::plain(
                        "which approach?",
                        vec!["a".into(), "b".into()],
                    )])
                }),
            )
            .await
            .unwrap();

        assert!(
            store
                .reject_ask("root-1", "user rejected the question")
                .await
                .unwrap()
        );
        let messages = store.messages("root-1", false).await.unwrap();
        let (_, last) = messages.last().unwrap();
        assert_eq!(last.role, Role::User);
        assert!(
            matches!(&last.block, Block::Text { text } if text == "user rejected the question")
        );
    }

    #[tokio::test]
    async fn rejecting_with_no_question_on_screen_appends_nothing() {
        let store = test_store().await;
        store
            .create_session(&session("root-1"), USER)
            .await
            .unwrap();
        store
            .append_message(
                "root-1",
                Role::User,
                &Block::Text {
                    text: "hello".into(),
                },
            )
            .await
            .unwrap();

        assert!(
            !store
                .reject_ask("root-1", "user rejected the question")
                .await
                .unwrap(),
            "a session with no live question has nothing to reject"
        );
        assert_eq!(
            store.messages("root-1", false).await.unwrap().len(),
            1,
            "the rejection marker is not appended"
        );
        // A resolved (answered) ask is history, not a live question.
        store
            .append_message(
                "root-1",
                Role::Assistant,
                &Block::Ask(Ask {
                    child_id: None,
                    answer: Some("yes".into()),
                    origin: None,
                    ..Ask::new(vec![Question::plain("done?", vec![])])
                }),
            )
            .await
            .unwrap();
        assert!(
            !store
                .reject_ask("root-1", "user rejected the question")
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn last_activity_secs_reports_the_newest_stamped_event_or_none() {
        let store = test_store().await;
        store.create_session(&session("a"), USER).await.unwrap();

        // A session that has recorded nothing has nothing to report.
        assert!(store.last_activity_secs("a").await.unwrap().is_none());

        let before = (bosun_common::time::unix_ms(SystemTime::now()) / 1000) as i64;
        store
            .append_message("a", Role::User, &Block::Text { text: "go".into() })
            .await
            .unwrap();
        let after = (bosun_common::time::unix_ms(SystemTime::now()) / 1000) as i64;
        let stamped = store.last_activity_secs("a").await.unwrap().unwrap();
        assert!(
            (before..=after).contains(&stamped),
            "the appended event's stamp {stamped} is outside {before}..={after}"
        );

        // The newest stamped event decides, and its milliseconds are dropped:
        // a raw row with a known stamp is read back as whole unix seconds.
        store
            .run(
                r#"INSERT INTO events (team_id, session_id, payload)
                   VALUES (current_setting('app.team_id'), 'a',
                     '{"kind":"state","state":"waiting_for_input","at_ms":1700000000123}')"#,
            )
            .await;
        assert_eq!(
            store.last_activity_secs("a").await.unwrap(),
            Some(1_700_000_000)
        );

        // A newer row carrying no stamp — an MCP warning, the one event the
        // store writes without one — does not hide the stamped row below it.
        store
            .append_event(
                "a",
                &Event::Warning {
                    text: "MCP server srv-a is unavailable".into(),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            store.last_activity_secs("a").await.unwrap(),
            Some(1_700_000_000)
        );

        let error = store.last_activity_secs("ghost").await.unwrap_err();
        assert!(matches!(error, StoreError::SessionNotFound { id } if id == "ghost"));
    }

    fn tool_result(name: &str) -> Message {
        Message {
            role: Role::User,
            block: Block::ToolResult {
                id: "call-1".into(),
                name: name.into(),
                is_error: false,
                content: json!({}),
            },
        }
    }

    fn file(path: &str, op: FileOp, lines: Option<(u64, u64)>, by: &str) -> FileChange {
        FileChange {
            path: path.into(),
            op,
            lines,
            by: by.into(),
            at_ms: Some(1),
            diff: Default::default(),
        }
    }

    #[tokio::test]
    async fn append_tool_result_merges_a_paths_changes_into_its_tree_row() {
        let store = test_store().await;
        store
            .create_session(&session("root-1"), USER)
            .await
            .unwrap();
        store
            .create_session(&child_session("child-1", "root-1"), USER)
            .await
            .unwrap();

        store
            .append_tool_result(
                "child-1",
                &tool_result("file_write"),
                vec![file("new.md", FileOp::Created, Some((2, 0)), "child-1")],
            )
            .await
            .unwrap();
        let mut edit = file("new.md", FileOp::Edited, Some((1, 1)), "child-1");
        edit.diff = bosun_common::crew::edit_diff("a", "c", bosun_common::crew::MAX_DIFF_LINES);
        store
            .append_tool_result("child-1", &tool_result("edit"), vec![edit.clone()])
            .await
            .unwrap();
        store
            .append_tool_result(
                "root-1",
                &tool_result("shell"),
                vec![
                    file("gone.rs", FileOp::Deleted, None, "root-1"),
                    file("made.rs", FileOp::Created, None, "root-1"),
                ],
            )
            .await
            .unwrap();

        let files = store.tree_files("root-1").await.unwrap();
        assert_eq!(
            files,
            vec![
                file("made.rs", FileOp::Created, None, "root-1"),
                file("gone.rs", FileOp::Deleted, None, "root-1"),
                FileChange {
                    op: FileOp::Created,
                    lines: Some((3, 1)),
                    ..edit
                },
            ],
            "newest first, the write and the edit summed"
        );
        assert!(store.tree_files("child-1").await.unwrap().is_empty());
        let messages = store.messages("child-1", false).await.unwrap();
        assert_eq!(messages.len(), 2, "each result is appended");
        let events = store.events_after("child-1", 0).await.unwrap();
        assert_eq!(events.len(), 2, "each result has its message event");
    }

    #[tokio::test]
    async fn append_tool_result_keeps_the_newest_paths_of_a_tree() {
        let store = test_store().await;
        store
            .create_session(&session("root-1"), USER)
            .await
            .unwrap();
        let files: Vec<FileChange> = (0..MAX_FILES + 3)
            .map(|index| file(&format!("f{index}"), FileOp::Edited, None, "root-1"))
            .collect();
        store
            .append_tool_result("root-1", &tool_result("shell"), files[..3].to_vec())
            .await
            .unwrap();
        store
            .append_tool_result("root-1", &tool_result("shell"), files[3..].to_vec())
            .await
            .unwrap();

        let kept = store.tree_files("root-1").await.unwrap();
        assert_eq!(kept.len(), MAX_FILES);
        assert_eq!(kept[0].path, format!("f{}", MAX_FILES + 2));
        assert_eq!(kept[MAX_FILES - 1].path, "f3", "the oldest paths drop");
    }

    #[tokio::test]
    async fn append_tool_result_writes_no_row_when_the_message_fails() {
        let store = test_store().await;
        store
            .create_session(&session("root-1"), USER)
            .await
            .unwrap();
        connect_as_server(&store.database.database)
            .await
            .batch_execute(
                "CREATE FUNCTION no_messages() RETURNS trigger LANGUAGE plpgsql AS
                   $$ BEGIN RAISE EXCEPTION 'no messages'; END $$;
                 CREATE TRIGGER no_messages BEFORE INSERT ON messages
                   FOR EACH ROW EXECUTE FUNCTION no_messages();",
            )
            .await
            .unwrap();

        let result = store
            .append_tool_result(
                "root-1",
                &tool_result("shell"),
                vec![file("a.rs", FileOp::Edited, None, "root-1")],
            )
            .await;
        assert!(matches!(result, Err(StoreError::Internal(_))), "{result:?}");
        assert!(store.tree_files("root-1").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn append_tool_result_on_a_missing_session_is_session_not_found() {
        let store = test_store().await;
        let result = store
            .append_tool_result(
                "ghost",
                &tool_result("shell"),
                vec![file("a.rs", FileOp::Edited, None, "ghost")],
            )
            .await;
        assert!(
            matches!(result, Err(StoreError::SessionNotFound { .. })),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn a_fork_starts_with_no_tree_files() {
        let store = test_store().await;
        store
            .create_session(&session("original"), USER)
            .await
            .unwrap();
        store
            .append_tool_result(
                "original",
                &tool_result("shell"),
                vec![file("a.rs", FileOp::Edited, None, "original")],
            )
            .await
            .unwrap();
        store
            .set_state("original", SessionState::WaitingForInput)
            .await
            .unwrap();
        let source = store.fork_source("original").await.unwrap().unwrap();
        store
            .fork_session(&session("fork"), USER, "original", &source.window)
            .await
            .unwrap();

        assert!(store.tree_files("fork").await.unwrap().is_empty());
        assert_eq!(store.tree_files("original").await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn remove_session_deletes_a_roots_tree_files() {
        let store = test_store().await;
        store
            .create_session(&session("root-1"), USER)
            .await
            .unwrap();
        store
            .create_session(&child_session("child-1", "root-1"), USER)
            .await
            .unwrap();
        store
            .append_tool_result(
                "child-1",
                &tool_result("shell"),
                vec![file("a.rs", FileOp::Edited, None, "child-1")],
            )
            .await
            .unwrap();

        store.remove_session("child-1").await.unwrap();
        assert_eq!(
            store.tree_files("root-1").await.unwrap().len(),
            1,
            "a child's removal keeps the tree's files"
        );
        store.remove_session("root-1").await.unwrap();
        assert!(store.tree_files("root-1").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn remove_session_clears_pending_asks_bound_to_it() {
        let store = test_store().await;
        store
            .create_session(&session("root-1"), USER)
            .await
            .unwrap();
        store
            .create_session(&child_session("mid-1", "root-1"), USER)
            .await
            .unwrap();
        let mut leaf = child_session("leaf-1", "mid-1");
        leaf.owner_id = "root-1".into();
        store.create_session(&leaf, USER).await.unwrap();
        let ask_id = store
            .append_message(
                "root-1",
                Role::Assistant,
                &surfaced_ask("mid-1", "may I push?"),
            )
            .await
            .unwrap();
        store
            .set_pending_ask("root-1", "mid-1", "leaf-1", "may I push?", ask_id)
            .await
            .unwrap();
        let mid_ask_id = store
            .append_message(
                "mid-1",
                Role::Assistant,
                &surfaced_ask("leaf-1", "may I push?"),
            )
            .await
            .unwrap();
        store
            .set_pending_ask("mid-1", "leaf-1", "leaf-1", "may I push?", mid_ask_id)
            .await
            .unwrap();

        // Stopping the origin leaf clears every binding that routes to it:
        // the root's row that names it as the origin, and the mid-level row
        // that raised it directly. An answer to a stopped leaf must not route
        // into the void.
        store.remove_session("leaf-1").await.unwrap();
        assert!(store.get_pending_ask("root-1").await.unwrap().is_none());
        assert!(store.get_pending_ask("mid-1").await.unwrap().is_none());

        // Stopping the root clears its own binding too.
        store
            .set_pending_ask("root-1", "mid-1", "leaf-1", "may I push?", ask_id)
            .await
            .unwrap();
        store.remove_session("root-1").await.unwrap();
        assert_eq!(store.count("pending_asks").await, 0);
    }

    fn shell_result(id: &str, content: Value) -> Message {
        Message {
            role: Role::User,
            block: Block::ToolResult {
                id: id.to_string(),
                name: "shell".to_string(),
                is_error: false,
                content,
            },
        }
    }

    #[tokio::test]
    async fn a_tool_result_is_stored_with_each_secret_value_replaced() {
        let store = test_store().await;
        store.create_session(&session("a"), USER).await.unwrap();
        store
            .set_secret("GITHUB_TOKEN", "ghp_value123", 100)
            .await
            .unwrap();
        let output = json!({ "output": "token=ghp_value123\n", "exit_code": 0 });
        let redacted = json!({ "output": "token=[secret GITHUB_TOKEN]\n", "exit_code": 0 });

        store
            .append_tool_call(
                "a",
                "c1",
                "shell",
                &json!({ "command": "echo $GITHUB_TOKEN" }),
            )
            .await
            .unwrap();
        store
            .complete_tool_call("a", "c1", &output, false)
            .await
            .unwrap();
        let (_, stored) = store
            .append_tool_result("a", &shell_result("c1", output.clone()), Vec::new())
            .await
            .unwrap();
        assert!(
            matches!(&stored.block, Block::ToolResult { content, .. } if content == &redacted),
            "{stored:?}"
        );
        let (_, stored) = store
            .append_message_as_stored("a", Role::User, &shell_result("c2", output.clone()).block)
            .await
            .unwrap();
        assert!(
            matches!(&stored.block, Block::ToolResult { content, .. } if content == &redacted),
            "{stored:?}"
        );

        assert_eq!(
            store.tool_calls("a").await.unwrap()[0].result,
            Some(redacted.clone())
        );
        let messages = store.messages("a", false).await.unwrap();
        for (_, message) in &messages {
            let Block::ToolResult { content, .. } = &message.block else {
                panic!("only tool results were stored");
            };
            assert_eq!(content, &redacted);
        }
        let events = store.events_after("a", 0).await.unwrap();
        let text = serde_json::to_string(&events).unwrap();
        assert!(text.contains("[secret GITHUB_TOKEN]"));
        assert!(
            !text.contains("ghp_value123"),
            "an event carries the value: {text}"
        );
    }

    #[tokio::test]
    async fn the_first_push_key_stored_is_the_one_kept() {
        let database = migrated_database().await;
        let directory = Directory::new(database.pool.clone());
        assert_eq!(
            directory.keep_push_key(vec![1, 2]).await.unwrap(),
            vec![1, 2]
        );
        assert_eq!(
            directory.keep_push_key(vec![3, 4]).await.unwrap(),
            vec![1, 2],
            "a second candidate must not replace the key browsers subscribed with"
        );
    }

    fn identity(subject: &str) -> ProviderIdentity {
        ProviderIdentity {
            provider: "corp".into(),
            subject: subject.into(),
            email: Some("ada@example.com".into()),
        }
    }

    /// A user `user-1` with the identity `corp`/`sub-1`.
    async fn known_user(database: &MigratedDatabase) {
        database
            .app
            .batch_execute(
                "INSERT INTO users (id, email, created_at_secs) VALUES ('user-1', NULL, 0);
                 INSERT INTO identities (user_id, provider, subject) VALUES ('user-1', 'corp', 'sub-1');",
            )
            .await
            .unwrap();
    }

    async fn row_count(database: &MigratedDatabase, table: &str) -> i64 {
        database
            .app
            .query_one(&format!("SELECT COUNT(*) FROM {table}"), &[])
            .await
            .unwrap()
            .get(0)
    }

    #[tokio::test]
    async fn an_identity_finds_its_user_and_only_its_user() {
        let database = migrated_database().await;
        known_user(&database).await;
        let directory = Directory::new(database.pool.clone());
        assert_eq!(
            directory.user_by_identity("corp", "sub-1").await.unwrap(),
            Some("user-1".to_string())
        );
        assert_eq!(
            directory.user_by_identity("corp", "sub-2").await.unwrap(),
            None
        );
        assert_eq!(
            directory.user_by_identity("other", "sub-1").await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn a_known_identity_signs_in_and_its_token_is_kept_until_deleted() {
        let database = migrated_database().await;
        known_user(&database).await;
        let directory = Directory::new(database.pool.clone());

        let outcome = directory
            .sign_in(&identity("sub-1"), None, b"hash-1")
            .await
            .unwrap();

        assert_eq!(
            outcome,
            SignInOutcome::SignedIn {
                user_id: "user-1".into()
            }
        );
        let token = directory.auth_token(b"hash-1").await.unwrap().unwrap();
        assert_eq!(token.user_id, "user-1");
        assert_eq!(token.created_at_secs, token.last_used_at_secs);
        assert!(directory.delete_auth_token(b"hash-1").await.unwrap());
        assert_eq!(directory.auth_token(b"hash-1").await.unwrap(), None);
        assert!(!directory.delete_auth_token(b"hash-1").await.unwrap());
    }

    const FIRST_SIGN_IN_TABLES: [&str; 5] =
        ["users", "identities", "teams", "members", "auth_tokens"];

    async fn assert_nothing_created(database: &MigratedDatabase) {
        for table in FIRST_SIGN_IN_TABLES {
            assert_eq!(row_count(database, table).await, 0, "{table}");
        }
    }

    /// The `used_by` of the invitation with `code`, if it is used.
    async fn invitation_used_by(database: &MigratedDatabase, code: &str) -> Option<String> {
        database
            .app
            .query_one(
                "SELECT used_by FROM invitations WHERE code_hash = $1",
                &[&invitation_hash(code)],
            )
            .await
            .unwrap()
            .get(0)
    }

    /// An invitation with `code` that expired a second ago.
    async fn expired_invitation(database: &MigratedDatabase, code: &str) {
        let now = bosun_common::time::unix_secs(SystemTime::now());
        database
            .app
            .execute(
                "INSERT INTO invitations (code_hash, kind, team_id, created_at_secs, expires_at_secs)
                 VALUES ($1, 'service', NULL, $2, $3)",
                &[&invitation_hash(code), &(now - 100), &(now - 1)],
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn an_unknown_identity_without_an_invitation_creates_nothing() {
        let database = migrated_database().await;
        let directory = Directory::new(database.pool.clone());
        let outcome = directory
            .sign_in(&identity("sub-9"), None, b"hash-9")
            .await
            .unwrap();
        assert_eq!(outcome, SignInOutcome::InvitationRequired);
        assert_nothing_created(&database).await;
    }

    #[tokio::test]
    async fn a_first_sign_in_creates_the_user_their_personal_team_and_uses_the_code() {
        let database = migrated_database().await;
        let directory = Directory::new(database.pool.clone());
        let code = directory.create_service_invitation(7).await.unwrap();

        let outcome = directory
            .sign_in(&identity("sub-9"), Some(code.as_str()), b"hash-9")
            .await
            .unwrap();

        let SignInOutcome::SignedIn { user_id } = outcome else {
            panic!("the first sign-in must succeed: {outcome:?}");
        };
        for table in FIRST_SIGN_IN_TABLES {
            assert_eq!(row_count(&database, table).await, 1, "{table}");
        }
        let user = database
            .app
            .query_one("SELECT id, email FROM users", &[])
            .await
            .unwrap();
        assert_eq!(user.get::<_, String>(0), user_id);
        assert_eq!(
            user.get::<_, Option<String>>(1).as_deref(),
            Some("ada@example.com")
        );
        assert_eq!(
            directory.user_by_identity("corp", "sub-9").await.unwrap(),
            Some(user_id.clone())
        );
        let team = database
            .app
            .query_one("SELECT id, name, personal_of FROM teams", &[])
            .await
            .unwrap();
        assert_eq!(team.get::<_, String>(1), PERSONAL_TEAM_NAME);
        assert_eq!(team.get::<_, Option<String>>(2), Some(user_id.clone()));
        let member = database
            .app
            .query_one("SELECT team_id, user_id, role FROM members", &[])
            .await
            .unwrap();
        assert_eq!(member.get::<_, String>(0), team.get::<_, String>(0));
        assert_eq!(member.get::<_, String>(1), user_id);
        assert_eq!(member.get::<_, String>(2), "admin");
        assert_eq!(
            invitation_used_by(&database, code.as_str()).await,
            Some(user_id.clone())
        );
        assert!(!directory.invitation_valid(code.as_str()).await.unwrap());
        assert_eq!(
            directory
                .auth_token(b"hash-9")
                .await
                .unwrap()
                .unwrap()
                .user_id,
            user_id
        );
    }

    #[tokio::test]
    async fn a_known_identity_with_a_used_code_signs_in_and_creates_nothing() {
        let database = migrated_database().await;
        let directory = Directory::new(database.pool.clone());
        let code = directory.create_service_invitation(7).await.unwrap();
        let first = directory
            .sign_in(&identity("sub-9"), Some(code.as_str()), b"hash-1")
            .await
            .unwrap();

        let again = directory
            .sign_in(&identity("sub-9"), Some(code.as_str()), b"hash-2")
            .await
            .unwrap();

        assert_eq!(again, first);
        assert_eq!(row_count(&database, "users").await, 1);
        assert_eq!(row_count(&database, "teams").await, 1);
        assert_eq!(row_count(&database, "auth_tokens").await, 2);
    }

    #[tokio::test]
    async fn a_used_an_expired_or_an_unknown_code_is_refused_and_creates_nothing() {
        let database = migrated_database().await;
        let directory = Directory::new(database.pool.clone());
        let used = directory.create_service_invitation(7).await.unwrap();
        directory
            .sign_in(&identity("sub-1"), Some(used.as_str()), b"hash-1")
            .await
            .unwrap();
        expired_invitation(&database, "expired-code").await;
        let counts = async || {
            let mut counts = Vec::new();
            for table in FIRST_SIGN_IN_TABLES {
                counts.push(row_count(&database, table).await);
            }
            counts
        };
        let before = counts().await;

        for code in [used.as_str(), "expired-code", "unknown-code"] {
            let outcome = directory
                .sign_in(&identity("sub-2"), Some(code), b"hash-2")
                .await
                .unwrap();
            assert_eq!(outcome, SignInOutcome::InvitationInvalid, "{code}");
        }

        assert_eq!(counts().await, before);
        assert_eq!(invitation_used_by(&database, "expired-code").await, None);
    }

    #[tokio::test]
    async fn two_sign_ins_racing_with_one_code_create_one_user() {
        let database = migrated_database().await;
        let directory = Directory::new(database.pool.clone());
        let code = directory.create_service_invitation(7).await.unwrap();

        let (one, two) = (identity("sub-1"), identity("sub-2"));
        let (first, second) = tokio::join!(
            directory.sign_in(&one, Some(code.as_str()), b"hash-1"),
            directory.sign_in(&two, Some(code.as_str()), b"hash-2"),
        );

        let mut outcomes = [first.unwrap(), second.unwrap()];
        outcomes.sort_by_key(|outcome| matches!(outcome, SignInOutcome::SignedIn { .. }));
        assert_eq!(outcomes[0], SignInOutcome::InvitationInvalid);
        assert!(matches!(outcomes[1], SignInOutcome::SignedIn { .. }));
        for table in FIRST_SIGN_IN_TABLES {
            assert_eq!(row_count(&database, table).await, 1, "{table}");
        }
    }

    #[tokio::test]
    async fn only_an_unused_unexpired_code_is_valid() {
        let database = migrated_database().await;
        let directory = Directory::new(database.pool.clone());
        let valid = directory.create_service_invitation(7).await.unwrap();
        let used = directory.create_service_invitation(7).await.unwrap();
        directory
            .sign_in(&identity("sub-1"), Some(used.as_str()), b"hash-1")
            .await
            .unwrap();
        expired_invitation(&database, "expired-code").await;

        assert!(directory.invitation_valid(valid.as_str()).await.unwrap());
        for code in [used.as_str(), "expired-code", "unknown-code"] {
            assert!(!directory.invitation_valid(code).await.unwrap(), "{code}");
        }
    }

    #[tokio::test]
    async fn a_new_invitation_keeps_only_the_hash_of_its_code_and_expires_after_its_days() {
        let database = migrated_database().await;
        let directory = Directory::new(database.pool.clone());
        let code = directory.create_service_invitation(3).await.unwrap();

        let row = database
            .app
            .query_one(
                "SELECT code_hash, kind, team_id, expires_at_secs - created_at_secs, used_at_secs
                 FROM invitations",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(row.get::<_, Vec<u8>>(0), invitation_hash(code.as_str()));
        assert_eq!(row.get::<_, String>(1), "service");
        assert_eq!(row.get::<_, Option<String>>(2), None);
        assert_eq!(row.get::<_, i64>(3), 3 * 24 * 60 * 60);
        assert_eq!(row.get::<_, Option<i64>>(4), None);
    }

    #[tokio::test]
    async fn a_created_token_names_its_user() {
        let database = migrated_database().await;
        known_user(&database).await;
        let directory = Directory::new(database.pool.clone());
        directory
            .create_auth_token(b"hash-2", "user-1")
            .await
            .unwrap();
        assert_eq!(
            directory
                .auth_token(b"hash-2")
                .await
                .unwrap()
                .unwrap()
                .user_id,
            "user-1"
        );
    }

    /// A token `hash-1` for `user-1`, last used at `last_used_at_secs`.
    async fn token_used_at(database: &MigratedDatabase, last_used_at_secs: i64) {
        database
            .app
            .execute(
                "INSERT INTO auth_tokens (token_hash, user_id, created_at_secs, last_used_at_secs)
                 VALUES ('hash-1', 'user-1', 0, $1)",
                &[&last_used_at_secs],
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_token_unused_for_thirty_days_is_refused_and_deleted() {
        let database = migrated_database().await;
        known_user(&database).await;
        let directory = Directory::new(database.pool.clone());
        token_used_at(&database, 1000).await;

        assert_eq!(
            directory
                .use_auth_token(b"hash-1", 1000 + UNUSED_TOKEN_LIMIT_SECS)
                .await
                .unwrap(),
            None
        );
        assert_eq!(directory.auth_token(b"hash-1").await.unwrap(), None);
        assert_eq!(
            directory.use_auth_token(b"unknown", 1000).await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn a_used_token_records_its_use_at_most_once_a_minute() {
        let database = migrated_database().await;
        known_user(&database).await;
        let directory = Directory::new(database.pool.clone());
        token_used_at(&database, 1000).await;
        let last_used = async || {
            directory
                .auth_token(b"hash-1")
                .await
                .unwrap()
                .unwrap()
                .last_used_at_secs
        };

        for (now, recorded, last) in [
            (1059, false, 1000),
            (1060, true, 1060),
            (1100, false, 1060),
            (1000, false, 1060),
        ] {
            assert_eq!(
                directory.use_auth_token(b"hash-1", now).await.unwrap(),
                Some(TokenUse {
                    user_id: "user-1".to_string(),
                    recorded,
                }),
                "at {now}"
            );
            assert_eq!(last_used().await, last, "at {now}");
        }
        let near_the_limit = 1060 + UNUSED_TOKEN_LIMIT_SECS - 1;
        assert!(
            directory
                .use_auth_token(b"hash-1", near_the_limit)
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(last_used().await, near_the_limit);
    }

    #[tokio::test]
    async fn a_user_reads_their_identities_and_teams_and_no_one_elses() {
        let database = migrated_database().await;
        known_user(&database).await;
        database
            .app
            .batch_execute(
                "INSERT INTO users (id, email, created_at_secs) VALUES ('user-2', 'bo@example.com', 0);
                 UPDATE users SET email = 'ada@example.com' WHERE id = 'user-1';
                 INSERT INTO identities (user_id, provider, subject, email)
                   VALUES ('user-1', 'gh', '42', 'ada@github.example'),
                          ('user-2', 'corp', 'sub-2', 'bo@example.com');
                 INSERT INTO teams (id, name, personal_of)
                   VALUES ('t-shared', 'Alpha', NULL), ('t-ada', 'Personal', 'user-1'),
                          ('t-bo', 'Personal', 'user-2');
                 INSERT INTO members (team_id, user_id, role)
                   VALUES ('t-shared', 'user-1', 'member'), ('t-ada', 'user-1', 'admin'),
                          ('t-bo', 'user-2', 'admin'), ('t-shared', 'user-2', 'admin');",
            )
            .await
            .unwrap();
        let directory = Directory::new(database.pool.clone());

        assert_eq!(
            directory.user("user-1").await.unwrap(),
            Some(User {
                id: "user-1".into(),
                email: Some("ada@example.com".into()),
            })
        );
        assert_eq!(directory.user("user-9").await.unwrap(), None);
        assert_eq!(
            directory.identities("user-1").await.unwrap(),
            [
                UserIdentity {
                    provider: "corp".into(),
                    email: None,
                },
                UserIdentity {
                    provider: "gh".into(),
                    email: Some("ada@github.example".into()),
                },
            ]
        );
        assert_eq!(
            directory.user_teams("user-1").await.unwrap(),
            [
                UserTeam {
                    id: "t-ada".into(),
                    name: "Personal".into(),
                    personal: true,
                    role: MemberRole::Admin,
                },
                UserTeam {
                    id: "t-shared".into(),
                    name: "Alpha".into(),
                    personal: false,
                    role: MemberRole::Member,
                },
            ]
        );
        assert!(directory.identities("user-9").await.unwrap().is_empty());
        assert!(directory.user_teams("user-9").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn teams_with_one_kind_sort_by_name_in_byte_order() {
        let database = migrated_database().await;
        known_user(&database).await;
        database
            .app
            .batch_execute(
                "INSERT INTO teams (id, name) VALUES ('t-1', 'beta'), ('t-2', 'Zulu'), ('t-3', 'alpha');
                 INSERT INTO members (team_id, user_id, role)
                   VALUES ('t-1', 'user-1', 'member'), ('t-2', 'user-1', 'member'),
                          ('t-3', 'user-1', 'member');",
            )
            .await
            .unwrap();
        let directory = Directory::new(database.pool.clone());

        let names: Vec<String> = directory
            .user_teams("user-1")
            .await
            .unwrap()
            .into_iter()
            .map(|team| team.name)
            .collect();
        assert_eq!(names, ["Zulu", "alpha", "beta"]);
    }

    #[tokio::test]
    async fn a_member_role_is_read_for_one_team_and_one_user() {
        let database = migrated_database().await;
        known_user(&database).await;
        database
            .app
            .batch_execute(
                "INSERT INTO users (id, email, created_at_secs) VALUES ('user-2', NULL, 0);
                 INSERT INTO teams (id, name) VALUES ('t-1', 'One'), ('t-2', 'Two');
                 INSERT INTO members (team_id, user_id, role)
                   VALUES ('t-1', 'user-1', 'admin'), ('t-2', 'user-1', 'member'),
                          ('t-2', 'user-2', 'admin');",
            )
            .await
            .unwrap();
        let directory = Directory::new(database.pool.clone());

        for (team, user, role) in [
            ("t-1", "user-1", Some(MemberRole::Admin)),
            ("t-2", "user-1", Some(MemberRole::Member)),
            ("t-2", "user-2", Some(MemberRole::Admin)),
            ("t-1", "user-2", None),
            ("t-9", "user-1", None),
        ] {
            assert_eq!(
                directory.member_role(team, user).await.unwrap(),
                role,
                "{user} in {team}"
            );
        }
    }

    #[tokio::test]
    async fn a_push_subscription_is_kept_once_per_endpoint_until_removed() {
        let store = test_store().await;
        let subscription = |endpoint: &str, auth: &str| PushSubscription {
            endpoint: endpoint.into(),
            p256dh: "key".into(),
            auth: auth.into(),
            origin: "https://pane.example".into(),
        };
        store
            .add_push_subscription(USER, &subscription("https://push.example/a", "old"))
            .await
            .unwrap();
        store
            .add_push_subscription("user-2", &subscription("https://push.example/a", "new"))
            .await
            .unwrap();
        store
            .add_push_subscription(USER, &subscription("https://push.example/b", "b"))
            .await
            .unwrap();
        let mut stored = store.push_subscriptions().await.unwrap();
        stored.sort_by(|a, b| a.subscription.endpoint.cmp(&b.subscription.endpoint));
        assert_eq!(
            stored,
            vec![
                UserPushSubscription {
                    user_id: "user-2".into(),
                    subscription: subscription("https://push.example/a", "new"),
                },
                UserPushSubscription {
                    user_id: USER.into(),
                    subscription: subscription("https://push.example/b", "b"),
                },
            ]
        );

        assert!(
            !store
                .remove_push_subscription(USER, "https://push.example/a")
                .await
                .unwrap(),
            "one member cannot remove another member's subscription"
        );
        assert_eq!(store.push_subscriptions().await.unwrap().len(), 2);
        assert!(
            store
                .remove_push_subscription("user-2", "https://push.example/a")
                .await
                .unwrap()
        );
        assert!(
            !store
                .remove_push_subscription("user-2", "https://push.example/a")
                .await
                .unwrap()
        );
        assert_eq!(store.push_subscriptions().await.unwrap().len(), 1);
    }

    fn alone(title: &str) -> NewDecision {
        NewDecision {
            title: title.into(),
            why: "because".into(),
            options_considered: vec!["the other way".into()],
            files: vec!["src/lib.rs".into()],
            made: DecisionMade::Alone,
        }
    }

    #[tokio::test]
    async fn a_decision_is_stored_in_its_tree_with_an_event_and_listed_newest_first() {
        let store = test_store().await;
        store
            .create_session(&session("root-1"), USER)
            .await
            .unwrap();
        store
            .create_session(&child_session("leaf-1", "root-1"), USER)
            .await
            .unwrap();
        let first = store
            .record_decision("leaf-1", &alone("first"), "call-decide")
            .await
            .unwrap();
        assert_eq!(first.root_id, "root-1");
        assert_eq!(first.session_id, "leaf-1");
        assert_eq!(first.state, DecisionState::Open);
        assert_eq!(first.files, ["src/lib.rs"]);
        store
            .record_decision("root-1", &alone("second"), "call-decide")
            .await
            .unwrap();

        let titles: Vec<String> = store
            .tree_decisions("root-1")
            .await
            .unwrap()
            .into_iter()
            .map(|decision| decision.title)
            .collect();
        assert_eq!(titles, ["second", "first"]);
        assert_eq!(
            store.get_decision(first.id).await.unwrap(),
            Some(first.clone())
        );
        let events = store.events_after("leaf-1", 0).await.unwrap();
        assert!(
            matches!(events.last(), Some((_, Event::Decision { decision, at_ms: Some(_) })) if *decision == first),
            "{events:?}"
        );
        assert!(store.tree_decisions("leaf-1").await.unwrap().is_empty());
        assert!(matches!(
            store
                .record_decision("gone", &alone("x"), "call-decide")
                .await,
            Err(StoreError::SessionNotFound { .. })
        ));
    }

    #[tokio::test]
    async fn a_decisions_state_moves_only_where_its_state_allows() {
        let store = test_store().await;
        store
            .create_session(&session("root-1"), USER)
            .await
            .unwrap();
        let decision = store
            .record_decision("root-1", &alone("first"), "call-decide")
            .await
            .unwrap();
        let kept = store
            .set_decision_state(decision.id, DecisionState::Kept)
            .await
            .unwrap();
        assert!(
            matches!(&kept, DecisionStateChange::Changed(d) if d.state == DecisionState::Kept),
            "{kept:?}"
        );
        assert_eq!(
            store
                .set_decision_state(decision.id, DecisionState::Kept)
                .await
                .unwrap(),
            DecisionStateChange::Refused {
                from: DecisionState::Kept
            }
        );
        assert!(matches!(
            store
                .set_decision_state(decision.id, DecisionState::Changed)
                .await
                .unwrap(),
            DecisionStateChange::Changed(_)
        ));
        assert_eq!(
            store
                .get_decision(decision.id)
                .await
                .unwrap()
                .unwrap()
                .state,
            DecisionState::Changed
        );
        let events = store.events_after("root-1", 0).await.unwrap();
        assert!(
            matches!(events.last(), Some((_, Event::Decision { decision, .. })) if decision.state == DecisionState::Changed),
            "the change replays as an event: {events:?}"
        );
        assert_eq!(
            store
                .set_decision_state(9_999, DecisionState::Kept)
                .await
                .unwrap(),
            DecisionStateChange::NotFound
        );
    }

    #[tokio::test]
    async fn changing_a_decision_writes_its_state_and_the_roots_message_together() {
        let store = test_store().await;
        store
            .create_session(&session("root-1"), USER)
            .await
            .unwrap();
        store
            .create_session(&child_session("leaf-1", "root-1"), USER)
            .await
            .unwrap();
        let decision = store
            .record_decision("leaf-1", &alone("first"), "call-decide")
            .await
            .unwrap();

        let change = store
            .change_decision(decision.id, "do the other way")
            .await
            .unwrap();
        let DecisionStateChange::Changed(changed) = change else {
            panic!("{change:?}");
        };
        assert_eq!(changed.state, DecisionState::Changed);
        assert!(!changed.moves.can_change);
        let messages = store.messages("root-1", true).await.unwrap();
        assert!(
            matches!(&messages.last().unwrap().1.block, Block::Text { text } if *text == change_message(&changed, "do the other way", &[])),
            "{messages:?}"
        );
        assert!(store.messages("leaf-1", true).await.unwrap().is_empty());

        assert_eq!(
            store.change_decision(decision.id, "again").await.unwrap(),
            DecisionStateChange::Refused {
                from: DecisionState::Changed
            }
        );
        assert_eq!(
            store.messages("root-1", true).await.unwrap().len(),
            messages.len(),
            "a refused change sends nothing"
        );
        assert_eq!(
            store.change_decision(9_999, "x").await.unwrap(),
            DecisionStateChange::NotFound
        );
    }

    /// A store whose root `root-1` recorded a decision alone between `the
    /// task` and `after the decision`, as the loop writes a `decide` call.
    async fn store_with_a_decision() -> (TestStore, Decision) {
        let store = test_store().await;
        store
            .create_session(&session("root-1"), USER)
            .await
            .unwrap();
        let text = |text: &str| Block::Text { text: text.into() };
        store
            .append_message("root-1", Role::User, &text("the task"))
            .await
            .unwrap();
        store
            .append_message(
                "root-1",
                Role::Assistant,
                &Block::ToolCall {
                    id: "c1".into(),
                    name: "decide".into(),
                    args: serde_json::json!({"title": "first", "why": "because"}),
                    continues_completion: false,
                },
            )
            .await
            .unwrap();
        // A message from elsewhere can land while the call runs; it came
        // after the decision.
        store
            .append_message("root-1", Role::User, &text("a message mid-call"))
            .await
            .unwrap();
        let decision = store
            .record_decision("root-1", &alone("first"), "c1")
            .await
            .unwrap();
        store
            .append_message(
                "root-1",
                Role::User,
                &Block::ToolResult {
                    id: "c1".into(),
                    name: "decide".into(),
                    is_error: false,
                    content: serde_json::json!({"decision_id": decision.id}),
                },
            )
            .await
            .unwrap();
        store
            .append_message("root-1", Role::Assistant, &text("after the decision"))
            .await
            .unwrap();
        (store, decision)
    }

    fn chat_session(id: &str) -> Session {
        Session {
            permission: Permission::ReadOnly,
            ..session(id)
        }
    }

    fn kinds(messages: &[(i64, Message)]) -> Vec<String> {
        messages
            .iter()
            .map(|(_, message)| match &message.block {
                Block::Text { text } => text.chars().take(24).collect(),
                Block::ToolCall { name, .. } => format!("call {name}"),
                Block::ToolResult { name, .. } => format!("result {name}"),
                other => format!("{other:?}"),
            })
            .collect()
    }

    #[tokio::test]
    async fn a_decision_chat_opens_once_with_the_makers_thread_cut_at_the_decision() {
        let (store, decision) = store_with_a_decision().await;

        let source = store
            .decision_chat_source(decision.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(source.maker.id, "root-1");
        assert_eq!(
            kinds(&source.window),
            ["the task", "call decide", "result decide"],
            "the chat knows the thread up to the decision and nothing after"
        );

        let opened = store
            .open_decision_chat(
                decision.id,
                &chat_session("chat-1"),
                "user-2",
                &source.window,
                "why?",
            )
            .await
            .unwrap();
        let DecisionChatOpen::Opened(opened) = opened else {
            panic!("{opened:?}");
        };
        assert_eq!(opened.chat_session_id.as_deref(), Some("chat-1"));
        assert_eq!(
            creator(&store, "chat-1").await,
            "user-2",
            "the chat is created by the user who opened it"
        );
        assert_eq!(
            store.get_decision(decision.id).await.unwrap(),
            Some(opened.clone())
        );
        let root_events = store.events_after("root-1", 0).await.unwrap();
        assert!(
            matches!(root_events.last(), Some((_, Event::Decision { decision, .. })) if decision.chat_session_id.as_deref() == Some("chat-1")),
            "the decision's event names its chat: {root_events:?}"
        );

        let chat_thread = store.messages("chat-1", true).await.unwrap();
        let chat_kinds = kinds(&chat_thread);
        assert_eq!(
            chat_kinds[..3],
            ["the task", "call decide", "result decide"]
        );
        assert!(chat_kinds[3].starts_with("The reader opened a cha"));
        assert_eq!(chat_kinds[4], "why?");
        let chat_events = store.events_after("chat-1", 0).await.unwrap();
        let shown: Vec<&Message> = chat_events
            .iter()
            .filter_map(|(_, event)| match event {
                Event::Message { message, .. } => Some(message),
                _ => None,
            })
            .collect();
        assert_eq!(
            shown.len(),
            1,
            "the reader's view of the chat starts with the chat: {chat_events:?}"
        );
        assert_eq!(
            store.messages("root-1", true).await.unwrap().len(),
            5,
            "the maker is not written to"
        );

        assert_eq!(
            store
                .open_decision_chat(decision.id, &chat_session("chat-2"), USER, &[], "again")
                .await
                .unwrap(),
            DecisionChatOpen::Exists {
                chat_id: "chat-1".into()
            }
        );
        assert!(store.get_session("chat-2").await.unwrap().is_none());

        let ids = |sessions: Vec<Session>| sessions.into_iter().map(|s| s.id).collect::<Vec<_>>();
        assert_eq!(ids(store.list_work_sessions().await.unwrap()), ["root-1"]);
        assert_eq!(
            ids(store.list_sessions().await.unwrap()),
            ["chat-1", "root-1"]
        );
        store.remove_session("chat-1").await.unwrap();
        assert_eq!(
            store
                .get_decision(decision.id)
                .await
                .unwrap()
                .unwrap()
                .chat_session_id,
            None,
            "a removed chat is forgotten"
        );
        assert_eq!(
            store
                .open_decision_chat(9_999, &chat_session("chat-3"), USER, &[], "x")
                .await
                .unwrap(),
            DecisionChatOpen::NotFound
        );
    }

    #[tokio::test]
    async fn changing_a_decision_with_a_chat_sends_the_chat_and_stops_it() {
        let (store, decision) = store_with_a_decision().await;
        store
            .open_decision_chat(decision.id, &chat_session("chat-1"), USER, &[], "why?")
            .await
            .unwrap();
        store
            .append_message(
                "chat-1",
                Role::Assistant,
                &Block::Text {
                    text: "because".into(),
                },
            )
            .await
            .unwrap();

        let change = store
            .change_decision(decision.id, "do the other way")
            .await
            .unwrap();
        let DecisionStateChange::Changed(changed) = change else {
            panic!("{change:?}");
        };
        let sent = store.messages("root-1", true).await.unwrap();
        let Block::Text { text } = &sent.last().unwrap().1.block else {
            panic!("{sent:?}");
        };
        assert!(text.contains("do the other way"));
        assert!(text.contains("Reader: why?") && text.contains("Agent: because"));
        assert!(
            !text.contains("The reader opened a chat"),
            "the chat's instructions are the chat model's, not the root's"
        );
        assert_eq!(changed.chat_session_id.as_deref(), Some("chat-1"));
        assert_eq!(
            store.get_session("chat-1").await.unwrap().unwrap().state,
            SessionState::Stopped,
            "the chat ends and stays readable"
        );
        assert_eq!(
            store
                .open_decision_chat(decision.id, &chat_session("chat-2"), USER, &[], "more")
                .await
                .unwrap(),
            DecisionChatOpen::Changed
        );
        assert_eq!(
            store.remove_session("root-1").await.unwrap(),
            ["chat-1"],
            "removing the maker names the chat its decision held"
        );
    }

    #[tokio::test]
    async fn a_chat_about_an_answered_question_starts_at_the_question() {
        let store = test_store().await;
        store
            .create_session(&session("root-1"), USER)
            .await
            .unwrap();
        store
            .append_message(
                "root-1",
                Role::Assistant,
                &Block::Ask(Ask::new(vec![Question::plain("Which store?", vec![])])),
            )
            .await
            .unwrap();
        store
            .answer_open_ask("root-1", "SQLite", &[])
            .await
            .unwrap();
        store
            .append_message(
                "root-1",
                Role::Assistant,
                &Block::Text {
                    text: "after the answer".into(),
                },
            )
            .await
            .unwrap();
        let decision = store.tree_decisions("root-1").await.unwrap().remove(0);
        let source = store
            .decision_chat_source(decision.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(source.window.len(), 1);
        assert!(
            matches!(&source.window[0].1.block, Block::Ask(ask) if ask.answer.as_deref() == Some("SQLite"))
        );
    }

    #[tokio::test]
    async fn a_long_question_is_cut_to_a_decisions_title() {
        let store = test_store().await;
        store
            .create_session(&session("root-1"), USER)
            .await
            .unwrap();
        store
            .append_message(
                "root-1",
                Role::Assistant,
                &Block::Ask(Ask::new(vec![Question::plain(
                    "q".repeat(MAX_TITLE_CHARS + 50),
                    vec![],
                )])),
            )
            .await
            .unwrap();
        store.answer_open_ask("root-1", "yes", &[]).await.unwrap();
        let decisions = store.tree_decisions("root-1").await.unwrap();
        assert_eq!(decisions[0].title.chars().count(), MAX_TITLE_CHARS);
    }

    #[tokio::test]
    async fn every_decision_is_listed_and_those_made_alone_are_counted_since_a_time() {
        let store = test_store().await;
        store
            .create_session(&session("root-1"), USER)
            .await
            .unwrap();
        store
            .create_session(&session("root-2"), USER)
            .await
            .unwrap();
        let before = bosun_common::time::unix_ms(SystemTime::now()) - 1;
        let kept = store
            .record_decision("root-1", &alone("a"), "call-decide")
            .await
            .unwrap();
        store
            .record_decision("root-1", &alone("b"), "call-decide")
            .await
            .unwrap();
        store
            .record_decision("root-2", &alone("c"), "call-decide")
            .await
            .unwrap();
        store
            .record_decision(
                "root-2",
                &NewDecision {
                    made: DecisionMade::WithReader,
                    ..alone("d")
                },
                "call-decide",
            )
            .await
            .unwrap();
        store
            .set_decision_state(kept.id, DecisionState::Kept)
            .await
            .unwrap();
        let all = store.all_decisions().await.unwrap();
        let titles: Vec<&str> = all.iter().map(|d| d.title.as_str()).collect();
        assert_eq!(titles, ["d", "c", "b", "a"]);
        assert!(
            !all[3].moves.needs_reader,
            "the kept decision reads back kept"
        );
        assert_eq!(store.decisions_alone_since_ms(before).await.unwrap(), 3);
        assert_eq!(
            store
                .decisions_alone_since_ms(kept.created_at_ms + 60_000)
                .await
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn an_answered_question_is_a_decision_made_with_the_reader() {
        let store = test_store().await;
        store
            .create_session(&session("root-1"), USER)
            .await
            .unwrap();
        store
            .append_message(
                "root-1",
                Role::Assistant,
                &Block::Ask(Ask::new(two_questions())),
            )
            .await
            .unwrap();
        let answers = vec!["Postgres".to_string(), "No".to_string()];
        store
            .answer_open_ask("root-1", "both answers", &answers)
            .await
            .unwrap();
        let decisions = store.tree_decisions("root-1").await.unwrap();
        let made: Vec<(&str, &str, DecisionMade, DecisionState)> = decisions
            .iter()
            .map(|d| (d.title.as_str(), d.why.as_str(), d.made, d.state))
            .collect();
        assert_eq!(
            made,
            [
                (
                    "Ship today?",
                    "No",
                    DecisionMade::WithReader,
                    DecisionState::Kept
                ),
                (
                    "Which database?",
                    "Postgres",
                    DecisionMade::WithReader,
                    DecisionState::Kept
                ),
            ]
        );
        assert_eq!(decisions[1].options_considered, ["Postgres", "SQLite"]);
    }

    #[tokio::test]
    async fn a_routed_answer_in_words_is_one_decision_made_with_the_reader() {
        let store = test_store().await;
        store
            .create_session(&session("root-1"), USER)
            .await
            .unwrap();
        store
            .create_session(&child_session("leaf-1", "root-1"), USER)
            .await
            .unwrap();
        let ask_id = store
            .append_message(
                "root-1",
                Role::Assistant,
                &Block::Ask(Ask {
                    child_id: Some("leaf-1".into()),
                    ..Ask::new(two_questions())
                }),
            )
            .await
            .unwrap();
        store
            .set_pending_ask("root-1", "leaf-1", "leaf-1", "Which database?", ask_id)
            .await
            .unwrap();
        store
            .route_answer("root-1", "SQLite, and not today", &[])
            .await
            .unwrap();
        let decisions = store.tree_decisions("root-1").await.unwrap();
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].title, "Which database?\nShip today?");
        assert_eq!(decisions[0].why, "SQLite, and not today");
        assert_eq!(decisions[0].made, DecisionMade::WithReader);
    }

    /// A skill package with the given references; fields the tests do not
    /// assert on carry fixed values.
    fn package(address: &str, repo: &str, name: &str, references: &[(&str, &str)]) -> SkillPackage {
        SkillPackage {
            address: address.to_string(),
            repo: repo.to_string(),
            name: name.to_string(),
            description: format!("does {name}"),
            when_to_use: Some("use when needed".to_string()),
            license: Some("MIT".to_string()),
            author: Some("the author".to_string()),
            instructions: format!("how to {name}"),
            references: references
                .iter()
                .map(|(path, content)| bosun_common::skills::SkillReference {
                    path: path.to_string(),
                    content: content.to_string(),
                })
                .collect(),
            sha: format!("sha-of-{name}"),
        }
    }

    #[tokio::test]
    async fn skill_packages_round_trip() {
        let store = test_store().await;

        store
            .insert_skill_repo("owner/acme", "github.com", Some("main"))
            .await
            .unwrap();
        let error = store
            .insert_skill_repo("owner/acme", "github.com", None)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, StoreError::RepoAlreadyExists { repo } if repo == "owner/acme"),
            "unexpected error: {error}"
        );

        store
            .replace_skill_repo(
                "owner/acme",
                "sha-1",
                &[
                    package(
                        "github.com/owner/acme/tools/skills/checkout",
                        "owner/acme",
                        "checkout",
                        &[
                            ("REFERENCE.md", "reference text"),
                            ("FORMS.md", "form text"),
                        ],
                    ),
                    package(
                        "github.com/owner/acme/tools/skills/review",
                        "owner/acme",
                        "review",
                        &[],
                    ),
                ],
            )
            .await
            .unwrap();

        // The advertisement lists the enabled repo's packages, sorted by
        // address.
        assert_eq!(
            store.advertised_skill_packages().await.unwrap(),
            [
                SkillAd {
                    address: "github.com/owner/acme/tools/skills/checkout".into(),
                    name: "checkout".into(),
                    description: "does checkout".into(),
                },
                SkillAd {
                    address: "github.com/owner/acme/tools/skills/review".into(),
                    name: "review".into(),
                    description: "does review".into(),
                },
            ]
        );

        // Short-name lookup returns every package with that name, sorted by
        // address.
        let by_name = store.skill_packages_by_name("checkout").await.unwrap();
        assert_eq!(by_name.len(), 1);
        assert_eq!(
            by_name[0].address,
            "github.com/owner/acme/tools/skills/checkout"
        );
        assert!(
            store
                .skill_packages_by_name("missing")
                .await
                .unwrap()
                .is_empty()
        );

        // Loading returns the instructions and the sorted reference paths.
        let (instructions, paths) = store
            .load_skill_package("github.com/owner/acme/tools/skills/checkout")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(instructions, "how to checkout");
        assert_eq!(paths, ["FORMS.md", "REFERENCE.md"]);

        // A reference chunk is one row, read by package and path.
        assert_eq!(
            store
                .read_skill_reference(
                    "github.com/owner/acme/tools/skills/checkout",
                    "REFERENCE.md"
                )
                .await
                .unwrap()
                .as_deref(),
            Some("reference text")
        );
        assert!(
            store
                .load_skill_package("github.com/owner/acme/skills/ghost")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .read_skill_reference("github.com/owner/acme/tools/skills/checkout", "ghost.md")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn disabling_a_skill_repo_hides_its_advertisements_but_keeps_rows() {
        let store = test_store().await;

        store
            .insert_skill_repo("owner/acme", "github.com", None)
            .await
            .unwrap();
        store
            .replace_skill_repo(
                "owner/acme",
                "sha-1",
                &[package(
                    "github.com/owner/acme/skills/a",
                    "owner/acme",
                    "a",
                    &[],
                )],
            )
            .await
            .unwrap();

        store
            .set_skill_repo_enabled("owner/acme", false)
            .await
            .unwrap();
        assert!(store.advertised_skill_packages().await.unwrap().is_empty());

        // The rows stay: the repo is still listed as disabled and its package
        // still loads.
        let repos = store.list_skill_repos().await.unwrap();
        assert_eq!(repos.len(), 1);
        assert!(!repos[0].enabled);
        assert!(
            store
                .load_skill_package("github.com/owner/acme/skills/a")
                .await
                .unwrap()
                .is_some()
        );

        store
            .set_skill_repo_enabled("owner/acme", true)
            .await
            .unwrap();
        let advertised = store.advertised_skill_packages().await.unwrap();
        assert_eq!(advertised.len(), 1);
        assert_eq!(advertised[0].address, "github.com/owner/acme/skills/a");
    }

    #[tokio::test]
    async fn replace_skill_repo_swaps_a_repos_packages_in_one_transaction() {
        let store = test_store().await;

        store
            .insert_skill_repo("owner/acme", "github.com", None)
            .await
            .unwrap();
        store
            .replace_skill_repo(
                "owner/acme",
                "sha-1",
                &[package(
                    "github.com/owner/acme/skills/a",
                    "owner/acme",
                    "a",
                    &[("OLD.md", "old reference")],
                )],
            )
            .await
            .unwrap();
        store
            .set_skill_repo_error("owner/acme", "previous failure")
            .await
            .unwrap();

        store
            .replace_skill_repo(
                "owner/acme",
                "sha-2",
                &[package(
                    "github.com/owner/acme/skills/b",
                    "owner/acme",
                    "b",
                    &[("NEW.md", "new reference")],
                )],
            )
            .await
            .unwrap();

        // The old package is gone with its references.
        assert!(
            store
                .load_skill_package("github.com/owner/acme/skills/a")
                .await
                .unwrap()
                .is_none()
        );
        // The new package carried exactly its own references.
        let (instructions, paths) = store
            .load_skill_package("github.com/owner/acme/skills/b")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(instructions, "how to b");
        assert_eq!(paths, ["NEW.md"]);
        assert_eq!(
            store
                .read_skill_reference("github.com/owner/acme/skills/b", "NEW.md")
                .await
                .unwrap()
                .as_deref(),
            Some("new reference")
        );
        assert!(
            store
                .read_skill_reference("github.com/owner/acme/skills/b", "OLD.md")
                .await
                .unwrap()
                .is_none()
        );

        // The repo row carries the new sha, a fresh timestamp and no error.
        let repos = store.list_skill_repos().await.unwrap();
        assert_eq!(repos.len(), 1);
        assert_eq!(repos[0].sha.as_deref(), Some("sha-2"));
        assert_eq!(repos[0].last_error, None);
        assert_eq!(repos[0].package_count, 1);
        assert!(repos[0].updated_at_secs.is_some());
    }

    #[tokio::test]
    async fn a_failed_package_insert_rolls_back_the_repos_old_rows_and_sha() {
        let store = test_store().await;

        store
            .insert_skill_repo("owner/acme", "github.com", None)
            .await
            .unwrap();
        store
            .replace_skill_repo(
                "owner/acme",
                "sha-1",
                &[package(
                    "github.com/owner/acme/skills/a",
                    "owner/acme",
                    "a",
                    &[("A.md", "a content")],
                )],
            )
            .await
            .unwrap();

        // The second replace carries two packages with the same address; the
        // address's primary key makes the second insert fail after the first
        // package of the same batch was already inserted inside the
        // transaction.
        store
            .insert_skill_repo("owner/beta", "github.com", None)
            .await
            .unwrap();
        store
            .replace_skill_repo(
                "owner/beta",
                "sha-1",
                &[package(
                    "github.com/owner/beta/skills/b",
                    "owner/beta",
                    "b",
                    &[],
                )],
            )
            .await
            .unwrap();
        store
            .replace_skill_repo(
                "owner/beta",
                "sha-2",
                &[
                    package("github.com/owner/beta/skills/c", "owner/beta", "c", &[]),
                    package("github.com/owner/beta/skills/c", "owner/beta", "c", &[]),
                ],
            )
            .await
            .unwrap_err();

        // beta keeps exactly its old package and sha; nothing from the failed
        // replace survives, and acme's package is untouched.
        let (_, paths) = store
            .load_skill_package("github.com/owner/beta/skills/b")
            .await
            .unwrap()
            .unwrap();
        assert!(paths.is_empty());
        assert!(
            store
                .load_skill_package("github.com/owner/beta/skills/c")
                .await
                .unwrap()
                .is_none()
        );
        let beta = store
            .list_skill_repos()
            .await
            .unwrap()
            .into_iter()
            .find(|r| r.repo == "owner/beta")
            .unwrap();
        assert_eq!(beta.sha.as_deref(), Some("sha-1"));
        assert_eq!(beta.package_count, 1);
        assert!(
            store
                .load_skill_package("github.com/owner/acme/skills/a")
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn replace_skill_repo_rejects_a_package_that_names_another_repo_before_any_write() {
        let store = test_store().await;

        store
            .insert_skill_repo("owner/acme", "github.com", None)
            .await
            .unwrap();
        store
            .replace_skill_repo(
                "owner/acme",
                "sha-1",
                &[package(
                    "github.com/owner/acme/skills/a",
                    "owner/acme",
                    "a",
                    &[("A.md", "a content")],
                )],
            )
            .await
            .unwrap();

        // A package whose repo names another repo would be stored under that
        // repo, so the call fails before its transaction starts.
        let error = store
            .replace_skill_repo(
                "owner/acme",
                "sha-2",
                &[package(
                    "github.com/owner/acme/skills/b",
                    "owner/beta",
                    "b",
                    &[],
                )],
            )
            .await
            .unwrap_err();
        assert!(matches!(
            &error,
            StoreError::PackageRepoMismatch {
                repo,
                address,
                package_repo,
            } if repo == "owner/acme"
                && address == "github.com/owner/acme/skills/b"
                && package_repo == "owner/beta"
        ));

        // Nothing changed: the old index survives and the mismatched package
        // was never stored.
        let (_, paths) = store
            .load_skill_package("github.com/owner/acme/skills/a")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(paths, ["A.md"]);
        assert!(
            store
                .load_skill_package("github.com/owner/acme/skills/b")
                .await
                .unwrap()
                .is_none()
        );
        let repos = store.list_skill_repos().await.unwrap();
        assert_eq!(repos.len(), 1);
        assert_eq!(repos[0].sha.as_deref(), Some("sha-1"));
        assert_eq!(repos[0].package_count, 1);
    }

    #[tokio::test]
    async fn remove_skill_repo_deletes_the_repo_its_packages_and_its_references() {
        let store = test_store().await;

        store
            .insert_skill_repo("owner/acme", "github.com", None)
            .await
            .unwrap();
        store
            .replace_skill_repo(
                "owner/acme",
                "sha-1",
                &[package(
                    "github.com/owner/acme/skills/a",
                    "owner/acme",
                    "a",
                    &[("A.md", "a content")],
                )],
            )
            .await
            .unwrap();
        store
            .insert_skill_repo("owner/other", "github.com", None)
            .await
            .unwrap();

        store.remove_skill_repo("owner/acme").await.unwrap();

        assert!(
            store
                .load_skill_package("github.com/owner/acme/skills/a")
                .await
                .unwrap()
                .is_none()
        );
        assert!(store.skill_packages_by_name("a").await.unwrap().is_empty());
        let repos = store.list_skill_repos().await.unwrap();
        assert_eq!(repos.len(), 1);
        assert_eq!(repos[0].repo, "owner/other");
        assert_eq!(store.count("skill_references").await, 0);
    }

    #[tokio::test]
    async fn set_skill_repo_error_records_the_message_and_leaves_packages_intact() {
        let store = test_store().await;

        store
            .insert_skill_repo("owner/acme", "github.com", None)
            .await
            .unwrap();
        store
            .replace_skill_repo(
                "owner/acme",
                "sha-1",
                &[package(
                    "github.com/owner/acme/skills/a",
                    "owner/acme",
                    "a",
                    &[("A.md", "a content")],
                )],
            )
            .await
            .unwrap();

        store
            .set_skill_repo_error("owner/acme", "fetch failed: 500 from github")
            .await
            .unwrap();

        let repos = store.list_skill_repos().await.unwrap();
        assert_eq!(
            repos[0].last_error.as_deref(),
            Some("fetch failed: 500 from github")
        );
        assert!(
            store
                .load_skill_package("github.com/owner/acme/skills/a")
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(store.advertised_skill_packages().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn get_skill_repo_returns_one_row_or_none() {
        let store = test_store().await;
        assert!(
            store.get_skill_repo("owner/acme").await.unwrap().is_none(),
            "an untracked repo has no row"
        );

        store
            .insert_skill_repo("owner/acme", "github.com", Some("main"))
            .await
            .unwrap();
        store
            .replace_skill_repo(
                "owner/acme",
                "sha-1",
                &[package(
                    "github.com/owner/acme/skills/a",
                    "owner/acme",
                    "a",
                    &[("A.md", "a content")],
                )],
            )
            .await
            .unwrap();
        store
            .set_skill_repo_error("owner/acme", "fetch failed")
            .await
            .unwrap();

        let row = store.get_skill_repo("owner/acme").await.unwrap().unwrap();
        assert_eq!(row.repo, "owner/acme");
        assert_eq!(row.sha.as_deref(), Some("sha-1"));
        assert_eq!(row.package_count, 1);
        assert_eq!(row.last_error.as_deref(), Some("fetch failed"));

        // The stored row matches the list view exactly.
        assert_eq!(store.list_skill_repos().await.unwrap()[0], row);
    }

    #[tokio::test]
    async fn clear_skill_repo_error_clears_the_recorded_error_but_keeps_packages() {
        let store = test_store().await;

        store
            .insert_skill_repo("owner/acme", "github.com", None)
            .await
            .unwrap();
        store
            .replace_skill_repo(
                "owner/acme",
                "sha-1",
                &[package(
                    "github.com/owner/acme/skills/a",
                    "owner/acme",
                    "a",
                    &[],
                )],
            )
            .await
            .unwrap();
        store
            .set_skill_repo_error("owner/acme", "fetch failed: 500 from github")
            .await
            .unwrap();

        store.clear_skill_repo_error("owner/acme").await.unwrap();

        let repos = store.list_skill_repos().await.unwrap();
        assert_eq!(repos[0].last_error, None);
        assert_eq!(repos[0].sha.as_deref(), Some("sha-1"));
        assert!(store.advertised_skill_packages().await.unwrap().len() == 1);
    }

    #[tokio::test]
    async fn skill_repo_writes_on_an_unknown_repo_fail_with_repo_not_found() {
        let store = test_store().await;

        let error = store
            .replace_skill_repo(
                "owner/ghost",
                "sha-1",
                &[package(
                    "github.com/owner/ghost/skills/a",
                    "owner/ghost",
                    "a",
                    &[],
                )],
            )
            .await
            .unwrap_err();
        assert!(matches!(
            &error,
            StoreError::RepoNotFound { repo } if repo == "owner/ghost"
        ));

        let error = store.remove_skill_repo("owner/ghost").await.unwrap_err();
        assert!(matches!(error, StoreError::RepoNotFound { ref repo } if repo == "owner/ghost"));

        let error = store
            .set_skill_repo_enabled("owner/ghost", false)
            .await
            .unwrap_err();
        assert!(matches!(error, StoreError::RepoNotFound { ref repo } if repo == "owner/ghost"));

        let error = store
            .set_skill_repo_error("owner/ghost", "fetch failed")
            .await
            .unwrap_err();
        assert!(matches!(error, StoreError::RepoNotFound { ref repo } if repo == "owner/ghost"));

        let error = store
            .clear_skill_repo_error("owner/ghost")
            .await
            .unwrap_err();
        assert!(matches!(error, StoreError::RepoNotFound { ref repo } if repo == "owner/ghost"));

        // The failed writes changed nothing and inserted no orphan rows.
        assert!(store.list_skill_repos().await.unwrap().is_empty());
        assert!(store.advertised_skill_packages().await.unwrap().is_empty());
        assert!(store.skill_packages_by_name("a").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_fresh_store_has_no_skill_repos_or_packages() {
        let store = test_store().await;

        assert!(store.list_skill_repos().await.unwrap().is_empty());
        assert!(store.advertised_skill_packages().await.unwrap().is_empty());
        assert!(
            store
                .skill_packages_by_name("anything")
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .load_skill_package("github.com/owner/repo/skills/nope")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .read_skill_reference("github.com/owner/repo/skills/nope", "A.md")
                .await
                .unwrap()
                .is_none()
        );
    }

    /// A full MCP server row with secret values set so tests can assert the
    /// split between the public and secret shapes.
    fn mcp_server(name: &str, enabled: bool) -> McpServerSecret {
        McpServerSecret {
            name: name.to_string(),
            url: format!("https://{name}.example"),
            enabled,
            auth: McpAuth::Bearer,
            bearer_token: Some(format!("bearer-{name}")),
            oauth_client_id: Some(format!("client-{name}")),
            oauth_client_secret: Some(format!("secret-{name}")),
            oauth_access_token: Some(format!("access-{name}")),
            oauth_refresh_token: Some(format!("refresh-{name}")),
            oauth_expires_at_secs: Some(1_800_000_000),
            oauth_scope: Some(format!("scope-{name}")),
            added_at_secs: 1_700_000_000,
            updated_at_secs: None,
            last_error: None,
        }
    }

    #[tokio::test]
    async fn inserting_and_listing_an_mcp_server_returns_the_public_shape_without_secrets() {
        let store = test_store().await;

        store
            .insert_mcp_server(&mcp_server("srv", true))
            .await
            .unwrap();

        let listed = store.list_mcp_servers().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "srv");
        assert_eq!(listed[0].auth, McpAuth::Bearer);

        let json = serde_json::to_value(&listed[0]).unwrap();
        assert!(json.get("bearer_token").is_none());
        assert!(json.get("oauth_client_id").is_none());
        assert!(json.get("oauth_client_secret").is_none());
        assert!(json.get("oauth_access_token").is_none());
        assert!(json.get("oauth_refresh_token").is_none());
        assert!(json.get("oauth_scope").is_none());
    }

    #[tokio::test]
    async fn load_mcp_server_returns_the_full_secret_row() {
        let store = test_store().await;

        store
            .insert_mcp_server(&mcp_server("srv", true))
            .await
            .unwrap();

        let loaded = store.load_mcp_server("srv").await.unwrap().unwrap();
        assert_eq!(loaded.name, "srv");
        assert_eq!(loaded.bearer_token.as_deref(), Some("bearer-srv"));
        assert_eq!(loaded.oauth_scope.as_deref(), Some("scope-srv"));
    }

    #[tokio::test]
    async fn inserting_a_duplicate_mcp_server_name_fails_with_already_exists() {
        let store = test_store().await;

        store
            .insert_mcp_server(&mcp_server("srv", true))
            .await
            .unwrap();

        let error = store
            .insert_mcp_server(&mcp_server("srv", false))
            .await
            .unwrap_err();
        assert!(
            matches!(&error, StoreError::McpServerAlreadyExists { name } if name == "srv"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn updating_an_unknown_mcp_server_fails_with_not_found_and_leaves_the_row_unchanged() {
        let store = test_store().await;

        store
            .insert_mcp_server(&mcp_server("srv", true))
            .await
            .unwrap();

        let error = store
            .update_mcp_server(
                "ghost",
                "https://ghost.example",
                McpAuth::None,
                None,
                None,
                None,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(&error, StoreError::McpServerNotFound { name } if name == "ghost"),
            "unexpected error: {error}"
        );

        let loaded = store.load_mcp_server("srv").await.unwrap().unwrap();
        assert_eq!(loaded.url, "https://srv.example");
        assert!(loaded.enabled);
        assert_eq!(loaded.auth, McpAuth::Bearer);
        assert_eq!(loaded.bearer_token.as_deref(), Some("bearer-srv"));
    }

    #[tokio::test]
    async fn set_mcp_oauth_tokens_updates_expiry_and_authorizes_without_exposing_tokens() {
        let store = test_store().await;

        store
            .insert_mcp_server(&mcp_server("srv", true))
            .await
            .unwrap();
        store
            .set_mcp_oauth_tokens(
                "srv",
                "new-access",
                Some("new-refresh"),
                Some(1_800_000_100),
                Some("files.read files.write"),
            )
            .await
            .unwrap();

        let public = store.get_mcp_server("srv").await.unwrap().unwrap();
        assert!(public.oauth_authorized);
        assert_eq!(public.oauth_expires_at_secs, Some(1_800_000_100));

        let json = serde_json::to_value(&public).unwrap();
        assert!(json.get("oauth_access_token").is_none());
        assert!(json.get("oauth_refresh_token").is_none());

        let secret = store.load_mcp_server("srv").await.unwrap().unwrap();
        assert_eq!(secret.oauth_access_token.as_deref(), Some("new-access"));
        assert_eq!(secret.oauth_refresh_token.as_deref(), Some("new-refresh"));
        assert_eq!(
            secret.oauth_scope.as_deref(),
            Some("files.read files.write")
        );
    }

    #[tokio::test]
    async fn set_mcp_server_enabled_flips_the_flag_and_remove_mcp_server_deletes() {
        let store = test_store().await;

        store
            .insert_mcp_server(&mcp_server("srv", true))
            .await
            .unwrap();

        store.set_mcp_server_enabled("srv", false).await.unwrap();
        assert!(!store.get_mcp_server("srv").await.unwrap().unwrap().enabled);

        store.set_mcp_server_enabled("srv", true).await.unwrap();
        assert!(store.get_mcp_server("srv").await.unwrap().unwrap().enabled);

        store.remove_mcp_server("srv").await.unwrap();
        assert!(store.get_mcp_server("srv").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn enabled_mcp_servers_returns_only_enabled_servers_with_secrets() {
        let store = test_store().await;

        store
            .insert_mcp_server(&mcp_server("on", true))
            .await
            .unwrap();
        store
            .insert_mcp_server(&mcp_server("off", false))
            .await
            .unwrap();

        let enabled = store.enabled_mcp_servers().await.unwrap();
        assert_eq!(enabled.len(), 1);
        assert_eq!(enabled[0].name, "on");
        assert_eq!(enabled[0].bearer_token.as_deref(), Some("bearer-on"));
    }

    #[tokio::test]
    async fn set_and_clear_mcp_server_error_round_trip_last_error() {
        let store = test_store().await;

        store
            .insert_mcp_server(&mcp_server("srv", true))
            .await
            .unwrap();

        store.set_mcp_server_error("srv", "boom").await.unwrap();
        assert_eq!(
            store
                .get_mcp_server("srv")
                .await
                .unwrap()
                .unwrap()
                .last_error
                .as_deref(),
            Some("boom")
        );

        store.clear_mcp_server_error("srv").await.unwrap();
        assert_eq!(
            store
                .get_mcp_server("srv")
                .await
                .unwrap()
                .unwrap()
                .last_error,
            None
        );
    }

    #[tokio::test]
    async fn a_prefixed_clear_leaves_a_different_error_alone() {
        let store = test_store().await;
        store
            .insert_mcp_server(&mcp_server("srv", true))
            .await
            .unwrap();

        // The step-up reason goes, and nothing else was recorded.
        store
            .set_mcp_server_error("srv", "the server requires more OAuth scopes; re-authorize")
            .await
            .unwrap();
        store
            .clear_mcp_server_error_with_prefix("srv", "the server requires more OAuth scopes")
            .await
            .unwrap();
        assert_eq!(
            store
                .get_mcp_server("srv")
                .await
                .unwrap()
                .unwrap()
                .last_error,
            None
        );

        // A connection failure does not, even though the same clear ran.
        store.set_mcp_server_error("srv", "boom").await.unwrap();
        store
            .clear_mcp_server_error_with_prefix("srv", "the server requires more OAuth scopes")
            .await
            .unwrap();
        assert_eq!(
            store
                .get_mcp_server("srv")
                .await
                .unwrap()
                .unwrap()
                .last_error
                .as_deref(),
            Some("boom")
        );
    }

    #[tokio::test]
    async fn the_readers_seen_time_is_none_until_set_and_then_replaced() {
        let store = test_store().await;
        assert_eq!(store.reader_seen_at_ms(USER).await.unwrap(), None);
        store.set_reader_seen_at_ms(USER, 1_000).await.unwrap();
        store.set_reader_seen_at_ms(USER, 2_000).await.unwrap();
        assert_eq!(store.reader_seen_at_ms(USER).await.unwrap(), Some(2_000));
    }

    #[tokio::test]
    async fn the_cost_since_a_time_sums_the_calls_recorded_after_it_and_counts_the_unknown() {
        let store = test_store().await;
        for (started_at_secs, cost) in [
            (9, "1.0"),
            (10, "2.0"),
            (11, "4.0"),
            (11, "NULL"),
            (12, "8.0"),
        ] {
            store
                .run(&format!(
                    "INSERT INTO model_calls
                       (team_id, session_id, model, provider, kind, cost, started_at_secs)
                     VALUES
                       (current_setting('app.team_id'), 'a', 'm', 'p', 'completion', {cost}, {started_at_secs})"
                ))
                .await;
        }
        let cost = |cost, unknown_cost_calls| ModelCost {
            cost,
            unknown_cost_calls,
        };
        assert_eq!(store.cost_since_ms(10_000).await.unwrap(), cost(12.0, 1));
        assert_eq!(store.cost_since_ms(10_500).await.unwrap(), cost(12.0, 1));
        assert_eq!(store.cost_since_ms(11_000).await.unwrap(), cost(8.0, 0));
        assert_eq!(store.cost_since_ms(99_000).await.unwrap(), cost(0.0, 0));
    }

    #[tokio::test]
    async fn a_secret_is_set_listed_without_its_value_replaced_and_removed() {
        let store = test_store().await;

        store
            .set_secret("GITHUB_TOKEN", "ghp_first_value", 100)
            .await
            .unwrap();
        store
            .set_secret("CRATES_TOKEN", "cio_value_1234", 110)
            .await
            .unwrap();
        let listed = store.list_secrets().await.unwrap();
        assert_eq!(
            listed,
            [
                SecretInfo {
                    name: "CRATES_TOKEN".into(),
                    created_at_secs: 110,
                    updated_at_secs: 110,
                    last_used_at_secs: None,
                    uses: 0,
                },
                SecretInfo {
                    name: "GITHUB_TOKEN".into(),
                    created_at_secs: 100,
                    updated_at_secs: 100,
                    last_used_at_secs: None,
                    uses: 0,
                },
            ]
        );
        let text = serde_json::to_string(&listed).unwrap();
        assert!(!text.contains("ghp_first_value"));
        assert!(!text.contains("cio_value_1234"));

        store
            .set_secret("GITHUB_TOKEN", "ghp_second_value", 200)
            .await
            .unwrap();
        let replaced = store.list_secrets().await.unwrap();
        assert_eq!(replaced[1].created_at_secs, 100);
        assert_eq!(replaced[1].updated_at_secs, 200);
        assert_eq!(
            store
                .use_secrets(&["GITHUB_TOKEN".to_string()], 300)
                .await
                .unwrap()
                .0["GITHUB_TOKEN"],
            "ghp_second_value"
        );

        store.delete_secret("GITHUB_TOKEN").await.unwrap();
        assert_eq!(store.secret_names().await.unwrap(), ["CRATES_TOKEN"]);
        let error = store.delete_secret("GITHUB_TOKEN").await.unwrap_err();
        assert!(matches!(error, StoreError::SecretNotFound { name } if name == "GITHUB_TOKEN"));
    }

    #[tokio::test]
    async fn using_secrets_returns_their_values_and_counts_each_use() {
        let store = test_store().await;
        store
            .set_secret("A_TOKEN", "value-aaaa", 100)
            .await
            .unwrap();
        store
            .set_secret("B_TOKEN", "value-bbbb", 100)
            .await
            .unwrap();

        let env = store
            .use_secrets(&["A_TOKEN".to_string(), "A_TOKEN".to_string()], 150)
            .await
            .unwrap();
        assert_eq!(
            env.0,
            BTreeMap::from([("A_TOKEN".to_string(), "value-aaaa".to_string())])
        );
        store
            .use_secrets(&["A_TOKEN".to_string()], 160)
            .await
            .unwrap();

        let listed = store.list_secrets().await.unwrap();
        assert_eq!(
            (listed[0].uses, listed[0].last_used_at_secs),
            (2, Some(160))
        );
        assert_eq!((listed[1].uses, listed[1].last_used_at_secs), (0, None));
    }

    #[tokio::test]
    async fn reading_a_secret_value_counts_no_use() {
        let store = test_store().await;
        store
            .set_secret("A_TOKEN", "value-aaaa", 100)
            .await
            .unwrap();

        assert_eq!(
            store.secret_value("A_TOKEN").await.unwrap().as_deref(),
            Some("value-aaaa")
        );
        assert_eq!(store.secret_value("GHOST").await.unwrap(), None);
        assert_eq!(store.list_secrets().await.unwrap()[0].uses, 0);
    }

    #[tokio::test]
    async fn an_unknown_secret_fails_the_use_and_counts_nothing() {
        let store = test_store().await;
        store
            .set_secret("A_TOKEN", "value-aaaa", 100)
            .await
            .unwrap();

        let error = store
            .use_secrets(&["A_TOKEN".to_string(), "GHOST".to_string()], 150)
            .await
            .unwrap_err();

        assert!(matches!(error, StoreError::SecretNotFound { name } if name == "GHOST"));
        assert_eq!(store.list_secrets().await.unwrap()[0].uses, 0);
    }

    #[tokio::test]
    async fn the_redactor_holds_every_stored_value() {
        let store = test_store().await;
        store
            .set_secret("A_TOKEN", "value-aaaa", 100)
            .await
            .unwrap();

        let redactor = store.redactor().await.unwrap();

        assert_eq!(redactor.redact_text("x value-aaaa"), "x [secret A_TOKEN]");
    }

    #[tokio::test]
    async fn two_users_of_one_team_keep_separate_reader_times() {
        let store = test_store().await;
        store.set_reader_seen_at_ms(USER, 1_000).await.unwrap();
        store.set_reader_seen_at_ms("user-2", 2_000).await.unwrap();
        store.set_reader_seen_at_ms(USER, 3_000).await.unwrap();

        assert_eq!(store.reader_seen_at_ms(USER).await.unwrap(), Some(3_000));
        assert_eq!(
            store.reader_seen_at_ms("user-2").await.unwrap(),
            Some(2_000)
        );
        assert_eq!(store.reader_seen_at_ms("user-3").await.unwrap(), None);
    }

    #[tokio::test]
    async fn two_teams_with_the_same_names_each_see_only_their_own() {
        let database = migrated_database().await;
        let a = TeamStore::for_team(database.pool.clone(), &test_master_key(), team(TEAM_A));
        let b = TeamStore::for_team(database.pool.clone(), &test_master_key(), team(TEAM_B));
        for (store, value) in [(&a, "value-of-a"), (&b, "value-of-b")] {
            store.set_secret("TOKEN", value, 100).await.unwrap();
            store
                .insert_skill_repo("owner/acme", "github.com", None)
                .await
                .unwrap();
            store
                .insert_mcp_server(&McpServerSecret {
                    bearer_token: Some(value.to_string()),
                    ..mcp_server("srv", true)
                })
                .await
                .unwrap();
        }
        a.replace_skill_repo(
            "owner/acme",
            "sha-a",
            &[package(
                "github.com/owner/acme/skills/a",
                "owner/acme",
                "a",
                &[("A.md", "a content")],
            )],
        )
        .await
        .unwrap();

        assert_eq!(
            a.secret_value("TOKEN").await.unwrap().as_deref(),
            Some("value-of-a")
        );
        assert_eq!(
            b.secret_value("TOKEN").await.unwrap().as_deref(),
            Some("value-of-b")
        );
        assert_eq!(
            b.redactor().await.unwrap().redact_text("value-of-a"),
            "value-of-a"
        );
        assert_eq!(b.list_skill_repos().await.unwrap().len(), 1);
        assert_eq!(
            b.get_skill_repo("owner/acme")
                .await
                .unwrap()
                .unwrap()
                .package_count,
            0
        );
        assert!(b.advertised_skill_packages().await.unwrap().is_empty());
        assert!(
            b.load_skill_package("github.com/owner/acme/skills/a")
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            b.load_mcp_server("srv")
                .await
                .unwrap()
                .unwrap()
                .bearer_token
                .as_deref(),
            Some("value-of-b")
        );

        b.delete_secret("TOKEN").await.unwrap();
        b.remove_skill_repo("owner/acme").await.unwrap();
        b.remove_mcp_server("srv").await.unwrap();
        assert_eq!(a.secret_names().await.unwrap(), ["TOKEN"]);
        assert_eq!(
            a.get_skill_repo("owner/acme")
                .await
                .unwrap()
                .unwrap()
                .package_count,
            1
        );
        assert!(a.get_mcp_server("srv").await.unwrap().is_some());
    }

    /// Every stored secret value and MCP server token as raw bytes, read as
    /// the server's superuser, past row-level security.
    async fn stored_sealed_values(database: &MigratedDatabase) -> Vec<Vec<u8>> {
        let server = connect_as_server(&database.database).await;
        let mut values = Vec::new();
        for row in server
            .query("SELECT value FROM secrets", &[])
            .await
            .unwrap()
        {
            values.push(row.get(0));
        }
        for row in server
            .query(
                "SELECT bearer_token, oauth_client_secret, oauth_access_token,
                   oauth_refresh_token FROM mcp_servers",
                &[],
            )
            .await
            .unwrap()
        {
            values.extend((0..4).filter_map(|index| row.get::<_, Option<Vec<u8>>>(index)));
        }
        values
    }

    fn holds(bytes: &[u8], text: &str) -> bool {
        bytes
            .windows(text.len())
            .any(|window| window == text.as_bytes())
    }

    #[tokio::test]
    async fn secret_values_and_mcp_tokens_are_stored_sealed_and_read_back_plain() {
        let store = test_store().await;
        store
            .set_secret("A_TOKEN", "value-aaaa", 100)
            .await
            .unwrap();
        store
            .insert_mcp_server(&mcp_server("srv", true))
            .await
            .unwrap();
        store
            .update_mcp_server(
                "srv",
                "https://srv.example",
                McpAuth::Bearer,
                Some("bearer-new"),
                Some("client-srv"),
                Some("secret-new"),
            )
            .await
            .unwrap();
        store
            .set_mcp_oauth_tokens("srv", "access-new", Some("refresh-new"), None, None)
            .await
            .unwrap();

        let stored = stored_sealed_values(&store.database).await;
        assert_eq!(stored.len(), 5);
        for plain in [
            "value-aaaa",
            "bearer-new",
            "secret-new",
            "access-new",
            "refresh-new",
        ] {
            assert!(
                !stored.iter().any(|bytes| holds(bytes, plain)),
                "{plain} is stored plain"
            );
        }
        assert_eq!(
            store.secret_value("A_TOKEN").await.unwrap().as_deref(),
            Some("value-aaaa")
        );
        let loaded = store.load_mcp_server("srv").await.unwrap().unwrap();
        assert_eq!(loaded.bearer_token.as_deref(), Some("bearer-new"));
        assert_eq!(loaded.oauth_client_secret.as_deref(), Some("secret-new"));
        assert_eq!(loaded.oauth_access_token.as_deref(), Some("access-new"));
        assert_eq!(loaded.oauth_refresh_token.as_deref(), Some("refresh-new"));
        assert!(
            store
                .get_mcp_server("srv")
                .await
                .unwrap()
                .unwrap()
                .oauth_authorized
        );
    }

    /// Copies team A's sealed `TOKEN` secret value into `column` of the row
    /// `name` of `team` in `table`, as the server's superuser, past
    /// row-level security.
    async fn copy_sealed_token(
        database: &MigratedDatabase,
        table: &str,
        column: &str,
        team: &str,
        name: &str,
    ) {
        let server = connect_as_server(&database.database).await;
        let copied = server
            .execute(
                &format!(
                    "UPDATE {table} SET {column} =
                       (SELECT value FROM secrets WHERE team_id = $1 AND name = 'TOKEN')
                     WHERE team_id = $2 AND name = $3"
                ),
                &[&TEAM_A, &team, &name],
            )
            .await
            .unwrap();
        assert_eq!(copied, 1);
    }

    #[tokio::test]
    async fn a_sealed_value_moved_to_another_team_row_or_column_does_not_open() {
        let database = migrated_database().await;
        let a = TeamStore::for_team(database.pool.clone(), &test_master_key(), team(TEAM_A));
        let b = TeamStore::for_team(database.pool.clone(), &test_master_key(), team(TEAM_B));
        a.set_secret("TOKEN", "value-of-a", 100).await.unwrap();
        a.set_secret("OTHER", "value-other", 100).await.unwrap();
        b.set_secret("TOKEN", "value-of-b", 100).await.unwrap();
        a.insert_mcp_server(&mcp_server("TOKEN", true))
            .await
            .unwrap();

        copy_sealed_token(&database, "secrets", "value", TEAM_B, "TOKEN").await;
        copy_sealed_token(&database, "secrets", "value", TEAM_A, "OTHER").await;
        copy_sealed_token(&database, "mcp_servers", "bearer_token", TEAM_A, "TOKEN").await;

        assert!(matches!(
            b.secret_value("TOKEN").await,
            Err(StoreError::Internal(_))
        ));
        assert!(matches!(
            a.use_secrets(&["OTHER".to_string()], 200).await,
            Err(StoreError::Internal(_))
        ));
        assert!(matches!(
            a.load_mcp_server("TOKEN").await,
            Err(StoreError::Internal(_))
        ));
        assert_eq!(
            a.secret_value("TOKEN").await.unwrap().as_deref(),
            Some("value-of-a")
        );
        // The redactor leaves out a value that does not open and keeps the
        // others.
        let redactor = a.redactor().await.unwrap();
        assert_eq!(
            redactor.redact_text("value-of-a value-other"),
            "[secret TOKEN] value-other"
        );
    }

    #[tokio::test]
    async fn an_mcp_server_whose_token_does_not_open_is_left_out_of_the_enabled_servers() {
        let store = test_store().await;
        store.set_secret("TOKEN", "value-of-a", 100).await.unwrap();
        for name in ["TOKEN", "good"] {
            store
                .insert_mcp_server(&mcp_server(name, true))
                .await
                .unwrap();
        }
        copy_sealed_token(
            &store.database,
            "mcp_servers",
            "bearer_token",
            TEAM_A,
            "TOKEN",
        )
        .await;

        let enabled = store.enabled_mcp_servers().await.unwrap();

        assert_eq!(enabled.len(), 1);
        assert_eq!(enabled[0].name, "good");
        assert_eq!(enabled[0].bearer_token.as_deref(), Some("bearer-good"));
    }

    #[tokio::test]
    async fn a_provider_key_is_set_listed_without_its_value_replaced_and_removed() {
        let store = test_store().await;

        store
            .set_provider_key("openai", "Team key", "sk-first-value", USER, 100)
            .await
            .unwrap();
        store
            .set_provider_key("anthropic", "Main", "sk-ant-value", USER, 110)
            .await
            .unwrap();
        let listed = store.list_provider_keys().await.unwrap();
        assert_eq!(
            listed,
            [
                ProviderKeyInfo {
                    provider: "anthropic".into(),
                    label: "Main".into(),
                    created_at_secs: 110,
                    last_used_at_secs: None,
                    users: Vec::new(),
                },
                ProviderKeyInfo {
                    provider: "openai".into(),
                    label: "Team key".into(),
                    created_at_secs: 100,
                    last_used_at_secs: None,
                    users: Vec::new(),
                },
            ]
        );
        let text = serde_json::to_string(&listed).unwrap();
        assert!(!text.contains("sk-first-value"));
        assert!(!text.contains("sk-ant-value"));

        store
            .run("UPDATE provider_keys SET last_used_at_secs = 150 WHERE provider = 'openai'")
            .await;
        store
            .set_provider_key("openai", "New key", "sk-second-value", USER, 200)
            .await
            .unwrap();
        let replaced = &store.list_provider_keys().await.unwrap()[1];
        assert_eq!(
            (
                replaced.label.as_str(),
                replaced.created_at_secs,
                replaced.last_used_at_secs
            ),
            ("New key", 200, None)
        );
        assert_eq!(
            store.provider_key("openai").await.unwrap().as_deref(),
            Some("sk-second-value")
        );

        store.delete_provider_key("openai").await.unwrap();
        assert_eq!(store.provider_key("openai").await.unwrap(), None);
        let error = store.delete_provider_key("openai").await.unwrap_err();
        assert!(
            matches!(error, StoreError::ProviderKeyNotFound { provider } if provider == "openai")
        );
    }

    #[tokio::test]
    async fn a_provider_key_lists_the_users_who_made_model_calls_with_its_provider() {
        let store = test_store().await;
        store
            .set_provider_key("openai", "Team key", "sk-value", USER, 100)
            .await
            .unwrap();
        for (provider, user) in [
            ("openai", "'user-b'"),
            ("openai", "'user-a'"),
            ("openai", "'user-b'"),
            ("openai", "NULL"),
            ("anthropic", "'user-c'"),
        ] {
            store
                .run(&format!(
                    "INSERT INTO model_calls
                       (team_id, session_id, model, provider, kind, started_at_secs, user_id)
                     VALUES
                       (current_setting('app.team_id'), 's', 'm', '{provider}', 'turn', 0, {user})"
                ))
                .await;
        }

        let listed = store.list_provider_keys().await.unwrap();

        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].users, ["user-a", "user-b"]);
    }

    #[tokio::test]
    async fn setting_a_provider_key_returns_it_without_its_value() {
        let store = test_store().await;
        let stored = store
            .set_provider_key("openai", "Team key", "sk-value", USER, 100)
            .await
            .unwrap();
        assert_eq!(stored, store.list_provider_keys().await.unwrap()[0]);
        assert_eq!(stored.label, "Team key");
    }

    /// A session `s` of `store`, a team key for `openai` and connection
    /// `proxy`, so a model call can go either way.
    async fn session_with_a_key_and_a_connection(store: &TestStore) {
        store.create_session(&session("s"), USER).await.unwrap();
        store
            .set_provider_key("openai", "Main", "sk-default", USER, 100)
            .await
            .unwrap();
        store
            .set_connection(
                "proxy",
                &crate::team_models::ConnectionFields {
                    kind: "openai",
                    base_url: "",
                    label: "Proxy",
                    key: Some("sk-connection"),
                },
                USER,
                100,
            )
            .await
            .unwrap();
    }

    async fn call_through(store: &TestStore, connection: Option<&str>) {
        store
            .append_model_call(
                "s",
                "flash",
                "gpt-small",
                "openai",
                connection,
                "completion",
                Some(1),
                None,
                Some(1),
                None,
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_call_through_a_connection_records_its_use_and_not_the_keys() {
        let store = test_store().await;
        session_with_a_key_and_a_connection(&store).await;

        call_through(&store, Some("proxy")).await;

        assert!(
            store.list_connections().await.unwrap()[0]
                .last_used_at_secs
                .is_some()
        );
        let key = &store.list_provider_keys().await.unwrap()[0];
        assert_eq!(key.last_used_at_secs, None);
        assert!(key.users.is_empty());
        let call = &store.model_calls("s").await.unwrap()[0];
        assert_eq!(call.model, "flash");
        assert_eq!(call.model_name.as_deref(), Some("gpt-small"));
        assert_eq!(call.connection.as_deref(), Some("proxy"));
    }

    #[tokio::test]
    async fn a_connection_use_is_recorded_at_most_once_a_minute() {
        let store = test_store().await;
        session_with_a_key_and_a_connection(&store).await;
        let now = bosun_common::time::unix_secs(std::time::SystemTime::now());
        let last_used = async || store.list_connections().await.unwrap()[0].last_used_at_secs;
        let used_at = async |at: i64| {
            store
                .execute(
                    "UPDATE model_connections SET last_used_at_secs = $1",
                    &[&at],
                )
                .await;
        };

        used_at(now - 30).await;
        call_through(&store, Some("proxy")).await;
        assert_eq!(last_used().await, Some(now - 30));

        used_at(now - 61).await;
        call_through(&store, Some("proxy")).await;
        assert!(last_used().await.is_some_and(|at| at >= now));
    }

    #[tokio::test]
    async fn a_model_call_records_the_trees_user_and_the_keys_use() {
        let store = test_store().await;
        store.create_session(&session("a"), "user-z").await.unwrap();
        store
            .set_provider_key("anthropic", "Main", "sk-value", USER, 100)
            .await
            .unwrap();
        let before = bosun_common::time::unix_secs(SystemTime::now());

        store
            .append_model_call(
                "a",
                "claude",
                "model-name",
                "anthropic",
                None,
                "completion",
                Some(1),
                None,
                Some(1),
                None,
            )
            .await
            .unwrap();

        let key = &store.list_provider_keys().await.unwrap()[0];
        assert_eq!(key.users, ["user-z"]);
        assert!(key.last_used_at_secs.is_some_and(|at| at >= before));
        assert_eq!(
            store.model_calls("a").await.unwrap()[0].provider,
            "anthropic"
        );
    }

    #[tokio::test]
    async fn a_provider_key_is_stored_sealed() {
        let store = test_store().await;
        store
            .set_provider_key("openai", "Team key", "sk-plain-value", USER, 100)
            .await
            .unwrap();

        let server = connect_as_server(&store.database.database).await;
        let stored: Vec<u8> = server
            .query_one("SELECT value FROM provider_keys", &[])
            .await
            .unwrap()
            .get(0);

        assert!(!holds(&stored, "sk-plain-value"));
    }

    #[tokio::test]
    async fn two_teams_keep_separate_provider_keys() {
        let database = migrated_database().await;
        let a = TeamStore::for_team(database.pool.clone(), &test_master_key(), team(TEAM_A));
        let b = TeamStore::for_team(database.pool.clone(), &test_master_key(), team(TEAM_B));
        a.set_provider_key("openai", "A", "sk-value-of-a", USER, 100)
            .await
            .unwrap();
        b.set_provider_key("openai", "B", "sk-value-of-b", USER, 100)
            .await
            .unwrap();
        a.set_provider_key("anthropic", "A", "sk-ant-of-a", USER, 100)
            .await
            .unwrap();

        assert_eq!(
            a.provider_key("openai").await.unwrap().as_deref(),
            Some("sk-value-of-a")
        );
        assert_eq!(
            b.provider_key("openai").await.unwrap().as_deref(),
            Some("sk-value-of-b")
        );
        assert_eq!(b.provider_key("anthropic").await.unwrap(), None);
        b.delete_provider_key("openai").await.unwrap();
        assert_eq!(
            a.provider_key("openai").await.unwrap().as_deref(),
            Some("sk-value-of-a")
        );
        assert!(b.list_provider_keys().await.unwrap().is_empty());
    }
}
