//! The node token, which tells the control plane which enrolled node is
//! calling. `bosun node --join` gets it from the control plane once and keeps
//! it in `<work_dir>/node-token`; every poll and tunnel request carries it.

use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use bosun_common::types::EnrolRequest;
use bosun_common::types::EnrolResponse;
use bosun_common::types::ErrorBody;

/// The name of the file in the node's work directory that holds its token.
pub const NODE_TOKEN_FILE: &str = "node-token";

/// The control plane answered `unauthenticated`: the node was removed from
/// its team, or its token is wrong.
#[derive(Debug, PartialEq, Eq)]
pub struct Unauthenticated;

pub fn node_token_path(work_dir: &Path) -> PathBuf {
    work_dir.join(NODE_TOKEN_FILE)
}

/// Enrols the node named `node_name` with the enrolment token `token` at the
/// control plane at `cp_url`.
pub async fn enrol(
    client: &reqwest::Client,
    cp_url: &str,
    token: &str,
    node_name: &str,
) -> anyhow::Result<EnrolResponse> {
    let url = format!("{}/node/v1/enrol", cp_url.trim_end_matches('/'));
    let response = client
        .post(&url)
        .json(&EnrolRequest {
            token: token.to_string(),
            node_name: node_name.to_string(),
        })
        .send()
        .await
        .with_context(|| format!("failed to reach the control plane at {url}"))?;
    if !response.status().is_success() {
        let status = response.status();
        let message = match response.json::<ErrorBody>().await {
            Ok(body) => body.error.message,
            Err(_) => status.to_string(),
        };
        anyhow::bail!("the control plane refused the enrolment: {message}");
    }
    response
        .json()
        .await
        .context("the control plane answered the enrolment with an unreadable body")
}

/// How `bosun node --join` ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Join {
    Enrolled {
        team_id: String,
    },
    /// A node token was kept already, so the enrolment token was not sent.
    AlreadyEnrolled,
}

/// Enrols the node named `node_name` with the enrolment token `token` and
/// keeps its node token at `token_path`, unless a node token is kept there
/// already. A restart after an update, or a service manager that keeps
/// `--join` in its command, runs `--join` again with a used token.
pub async fn join(
    client: &reqwest::Client,
    cp_url: &str,
    token: &str,
    node_name: &str,
    token_path: &Path,
) -> anyhow::Result<Join> {
    if read_node_token(token_path)?.is_some() {
        return Ok(Join::AlreadyEnrolled);
    }
    let enrolled = enrol(client, cp_url, token, node_name).await?;
    if enrolled.sandbox {
        let marker = token_path.with_file_name(crate::manager::SANDBOX_MARKER_FILE);
        std::fs::write(&marker, "")
            .with_context(|| format!("failed to write {}", marker.display()))?;
    }
    write_node_token(token_path, &enrolled.node_token)?;
    Ok(Join::Enrolled {
        team_id: enrolled.team_id,
    })
}

/// Writes the node token to `path` so that only the node's user can read it.
/// The token goes to a new file next to `path` that is then renamed over it,
/// so a crash never leaves half a token and a symlink at `path` is replaced,
/// not followed.
pub fn write_node_token(path: &Path, token: &str) -> anyhow::Result<()> {
    let dir = path
        .parent()
        .with_context(|| format!("{} has no parent directory", path.display()))?;
    std::fs::create_dir_all(dir).with_context(|| format!("failed to create {}", dir.display()))?;
    let mut temp_name = path.as_os_str().to_os_string();
    temp_name.push(".tmp");
    let temp = PathBuf::from(temp_name);
    // A crash can leave the file behind. Removing a symlink removes the link.
    match std::fs::remove_file(&temp) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("failed to remove {}", temp.display()));
        }
    }
    let mut options = std::fs::OpenOptions::new();
    // create_new refuses a path that exists, a symlink included.
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temp)
        .with_context(|| format!("failed to create {}", temp.display()))?;
    std::io::Write::write_all(&mut file, token.as_bytes())
        .with_context(|| format!("failed to write {}", temp.display()))?;
    file.sync_all()
        .with_context(|| format!("failed to sync {}", temp.display()))?;
    std::fs::rename(&temp, path)
        .with_context(|| format!("failed to move {} to {}", temp.display(), path.display()))?;
    Ok(())
}

