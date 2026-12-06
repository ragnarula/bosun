//! Test helpers shared across the workspace crate test suites.

use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use semver::Prerelease;
use semver::Version;
use tokio::net::TcpListener;
use tracing::subscriber::DefaultGuard;
use tracing_subscriber::fmt::format::FmtSpan;

/// A version strictly newer than `version`: the patch bumped and the
/// prerelease dropped, so a zero patch or a prerelease `version` cannot break
/// the arithmetic.
pub fn newer_than(version: &str) -> String {
    let mut parsed = Version::parse(version).expect("version must parse as semver");
    if parsed.patch == u64::MAX {
        parsed.minor += 1;
        parsed.patch = 0;
    } else {
        parsed.patch += 1;
    }
    parsed.pre = Prerelease::EMPTY;
    parsed.to_string()
}

/// A version strictly older than `version`: the patch dropped, or the
/// previous minor or major release when the patch is 0, with the prerelease
/// dropped. `0.0.0` falls back to a prerelease, which sorts below every
/// release.
pub fn older_than(version: &str) -> String {
    let mut parsed = Version::parse(version).expect("version must parse as semver");
    if parsed.patch > 0 {
        parsed.patch -= 1;
    } else if parsed.minor > 0 {
        parsed.minor -= 1;
    } else if parsed.major > 0 {
        parsed.major -= 1;
    } else {
        return "0.0.0-0".to_string();
    }
    parsed.pre = Prerelease::EMPTY;
    parsed.to_string()
}

/// Polls `condition` every 10ms until it returns true, failing the test after
/// 15 seconds. The deadline is generous because the workspace runs many test
/// binaries in parallel: a condition reached in milliseconds on an idle
/// machine can wait seconds behind multi-session chains and stub HTTP servers
/// on a loaded one.
pub async fn wait_for<F, Fut>(what: &str, mut condition: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        if condition().await {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Every log line and span this thread writes while it is kept, at TRACE
/// level, with each span's fields as it opens and closes. A test on a
/// current-thread runtime also captures the lines of the tasks it spawns,
/// because they run on its thread. A multi-thread runtime captures nothing
/// from its workers, so a test that uses this must run on the current-thread
/// runtime and must also assert one line it expects to see.
pub struct CapturedLogs {
    buffer: Arc<Mutex<Vec<u8>>>,
    _guard: DefaultGuard,
}

impl CapturedLogs {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.buffer.lock().unwrap()).into_owned()
    }
}

/// Starts capturing this thread's logs. See [`CapturedLogs`].
pub fn capture_logs() -> CapturedLogs {
    let buffer = Arc::new(Mutex::new(Vec::new()));
    let writer = buffer.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_span_events(FmtSpan::FULL)
        .with_ansi(false)
        .with_writer(move || BufferWriter(writer.clone()))
        .finish();
    CapturedLogs {
        buffer,
        _guard: tracing::subscriber::set_default(subscriber),
    }
}

struct BufferWriter(Arc<Mutex<Vec<u8>>>);

impl io::Write for BufferWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Serves one `ok` response per connection until the listener is dropped.
pub async fn stub_backend() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                use tokio::io::AsyncReadExt;
                use tokio::io::AsyncWriteExt;
                let mut buf = [0u8; 4096];
                let mut read = 0;
                while let Ok(n) = stream.read(&mut buf[read..]).await {
                    if n == 0 {
                        break;
                    }
                    read += n;
                    if buf[..read].windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                    .await;
            });
        }
    });
    addr
}

/// Runs `git` in `dir`, asserting the command succeeds.
pub fn git_quiet(dir: &Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .status()
        .expect("failed to run git");
    assert!(status.success(), "git {args:?} failed");
}

/// Creates a git repository in `dir` with a fixed test identity.
pub fn init_repo(dir: &Path) {
    git_quiet(dir, &["init", "-q"]);
    git_quiet(dir, &["config", "user.name", "test"]);
    git_quiet(dir, &["config", "user.email", "test@example.com"]);
}

const TEST_DATABASE_URL_VAR: &str = "BOSUN_TEST_DATABASE_URL";

