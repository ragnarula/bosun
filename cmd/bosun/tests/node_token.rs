//! `bosun node` and its node token: a node that is not enrolled does not
//! start, `--join` keeps the token, and a node the control plane does not
//! accept exits with status 2. The control plane is a stub.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::http::StatusCode;
use axum::routing::get;
use axum::routing::post;
use serde_json::json;
use tokio::process::Command;

const BOSUN: &str = env!("CARGO_BIN_EXE_bosun");

/// A control plane that enrols any node with the node token `node-token-1`
/// and answers every poll and tunnel request `unauthenticated`.
async fn refusing_control_plane() -> String {
    let unauthenticated = || async {
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": { "code": "unauthenticated", "message": "sign in first" } })),
        )
    };
    let app = Router::new()
        .route(
            "/node/v1/enrol",
            post(|| async { Json(json!({ "node_token": "node-token-1", "team_id": "team-a" })) }),
        )
        .route("/node/v1/poll", post(unauthenticated))
        .route("/node/v1/tunnel/{node}", get(unauthenticated));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

/// Writes a node config for the control plane at `cp_url` with its work
/// directory under `root`, with updates off.
fn node_config(root: &Path, cp_url: &str) -> std::path::PathBuf {
    let path = root.join("node.toml");
    std::fs::write(
        &path,
        format!(
            "cp_url = \"{cp_url}\"\n\
             node_name = \"alpha\"\n\
             work_dir = \"{}\"\n\
             \n\
             [update]\n\
             enabled = false\n",
            root.join("work").display()
        ),
    )
    .unwrap();
    path
}

/// Runs `bosun node` with `args` and returns its exit code.
async fn node_exit_code(args: &[&str]) -> Option<i32> {
    let mut child = Command::new(BOSUN)
        .arg("node")
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), child.wait())
        .await
        .expect("the node must exit")
        .unwrap()
        .code()
}

#[tokio::test]
async fn a_node_that_is_not_enrolled_does_not_start() {
    let dir = tempfile::tempdir().unwrap();
    let cp_url = refusing_control_plane().await;
    let config = node_config(dir.path(), &cp_url);

    let code = node_exit_code(&["--config", config.to_str().unwrap()]).await;

    assert_eq!(code, Some(1));
}

#[tokio::test]
async fn a_joined_node_keeps_its_token_and_exits_with_2_when_it_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let cp_url = refusing_control_plane().await;
    let config = node_config(dir.path(), &cp_url);

    let code = node_exit_code(&[
        "--config",
        config.to_str().unwrap(),
        "--join",
        "enrolment-token",
    ])
    .await;

    assert_eq!(code, Some(2));
    let token_path = dir.path().join("work").join("node-token");
    assert_eq!(
        std::fs::read_to_string(&token_path).unwrap(),
        "node-token-1"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&token_path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

#[tokio::test]
async fn a_node_with_http_to_another_host_does_not_start() {
    let dir = tempfile::tempdir().unwrap();
    let config = node_config(dir.path(), "http://bosun.example.com:8090");
    // An enrolled node, so the config is the only reason not to start.
    std::fs::create_dir_all(dir.path().join("work")).unwrap();
    std::fs::write(dir.path().join("work").join("node-token"), "node-token-1").unwrap();

    let code = node_exit_code(&["--config", config.to_str().unwrap()]).await;

    assert_eq!(code, Some(1));
}
