use std::collections::HashMap;
use std::env;
use std::future::IntoFuture;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use bosun_agent::adapters::provider_for;
use bosun_agent::config::resolve_api_key;
use bosun_agent::config::resolve_model;
use bosun_agent::provider::Provider;
use bosun_agent::provider::ProviderError;
use bosun_common::config::ControlConfig;
use bosun_common::config::NodeConfig;
use bosun_common::config::load_cli_config;
use bosun_common::config::load_config;
#[cfg(windows)]
use bosun_common::error::ErrorExt;
use bosun_common::telemetry::setup_logging;
use bosun_control::api::AppState;
use bosun_control::commands::CommandQueue;
use bosun_control::loops::AgentRegistry;
use bosun_control::mcp_manager::McpManager;
use bosun_control::registry::NodeRegistry;
use bosun_control::skills_repos::GitHubClient;
use bosun_control::tunnel::TunnelRegistry;
use bosun_node::manager::NodeManager;
use bosun_store::store::Store;
use clap::Args;
use clap::Parser;
use clap::Subcommand;
#[cfg(windows)]
use tracing::error;
use tracing::info;
use tracing::warn;

mod update;

#[derive(Parser)]
#[command(name = "bosun", version, about = "Control panel for coding agents")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the control plane.
    Serve(ServeArgs),
    /// Run a node daemon.
    Node(NodeArgs),
    /// Update this binary to the control plane's version, or demand updates
    /// from nodes. The self-update fetches its binary from the release feed:
    /// BOSUN_UPDATE_BASE_URL when set, else GitHub Releases.
    Update(UpdateArgs),
}

#[derive(Args)]
struct ServeArgs {
    /// Path to the control-plane config file.
    #[arg(long)]
    config: PathBuf,
    /// Override the log filter. Defaults to RUST_LOG, then info.
    #[arg(long)]
    log_filter: Option<String>,
}

#[derive(Args)]
struct NodeArgs {
    /// Path to the node config file. Required for a node boot, not for
    /// `--rollback`.
    #[arg(long)]
    config: Option<PathBuf>,
    /// Override the log filter. Defaults to RUST_LOG, then info.
    #[arg(long)]
    log_filter: Option<String>,
    /// Revert to the previous binary and restart into it, or swap and stop
    /// when no --config is given.
    #[arg(long)]
    rollback: bool,
}

#[derive(Args)]
struct UpdateArgs {
    /// Nodes to command an update on. When omitted, updates this binary.
    nodes: Vec<String>,
    /// Allow a downgrade to the control plane's version.
    #[arg(long)]
    force: bool,
    /// Control-plane base URL. Defaults to BOSUN_CP_URL, then the stored config, then http://127.0.0.1:8090.
    #[arg(long)]
    cp_url: Option<String>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    #[cfg(windows)]
    if update::update_marker_is_set() {
        let result = update::finalize_update().await;
        if let Err(error) = result {
            error!(error = %error.display_chain(), "failed to install the update");
            std::process::exit(1);
        }
        std::process::exit(0);
    }

    let cli = Cli::parse();

    match cli.command {
        Command::Serve(args) => run_serve(args).await,
        Command::Node(args) => run_node(args).await,
        Command::Update(args) => run_update_cmd(args).await,
    }
}

fn resolve_cp_url(flag: Option<&str>) -> anyhow::Result<String> {
    let stored = load_cli_config()?.cp_url;
    Ok(resolve_cp_url_from(
        flag,
        env::var("BOSUN_CP_URL").ok(),
        stored,
    ))
}

fn resolve_cp_url_from(flag: Option<&str>, env_url: Option<String>, stored: String) -> String {
    flag.map(ToString::to_string).or(env_url).unwrap_or(stored)
}

/// Resolves the configured GitHub token. `env:VAR` reads the environment;
/// any other value is a literal. An empty literal means no token, exactly
/// like an absent one, so the client never sends an empty Authorization
/// header. The resolved value only lives in the GitHub client and is never
/// stored or exposed.
fn resolve_github_token(github_token: &Option<String>) -> Result<Option<String>, ProviderError> {
    Ok(github_token
        .as_deref()
        .map(resolve_api_key)
        .transpose()?
        .filter(|token| !token.is_empty()))
}

