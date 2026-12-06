//! End-to-end tests: boot the control plane and a node over HTTPS with a
//! self-signed certificate, sign in as a user of one team, enrol the node in
//! the team with `bosun node --join`, clone a session on a local repo
//! through the team's session API, and stop it. A second test
//! spawns a dev session in an existing directory and checks the directory
//! survives a stop.
//!
//! Needs `git` on PATH and `BOSUN_TEST_DATABASE_URL`.
//!
//! Run with:
//!   cargo test -p bosun --test e2e -- --ignored --nocapture

use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use bosun_store::testing::MigratedDatabase;
use bosun_store::testing::app_url;
use bosun_store::testing::migrated_database;
use bosun_store::testing::signed_in_user;
use rcgen::BasicConstraints;
use rcgen::CertificateParams;
use rcgen::IsCa;
use rcgen::KeyPair;
use serde_json::Value;
use tokio::process::Child;
use tokio::process::Command;
use tokio::time::sleep;

const BOSUN: &str = env!("CARGO_BIN_EXE_bosun");

/// The team the signed-in test user works in.
const TEAM: &str = "team-a";

/// Writes a self-signed CA and a leaf certificate for `127.0.0.1`. Returns
/// the CA, leaf certificate, and leaf key paths.
fn write_tls_files(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::new(vec![]).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();

    let leaf_key = KeyPair::generate().unwrap();
    let mut leaf_params = CertificateParams::new(vec!["127.0.0.1".to_string()]).unwrap();
    leaf_params.is_ca = IsCa::NoCa;
    let leaf_cert = leaf_params.signed_by(&leaf_key, &ca_cert, &ca_key).unwrap();

    let ca_path = root.join("ca.pem");
    let cert_path = root.join("cert.pem");
    let key_path = root.join("key.pem");
    std::fs::write(&ca_path, ca_cert.pem()).unwrap();
    std::fs::write(&cert_path, leaf_cert.pem()).unwrap();
    std::fs::write(&key_path, leaf_key.serialize_pem()).unwrap();
    (ca_path, cert_path, key_path)
}

/// An HTTP client that trusts the test CA, so it can reach the HTTPS control
/// plane, and that is signed in as a user whose personal team is `TEAM`.
async fn test_client(ca_path: &Path, database: &MigratedDatabase) -> reqwest::Client {
    let token = "e2e-token";
    signed_in_user(&database.pool, "e2e-user", TEAM, token).await;
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::COOKIE,
        reqwest::header::HeaderValue::from_str(&format!("bosun_session={token}")).unwrap(),
    );
    let ca = std::fs::read(ca_path).unwrap();
    reqwest::Client::builder()
        .add_root_certificate(reqwest::Certificate::from_pem(&ca).unwrap())
        .default_headers(headers)
        .build()
        .unwrap()
}

/// Maps the team's slot `test` to a connection at an address nothing
/// answers on, which a session needs before it is created.
async fn map_test_model(client: &reqwest::Client, team_url: &str) {
    for (path, body) in [
        (
            "connections/e2e",
            serde_json::json!({
                "kind": "openai",
                "base_url": "http://127.0.0.1:1",
                "label": "e2e",
                "key": "x",
            }),
        ),
        (
            "models/test",
            serde_json::json!({ "connection": "e2e", "model_name": "test" }),
        ),
    ] {
        client
            .put(format!("{team_url}/{path}"))
            .json(&body)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
    }
}