/// An empty Postgres database made for one test. Dropping it drops the
/// database.
pub struct TestDatabase {
    url: String,
    name: String,
}

impl TestDatabase {
    pub fn url(&self) -> &str {
        &self.url
    }
}

impl Drop for TestDatabase {
    // Drop cannot await, and it may run on a runtime thread where blocking on
    // that runtime panics, so the database is dropped from a new thread with
    // its own runtime.
    fn drop(&mut self) {
        let name = std::mem::take(&mut self.name);
        let result = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("failed to build a runtime to drop the test database")
                .block_on(async {
                    connect(&server_url())
                        .await
                        .batch_execute(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"))
                        .await
                })
        })
        .join();
        // A panic during an unwind aborts the process, which hides the
        // failure of the test that is unwinding.
        if !std::thread::panicking() {
            result
                .expect("dropping the test database panicked")
                .expect("failed to drop the test database");
        }
    }
}

/// Creates a database named `bosun_test_<random>` on the server in
/// `BOSUN_TEST_DATABASE_URL`, so each test has its own store.
pub async fn test_database() -> TestDatabase {
    let server_url = server_url();
    let name = format!("bosun_test_{}", uuid::Uuid::new_v4().simple());
    connect(&server_url)
        .await
        .batch_execute(&format!("CREATE DATABASE {name}"))
        .await
        .expect("failed to create the test database");
    TestDatabase {
        url: database_url(&server_url, &name),
        name,
    }
}

fn server_url() -> String {
    std::env::var(TEST_DATABASE_URL_VAR).unwrap_or_else(|_| {
        panic!("set {TEST_DATABASE_URL_VAR} to a Postgres server; see deploy/dev/README.md")
    })
}

async fn connect(url: &str) -> tokio_postgres::Client {
    let (client, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls)
        .await
        .unwrap_or_else(|e| panic!("failed to connect to {TEST_DATABASE_URL_VAR}: {e}"));
    tokio::spawn(connection);
    client
}

/// `url` with its database name replaced by `name`.
fn database_url(url: &str, name: &str) -> String {
    let authority_start = url.find("://").map_or(0, |i| i + 3);
    let (base, query) = match url.find('?') {
        Some(i) => url.split_at(i),
        None => (url, ""),
    };
    let authority_end = base[authority_start..]
        .find('/')
        .map_or(base.len(), |i| authority_start + i);
    format!("{}/{name}{query}", &base[..authority_end])
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn database_exists(name: &str) -> bool {
        let client = connect(&server_url()).await;
        let row = client
            .query_one(
                "SELECT count(*) FROM pg_database WHERE datname = $1",
                &[&name],
            )
            .await
            .unwrap();
        row.get::<_, i64>(0) == 1
    }

    fn database_name(url: &str) -> &str {
        url.rsplit('/').next().unwrap()
    }

    #[tokio::test]
    async fn concurrent_test_databases_are_different() {
        let (a, b) = tokio::join!(test_database(), test_database());
        assert_ne!(a.url(), b.url());
        assert!(database_exists(database_name(a.url())).await);
        assert!(database_exists(database_name(b.url())).await);
    }

    #[tokio::test]
    async fn dropping_a_test_database_removes_it() {
        let database = test_database().await;
        let name = database_name(database.url()).to_string();
        assert!(database_exists(&name).await);
        drop(database);
        assert!(!database_exists(&name).await);
    }

    #[test]
    fn database_url_replaces_the_database_name() {
        assert_eq!(
            database_url("postgres://u:p@127.0.0.1:5433/postgres", "bosun_test_x"),
            "postgres://u:p@127.0.0.1:5433/bosun_test_x"
        );
        assert_eq!(
            database_url(
                "postgres://u:p@host/postgres?sslmode=disable",
                "bosun_test_x"
            ),
            "postgres://u:p@host/bosun_test_x?sslmode=disable"
        );
        assert_eq!(
            database_url("postgres://u:p@host", "bosun_test_x"),
            "postgres://u:p@host/bosun_test_x"
        );
    }
}