/// Builds the HTTP client the CLI uses to reach the control plane. When
/// `BOSUN_CA_CERT` names a PEM file, the client trusts it, so a control plane
/// behind a private CA (or self-signed certificate) can be reached.
fn cp_client() -> anyhow::Result<reqwest::Client> {
    let ca_cert = std::env::var("BOSUN_CA_CERT")
        .ok()
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    bosun_common::tls::reqwest_client(ca_cert.as_deref())
}

async fn run_serve(args: ServeArgs) -> anyhow::Result<()> {
    setup_logging(args.log_filter.as_deref())?;
    let mut config: ControlConfig =
        load_config(&args.config).context("failed to load control-plane config")?;
    // The error's Display lists every problem on its own line.
    config.validate_personas()?;
    if let Some(redirect_uri) = config.oauth_redirect_uri.as_deref() {
        // The callback route registers here; a path the router cannot serve
        // or already serves would leave the callback unreachable, so the
        // operator's flow could never complete.
        bosun_control::api::oauth_callback_path(redirect_uri)?;
    }
    // An entry no browser sends as its origin would never match, so the
    // operator would see cross-origin calls fail with no reason given.
    bosun_control::cors::cors_layer(&config.cors_origins)?;
    info!(
        listen_addr = %config.listen_addr,
        node_timeout_secs = config.node_timeout_secs,
        "control plane configured"
    );

    tokio::fs::create_dir_all(&config.data_dir)
        .await
        .with_context(|| {
            format!(
                "failed to create data directory {}",
                config.data_dir.display()
            )
        })?;
    // Prompt files are optional, but the directory exists so an operator knows
    // where to drop `<persona name>.md` files.
    let personas_dir = config.data_dir.join("personas");
    tokio::fs::create_dir_all(&personas_dir)
        .await
        .with_context(|| {
            format!(
                "failed to create personas directory {}",
                personas_dir.display()
            )
        })?;
    config
        .load_persona_prompts()
        .context("failed to load persona prompts")?;
    let store = Store::open(&config.data_dir.join("store.db")).with_context(|| {
        format!(
            "failed to open the session store at {}",
            config.data_dir.display()
        )
    })?;

    let mut providers: HashMap<String, Arc<dyn Provider>> = HashMap::new();
    let mut prices: HashMap<String, (f64, f64)> = HashMap::new();
    let mut model_names: Vec<&String> = config.models.keys().collect();
    model_names.sort();
    for name in model_names {
        let resolved = resolve_model(&config.models, Some(name))?;
        let provider = provider_for(&resolved)?;
        providers.insert(name.clone(), Arc::from(provider));
        prices.insert(
            name.clone(),
            (
                resolved.config.price_input_per_mtok,
                resolved.config.price_output_per_mtok,
            ),
        );
    }
    if providers.is_empty() {
        warn!("no models configured; sessions cannot run");
    }
    if config.personas.is_empty() {
        warn!("no personas configured; sessions cannot run");
    }

    let github_token = resolve_github_token(&config.github_token)?;
    let mcp_oauth = bosun_control::mcp_oauth::McpOAuthContext::new(
        reqwest::Client::new(),
        store.clone(),
        config.oauth_redirect_uri.clone(),
    );
    // Every enabled server connects in its own task, so a server that is down
    // delays nothing here and does not stop the control plane from starting.
    let mcp = Arc::new(McpManager::new(
        store.clone(),
        mcp_oauth.clone(),
        reqwest::Client::new(),
    ));
    mcp.start().await;
    let mut loops = AgentRegistry::new(providers.clone(), config.personas.clone(), prices);
    loops.mcp = Some(mcp.clone());
    loops.nudge = config.nudge;
    let github = GitHubClient::new(
        "https://api.github.com",
        "https://raw.githubusercontent.com",
        github_token,
    );

    let state = Arc::new(AppState {
        registry: Arc::new(NodeRegistry::new(Duration::from_secs(
            config.node_timeout_secs,
        ))),
        commands: Arc::new(CommandQueue::new(Duration::from_secs(
            config.node_timeout_secs,
        ))),
        tunnels: Arc::new(TunnelRegistry::new()),
        store,
        github,
        loops: Arc::new(loops),
        providers,
        personas: config.personas,
        default_persona: config.default_persona,
        oauth_redirect_uri: config.oauth_redirect_uri,
        cors_origins: config.cors_origins,
        parked_after_days: config.parked_after_days,
        mcp_oauth,
        mcp,
    });
    // The loops' `spawn` tool starts child sessions through the registry, so
    // the registry needs the node-facing handles before any loop runs.
    state.loops.attach_child_spawner(
        state.registry.clone(),
        state.commands.clone(),
        state.tunnels.clone(),
    );
    bosun_control::api::recover(&state).await;
    tokio::spawn(bosun_control::push::run(state.store.clone()));
    let app = bosun_control::api::router(state);

    let listener = tokio::net::TcpListener::bind(&config.listen_addr)
        .await
        .with_context(|| format!("failed to bind {}", config.listen_addr))?;

    match (config.tls_cert.as_deref(), config.tls_key.as_deref()) {
        (Some(cert), Some(key)) => {
            let server_config = bosun_common::tls::load_server_config(cert, key)
                .context("failed to load the control-plane TLS certificate")?;
            let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_config));
            serve_until_stopped(
                |stopped| async move {
                    serve_tls(listener, app, acceptor, &config.listen_addr, stopped).await
                },
                shutdown_signal(),
            )
            .await
        }
        (None, None) => {
            info!(listen_addr = %config.listen_addr, "control plane listening");
            serve_until_stopped(
                |stopped| async move {
                    axum::serve(listener, app)
                        .with_graceful_shutdown(async move {
                            let _ = stopped.await;
                        })
                        .into_future()
                        .await
                        .context("control plane server failed")
                },
                shutdown_signal(),
            )
            .await
        }
        _ => Err(anyhow::anyhow!("tls_cert and tls_key must be set together")),
    }
}

