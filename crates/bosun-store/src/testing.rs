//! A migrated test database and a connection to it as `bosun_app`.

use std::ops::Deref;

use bosun_common::seal::MASTER_KEY_BYTES;
use bosun_common::seal::MasterKey;
use bosun_test_support::TestDatabase;
use bosun_test_support::test_database;
use deadpool_postgres::Manager;
use deadpool_postgres::Pool;
use tokio_postgres::Client;
use tokio_postgres::Config;
use tokio_postgres::NoTls;
use tokio_postgres::config::Host;
use tokio_postgres::types::ToSql;

use crate::auth_token::token_hash;
use crate::migrate::migrate;
use crate::team_store::Directory;
use crate::team_store::TeamId;
use crate::team_store::TeamStore;

const APP_ROLE: &str = "bosun_app";
// The role is shared by every database on the server, so this is also the
// password deploy/dev/postgres-init.sql gives it: tests and a dev control
// plane on one server both keep working.
const APP_PASSWORD: &str = "bosun";

/// The team `test_store` reads and writes.
pub const TEST_TEAM: &str = "team-a";

/// The master key every test store derives its team key from.
pub fn test_master_key() -> MasterKey {
    MasterKey::new([7; MASTER_KEY_BYTES])
}

/// A user for the store methods that name one, such as `create_session`.
pub const TEST_USER: &str = "user-1";

/// A test database with every migration applied. `app` and every connection
/// of `pool` connect as `bosun_app`, which is not a superuser and owns no
/// table, so row-level security applies to them. Dropping it drops the
/// database.
pub struct MigratedDatabase {
    pub database: TestDatabase,
    pub app: Client,
    pub pool: Pool,
}

pub async fn migrated_database() -> MigratedDatabase {
    let database = test_database().await;
    let mut server = connect_as_server(&database).await;
    migrate(&mut server).await.expect("migrations must apply");
    set_app_password(&mut server).await;
    let app = connect(app_config(&database)).await;
    let pool = app_pool(&database);
    MigratedDatabase {
        database,
        app,
        pool,
    }
}

/// A `TeamStore` for `TEST_TEAM` on a migrated database of its own.
/// Dropping it drops the database.
pub struct TestStore {
    pub store: TeamStore,
    pub database: MigratedDatabase,
}

impl Deref for TestStore {
    type Target = TeamStore;

    fn deref(&self) -> &TeamStore {
        &self.store
    }
}

impl TestStore {
    /// Runs `sql` with `params` in a write transaction of the store's team,
    /// as the store's own writes run, for rows no store method writes.
    /// `current_setting('app.team_id')` in `sql` is the team's id.
    pub async fn execute(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) {
        self.store
            .in_team_write(async |tx| Ok(tx.execute(sql, params).await?))
            .await
            .expect("the test statement must run");
    }
}

/// `test_store`'s team is in the teams table, so `Directory::teams` lists it.
pub async fn test_store() -> TestStore {
    let database = migrated_database().await;
    let team = TeamId::trusted(TEST_TEAM.to_string()).expect("the test team is not empty");
    Directory::new(database.pool.clone())
        .ensure_team(&team, TEST_TEAM)
        .await
        .expect("the test team must be added");
    TestStore {
        store: TeamStore::for_team(database.pool.clone(), &test_master_key(), team),
        database,
    }
}

