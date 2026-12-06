//! Copies the rows of a single-user store into a new team, in one
//! transaction. The caller reads the old store and hands its rows over with
//! an `Importer`; this module owns the Postgres side.

use std::cell::Cell;
use std::error::Error as StdError;
use std::time::SystemTime;

use anyhow::Context;
use bosun_common::seal::MasterKey;
use bosun_common::seal::SealedAt;
use bosun_common::seal::TeamKey;
use bytes::BytesMut;
use thiserror::Error;
use tokio_postgres::Transaction;
use tokio_postgres::types::IsNull;
use tokio_postgres::types::ToSql;
use tokio_postgres::types::Type;
use tokio_postgres::types::to_sql_checked;

use crate::invitation::INVITATION_DAYS;
use crate::invitation::InvitationCode;
use crate::invitation::insert_service_invitation;
use crate::team_store::Directory;
use crate::team_store::TeamId;
use crate::team_store::seal_value;

/// The user an imported team's rows name until a person claims the team by
/// signing in with the import's invitation.
pub const IMPORTED_OWNER: &str = "imported-owner";

const IMPORTED_TEAM_NAME: &str = "Imported";

/// A table of the single-user store and the columns its rows carry, in the
/// order the importer takes them. Each column has the same name in the team
/// table it is copied into.
pub struct OldTable {
    pub name: &'static str,
    pub columns: &'static [&'static str],
    target: Target,
}

