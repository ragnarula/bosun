//! Connections to the store's Postgres database.

use anyhow::Context;
use anyhow::anyhow;
use deadpool_postgres::Manager;
use deadpool_postgres::Pool;
use tokio_postgres::Client;
use tokio_postgres::Config;
use tokio_postgres::NoTls;
use tracing::warn;

use crate::store::StoreError;

/// A pool of connections to the database at `url`. It connects on first use,
/// so a wrong URL fails the first query, not this call.
pub fn pool(url: &str) -> Result<Pool, StoreError> {
    let config: Config = url.parse().context("failed to parse the database URL")?;
    let pool = Pool::builder(Manager::new(config, NoTls))
        .build()
        .context("failed to build the database pool")?;
    Ok(pool)
}

/// One connection to the database at `url`. Dropping the client closes it.
pub async fn connect(url: &str) -> Result<Client, StoreError> {
    let (client, connection) = tokio_postgres::connect(url, NoTls)
        .await
        .context("failed to connect to the database")?;
    tokio::spawn(async move {
        if let Err(error) = connection.await {
            warn!(error = %error, "database connection failed");
        }
    });
    Ok(client)
}

/// Refuses a connection whose role is a superuser or has `BYPASSRLS`.
/// Row-level security does not apply to such a role, so every team would
/// read every other team's rows.
pub async fn check_app_role(client: &Client) -> Result<(), StoreError> {
    let bypasses: bool = client
        .query_one(
            "SELECT rolsuper OR rolbypassrls FROM pg_roles WHERE rolname = current_user",
            &[],
        )
        .await
        .context("failed to read the database role")?
        .try_get(0)
        .context("failed to read the database role")?;
    if bypasses {
        return Err(
            anyhow!("the database role is a superuser or bypasses row-level security").into(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::connect_as_server;
    use crate::testing::migrated_database;

    #[tokio::test]
    async fn a_role_that_bypasses_row_level_security_is_refused() {
        let database = migrated_database().await;
        let server = connect_as_server(&database.database).await;
        assert!(check_app_role(&server).await.is_err());
        assert!(check_app_role(&database.app).await.is_ok());
    }
}