async fn serve_tls(
    listener: tokio::net::TcpListener,
    app: axum::Router,
    acceptor: tokio_rustls::TlsAcceptor,
    listen_addr: &str,
    stopped: tokio::sync::oneshot::Receiver<()>,
) -> anyhow::Result<()> {
    info!(listen_addr = %listen_addr, "control plane listening (TLS)");
    let mut stopped = stopped;
    // The connections are kept, not detached: the caller bounds how long they
    // are waited for, and a client that holds a stream open is why that bound
    // exists.
    let mut connections = tokio::task::JoinSet::new();
    loop {
        let (stream, _) = tokio::select! {
            accepted = listener.accept() => accepted.context("control plane accept failed")?,
            _ = &mut stopped => break,
        };
        let acceptor = acceptor.clone();
        let service = hyper_util::service::TowerToHyperService::new(app.clone().into_service());
        connections.spawn(async move {
            let stream = acceptor
                .accept(stream)
                .await
                .context("TLS handshake failed")?;
            let io = hyper_util::rt::TokioIo::new(stream);
            hyper_util::server::conn::auto::Builder::new(hyper_util::rt::TokioExecutor::new())
                .serve_connection_with_upgrades(io, service)
                .await
                .map_err(|error| anyhow::anyhow!("TLS connection failed: {error}"))?;
            Ok::<(), anyhow::Error>(())
        });
    }
    // The listener is closed. Every connection that is still open is a client
    // that has not finished, and the caller gives them the drain before it
    // stops the process.
    while connections.join_next().await.is_some() {}
    Ok(())
}

/// Serves until the process is asked to stop, then waits for the connections the
/// stop leaves open. A pane's event stream never completes on its own, so the
/// wait is bounded: the clients reconnect from their cursors, and a service
/// manager that waited for the process would run out its own timeout and kill it
/// less politely.
///
/// `serve` receives the future that fires when the wait begins: the plain path
/// hands it to axum's graceful shutdown, the TLS path stops accepting and joins
/// the connections it opened, so both paths drain the same way.
async fn serve_until_stopped<S, F>(
    serve: S,
    stop: impl std::future::Future<Output = ()>,
) -> anyhow::Result<()>
where
    S: FnOnce(tokio::sync::oneshot::Receiver<()>) -> F,
    F: std::future::Future<Output = anyhow::Result<()>>,
{
    let (stopping, stopped) = tokio::sync::oneshot::channel();
    let mut serving = Box::pin(serve(stopped));
    tokio::select! {
        result = &mut serving => result,
        _ = stop => {
            let _ = stopping.send(());
            match tokio::time::timeout(SHUTDOWN_DRAIN, &mut serving).await {
                Ok(result) => result,
                Err(_) => {
                    warn!(
                        secs = SHUTDOWN_DRAIN.as_secs(),
                        "streams are still open after the shutdown drain; stopping anyway"
                    );
                    Ok(())
                }
            }
        }
    }
}