enum Target {
    /// A team table. `user_column`, when set, is a column the old table does
    /// not have, set to `IMPORTED_OWNER`.
    Team { user_column: Option<&'static str> },
    /// The service-wide push signing key. A key already stored is kept.
    PushKey,
}

/// Every table of the single-user store.
pub const OLD_TABLES: &[OldTable] = &[
    OldTable {
        name: "sessions",
        columns: &[
            "id",
            "node",
            "repo_url",
            "git_ref",
            "dir",
            "model",
            "persona",
            "permission",
            "allowed_tools",
            "mcp_servers",
            "state",
            "created_at_secs",
            "prompt",
            "parent_id",
            "owner_id",
            "interrupt_cause",
            "summary",
            "todos",
        ],
        target: Target::Team {
            user_column: Some("created_by"),
        },
    },
    OldTable {
        name: "messages",
        columns: &["id", "session_id", "role", "block", "archived"],
        target: Target::Team { user_column: None },
    },
    OldTable {
        name: "tool_calls",
        columns: &[
            "id",
            "session_id",
            "call_id",
            "name",
            "args",
            "result",
            "is_error",
        ],
        target: Target::Team { user_column: None },
    },
    OldTable {
        name: "pending_asks",
        columns: &[
            "session_id",
            "child_id",
            "origin_leaf",
            "question",
            "ask_message_id",
        ],
        target: Target::Team { user_column: None },
    },
    OldTable {
        name: "model_calls",
        columns: &[
            "id",
            "session_id",
            "model",
            "provider",
            "kind",
            "input_tokens",
            "cached_input_tokens",
            "output_tokens",
            "cost",
            "started_at_secs",
        ],
        target: Target::Team { user_column: None },
    },
    OldTable {
        name: "events",
        columns: &["seq", "session_id", "payload"],
        target: Target::Team { user_column: None },
    },
    OldTable {
        name: "skill_repos",
        columns: &[
            "repo",
            "host",
            "ref",
            "sha",
            "enabled",
            "added_at_secs",
            "updated_at_secs",
            "last_error",
        ],
        target: Target::Team { user_column: None },
    },
    OldTable {
        name: "skill_packages",
        columns: &[
            "address",
            "repo",
            "name",
            "description",
            "when_to_use",
            "license",
            "author",
            "instructions",
            "sha",
            "updated_at_secs",
        ],
        target: Target::Team { user_column: None },
    },
    OldTable {
        name: "skill_references",
        columns: &["package", "path", "content"],
        target: Target::Team { user_column: None },
    },
    OldTable {
        name: "push_subscriptions",
        columns: &["endpoint", "p256dh", "auth", "origin", "added_at_secs"],
        target: Target::Team {
            user_column: Some("user_id"),
        },
    },
    OldTable {
        name: "push_key",
        columns: &["id", "pkcs8"],
        target: Target::PushKey,
    },
    OldTable {
        name: "tree_files",
        columns: &[
            "id",
            "root_id",
            "path",
            "op",
            "added",
            "removed",
            "by_session",
            "at_ms",
            "diff",
        ],
        target: Target::Team { user_column: None },
    },
    OldTable {
        name: "mcp_servers",
        columns: &[
            "name",
            "url",
            "enabled",
            "auth",
            "bearer_token",
            "oauth_client_id",
            "oauth_client_secret",
            "oauth_access_token",
            "oauth_refresh_token",
            "oauth_expires_at_secs",
            "oauth_scope",
            "added_at_secs",
            "updated_at_secs",
            "last_error",
        ],
        target: Target::Team { user_column: None },
    },
    OldTable {
        name: "secrets",
        columns: &[
            "name",
            "value",
            "created_at_secs",
            "updated_at_secs",
            "last_used_at_secs",
            "uses",
        ],
        target: Target::Team { user_column: None },
    },
    OldTable {
        name: "reader",
        columns: &["seen_at_ms"],
        target: Target::Team {
            user_column: Some("user_id"),
        },
    },
    OldTable {
        name: "decisions",
        columns: &[
            "id",
            "root_id",
            "session_id",
            "title",
            "why",
            "options_considered",
            "files",
            "made",
            "state",
            "created_at_ms",
            "at_message_id",
            "chat_session_id",
        ],
        target: Target::Team { user_column: None },
    },
];

/// The columns an import seals with the team's key, by table. Each of these
/// tables has a `name` column, which names the row the value is sealed for.
const SEALED_COLUMNS: &[(&str, &[&str])] = &[
    ("secrets", &["value"]),
    (
        "mcp_servers",
        &[
            "bearer_token",
            "oauth_client_secret",
            "oauth_access_token",
            "oauth_refresh_token",
        ],
    ),
];

/// The identity columns whose ids an import keeps, as (table, column).
const IDENTITY_COLUMNS: &[(&str, &str)] = &[
    ("messages", "id"),
    ("tool_calls", "id"),
    ("model_calls", "id"),
    ("events", "seq"),
    ("tree_files", "id"),
    ("decisions", "id"),
];

impl OldTable {
    fn insert_sql(&self) -> String {
        let mut columns: Vec<&str> = Vec::with_capacity(self.columns.len() + 2);
        let conflict = match self.target {
            Target::Team { user_column } => {
                columns.push("team_id");
                columns.extend(self.columns);
                columns.extend(user_column);
                ""
            }
            Target::PushKey => {
                columns.extend(self.columns);
                " ON CONFLICT (id) DO NOTHING"
            }
        };
        let placeholders: Vec<String> = (1..=columns.len()).map(|n| format!("${n}")).collect();
        format!(
            "INSERT INTO {} ({}) VALUES ({}){conflict}",
            self.name,
            columns.join(", "),
            placeholders.join(", ")
        )
    }
}

/// One value of the single-user store, as SQLite holds it.
#[derive(Debug, Clone, PartialEq)]
pub enum OldValue {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl ToSql for OldValue {
    fn to_sql(
        &self,
        ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn StdError + Sync + Send>> {
        match self {
            OldValue::Null => Ok(IsNull::Yes),
            // SQLite keeps a whole number in a REAL column as an integer
            // when it can.
            OldValue::Integer(value) if *ty == Type::FLOAT8 => {
                (*value as f64).to_sql_checked(ty, out)
            }
            OldValue::Integer(value) => value.to_sql_checked(ty, out),
            OldValue::Real(value) => value.to_sql_checked(ty, out),
            OldValue::Text(value) => value.to_sql_checked(ty, out),
            OldValue::Blob(value) => value.to_sql_checked(ty, out),
        }
    }

    fn accepts(_: &Type) -> bool {
        true
    }

    to_sql_checked!();
}

/// The file a store is imported from. A second import with the same path
/// and size is refused.
pub struct ImportSource {
    pub path: String,
    pub size_bytes: i64,
}

/// The new team and the service invitation whose user will own it.
pub struct ImportedTeam {
    pub team_id: TeamId,
    pub invitation: InvitationCode,
    /// The database already held a push signing key other than the old
    /// store's, and kept it. Browsers subscribed with the old key, so the
    /// imported push subscriptions do not work until they subscribe again.
    pub push_key_differs: bool,
}

#[derive(Debug, Error)]
pub enum ImportError {
    #[error("a team was already imported from {path} at its current size")]
    AlreadyImported { path: String },

