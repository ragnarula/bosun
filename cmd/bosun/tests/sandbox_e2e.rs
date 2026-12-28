//! End-to-end test of a sandbox: boot the control plane and a node that only
//! provisions, save the Docker template, and start a conversation with a goal
//! only. A scripted model calls `provision`, which runs the template's apply
//! job on the provisioner with OpenTofu. The container it starts joins the
//! team as the sandbox's node. The model makes a workspace on it, clones a
//! repository into the workspace, sees the clone in the list of workspaces of
//! its next request, and runs `shell` in the clone. A stop then destroys the
//! container.
//!
//! Needs `BOSUN_TEST_DATABASE_URL`, Docker that the user can reach, network
//! access to GitHub and the OpenTofu registry, and OpenTofu at
//! `BOSUN_TEST_TOFU` or on PATH as `tofu`.
//!
//! Run with:
//!   cargo test -p bosun --test sandbox_e2e -- --ignored --nocapture

use std::collections::VecDeque;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use axum::response::IntoResponse;
use axum::response::sse::Event as SseEvent;
use axum::response::sse::Sse;
use bosun_store::testing::app_url;
use bosun_store::testing::migrated_database;
use bosun_store::testing::signed_in_user;
use serde_json::Value;
use serde_json::json;
use tokio::process::Child;
use tokio::process::Command;
use tokio::time::sleep;

const BOSUN: &str = env!("CARGO_BIN_EXE_bosun");
const TEAM: &str = "team-a";
const MASTER_KEY: &str = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=";
const TEMPLATE: &str = include_str!("../../../deploy/templates/docker/main.tf");
const REPO: &str = "https://github.com/octocat/Hello-World.git";

/// One streamed tool call.
fn tool_call(id: &str, name: &str, args: Value) -> Vec<Value> {
    vec![
        json!({ "choices": [{ "index": 0, "delta": { "tool_calls": [{
        "index": 0,
        "id": id,
        "type": "function",
        "function": { "name": name, "arguments": args.to_string() },
    }] } }] }),
    ]
}

fn text(text: &str) -> Vec<Value> {
    vec![json!({ "choices": [{ "index": 0, "delta": { "content": text } }] })]
}

/// One answer of the scripted model, made from the request it answers.
type Script = Box<dyn Fn(&str) -> Vec<Value> + Send + Sync>;