/// How long a stopping control plane waits for its open connections to finish.
/// An event stream a client holds open never finishes on its own, so the wait
/// has to end somewhere: the streams are clients that reconnect, and a service
/// manager that waits for the process would kill it less politely.
const SHUTDOWN_DRAIN: Duration = Duration::from_secs(5);

/// Resolves when the process is asked to stop: Ctrl-C in a terminal, or the
/// SIGTERM a service manager sends when a unit is stopped or restarted. A
/// process that watched only for Ctrl-C is killed outright under systemd, with
/// no chance to close what it holds: for the node, that is the shells it is
/// running.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut terminate =
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(terminate) => terminate,
                Err(error) => {
                    warn!(error = %error, "failed to watch for SIGTERM; watching Ctrl-C alone");
                    let _ = tokio::signal::ctrl_c().await;
                    return;
                }
            };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn run_node(args: NodeArgs) -> anyhow::Result<()> {
    setup_logging(args.log_filter.as_deref())?;
    #[cfg(windows)]
    if let Err(error) = bosun_node::update::finalize_staged_update().await {
        error!(error = %error.display_chain(), "failed to install the staged update; continuing from the staged path");
    }
    #[cfg(windows)]
    if let Err(error) = bosun_node::update::finalize_rollback().await {
        error!(error = %error.display_chain(), "failed to finalize the rollback; continuing from the current binary");
    }
    if args.rollback {
        // Without --config the rollback swaps and stops here; with --config
        // it restarts the process and never returns.
        bosun_node::update::rollback(args.config.is_none())
            .await
            .context("node rollback failed")?;
        return Ok(());
    }
    let config_path = args
        .config
        .as_deref()
        .context("node boot requires --config")?;
    let config: NodeConfig = load_config(config_path).context("failed to load node config")?;
    info!(
        cp_url = %config.cp_url,
        node_name = %config.node_name,
        "node configured"
    );

    let tls_config =
        bosun_common::tls::load_client_config(config.ca_cert.as_deref())?.map(Arc::new);
    let manager = Arc::new(NodeManager::new(
        config.work_dir.clone(),
        config.browse_roots.clone(),
        config.cp_url.clone(),
        tls_config.clone(),
    ));
    // The one outbound tunnel starts at boot and reconnects on its own, so
    // every session's tool calls reach the control plane as soon as it is up.
    manager.start_node_tunnel(&config.node_name);
    manager.restore().await;
    // Sessions are restored and the tunnel is up, so the node is as ready
    // as it gets. Under Type=notify the unit is not started until this.
    bosun_node::notify::ready();

    let polling = manager.clone();
    tokio::select! {
        _ = bosun_node::poll::run_poll_loop(
            config.cp_url.clone(),
            config.node_name.clone(),
            polling,
            tls_config,
            config.update.enabled,
            config.update.base_url.clone(),
            bosun_node::poll::UPDATE_RETRY_DELAY,
        ) => {}
        _ = shutdown_signal() => {}
    }
    // The node is going down: kill the shells it is running, so a restart
    // cannot leave a command running with nothing left to report its exit to.
    // Nothing re-runs that call by itself: the control plane records the
    // failure, and a boot that resumes the session is what re-issues it.
    manager.kill_all_shells().await;
    Ok(())
}