    #[error("internal error")]
    Internal(#[from] anyhow::Error),
}

#[derive(Debug, Error)]
pub enum ClaimError {
    #[error("team {team_id} is not an imported team that no one has claimed")]
    NotClaimable { team_id: String },

    #[error("internal error")]
    Internal(#[from] anyhow::Error),
}

/// Writes rows into the import's transaction.
pub struct Importer<'a> {
    tx: &'a Transaction<'a>,
    team_id: &'a TeamId,
    key: TeamKey,
    push_key_differs: Cell<bool>,
}

impl Importer<'_> {
    /// Copies `rows` of `table`. Each row holds one value for each of
    /// `table.columns`, in that order.
    pub async fn insert_rows(
        &self,
        table: &OldTable,
        rows: &[Vec<OldValue>],
    ) -> Result<(), anyhow::Error> {
        let statement = self
            .tx
            .prepare(&table.insert_sql())
            .await
            .with_context(|| format!("failed to prepare the insert into {}", table.name))?;
        let team = self.team_id.as_str();
        for row in rows {
            anyhow::ensure!(
                row.len() == table.columns.len(),
                "a row of {} has {} values, not {}",
                table.name,
                row.len(),
                table.columns.len()
            );
            let sealed_row = self.seal_row(table, row)?;
            let row = sealed_row.as_deref().unwrap_or(row);
            let mut params: Vec<&(dyn ToSql + Sync)> = Vec::with_capacity(row.len() + 2);
            if let Target::Team { user_column } = table.target {
                params.push(&team);
                params.extend(row.iter().map(|value| value as &(dyn ToSql + Sync)));
                if user_column.is_some() {
                    params.push(&IMPORTED_OWNER);
                }
            } else {
                params.extend(row.iter().map(|value| value as &(dyn ToSql + Sync)));
            }
            self.tx
                .execute(&statement, &params)
                .await
                .with_context(|| format!("failed to copy a row into {}", table.name))?;
            if let Target::PushKey = table.target {
                self.check_push_key(row).await?;
            }
        }
        Ok(())
    }

    /// `row` with each of the table's `SEALED_COLUMNS` sealed, or None when
    /// the table has none.
    fn seal_row(
        &self,
        table: &OldTable,
        row: &[OldValue],
    ) -> Result<Option<Vec<OldValue>>, anyhow::Error> {
        let Some((_, sealed_columns)) = SEALED_COLUMNS.iter().find(|(name, _)| *name == table.name)
        else {
            return Ok(None);
        };
        let position = |column: &str| table.columns.iter().position(|name| *name == column);
        let name = match position("name").map(|index| &row[index]) {
            Some(OldValue::Text(name)) => name,
            _ => anyhow::bail!("a row of {} has no text name", table.name),
        };
        let mut sealed_row = row.to_vec();
        for column in *sealed_columns {
            let index = position(column)
                .with_context(|| format!("{} has no column {column}", table.name))?;
            sealed_row[index] = match &row[index] {
                OldValue::Null => OldValue::Null,
                OldValue::Text(value) => {
                    let at = SealedAt {
                        table: table.name,
                        column,
                        row: name,
                    };
                    OldValue::Blob(seal_value(&self.key, at, value)?)
                }
                _ => anyhow::bail!("{}.{column} of {name} is not text", table.name),
            };
        }
        Ok(Some(sealed_row))
    }