#[tokio::test]
#[ignore]
async fn clone_drive_and_stop_a_session_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    git(
        &repo,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--allow-empty",
            "-m",
            "init",
        ],
    );

    let (ca_path, cert_path, key_path) = write_tls_files(root);

    let serve_port = free_port().await;
    let cp_url = format!("https://127.0.0.1:{serve_port}");
    let team_url = format!("{cp_url}/api/v1/teams/{TEAM}");

    let database: MigratedDatabase = migrated_database().await;
    let client = test_client(&ca_path, &database).await;
    let serve_config = root.join("serve.toml");
    std::fs::write(
        &serve_config,
        format!(
            "listen_addr = \"127.0.0.1:{serve_port}\"\n\
             node_timeout_secs = 10\n\
             data_dir = \"{}\"\n\
             database_url = \"{}\"\n\
             database_owner_url = \"{}\"\n\
             master_key = \"env:BOSUN_MASTER_KEY\"\n\
             tls_cert = \"{}\"\n\
             tls_key = \"{}\"\n\
             default_persona = \"test\"\n\
             allow_private_model_urls = true\n\
             \n\
             [models.test]\n\
             description = \"test\"\n\
             \n\
             [personas.test]\n\
             model = \"test\"\n\
             permission = \"read_write\"\n",
            root.join("cp-data").display(),
            app_url(&database.database),
            database.database.url(),
            cert_path.display(),
            key_path.display()
        ),
    )
    .unwrap();

    let work_dir = root.join("work");
    let node_config = root.join("node.toml");
    std::fs::write(
        &node_config,
        format!(
            "cp_url = \"{cp_url}\"\n\
             node_name = \"e2e-node\"\n\
             work_dir = \"{}\"\n\
             browse_roots = [\"{}\"]\n\
             ca_cert = \"{}\"\n",
            work_dir.display(),
            root.display(),
            ca_path.display()
        ),
    )
    .unwrap();

    let mut serve = spawn_bosun(
        &["serve", "--config", serve_config.to_str().unwrap()],
        &root.join("serve.log"),
        &ca_path,
    );
    let token = enrolment_token(&client, &team_url).await;
    let mut node = spawn_bosun(
        &[
            "node",
            "--config",
            node_config.to_str().unwrap(),
            "--join",
            &token,
        ],
        &root.join("node.log"),
        &ca_path,
    );

    wait_for_value(
        || async {
            let Ok(response) = client.get(format!("{team_url}/nodes")).send().await else {
                return None;
            };
            let Ok(nodes) = response.json::<Vec<Value>>().await else {
                return None;
            };
            nodes
                .iter()
                .any(|n| n["name"] == "e2e-node" && n["up"] == true)
                .then_some(())
        },
        "node to register",
    )
    .await;

    map_test_model(&client, &team_url).await;

    // Clone a session.
    let request = serde_json::json!({
        "node": "e2e-node",
        "source": { "clone": { "repo_url": repo.display().to_string() } },
    });
    client
        .post(format!("{team_url}/sessions"))
        .json(&request)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    // The session appears in the store. Without a prompt no turn runs, so the
    // session ends up waiting for input without ever contacting the provider.
    let session = wait_for_value(
        || async {
            let Ok(response) = client.get(format!("{team_url}/sessions")).send().await else {
                return None;
            };
            let Ok(sessions) = response.json::<Vec<Value>>().await else {
                return None;
            };
            sessions
                .into_iter()
                .find(|s| s["state"] == "creating" || s["state"] == "waiting_for_input")
        },
        "session to appear",
    )
    .await;
    let session_id = session["id"].as_str().unwrap().to_string();
    assert_eq!(
        session["repo_url"].as_str(),
        repo.to_str(),
        "clone session must report its repository"
    );
    assert_eq!(
        session["state"], "waiting_for_input",
        "a clone without a prompt idles at waiting_for_input"
    );

    // Stop the session.
    stop(&client, &team_url, &session_id).await;

    // The session disappears and its data directory is removed.
    wait_for_value(
        || async {
            let Ok(response) = client.get(format!("{team_url}/sessions")).send().await else {
                return None;
            };
            let Ok(sessions) = response.json::<Vec<Value>>().await else {
                return None;
            };
            sessions.is_empty().then_some(())
        },
        "session to be removed",
    )
    .await;
    assert!(!work_dir.join(&session_id).exists());

    shutdown(&mut serve, &mut node).await;
}