/// The sandbox's machine name, which the `provision` result in `request`
/// names.
fn machine_in(request: &str) -> String {
    let at = request
        .find("Sandbox sandbox-")
        .expect("the request holds the provision result")
        + "Sandbox ".len();
    request[at..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect()
}

/// An OpenAI-compatible model that answers each request with the next
/// script, and with a short text once the scripts run out, which covers the
/// summary calls. Every request's body is kept, so the test can read what
/// the model was sent.
async fn scripted_model(scripts: Vec<Script>, requests: Arc<Mutex<Vec<String>>>) -> SocketAddr {
    let scripts = Arc::new(Mutex::new(VecDeque::from(scripts)));
    let answer = move |body: String| {
        let scripts = scripts.clone();
        let requests = requests.clone();
        async move {
            requests.lock().unwrap().push(body.clone());
            let script = scripts.lock().unwrap().pop_front();
            let chunks = match script {
                Some(script) => script(&body),
                None => text("ok"),
            };
            let mut frames: Vec<Result<SseEvent, Infallible>> = chunks
                .into_iter()
                .map(|chunk| Ok(SseEvent::default().json_data(&chunk).unwrap()))
                .collect();
            frames.push(Ok(SseEvent::default().data("[DONE]")));
            Sse::new(futures_util::stream::iter(frames)).into_response()
        }
    };
    let app = axum::Router::new()
        .route("/chat/completions", axum::routing::post(answer.clone()))
        .route("/v1/chat/completions", axum::routing::post(answer));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

#[tokio::test]
#[ignore]
async fn a_conversation_provisions_a_docker_sandbox_works_in_a_clone_on_it_and_destroys_it_on_stop()
{
    // The logs of the control plane and the provisioner are here; set
    // BOSUN_TEST_KEEP_LOGS to keep them after the test, passed or failed.
    let dir = tempfile::tempdir().unwrap();
    let (_dir, root) = if std::env::var_os("BOSUN_TEST_KEEP_LOGS").is_some() {
        (None, dir.keep())
    } else {
        let root = dir.path().to_path_buf();
        (Some(dir), root)
    };
    let root = root.as_path();
    eprintln!("logs: {}", root.display());
    let tofu = std::env::var("BOSUN_TEST_TOFU").unwrap_or_else(|_| "tofu".to_string());

    let requests: Arc<Mutex<Vec<String>>> = Arc::default();
    let scripts: Vec<Script> = vec![
        Box::new(|_| tool_call("call-1", "provision", json!({ "template": "docker" }))),
        Box::new(|request| {
            tool_call(
                "call-2",
                "workspace",
                json!({
                    "machine": machine_in(request),
                    "path": "/work/fix",
                    "note": "look at the repository",
                }),
            )
        }),
        Box::new(|request| {
            tool_call(
                "call-3",
                "clone",
                json!({
                    "machine": machine_in(request),
                    "workspace": "/work/fix",
                    "repo": REPO,
                    "name": "hello",
                }),
            )
        }),
        Box::new(|request| {
            tool_call(
                "call-4",
                "shell",
                json!({
                    "machine": machine_in(request),
                    "dir": "/work/fix/hello",
                    "command": "test -f README && echo in-sandbox > marker.txt && pwd",
                }),
            )
        }),
        Box::new(|_| text("done")),
    ];
    let model = scripted_model(scripts, requests.clone()).await;

    let port = free_port().await;
    let cp_url = format!("http://127.0.0.1:{port}");
    let team_url = format!("{cp_url}/api/v1/teams/{TEAM}");
    let database = migrated_database().await;
    let token = "sandbox-e2e-token";
    signed_in_user(&database.pool, "e2e-user", TEAM, token).await;
    let client = reqwest::Client::builder()
        .default_headers(reqwest::header::HeaderMap::from_iter([(
            reqwest::header::COOKIE,
            reqwest::header::HeaderValue::from_str(&format!("bosun_session={token}")).unwrap(),
        )]))
        .build()
        .unwrap();

    let serve_config = root.join("serve.toml");
    std::fs::write(
        &serve_config,
        format!(
            "listen_addr = \"127.0.0.1:{port}\"\n\
             public_url = \"{cp_url}\"\n\
             node_timeout_secs = 10\n\
             data_dir = \"{}\"\n\
             database_url = \"{}\"\n\
             database_owner_url = \"{}\"\n\
             master_key = \"env:BOSUN_MASTER_KEY\"\n\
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
        ),
    )
    .unwrap();
    let provisioner_config = root.join("provisioner.toml");
    std::fs::write(
        &provisioner_config,
        format!(
            "cp_url = \"{cp_url}\"\n\
             node_name = \"provisioner\"\n\
             work_dir = \"{}\"\n\
             \n\
             [update]\n\
             enabled = false\n\
             \n\
             [provisioner]\n\
             enabled = true\n\
             only = true\n\
             labels = [\"docker\"]\n\
             tofu = \"{tofu}\"\n",
            root.join("provisioner-work").display(),
        ),
    )
    .unwrap();

    let mut serve = spawn_bosun(
        &["serve", "--config", serve_config.to_str().unwrap()],
        &root.join("serve.log"),
    );
    let enrolment = wait_for_value(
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
        Duration::from_secs(60),
    )
    .await;
    let mut provisioner = spawn_bosun(
        &[
            "node",
            "--config",
            provisioner_config.to_str().unwrap(),
            "--join",
            &enrolment,
        ],
        &root.join("provisioner.log"),
    );
    wait_for_value(
        || async {
            let nodes: Vec<Value> = client
                .get(format!("{team_url}/nodes"))
                .send()
                .await
                .ok()?
                .json()
                .await
                .ok()?;
            nodes
                .iter()
                .any(|node| {
                    node["name"] == "provisioner"
                        && node["up"] == true
                        && node["provisioner"]["tofu_version"].is_string()
                })
                .then_some(())
        },
        "the provisioner to be up with OpenTofu",
        Duration::from_secs(60),
    )
    .await;

    for (path, body) in [
        (
            "connections/e2e".to_string(),
            json!({ "kind": "openai", "base_url": format!("http://{model}"), "label": "e2e", "key": "x" }),
        ),
        (
            "models/test".to_string(),
            json!({ "connection": "e2e", "model_name": "test" }),
        ),
        (
            "templates/docker".to_string(),
            json!({
                "description": "A container on the provisioner's Docker",
                "isolation": "container",
                "labels": ["docker"],
                // The control plane is at a loopback address of this machine.
                "main_tf": TEMPLATE.replace("default = \"bridge\"", "default = \"host\""),
            }),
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

    // 1. Static checks: a module that never uses the join token is refused
    // when it is saved, before any provisioner sees it.
    let refused = client
        .put(format!("{team_url}/templates/no-join"))
        .json(&json!({
            "description": "Never joins",
            "isolation": "container",
            "main_tf": "resource \"terraform_data\" \"x\" {}\n",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), reqwest::StatusCode::BAD_REQUEST);
    let refused: Value = refused.json().await.unwrap();
    assert_eq!(refused["error"]["code"], "template_invalid");
    eprintln!("static check refused: {}", refused["error"]["message"]);

    // 2. Validate jobs: the provisioner checks each template's newest
    // version. The Docker template passes; one with an argument the Docker
    // provider does not have fails, with OpenTofu's error.
    client
        .put(format!("{team_url}/templates/broken"))
        .json(&json!({
            "description": "An argument the provider does not have",
            "isolation": "container",
            "labels": ["docker"],
            "main_tf": TEMPLATE.replace("restart = \"unless-stopped\"", "no_such_argument = true"),
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let checks = wait_for_value(
        || async {
            let templates: Vec<Value> = client
                .get(format!("{team_url}/templates"))
                .send()
                .await
                .ok()?
                .json()
                .await
                .ok()?;
            let status = |name: &str| {
                templates
                    .iter()
                    .find(|template| template["name"] == name)
                    .and_then(|template| template["checks"].as_array()?.first().cloned())
                    .filter(|check| check["status"] == "succeeded" || check["status"] == "failed")
            };
            Some((status("docker")?, status("broken")?))
        },
        "the provisioner to check both templates",
        Duration::from_secs(180),
    )
    .await;
    assert_eq!(checks.0["status"], "succeeded", "{:#}", checks.0);
    assert_eq!(checks.0["provisioner"], "provisioner");
    assert_eq!(checks.1["status"], "failed");
    assert!(
        checks.1["log"]
            .as_str()
            .unwrap()
            .contains("no_such_argument"),
        "{}",
        checks.1["log"]
    );
    eprintln!(
        "validate job: docker {}, broken {}",
        checks.0["status"], checks.1["status"]
    );

    // 3. Try it: a trial sandbox is made from the newest version, joins,
    // makes a working directory, and is destroyed.
    let started = client
        .post(format!("{team_url}/templates/docker/trials"))
        .send()
        .await
        .unwrap();
    assert_eq!(started.status(), reqwest::StatusCode::ACCEPTED);
    let trial = wait_for_value(
        || async {
            let trials: Vec<Value> = client
                .get(format!("{team_url}/templates/docker/trials"))
                .send()
                .await
                .ok()?
                .json()
                .await
                .ok()?;
            let trial = trials.into_iter().next()?;
            matches!(trial["status"].as_str(), Some("destroyed" | "failed")).then_some(trial)
        },
        "the trial to finish",
        Duration::from_secs(300),
    )
    .await;
    assert_eq!(trial["status"], "destroyed", "{trial:#}");
    assert!(
        trial["ready_at_secs"].is_i64(),
        "the trial never joined: {trial:#}"
    );
    assert!(trial["error"].is_null(), "{trial:#}");
    let actions: Vec<&str> = trial["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|job| job["action"].as_str().unwrap())
        .collect();
    assert_eq!(actions, ["apply", "destroy"]);
    eprintln!(
        "trial: joined after {}s, then destroyed",
        trial["ready_at_secs"].as_i64().unwrap() - trial["created_at_secs"].as_i64().unwrap()
    );

    // A conversation with a goal only: no node runs sessions in this team.
    let session: Value = client
        .post(format!("{team_url}/sessions"))
        .json(&json!({ "prompt": "Look at the repository." }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let session_id = session["id"].as_str().unwrap().to_string();
    assert_eq!(session["node"], "");

    // The sandbox joins, and the model's workspace and clone are listed.
    let place: Value = wait_for_value(
        || async {
            let place: Value = client
                .get(format!("{team_url}/sessions/{session_id}/place"))
                .send()
                .await
                .ok()?
                .json()
                .await
                .ok()?;
            let machine = place["machines"].as_array()?.first()?.clone();
            assert_ne!(machine["state"], "failed", "the sandbox failed: {place:#}");
            let clones = machine["workspaces"][0]["clones"].as_array()?;
            (!clones.is_empty()).then_some(place)
        },
        "the sandbox with a workspace and a clone",
        Duration::from_secs(300),
    )
    .await;
    let machine = &place["machines"][0];
    let node_name = machine["name"].as_str().unwrap().to_string();
    let sandbox_id = machine["sandbox_id"].as_str().unwrap().to_string();
    assert_eq!(machine["kind"], "sandbox");
    assert_eq!(machine["workspaces"][0]["path"], "/work/fix");
    assert_eq!(machine["workspaces"][0]["note"], "look at the repository");
    assert_eq!(
        machine["workspaces"][0]["clones"][0]["path"],
        "/work/fix/hello"
    );

    // The model's shell call ran in the container, in the clone.
    let marker = wait_for_value(
        || async {
            let output = Command::new("docker")
                .args(["exec", &node_name, "cat", "/work/fix/hello/marker.txt"])
                .output()
                .await
                .ok()?;
            output
                .status
                .success()
                .then(|| String::from_utf8_lossy(&output.stdout).to_string())
        },
        "the shell call's marker in the sandbox",
        Duration::from_secs(60),
    )
    .await;
    assert_eq!(marker.trim(), "in-sandbox");
    // The request after the clone listed it, late in the request.
    let listed = requests.lock().unwrap().iter().any(|request| {
        request.contains("Workspaces of this conversation:")
            && request.contains("clone /work/fix/hello")
    });
    assert!(
        listed,
        "a request lists the clone in the conversation's workspaces"
    );
    // What the test saw, for a reader of its output.
    eprintln!("--- place route ---\n{place:#}");
    let last = requests.lock().unwrap().last().cloned().unwrap_or_default();
    let body: Value = serde_json::from_str(&last).unwrap();
    for message in body["messages"].as_array().unwrap() {
        let role = message["role"].as_str().unwrap_or_default();
        if role == "tool" {
            eprintln!("--- tool result ---\n{}", message["content"]);
        }
        if let Some(text) = message["content"].as_str()
            && let Some(at) = text.find("[session context]")
        {
            eprintln!(
                "--- session context in the last request ---\n{}",
                &text[at..]
            );
        }
    }
    eprintln!("--- marker in the container ---\n{}", marker.trim());

    // A stop destroys the container and removes the sandbox's node.
    client
        .delete(format!("{team_url}/sessions/{session_id}"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    wait_for_value(
        || async {
            let output = Command::new("docker")
                .args([
                    "ps",
                    "-aq",
                    "--filter",
                    &format!("label=bosun.sandbox={sandbox_id}"),
                ])
                .output()
                .await
                .ok()?;
            String::from_utf8_lossy(&output.stdout)
                .trim()
                .is_empty()
                .then_some(())
        },
        "the container to be destroyed",
        Duration::from_secs(120),
    )
    .await;
    eprintln!("--- after the stop ---\nno container is labelled bosun.sandbox={sandbox_id}");
    wait_for_value(
        || async {
            let nodes: Vec<Value> = client
                .get(format!("{team_url}/nodes"))
                .send()
                .await
                .ok()?
                .json()
                .await
                .ok()?;
            (!nodes.iter().any(|node| node["name"] == node_name.as_str())).then_some(())
        },
        "the sandbox's node to be removed",
        Duration::from_secs(30),
    )
    .await;

    shutdown(&mut serve, &mut provisioner).await;
}

async fn wait_for_value<F, Fut, T>(mut poll: F, what: &str, limit: Duration) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        if let Some(value) = poll().await {
            return value;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("timed out waiting for {what}");
        }
        sleep(Duration::from_millis(500)).await;
    }
}

async fn free_port() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    listener.local_addr().unwrap().port()
}

fn spawn_bosun(args: &[&str], log_path: &Path) -> Child {
    let log = std::fs::File::create(log_path).unwrap();
    Command::new(BOSUN)
        .args(args)
        .env("BOSUN_MASTER_KEY", MASTER_KEY)
        .stdout(Stdio::null())
        .stderr(Stdio::from(log))
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

async fn shutdown(serve: &mut Child, provisioner: &mut Child) {
    let _ = provisioner.kill().await;
    let _ = provisioner.wait().await;
    let _ = serve.kill().await;
    let _ = serve.wait().await;
}