    /// Notes when the stored push key is not the old store's `row`, because
    /// the insert kept a key already stored.
    async fn check_push_key(&self, row: &[OldValue]) -> Result<(), anyhow::Error> {
        let OldValue::Blob(old_key) = &row[1] else {
            anyhow::bail!("the old store's push key is not a blob");
        };
        let stored: Vec<u8> = self
            .tx
            .query_one("SELECT pkcs8 FROM push_key WHERE id = 1", &[])
            .await
            .context("failed to read the push key")?
            .try_get(0)
            .context("failed to read the push key")?;
        if &stored != old_key {
            self.push_key_differs.set(true);
        }
        Ok(())
    }
}

impl Directory {
    /// Creates a team, records `source` in `imports`, lets `copy` write the
    /// old store's rows through an `Importer`, moves each identity sequence
    /// past the copied ids, and creates a service invitation for the team,
    /// all in one transaction. Nothing is written when any step fails. The
    /// importer seals secret values and MCP server tokens with the new
    /// team's key, derived from `master_key`.
    pub async fn import_store<F>(
        &self,
        master_key: &MasterKey,
        source: &ImportSource,
        copy: F,
    ) -> Result<ImportedTeam, ImportError>
    where
        F: AsyncFnOnce(&Importer<'_>) -> Result<(), anyhow::Error>,
    {
        let mut client = self
            .pool()
            .get()
            .await
            .context("failed to take a database connection")?;
        let tx = client
            .transaction()
            .await
            .context("failed to begin transaction")?;
        let team_id =
            TeamId::trusted(uuid::Uuid::new_v4().to_string()).context("a new team id is empty")?;
        tx.execute(
            "SELECT set_config('app.team_id', $1, true)",
            &[&team_id.as_str()],
        )
        .await
        .context("failed to set the transaction's team")?;
        tx.execute(
            "INSERT INTO teams (id, name) VALUES ($1, $2)",
            &[&team_id.as_str(), &IMPORTED_TEAM_NAME],
        )
        .await
        .context("failed to add the team")?;
        let now = now_secs();
        // A second import of the same file waits here for the first to
        // commit, and then inserts nothing.
        let recorded = tx
            .execute(
                "INSERT INTO imports (path, size_bytes, team_id, imported_at_secs)
                 VALUES ($1, $2, $3, $4) ON CONFLICT (path, size_bytes) DO NOTHING",
                &[&source.path, &source.size_bytes, &team_id.as_str(), &now],
            )
            .await
            .context("failed to record the import")?;
        if recorded == 0 {
            return Err(ImportError::AlreadyImported {
                path: source.path.clone(),
            });
        }
        let importer = Importer {
            tx: &tx,
            team_id: &team_id,
            key: TeamKey::derive(master_key, team_id.as_str()),
            push_key_differs: Cell::new(false),
        };
        copy(&importer).await?;
        let push_key_differs = importer.push_key_differs.get();
        for (table, column) in IDENTITY_COLUMNS {
            // The sequences serve every team, and this transaction sees only
            // its own team's rows, so the sequence moves to the larger of its
            // next value and the largest copied id.
            tx.execute(
                &format!(
                    "SELECT setval(pg_get_serial_sequence('{table}', '{column}'),
                       GREATEST(nextval(pg_get_serial_sequence('{table}', '{column}')),
                                (SELECT COALESCE(max({column}), 0) FROM {table})))"
                ),
                &[],
            )
            .await
            .with_context(|| format!("failed to move the sequence of {table}.{column}"))?;
        }
        let invitation = insert_service_invitation(&tx, Some(&team_id), INVITATION_DAYS).await?;
        tx.commit().await.context("failed to commit the import")?;
        Ok(ImportedTeam {
            team_id,
            invitation,
            push_key_differs,
        })
    }
}

/// Makes `user_id` the user of an imported team that no one has claimed: the
/// team becomes their personal team, and every row that names
/// `IMPORTED_OWNER` names them instead. It runs in `tx`, so a first sign-in
/// can claim the team in the transaction that creates the user. It sets
/// `app.team_id` to the team for the rest of `tx`.
pub async fn claim_imported_team(
    tx: &Transaction<'_>,
    team_id: &TeamId,
    user_id: &str,
) -> Result<(), ClaimError> {
    tx.execute(
        "SELECT set_config('app.team_id', $1, true)",
        &[&team_id.as_str()],
    )
    .await
    .context("failed to set the transaction's team")?;
    let claimed = tx
        .execute(
            "UPDATE teams SET personal_of = $2
             WHERE id = $1 AND personal_of IS NULL
               AND EXISTS (SELECT 1 FROM imports WHERE team_id = $1)",
            &[&team_id.as_str(), &user_id],
        )
        .await
        .context("failed to set the team's user")?;
    if claimed != 1 {
        return Err(ClaimError::NotClaimable {
            team_id: team_id.as_str().to_string(),
        });
    }
    for (table, column) in [
        ("sessions", "created_by"),
        ("push_subscriptions", "user_id"),
        ("reader", "user_id"),
    ] {
        tx.execute(
            &format!("UPDATE {table} SET {column} = $1 WHERE {column} = $2"),
            &[&user_id, &IMPORTED_OWNER],
        )
        .await
        .with_context(|| format!("failed to replace the imported owner in {table}"))?;
    }
    Ok(())
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::team_store::ProviderIdentity;
    use crate::team_store::SignInOutcome;
    use crate::team_store::TeamStore;
    use crate::testing::MigratedDatabase;
    use crate::testing::migrated_database;
    use crate::testing::test_master_key;

    fn table(name: &str) -> &'static OldTable {
        OLD_TABLES
            .iter()
            .find(|table| table.name == name)
            .expect("the table is listed")
    }