#[tokio::test]
#[ignore]
async fn dev_session_in_existing_directory_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    let repo = root.join("existing");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);

    let (ca_path, cert_path, key_path) = write_tls_files(root);

    let serve_port = free_port().await;
    let cp_url = format!("https://127.0.0.1:{serve_port}");
    let team_url = format!("{cp_url}/api/v1/teams/{TEAM}");

    let database: MigratedDatabase = migrated_database().await;
    let client = test_client(&ca_path, &database).await;
    let serve_config = root.join("serve.toml");
    std::fs::write(
        &serve_config,
        format!(
            "listen_addr = \"127.0.0.1:{serve_port}\"\n\
             node_timeout_secs = 10\n\
             data_dir = \"{}\"\n\
             database_url = \"{}\"\n\
             database_owner_url = \"{}\"\n\
             master_key = \"env:BOSUN_MASTER_KEY\"\n\
             tls_cert = \"{}\"\n\
             tls_key = \"{}\"\n\
             default_persona = \"test\"\n\
             allow_private_model_urls = true\n\
             \n\
             [models.test]\n\
             description = \"test\"\n\
             \n\
             [personas.test]\n\
             model = \"test\"\n\
             permission = \"read_write\"\n",
            root.join("cp-data").display(),
            app_url(&database.database),
            database.database.url(),
            cert_path.display(),
            key_path.display()
        ),
    )
    .unwrap();

    let node_config = root.join("node.toml");
    std::fs::write(
        &node_config,
        format!(
            "cp_url = \"{cp_url}\"\n\
             node_name = \"e2e-node\"\n\
             work_dir = \"{}\"\n\
             browse_roots = [\"{}\"]\n\
             ca_cert = \"{}\"\n",
            root.join("work").display(),
            root.display(),
            ca_path.display()
        ),
    )
    .unwrap();

    let mut serve = spawn_bosun(
        &["serve", "--config", serve_config.to_str().unwrap()],
        &root.join("serve.log"),
        &ca_path,
    );
    let token = enrolment_token(&client, &team_url).await;
    let mut node = spawn_bosun(
        &[
            "node",
            "--config",
            node_config.to_str().unwrap(),
            "--join",
            &token,
        ],
        &root.join("node.log"),
        &ca_path,
    );

    wait_for_value(
        || async {
            let Ok(response) = client.get(format!("{team_url}/nodes")).send().await else {
                return None;
            };
            let Ok(nodes) = response.json::<Vec<Value>>().await else {
                return None;
            };
            nodes
                .iter()
                .any(|n| n["name"] == "e2e-node" && n["up"] == true)
                .then_some(())
        },
        "node to register",
    )
    .await;

    // The node lists the existing repository as a browsable directory.
    let canonical_root = root.canonicalize().unwrap();
    let listing: Value = client
        .get(format!("{team_url}/nodes/e2e-node/dirs"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        listing["entries"][0]["name"],
        canonical_root.display().to_string()
    );
    assert_eq!(listing["entries"][0]["is_repo"], false);

    let child_listing: Value = client
        .get(format!(
            "{team_url}/nodes/e2e-node/dirs?path={}",
            root.display()
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let entries = child_listing["entries"].as_array().unwrap();
    assert!(
        entries
            .iter()
            .any(|e| e["name"] == "existing" && e["is_repo"] == true)
    );

    map_test_model(&client, &team_url).await;

    // Spawn a dev session in the existing directory.
    let request = serde_json::json!({
        "node": "e2e-node",
        "source": { "dir": { "path": repo.display().to_string() } },
    });
    let dev_response: Value = client
        .post(format!("{team_url}/sessions"))
        .json(&request)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let session_id = dev_response["id"].as_str().unwrap().to_string();
    assert_eq!(dev_response["state"], "waiting_for_input");

    // Stop the session; the existing directory stays.
    stop(&client, &team_url, &session_id).await;
    assert!(repo.is_dir(), "dev session must not delete the directory");
    assert!(
        !root.join("work").join(&session_id).exists(),
        "stopping a dev session must remove its data directory"
    );

    shutdown(&mut serve, &mut node).await;
}

/// An enrolment token for the team, made once the control plane answers.
async fn enrolment_token(client: &reqwest::Client, team_url: &str) -> String {
    wait_for_value(
        || async {
            let response = client
                .post(format!("{team_url}/nodes/enrolment"))
                .send()
                .await
                .ok()?
                .error_for_status()
                .ok()?;
            let enrolment: Value = response.json().await.ok()?;
            Some(enrolment["token"].as_str()?.to_string())
        },
        "an enrolment token",
    )
    .await
}

async fn stop(client: &reqwest::Client, team_url: &str, session_id: &str) {
    client
        .delete(format!("{team_url}/sessions/{session_id}"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
}

async fn wait_for_value<F, Fut, T>(mut poll: F, what: &str) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(value) = poll().await {
            return value;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("timed out waiting for {what}");
        }
        sleep(Duration::from_millis(200)).await;
    }
}

async fn free_port() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    listener.local_addr().unwrap().port()
}

/// 32 bytes in base64, for `master_key`.
const MASTER_KEY: &str = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=";

fn spawn_bosun(args: &[&str], log_path: &Path, ca_path: &Path) -> Child {
    let log = std::fs::File::create(log_path).unwrap();
    Command::new(BOSUN)
        .args(args)
        .env("BOSUN_CA_CERT", ca_path)
        .env("BOSUN_MASTER_KEY", MASTER_KEY)
        .stdout(Stdio::null())
        .stderr(Stdio::from(log))
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

async fn shutdown(serve: &mut Child, node: &mut Child) {
    let _ = node.kill().await;
    let _ = node.wait().await;
    let _ = serve.kill().await;
    let _ = serve.wait().await;
}

fn git(dir: &PathBuf, args: &[&str]) {
    let status = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?} failed");
}
