//! A team's model connections and team models. A connection is an endpoint
//! the team sends model calls to, with its key sealed with the team's key. A
//! team model maps one of the operator's model slots to a connection and the
//! model name sent to it.

use std::fmt;

use anyhow::Context;
use bosun_common::seal::SealedAt;
use bosun_common::types::ReasoningEffort;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use tokio_postgres::Row;
use tokio_postgres::Transaction;
use tokio_postgres::error::SqlState;

use crate::store::StoreError;
use crate::team_store::TeamStore;
use crate::team_store::open_value;
use crate::team_store::seal_value;

/// One of a team's connections as a client sees it. The key is never part
/// of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConnectionInfo {
    pub name: String,
    /// The provider API the endpoint speaks, such as `anthropic`.
    pub kind: String,
    /// Empty for the kind's public API.
    pub base_url: String,
    pub label: String,
    pub created_by: String,
    pub created_at_secs: i64,
    pub updated_at_secs: i64,
    /// When a model call last used the connection, if one has.
    pub last_used_at_secs: Option<i64>,
    /// The slots whose team models use the connection, in order.
    pub used_by: Vec<String>,
}

/// What a write of a connection sets. A `key` of None keeps the stored key;
/// a new connection needs one.
pub struct ConnectionFields<'a> {
    pub kind: &'a str,
    pub base_url: &'a str,
    pub label: &'a str,
    pub key: Option<&'a str>,
}

/// A connection with its opened key, for a model call.
#[derive(Clone, PartialEq, Eq)]
pub struct Connection {
    pub name: String,
    pub kind: String,
    pub base_url: String,
    pub key: String,
}

impl fmt::Debug for Connection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connection")
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("base_url", &self.base_url)
            .finish_non_exhaustive()
    }
}

/// A team's choice for one slot. A price of None is unknown; a budget of
/// None comes from the slot's entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TeamModel {
    pub slot: String,
    pub connection: String,
    /// The model name sent to the connection's endpoint.
    pub model_name: String,
    pub price_input_per_mtok: Option<f64>,
    pub price_output_per_mtok: Option<f64>,
    pub max_output_tokens: Option<u32>,
    pub thinking_budget_tokens: Option<u32>,
    /// None sends no effort, so the provider's default applies.
    pub reasoning_effort: Option<ReasoningEffort>,
    pub updated_by: String,
    pub updated_at_secs: i64,
}

impl TeamStore {
    /// Every connection of the team by name, without its key.
    pub async fn list_connections(&self) -> Result<Vec<ConnectionInfo>, StoreError> {
        self.in_team(async |tx| {
            let rows = tx
                .query(&connection_info_query(""), &[])
                .await
                .context("failed to query the connections")?;
            rows.iter().map(connection_info_from_row).collect()
        })
        .await
    }