/// The node token in `path`, or None when the file does not exist.
pub fn read_node_token(path: &Path) -> anyhow::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text.trim().to_string())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("failed to read {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use axum::Json;
    use axum::Router;
    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::response::Response;
    use axum::routing::post;
    use serde_json::json;
    use tempfile::tempdir;

    use super::*;

    /// A control plane whose enrolment tokens each work once. Returns its URL
    /// and the count of enrolment requests it got.
    async fn fake_control_plane() -> (String, Arc<AtomicUsize>) {
        async fn serve_enrol(
            State(requests): State<Arc<AtomicUsize>>,
            Json(_): Json<EnrolRequest>,
        ) -> Response {
            if requests.fetch_add(1, Ordering::SeqCst) > 0 {
                return (
                    StatusCode::FORBIDDEN,
                    Json(json!({ "error": { "code": "enrolment_token_invalid", "message": "used" } })),
                )
                    .into_response();
            }
            Json(EnrolResponse {
                node_token: "node-token-1".into(),
                team_id: "team-a".into(),
                sandbox: false,
            })
            .into_response()
        }
        let requests = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route("/node/v1/enrol", post(serve_enrol))
            .with_state(requests.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{addr}"), requests)
    }

    #[tokio::test]
    async fn joining_again_with_a_used_token_keeps_the_enrolment() {
        let (cp_url, requests) = fake_control_plane().await;
        let dir = tempdir().unwrap();
        let path = node_token_path(dir.path());
        let client = reqwest::Client::new();

        let first = join(&client, &cp_url, "enrol-1", "alpha", &path)
            .await
            .unwrap();
        let second = join(&client, &cp_url, "enrol-1", "alpha", &path)
            .await
            .unwrap();

        assert_eq!(
            first,
            Join::Enrolled {
                team_id: "team-a".into()
            }
        );
        assert_eq!(second, Join::AlreadyEnrolled);
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        assert_eq!(
            read_node_token(&path).unwrap().as_deref(),
            Some("node-token-1")
        );
    }

    #[test]
    fn a_written_token_reads_back_and_only_its_user_can_read_it() {
        let dir = tempdir().unwrap();
        let path = node_token_path(&dir.path().join("work"));
        assert_eq!(read_node_token(&path).unwrap(), None);

        write_node_token(&path, "first-token").unwrap();
        write_node_token(&path, "second").unwrap();

        assert_eq!(read_node_token(&path).unwrap().as_deref(), Some("second"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[cfg(unix)]
    #[test]
    fn writing_replaces_a_symlink_instead_of_following_it() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("elsewhere");
        std::fs::write(&target, "untouched").unwrap();
        let path = node_token_path(dir.path());
        std::os::unix::fs::symlink(&target, &path).unwrap();

        write_node_token(&path, "token").unwrap();

        assert_eq!(std::fs::read_to_string(&target).unwrap(), "untouched");
        assert!(!std::fs::symlink_metadata(&path).unwrap().is_symlink());
        assert_eq!(read_node_token(&path).unwrap().as_deref(), Some("token"));
    }

    #[test]
    fn writing_succeeds_over_a_temporary_file_left_by_a_crash() {
        let dir = tempdir().unwrap();
        let path = node_token_path(dir.path());
        std::fs::write(dir.path().join("node-token.tmp"), "half").unwrap();

        write_node_token(&path, "token").unwrap();

        assert_eq!(read_node_token(&path).unwrap().as_deref(), Some("token"));
        assert!(!dir.path().join("node-token.tmp").exists());
    }

    #[cfg(unix)]
    #[test]
    fn writing_narrows_the_mode_of_a_file_that_was_there() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempdir().unwrap();
        let path = node_token_path(dir.path());
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        write_node_token(&path, "new").unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