    fn text(value: &str) -> OldValue {
        OldValue::Text(value.to_string())
    }

    fn source(path: &str) -> ImportSource {
        ImportSource {
            path: path.to_string(),
            size_bytes: 4096,
        }
    }

    async fn import_owned_rows(directory: &Directory) -> TeamId {
        let session = vec![
            text("s1"),
            text("alpha"),
            OldValue::Null,
            OldValue::Null,
            text("/w"),
            text("m"),
            OldValue::Null,
            text("read_write"),
            text("*"),
            text(""),
            text("idle"),
            OldValue::Integer(0),
            OldValue::Null,
            OldValue::Null,
            text("s1"),
            OldValue::Null,
            OldValue::Null,
            OldValue::Null,
        ];
        let subscription = vec![
            text("https://push.example/1"),
            text("k"),
            text("a"),
            text("https://bosun.example"),
            OldValue::Integer(0),
        ];
        directory
            .import_store(
                &test_master_key(),
                &source("/data/store.db"),
                async |importer| {
                    importer.insert_rows(table("sessions"), &[session]).await?;
                    importer
                        .insert_rows(table("push_subscriptions"), &[subscription])
                        .await?;
                    importer
                        .insert_rows(table("reader"), &[vec![OldValue::Integer(7)]])
                        .await?;
                    Ok(())
                },
            )
            .await
            .unwrap()
            .team_id
    }

    #[test]
    fn an_insert_names_the_team_the_columns_and_the_user_column() {
        assert_eq!(
            table("reader").insert_sql(),
            "INSERT INTO reader (team_id, seen_at_ms, user_id) VALUES ($1, $2, $3)"
        );
        assert_eq!(
            table("push_key").insert_sql(),
            "INSERT INTO push_key (id, pkcs8) VALUES ($1, $2) ON CONFLICT (id) DO NOTHING"
        );
    }