    /// Stores connection `name`, or changes the one the team has, and
    /// returns it as a client sees it. A change without a key keeps the
    /// stored key and may change only the label. A new connection, or a
    /// change of kind or base URL, without a key fails with
    /// `ConnectionKeyMissing` and writes nothing, so a stored key is never
    /// sent to an endpoint chosen by someone who did not know it.
    pub async fn set_connection(
        &self,
        name: &str,
        fields: &ConnectionFields<'_>,
        by: &str,
        now_secs: i64,
    ) -> Result<ConnectionInfo, StoreError> {
        let sealed = fields
            .key
            .map(|key| seal_value(&self.key, connection_key_at(name), key))
            .transpose()?;
        self.in_team_write(async |tx| {
            match &sealed {
                Some(sealed) => {
                    tx.execute(
                        "INSERT INTO model_connections (team_id, name, kind, base_url, label,
                           key, created_by, created_at_secs, updated_at_secs)
                         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $8)
                         ON CONFLICT (team_id, name) DO UPDATE SET
                           kind = excluded.kind,
                           base_url = excluded.base_url,
                           label = excluded.label,
                           key = excluded.key,
                           updated_at_secs = excluded.updated_at_secs",
                        &[
                            &self.team(),
                            &name,
                            &fields.kind,
                            &fields.base_url,
                            &fields.label,
                            sealed,
                            &by,
                            &now_secs,
                        ],
                    )
                    .await
                    .context("failed to store the connection")?;
                }
                None => {
                    let updated = tx
                        .execute(
                            "UPDATE model_connections
                             SET label = $4, updated_at_secs = $5
                             WHERE name = $1 AND kind = $2 AND base_url = $3",
                            &[
                                &name,
                                &fields.kind,
                                &fields.base_url,
                                &fields.label,
                                &now_secs,
                            ],
                        )
                        .await
                        .context("failed to change the connection")?;
                    if updated == 0 {
                        return Err(anyhow::Error::new(StoreError::ConnectionKeyMissing {
                            name: name.to_string(),
                        }));
                    }
                }
            }
            let row = tx
                .query_one(&connection_info_query("WHERE c.name = $1"), &[&name])
                .await
                .context("failed to read the stored connection")?;
            connection_info_from_row(&row)
        })
        .await
    }

    /// Removes connection `name`. It fails with `ConnectionInUse`, and
    /// changes nothing, while a team model uses it.
    pub async fn delete_connection(&self, name: &str) -> Result<(), StoreError> {
        self.in_team_write(async |tx| {
            let slots = slots_using(tx, name).await?;
            if !slots.is_empty() {
                return Err(anyhow::Error::new(StoreError::ConnectionInUse {
                    name: name.to_string(),
                    slots,
                }));
            }
            let deleted = tx
                .execute("DELETE FROM model_connections WHERE name = $1", &[&name])
                .await
                .context("failed to delete the connection")?;
            if deleted == 0 {
                return Err(anyhow::Error::new(StoreError::ConnectionNotFound {
                    name: name.to_string(),
                }));
            }
            Ok(())
        })
        .await
    }

    /// Connection `name` with its key, or None when the team has none.
    pub async fn connection(&self, name: &str) -> Result<Option<Connection>, StoreError> {
        self.in_team(async |tx| {
            let Some(row) = tx
                .query_opt(
                    "SELECT kind, base_url, key FROM model_connections WHERE name = $1",
                    &[&name],
                )
                .await
                .context("failed to query the connection")?
            else {
                return Ok(None);
            };
            let sealed: Vec<u8> = row.try_get("key").context("failed to read the key")?;
            Ok(Some(Connection {
                name: name.to_string(),
                kind: row.try_get("kind")?,
                base_url: row.try_get("base_url")?,
                key: open_value(&self.key, connection_key_at(name), sealed)?,
            }))
        })
        .await
    }

    /// The team model for `slot`, or None when the team has none.
    pub async fn team_model(&self, slot: &str) -> Result<Option<TeamModel>, StoreError> {
        self.in_team(async |tx| {
            let row = tx
                .query_opt(&format!("{TEAM_MODEL_COLUMNS} WHERE slot = $1"), &[&slot])
                .await
                .context("failed to query the team model")?;
            row.as_ref().map(team_model_from_row).transpose()
        })
        .await
    }

    /// Every team model of the team by slot.
    pub async fn list_team_models(&self) -> Result<Vec<TeamModel>, StoreError> {
        self.in_team(async |tx| {
            let rows = tx
                .query(
                    &format!("{TEAM_MODEL_COLUMNS} ORDER BY slot COLLATE \"C\""),
                    &[],
                )
                .await
                .context("failed to query the team models")?;
            rows.iter().map(team_model_from_row).collect()
        })
        .await
    }

    /// Stores the team model for `model.slot`, or replaces the one the team
    /// has. It fails with `ConnectionNotFound` when the team has no
    /// connection `model.connection`.
    pub async fn set_team_model(&self, model: &TeamModel) -> Result<(), StoreError> {
        self.in_team_write(async |tx| {
            // The foreign key refuses a connection the team does not have,
            // also one removed by a concurrent request.
            tx.execute(
                "INSERT INTO team_models (team_id, slot, connection, model_name,
                   price_input_per_mtok, price_output_per_mtok, max_output_tokens,
                   thinking_budget_tokens, reasoning_effort, updated_by, updated_at_secs)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
                 ON CONFLICT (team_id, slot) DO UPDATE SET
                   connection = excluded.connection,
                   model_name = excluded.model_name,
                   price_input_per_mtok = excluded.price_input_per_mtok,
                   price_output_per_mtok = excluded.price_output_per_mtok,
                   max_output_tokens = excluded.max_output_tokens,
                   thinking_budget_tokens = excluded.thinking_budget_tokens,
                   reasoning_effort = excluded.reasoning_effort,
                   updated_by = excluded.updated_by,
                   updated_at_secs = excluded.updated_at_secs",
                &[
                    &self.team(),
                    &model.slot,
                    &model.connection,
                    &model.model_name,
                    &model.price_input_per_mtok,
                    &model.price_output_per_mtok,
                    &model.max_output_tokens.map(i64::from),
                    &model.thinking_budget_tokens.map(i64::from),
                    &model.reasoning_effort.map(ReasoningEffort::as_str),
                    &model.updated_by,
                    &model.updated_at_secs,
                ],
            )
            .await
            .map_err(|error| {
                if error.code() == Some(&SqlState::FOREIGN_KEY_VIOLATION) {
                    anyhow::Error::new(StoreError::ConnectionNotFound {
                        name: model.connection.clone(),
                    })
                } else {
                    anyhow::Error::new(error).context("failed to store the team model")
                }
            })?;
            Ok(())
        })
        .await
    }

    /// Removes the team model for `slot`, so the slot goes back to its
    /// default, and answers whether there was one. A slot without one is
    /// left as it is.
    pub async fn delete_team_model(&self, slot: &str) -> Result<bool, StoreError> {
        self.in_team_write(async |tx| {
            let deleted = tx
                .execute("DELETE FROM team_models WHERE slot = $1", &[&slot])
                .await
                .context("failed to delete the team model")?;
            Ok(deleted > 0)
        })
        .await
    }
}