async fn run_update_cmd(args: UpdateArgs) -> anyhow::Result<()> {
    let cp_url = resolve_cp_url(args.cp_url.as_deref())?;
    let client = cp_client()?;
    if args.nodes.is_empty() {
        update::run_update(&client, &cp_url, args.force)
            .await
            .map_err(anyhow::Error::from)
    } else {
        update::update_nodes(&client, &cp_url, &args.nodes, args.force).await
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    /// The TLS path drains like the plain one: a connection that is open when
    /// the stop begins is waited for, not cut. This is the path a deployed
    /// control plane runs, and it had no drain before `serve_until_stopped`
    /// owned one. The test drives the helper with its own stop, which is why
    /// the helper takes that future rather than the process signal.
    #[tokio::test]
    async fn a_tls_stop_waits_for_an_open_connection() {
        use std::io::Write as _;

        use tokio::io::AsyncWriteExt as _;

        let dir = tempfile::tempdir().unwrap();
        let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let cert_path = dir.path().join("cert.pem");
        let key_path = dir.path().join("key.pem");
        let mut cert_file = std::fs::File::create(&cert_path).unwrap();
        cert_file
            .write_all(certified.cert.pem().as_bytes())
            .unwrap();
        let mut key_file = std::fs::File::create(&key_path).unwrap();
        key_file
            .write_all(certified.key_pair.serialize_pem().as_bytes())
            .unwrap();

        let server_config = bosun_common::tls::load_server_config(&cert_path, &key_path).unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_config));
        // A route that never answers, the way an event stream never completes.
        let app = axum::Router::new().route(
            "/hang",
            axum::routing::get(|| async { std::future::pending::<()>().await }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let (stopping, stopped) = tokio::sync::oneshot::channel();
        let serving = tokio::spawn(serve_until_stopped(
            move |stopped| async move { serve_tls(listener, app, acceptor, "tls", stopped).await },
            async move {
                let _ = stopped.await;
            },
        ));

        // One connection, with a request that will not finish.
        let client_config = bosun_common::tls::load_client_config(Some(&cert_path))
            .unwrap()
            .expect("a CA file builds a client config");
        let connector = tokio_rustls::TlsConnector::from(Arc::new(client_config));
        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let name = tokio_rustls::rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let mut tls = connector.connect(name, stream).await.unwrap();
        tls.write_all(b"GET /hang HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();

        // The stop begins: the connection that is open is waited for, and the
        // drain ends it at the bound rather than cutting it at once.
        let started = std::time::Instant::now();
        let _ = stopping.send(());
        let result = tokio::time::timeout(SHUTDOWN_DRAIN + Duration::from_secs(5), serving)
            .await
            .expect("the drain must end at its bound")
            .unwrap();
        assert!(result.is_ok(), "the server stopped cleanly");
        assert!(
            started.elapsed() >= SHUTDOWN_DRAIN,
            "the stop waits for the open connection rather than cutting it: {:?}",
            started.elapsed()
        );
        drop(tls);
    }

    /// The drain that both serve paths share. A serving future that never
    /// finishes — an open pane's event stream — is abandoned once the wait runs
    /// out, and the process stops anyway. It costs the bound, because the bound
    /// is what the test is about.
    #[tokio::test]
    async fn a_serving_future_that_never_finishes_is_abandoned_at_the_drain() {
        let started = std::time::Instant::now();
        let result = serve_until_stopped(
            |stopped| async move {
                let _ = stopped.await;
                std::future::pending::<()>().await;
                anyhow::Ok(())
            },
            std::future::ready(()),
        )
        .await;
        assert!(result.is_ok(), "the process stops anyway");
        let waited = started.elapsed();
        assert!(
            waited >= SHUTDOWN_DRAIN,
            "the drain is given its full bound, not skipped: {waited:?}"
        );
        assert!(
            waited < SHUTDOWN_DRAIN + Duration::from_secs(2),
            "and the bound ends it, rather than the future: {waited:?}"
        );
    }

    /// A serving future that finishes inside the drain is the one whose result
    /// the caller sees: a stop does not swallow a server failure.
    #[tokio::test]
    async fn a_serving_future_that_finishes_inside_the_drain_returns_its_result() {
        let result = serve_until_stopped(
            |stopped| async move {
                let _ = stopped.await;
                anyhow::bail!("the server failed on the way out");
            },
            std::future::ready(()),
        )
        .await;
        assert!(
            result.is_err(),
            "the serving future's failure reaches the caller"
        );
    }

    #[test]
    fn resolve_cp_url_prefers_flag_over_env_over_stored() {
        let flag = Some("http://flag:8090");
        let env = Some("http://env:8090".to_string());
        let stored = "http://stored:8090".to_string();
        assert_eq!(
            resolve_cp_url_from(flag, env.clone(), stored.clone()),
            "http://flag:8090"
        );
        assert_eq!(
            resolve_cp_url_from(None, env, stored.clone()),
            "http://env:8090"
        );
        assert_eq!(
            resolve_cp_url_from(None, None, stored),
            "http://stored:8090"
        );
    }

    #[test]
    fn an_empty_github_token_literal_is_treated_as_absent() {
        assert_eq!(resolve_github_token(&None).unwrap(), None);
        assert_eq!(resolve_github_token(&Some("".to_string())).unwrap(), None);
        assert_eq!(
            resolve_github_token(&Some("a-secret-token".to_string())).unwrap(),
            Some("a-secret-token".to_string())
        );
    }

    #[test]
    fn node_args_parse_the_rollback_flag_without_a_config() {
        let with_flag = Cli::try_parse_from(["bosun", "node", "--rollback"])
            .expect("--rollback should parse without --config");
        let Command::Node(args) = with_flag.command else {
            panic!("expected the node command");
        };
        assert!(args.rollback);
        assert!(
            args.config.is_none(),
            "a rollback without --config must swap without restarting"
        );

        let with_config =
            Cli::try_parse_from(["bosun", "node", "--rollback", "--config", "x.toml"])
                .expect("--rollback with --config should parse");
        let Command::Node(args) = with_config.command else {
            panic!("expected the node command");
        };
        assert!(args.rollback);
        assert_eq!(
            args.config.as_deref(),
            Some(Path::new("x.toml")),
            "a rollback with --config must restart into the restored binary"
        );

        let without = Cli::try_parse_from(["bosun", "node", "--config", "x.toml"])
            .expect("node args without --rollback should parse");
        let Command::Node(args) = without.command else {
            panic!("expected the node command");
        };
        assert!(!args.rollback);
        assert_eq!(args.config.as_deref(), Some(Path::new("x.toml")));
    }

    #[test]
    fn help_lists_serve_node_and_update_only() {
        use clap::CommandFactory as _;

        let names: Vec<_> = Cli::command()
            .get_subcommands()
            .map(|command| command.get_name().to_string())
            .collect();
        assert_eq!(names, ["serve", "node", "update"]);
    }

    #[test]
    fn update_args_parse_force_and_cp_url() {
        let plain = Cli::try_parse_from(["bosun", "update"]).expect("update should parse");
        let Command::Update(args) = plain.command else {
            panic!("expected the update command");
        };
        assert!(!args.force);
        assert!(args.cp_url.is_none());
        assert!(args.nodes.is_empty(), "no node args means self-update");

        let forced =
            Cli::try_parse_from(["bosun", "update", "--force"]).expect("--force should parse");
        let Command::Update(args) = forced.command else {
            panic!("expected the update command");
        };
        assert!(args.force);
        assert!(args.nodes.is_empty());

        let with_url =
            Cli::try_parse_from(["bosun", "update", "--cp-url", "http://cp:8090", "--force"])
                .expect("--cp-url and --force should parse together");
        let Command::Update(args) = with_url.command else {
            panic!("expected the update command");
        };
        assert!(args.force);
        assert_eq!(args.cp_url.as_deref(), Some("http://cp:8090"));
    }

    #[test]
    fn update_args_parse_named_nodes_as_an_update_command() {
        let with_node =
            Cli::try_parse_from(["bosun", "update", "node-a"]).expect("a node should parse");
        let Command::Update(args) = with_node.command else {
            panic!("expected the update command");
        };
        assert_eq!(args.nodes, ["node-a"]);
        assert!(!args.force);

        let forced = Cli::try_parse_from(["bosun", "update", "node-a", "node-b", "--force"])
            .expect("nodes and --force should parse");
        let Command::Update(args) = forced.command else {
            panic!("expected the update command");
        };
        assert_eq!(args.nodes, ["node-a", "node-b"]);
        assert!(args.force);

        let flag_first = Cli::try_parse_from(["bosun", "update", "--force", "node-a"])
            .expect("--force before a node should parse");
        let Command::Update(args) = flag_first.command else {
            panic!("expected the update command");
        };
        assert_eq!(args.nodes, ["node-a"]);
        assert!(args.force);
    }
}