    #[tokio::test]
    async fn a_second_import_of_the_same_path_and_size_is_refused_and_writes_nothing() {
        let database = migrated_database().await;
        let directory = Directory::new(database.pool.clone());
        directory
            .import_store(&test_master_key(), &source("/data/store.db"), async |_| {
                Ok(())
            })
            .await
            .unwrap();
        let error = directory
            .import_store(&test_master_key(), &source("/data/store.db"), async |_| {
                Ok(())
            })
            .await
            .err()
            .expect("a second import must be refused");
        assert!(matches!(error, ImportError::AlreadyImported { .. }));
        assert_eq!(directory.teams().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_failed_copy_writes_nothing() {
        let database = migrated_database().await;
        let directory = Directory::new(database.pool.clone());
        let result = directory
            .import_store(&test_master_key(), &source("/data/store.db"), async |_| {
                anyhow::bail!("the old store could not be read")
            })
            .await;
        assert!(matches!(result, Err(ImportError::Internal(_))));
        assert!(directory.teams().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_import_seals_secret_values_and_mcp_tokens() {
        let database = migrated_database().await;
        let directory = Directory::new(database.pool.clone());
        let secret = vec![
            text("A_TOKEN"),
            text("value-aaaa"),
            OldValue::Integer(1),
            OldValue::Integer(1),
            OldValue::Null,
            OldValue::Integer(0),
        ];
        let server = vec![
            text("srv"),
            text("https://srv.example"),
            OldValue::Integer(1),
            text("oauth"),
            OldValue::Null,
            text("client-id"),
            text("client-secret"),
            text("access-token"),
            text("refresh-token"),
            OldValue::Null,
            OldValue::Null,
            OldValue::Integer(1),
            OldValue::Null,
            OldValue::Null,
        ];
        let team = directory
            .import_store(
                &test_master_key(),
                &source("/data/store.db"),
                async |importer| {
                    importer.insert_rows(table("secrets"), &[secret]).await?;
                    importer.insert_rows(table("mcp_servers"), &[server]).await
                },
            )
            .await
            .unwrap()
            .team_id;

        let server = crate::testing::connect_as_server(&database.database).await;
        let mut stored: Vec<Vec<u8>> = vec![
            server
                .query_one("SELECT value FROM secrets", &[])
                .await
                .unwrap()
                .get(0),
        ];
        let row = server
            .query_one(
                "SELECT bearer_token, oauth_client_secret, oauth_access_token,
                   oauth_refresh_token FROM mcp_servers",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(row.get::<_, Option<Vec<u8>>>(0), None);
        stored.extend((1..4).map(|index| row.get::<_, Vec<u8>>(index)));
        for plain in [
            "value-aaaa",
            "client-secret",
            "access-token",
            "refresh-token",
        ] {
            assert!(
                !stored
                    .iter()
                    .any(|bytes| bytes.windows(plain.len()).any(|w| w == plain.as_bytes())),
                "{plain} is stored plain"
            );
        }
        let store = TeamStore::for_team(database.pool.clone(), &test_master_key(), team);
        assert_eq!(
            store.secret_value("A_TOKEN").await.unwrap().as_deref(),
            Some("value-aaaa")
        );
        let loaded = store.load_mcp_server("srv").await.unwrap().unwrap();
        assert_eq!(loaded.bearer_token, None);
        assert_eq!(loaded.oauth_client_id.as_deref(), Some("client-id"));
        assert_eq!(loaded.oauth_client_secret.as_deref(), Some("client-secret"));
        assert_eq!(loaded.oauth_access_token.as_deref(), Some("access-token"));
        assert_eq!(loaded.oauth_refresh_token.as_deref(), Some("refresh-token"));
    }

    /// Claims `team` for `user_id` in a transaction of its own.
    async fn claim(
        database: &MigratedDatabase,
        team: &TeamId,
        user_id: &str,
    ) -> Result<(), ClaimError> {
        let mut client = database.pool.get().await.unwrap();
        let tx = client.transaction().await.unwrap();
        claim_imported_team(&tx, team, user_id).await?;
        tx.commit().await.unwrap();
        Ok(())
    }

    #[tokio::test]
    async fn claiming_an_imported_team_replaces_the_imported_owner() {
        let database = migrated_database().await;
        let directory = Directory::new(database.pool.clone());
        let team = import_owned_rows(&directory).await;

        claim(&database, &team, "user-7").await.unwrap();

        let personal_of: Option<String> = database
            .app
            .query_one(
                "SELECT personal_of FROM teams WHERE id = $1",
                &[&team.as_str()],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(personal_of.as_deref(), Some("user-7"));
        let store = TeamStore::for_team(database.pool.clone(), &test_master_key(), team.clone());
        let subscriptions = store.push_subscriptions().await.unwrap();
        assert_eq!(subscriptions.len(), 1);
        assert_eq!(subscriptions[0].user_id, "user-7");
        assert_eq!(store.reader_seen_at_ms("user-7").await.unwrap(), Some(7));
        assert_eq!(store.reader_seen_at_ms(IMPORTED_OWNER).await.unwrap(), None);
        let mut app = database.app;
        let tx = app.transaction().await.unwrap();
        tx.execute(
            "SELECT set_config('app.team_id', $1, true)",
            &[&team.as_str()],
        )
        .await
        .unwrap();
        let created_by: String = tx
            .query_one("SELECT created_by FROM sessions WHERE id = 's1'", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(created_by, "user-7");
    }

    #[tokio::test]
    async fn a_first_sign_in_with_an_imported_teams_invitation_owns_that_team() {
        let database = migrated_database().await;
        let directory = Directory::new(database.pool.clone());
        let imported = directory
            .import_store(
                &test_master_key(),
                &source("/data/store.db"),
                async |importer| {
                    importer
                        .insert_rows(table("reader"), &[vec![OldValue::Integer(7)]])
                        .await
                },
            )
            .await
            .unwrap();
        let identity = ProviderIdentity {
            provider: "corp".into(),
            subject: "sub-1".into(),
            email: None,
        };

        let outcome = directory
            .sign_in(&identity, Some(imported.invitation.as_str()), b"hash-1")
            .await
            .unwrap();

        let SignInOutcome::SignedIn { user_id } = outcome else {
            panic!("the first sign-in must succeed: {outcome:?}");
        };
        let teams = database
            .app
            .query("SELECT id, personal_of FROM teams", &[])
            .await
            .unwrap();
        assert_eq!(teams.len(), 1, "the imported team is the user's only team");
        assert_eq!(teams[0].get::<_, String>(0), imported.team_id.as_str());
        assert_eq!(teams[0].get::<_, Option<String>>(1), Some(user_id.clone()));
        let members = database
            .app
            .query("SELECT team_id, user_id, role FROM members", &[])
            .await
            .unwrap();
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].get::<_, String>(0), imported.team_id.as_str());
        assert_eq!(members[0].get::<_, String>(1), user_id);
        assert_eq!(members[0].get::<_, String>(2), "admin");
        let store =
            TeamStore::for_team(database.pool.clone(), &test_master_key(), imported.team_id);
        assert_eq!(store.reader_seen_at_ms(&user_id).await.unwrap(), Some(7));
        assert!(
            !directory
                .invitation_valid(imported.invitation.as_str())
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn only_an_imported_team_that_no_one_has_claimed_can_be_claimed() {
        let database = migrated_database().await;
        let directory = Directory::new(database.pool.clone());
        let unknown = TeamId::trusted("no-such-team".to_string()).unwrap();
        let not_imported = TeamId::trusted("default".to_string()).unwrap();
        directory
            .ensure_team(&not_imported, "default")
            .await
            .unwrap();
        let imported = import_owned_rows(&directory).await;
        claim(&database, &imported, "user-7").await.unwrap();

        for team in [&unknown, &not_imported, &imported] {
            let error = claim(&database, team, "user-8")
                .await
                .expect_err("the claim must be refused");
            assert!(
                matches!(error, ClaimError::NotClaimable { .. }),
                "{}: {error:?}",
                team.as_str()
            );
        }
        let store = TeamStore::for_team(database.pool.clone(), &test_master_key(), imported);
        assert_eq!(store.reader_seen_at_ms("user-7").await.unwrap(), Some(7));
    }

    async fn import_push_key(directory: &Directory, path: &str, key: &[u8]) -> bool {
        let row = vec![OldValue::Integer(1), OldValue::Blob(key.to_vec())];
        directory
            .import_store(&test_master_key(), &source(path), async |importer| {
                importer.insert_rows(table("push_key"), &[row]).await
            })
            .await
            .unwrap()
            .push_key_differs
    }

    #[tokio::test]
    async fn an_import_reports_a_different_push_key_already_stored_and_keeps_it() {
        let database = migrated_database().await;
        let directory = Directory::new(database.pool.clone());
        directory.keep_push_key(vec![9]).await.unwrap();

        assert!(import_push_key(&directory, "/data/store.db", &[1, 2]).await);
        assert_eq!(directory.keep_push_key(vec![3]).await.unwrap(), vec![9]);
    }

    #[tokio::test]
    async fn an_import_with_no_push_key_or_the_same_one_stored_reports_nothing() {
        let database = migrated_database().await;
        let directory = Directory::new(database.pool.clone());

        assert!(!import_push_key(&directory, "/data/first.db", &[1, 2]).await);
        assert!(!import_push_key(&directory, "/data/second.db", &[1, 2]).await);
        assert_eq!(directory.keep_push_key(vec![3]).await.unwrap(), vec![1, 2]);
    }
}