/// Selects the columns `team_model_from_row` reads from `team_models`.
const TEAM_MODEL_COLUMNS: &str = "SELECT slot, connection, model_name, price_input_per_mtok,
       price_output_per_mtok, max_output_tokens, thinking_budget_tokens, reasoning_effort,
       updated_by, updated_at_secs
     FROM team_models";

/// Where a connection's key is sealed.
fn connection_key_at(name: &str) -> SealedAt<'_> {
    SealedAt {
        table: "model_connections",
        column: "key",
        row: name,
    }
}

/// The slots whose team models use connection `name`, in order.
async fn slots_using(tx: &Transaction<'_>, name: &str) -> Result<Vec<String>, anyhow::Error> {
    let rows = tx
        .query(
            "SELECT slot FROM team_models WHERE connection = $1 ORDER BY slot COLLATE \"C\"",
            &[&name],
        )
        .await
        .context("failed to query the team models of the connection")?;
    rows.iter().map(|row| Ok(row.try_get("slot")?)).collect()
}

/// Selects `ConnectionInfo` rows, in name order, filtered by `filter`, a
/// `WHERE` clause on `c` or nothing.
fn connection_info_query(filter: &str) -> String {
    format!(
        "SELECT c.name, c.kind, c.base_url, c.label, c.created_by, c.created_at_secs,
           c.updated_at_secs, c.last_used_at_secs,
           COALESCE(
             array_agg(m.slot ORDER BY m.slot COLLATE \"C\") FILTER (WHERE m.slot IS NOT NULL),
             '{{}}'
           ) AS used_by
         FROM model_connections c
         LEFT JOIN team_models m ON m.team_id = c.team_id AND m.connection = c.name
         {filter}
         GROUP BY c.team_id, c.name
         ORDER BY c.name COLLATE \"C\""
    )
}

fn connection_info_from_row(row: &Row) -> Result<ConnectionInfo, anyhow::Error> {
    Ok(ConnectionInfo {
        name: row.try_get("name")?,
        kind: row.try_get("kind")?,
        base_url: row.try_get("base_url")?,
        label: row.try_get("label")?,
        created_by: row.try_get("created_by")?,
        created_at_secs: row.try_get("created_at_secs")?,
        updated_at_secs: row.try_get("updated_at_secs")?,
        last_used_at_secs: row.try_get("last_used_at_secs")?,
        used_by: row.try_get("used_by")?,
    })
}

fn team_model_from_row(row: &Row) -> Result<TeamModel, anyhow::Error> {
    let budget = |column: &str| -> Result<Option<u32>, anyhow::Error> {
        row.try_get::<_, Option<i64>>(column)?
            .map(|n| u32::try_from(n).with_context(|| format!("{column} is out of range")))
            .transpose()
    };
    Ok(TeamModel {
        slot: row.try_get("slot")?,
        connection: row.try_get("connection")?,
        model_name: row.try_get("model_name")?,
        price_input_per_mtok: row.try_get("price_input_per_mtok")?,
        price_output_per_mtok: row.try_get("price_output_per_mtok")?,
        max_output_tokens: budget("max_output_tokens")?,
        thinking_budget_tokens: budget("thinking_budget_tokens")?,
        reasoning_effort: row
            .try_get::<_, Option<&str>>("reasoning_effort")?
            .map(|value| {
                ReasoningEffort::parse(value)
                    .with_context(|| format!("reasoning_effort {value} is not an effort"))
            })
            .transpose()?,
        updated_by: row.try_get("updated_by")?,
        updated_at_secs: row.try_get("updated_at_secs")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::team_store::TeamId;
    use crate::testing::TEST_TEAM;
    use crate::testing::TEST_USER;
    use crate::testing::connect_as_server;
    use crate::testing::migrated_database;
    use crate::testing::test_master_key;
    use crate::testing::test_store;

    const KEY: &str = "sk-connection-key";

    fn fields(key: Option<&str>) -> ConnectionFields<'_> {
        ConnectionFields {
            kind: "openai",
            base_url: "https://models.example/v1",
            label: "Proxy",
            key,
        }
    }

    fn team_model(slot: &str, connection: &str) -> TeamModel {
        TeamModel {
            slot: slot.to_string(),
            connection: connection.to_string(),
            model_name: "gpt-small".to_string(),
            price_input_per_mtok: Some(0.5),
            price_output_per_mtok: None,
            max_output_tokens: Some(4096),
            thinking_budget_tokens: None,
            reasoning_effort: None,
            updated_by: TEST_USER.to_string(),
            updated_at_secs: 300,
        }
    }

    #[tokio::test]
    async fn a_connection_is_listed_without_its_key_and_read_with_it() {
        let store = test_store().await;

        let stored = store
            .set_connection("proxy", &fields(Some(KEY)), TEST_USER, 100)
            .await
            .unwrap();

        let listed = store.list_connections().await.unwrap();
        assert_eq!(
            listed,
            [ConnectionInfo {
                name: "proxy".into(),
                kind: "openai".into(),
                base_url: "https://models.example/v1".into(),
                label: "Proxy".into(),
                created_by: TEST_USER.into(),
                created_at_secs: 100,
                updated_at_secs: 100,
                last_used_at_secs: None,
                used_by: Vec::new(),
            }]
        );
        assert_eq!(stored, listed[0]);
        assert!(!serde_json::to_string(&listed).unwrap().contains(KEY));
        let connection = store.connection("proxy").await.unwrap().unwrap();
        assert_eq!(connection.key, KEY);
        assert!(!format!("{connection:?}").contains(KEY));
        assert_eq!(store.connection("other").await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_connection_key_is_stored_sealed() {
        let store = test_store().await;
        store
            .set_connection("proxy", &fields(Some(KEY)), TEST_USER, 100)
            .await
            .unwrap();

        let server = connect_as_server(&store.database.database).await;
        let stored: Vec<u8> = server
            .query_one("SELECT key FROM model_connections", &[])
            .await
            .unwrap()
            .get(0);

        assert!(!stored.windows(KEY.len()).any(|w| w == KEY.as_bytes()));
    }

    #[tokio::test]
    async fn an_update_without_a_key_keeps_the_old_key() {
        let store = test_store().await;
        store
            .set_connection("proxy", &fields(Some(KEY)), TEST_USER, 100)
            .await
            .unwrap();

        let changed = ConnectionFields {
            label: "Renamed",
            ..fields(None)
        };
        let stored = store
            .set_connection("proxy", &changed, "user-2", 200)
            .await
            .unwrap();

        assert_eq!(
            (
                stored.label.as_str(),
                stored.created_by.as_str(),
                stored.created_at_secs,
                stored.updated_at_secs,
            ),
            ("Renamed", TEST_USER, 100, 200)
        );
        assert_eq!(store.connection("proxy").await.unwrap().unwrap().key, KEY);
    }

    #[tokio::test]
    async fn an_update_of_the_kind_or_base_url_without_a_key_is_refused() {
        let store = test_store().await;
        let stored = store
            .set_connection("proxy", &fields(Some(KEY)), TEST_USER, 100)
            .await
            .unwrap();

        for changed in [
            ConnectionFields {
                kind: "anthropic",
                ..fields(None)
            },
            ConnectionFields {
                base_url: "https://elsewhere.example/v1",
                ..fields(None)
            },
        ] {
            let error = store
                .set_connection("proxy", &changed, TEST_USER, 200)
                .await
                .unwrap_err();
            assert!(matches!(error, StoreError::ConnectionKeyMissing { name } if name == "proxy"));
        }
        assert_eq!(store.list_connections().await.unwrap(), [stored]);
    }

    #[tokio::test]
    async fn an_update_with_a_key_replaces_the_key() {
        let store = test_store().await;
        store
            .set_connection("proxy", &fields(Some(KEY)), TEST_USER, 100)
            .await
            .unwrap();

        store
            .set_connection("proxy", &fields(Some("sk-new-key")), TEST_USER, 200)
            .await
            .unwrap();

        assert_eq!(
            store.connection("proxy").await.unwrap().unwrap().key,
            "sk-new-key"
        );
        assert_eq!(store.list_connections().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_new_connection_without_a_key_is_refused() {
        let store = test_store().await;

        let error = store
            .set_connection("proxy", &fields(None), TEST_USER, 100)
            .await
            .unwrap_err();

        assert!(matches!(error, StoreError::ConnectionKeyMissing { name } if name == "proxy"));
        assert!(store.list_connections().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn deleting_a_connection_a_team_model_uses_fails_and_changes_nothing() {
        let store = test_store().await;
        store
            .set_connection("proxy", &fields(Some(KEY)), TEST_USER, 100)
            .await
            .unwrap();
        store
            .set_team_model(&team_model("strong", "proxy"))
            .await
            .unwrap();
        store
            .set_team_model(&team_model("flash", "proxy"))
            .await
            .unwrap();

        let error = store.delete_connection("proxy").await.unwrap_err();

        assert!(matches!(
            error,
            StoreError::ConnectionInUse { name, slots }
                if name == "proxy" && slots == ["flash", "strong"]
        ));
        assert_eq!(store.connection("proxy").await.unwrap().unwrap().key, KEY);
        assert_eq!(store.list_team_models().await.unwrap().len(), 2);
        assert_eq!(
            store.list_connections().await.unwrap()[0].used_by,
            ["flash", "strong"]
        );
    }

    #[tokio::test]
    async fn an_unused_connection_is_deleted_once() {
        let store = test_store().await;
        store
            .set_connection("proxy", &fields(Some(KEY)), TEST_USER, 100)
            .await
            .unwrap();

        store.delete_connection("proxy").await.unwrap();

        assert_eq!(store.connection("proxy").await.unwrap(), None);
        let error = store.delete_connection("proxy").await.unwrap_err();
        assert!(matches!(error, StoreError::ConnectionNotFound { name } if name == "proxy"));
    }

    #[tokio::test]
    async fn a_team_model_is_set_replaced_listed_and_deleted() {
        let store = test_store().await;
        store
            .set_connection("proxy", &fields(Some(KEY)), TEST_USER, 100)
            .await
            .unwrap();
        store
            .set_connection("other", &fields(Some(KEY)), TEST_USER, 100)
            .await
            .unwrap();
        store
            .set_team_model(&team_model("flash", "proxy"))
            .await
            .unwrap();

        let replacement = TeamModel {
            connection: "other".into(),
            model_name: "gpt-large".into(),
            price_output_per_mtok: Some(2.0),
            thinking_budget_tokens: Some(1024),
            updated_at_secs: 400,
            ..team_model("flash", "proxy")
        };
        store.set_team_model(&replacement).await.unwrap();
        store
            .set_team_model(&team_model("strong", "proxy"))
            .await
            .unwrap();

        assert_eq!(
            store.list_team_models().await.unwrap(),
            [replacement, team_model("strong", "proxy")]
        );
        assert!(store.delete_team_model("flash").await.unwrap());
        assert!(!store.delete_team_model("flash").await.unwrap());
        assert_eq!(
            store.list_team_models().await.unwrap(),
            [team_model("strong", "proxy")]
        );
    }

    #[tokio::test]
    async fn a_team_model_on_an_unknown_connection_is_refused() {
        let store = test_store().await;

        let error = store
            .set_team_model(&team_model("flash", "missing"))
            .await
            .unwrap_err();

        assert!(matches!(error, StoreError::ConnectionNotFound { name } if name == "missing"));
        assert!(store.list_team_models().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_team_model_is_read_by_its_slot() {
        let store = test_store().await;
        store
            .set_connection("proxy", &fields(Some(KEY)), TEST_USER, 100)
            .await
            .unwrap();
        store
            .set_team_model(&team_model("flash", "proxy"))
            .await
            .unwrap();

        assert_eq!(
            store.team_model("flash").await.unwrap(),
            Some(team_model("flash", "proxy"))
        );
        assert_eq!(store.team_model("main").await.unwrap(), None);
    }

    #[tokio::test]
    async fn team_b_reads_none_of_team_as_connections_or_team_models() {
        let database = migrated_database().await;
        let team = |id: &str| TeamId::trusted(id.to_string()).unwrap();
        let a = TeamStore::for_team(database.pool.clone(), &test_master_key(), team(TEST_TEAM));
        let b = TeamStore::for_team(database.pool.clone(), &test_master_key(), team("team-b"));
        a.set_connection("proxy", &fields(Some(KEY)), TEST_USER, 100)
            .await
            .unwrap();
        a.set_team_model(&team_model("flash", "proxy"))
            .await
            .unwrap();

        assert!(b.list_connections().await.unwrap().is_empty());
        assert_eq!(b.connection("proxy").await.unwrap(), None);
        assert!(b.list_team_models().await.unwrap().is_empty());
        let error = b
            .set_team_model(&team_model("flash", "proxy"))
            .await
            .unwrap_err();
        assert!(matches!(error, StoreError::ConnectionNotFound { .. }));
        let error = b
            .set_connection("proxy", &fields(None), TEST_USER, 200)
            .await
            .unwrap_err();
        assert!(matches!(error, StoreError::ConnectionKeyMissing { .. }));
        assert!(matches!(
            b.delete_connection("proxy").await.unwrap_err(),
            StoreError::ConnectionNotFound { .. }
        ));
        assert_eq!(a.connection("proxy").await.unwrap().unwrap().key, KEY);
        assert_eq!(a.list_team_models().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_connection_key_moved_to_another_connection_does_not_open() {
        let store = test_store().await;
        store
            .set_connection("proxy", &fields(Some(KEY)), TEST_USER, 100)
            .await
            .unwrap();
        store
            .set_connection("other", &fields(Some("sk-other")), TEST_USER, 100)
            .await
            .unwrap();
        store
            .execute(
                "UPDATE model_connections
                 SET key = (SELECT key FROM model_connections WHERE name = 'proxy')
                 WHERE name = 'other'",
                &[],
            )
            .await;

        assert!(store.connection("other").await.is_err());
    }
}