/// Makes `user_id` a user whose personal team is `team_id`, as a first
/// sign-in does: the user, the team, an admin `members` row, and the sign-in
/// token `token`, which a test sends in the `bosun_session` cookie. A user
/// or team that exists is kept.
pub async fn signed_in_user(pool: &Pool, user_id: &str, team_id: &str, token: &str) {
    let client = pool.get().await.expect("a test database connection");
    client
        .execute(
            "INSERT INTO users (id, email, created_at_secs) VALUES ($1, NULL, 0)
             ON CONFLICT (id) DO NOTHING",
            &[&user_id],
        )
        .await
        .expect("the test user must be added");
    client
        .execute(
            "INSERT INTO teams (id, name, personal_of) VALUES ($1, $1, $2)
             ON CONFLICT (id) DO UPDATE SET personal_of = EXCLUDED.personal_of",
            &[&team_id, &user_id],
        )
        .await
        .expect("the test team must be added");
    client
        .execute(
            "INSERT INTO members (team_id, user_id, role) VALUES ($1, $2, 'admin')
             ON CONFLICT (team_id, user_id) DO NOTHING",
            &[&team_id, &user_id],
        )
        .await
        .expect("the test member must be added");
    let now = bosun_common::time::unix_secs(std::time::SystemTime::now());
    client
        .execute(
            "INSERT INTO auth_tokens (token_hash, user_id, created_at_secs, last_used_at_secs)
             VALUES ($1, $2, $3, $3)",
            &[&token_hash(token), &user_id, &now],
        )
        .await
        .expect("the test sign-in token must be added");
}

/// Enrols a node named `name` in `team_id`, as `bosun node --join` does,
/// and returns its node token. A node that is enrolled already is kept, and
/// its token is the same.
pub async fn enrol_test_node(pool: &Pool, team_id: &str, name: &str) -> String {
    let token = format!("node-token-{team_id}-{name}");
    pool.get()
        .await
        .expect("a test database connection")
        .execute(
            "INSERT INTO nodes (team_id, name, token_hash, enrolled_at_secs)
             VALUES ($1, $2, $3, 0)
             ON CONFLICT (team_id, name) DO NOTHING",
            &[&team_id, &name, &token_hash(&token)],
        )
        .await
        .expect("the test node must be enrolled");
    token
}

// Tests run at the same time on one server, and Postgres allows 100
// connections in all, so each test's pool stays small.
const TEST_POOL_SIZE: usize = 4;

/// A new pool of connections to the test database as `bosun_app`.
pub fn app_pool(database: &TestDatabase) -> Pool {
    Pool::builder(Manager::new(app_config(database), NoTls))
        .max_size(TEST_POOL_SIZE)
        .build()
        .expect("failed to build the test database pool")
}

/// The test database's connection settings with `bosun_app` as the user.
pub fn app_config(database: &TestDatabase) -> Config {
    let mut config: Config = database
        .url()
        .parse()
        .expect("test database URL must parse");
    config.user(APP_ROLE).password(APP_PASSWORD);
    config
}

/// `app_config` as a connection string, for a control plane's
/// `database_url`.
pub fn app_url(database: &TestDatabase) -> String {
    let config = app_config(database);
    let host = match config.get_hosts().first() {
        Some(Host::Tcp(host)) => host.clone(),
        Some(Host::Unix(path)) => path.display().to_string(),
        None => "localhost".to_string(),
    };
    let port = config.get_ports().first().copied().unwrap_or(5432);
    let dbname = config.get_dbname().unwrap_or_default();
    format!("host={host} port={port} user={APP_ROLE} password={APP_PASSWORD} dbname={dbname}")
}

/// Connects with the server credentials in the test database URL.
pub async fn connect_as_server(database: &TestDatabase) -> Client {
    connect(
        database
            .url()
            .parse()
            .expect("test database URL must parse"),
    )
    .await
}

// The role is shared by every database on the server, and two tests that
// alter it at the same time can fail with "tuple concurrently updated". The
// lock on pg_authid is held across the whole server, so the updates take
// turns.
async fn set_app_password(server: &mut Client) {
    let transaction = server.transaction().await.unwrap();
    transaction
        .batch_execute(&format!(
            "LOCK TABLE pg_catalog.pg_authid IN SHARE ROW EXCLUSIVE MODE;
             ALTER ROLE {APP_ROLE} PASSWORD '{APP_PASSWORD}';"
        ))
        .await
        .expect("failed to set the bosun_app password");
    transaction.commit().await.unwrap();
}

async fn connect(config: Config) -> Client {
    let (client, connection) = config
        .connect(NoTls)
        .await
        .expect("failed to connect to the test database");
    tokio::spawn(connection);
    client
}
