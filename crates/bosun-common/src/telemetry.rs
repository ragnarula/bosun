use std::env;

use anyhow::Context;
use tracing_subscriber::EnvFilter;

/// tokio-postgres logs each statement's parameters at debug, and those hold
/// prompts, messages and sealed values, so its level stays at info unless the
/// operator's filter names it.
const POSTGRES_TARGET: &str = "tokio_postgres";

pub fn setup_logging(cli_filter: Option<&str>) -> Result<(), anyhow::Error> {
    let filter = log_filter(cli_filter, env::var("RUST_LOG").ok().as_deref());
    let filter = EnvFilter::try_new(filter).context("failed to parse log filter")?;

    // Logs go to stderr, so a command's own output on stdout, such as an
    // invitation link, stays apart from them.
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
    Ok(())
}

/// The filter directives: the CLI filter, then `RUST_LOG`, then `info`, with
/// tokio-postgres held at info unless the chosen filter names it.
fn log_filter(cli_filter: Option<&str>, env_filter: Option<&str>) -> String {
    let filter = cli_filter.or(env_filter).unwrap_or("info").to_string();
    let names_postgres = filter
        .split(',')
        .any(|directive| directive.trim().starts_with(POSTGRES_TARGET));
    if names_postgres {
        filter
    } else {
        format!("{filter},{POSTGRES_TARGET}=info")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cli_filter_wins_over_rust_log_and_both_over_info() {
        assert_eq!(
            log_filter(Some("warn"), Some("debug")),
            "warn,tokio_postgres=info"
        );
        assert_eq!(log_filter(None, Some("debug")), "debug,tokio_postgres=info");
        assert_eq!(log_filter(None, None), "info,tokio_postgres=info");
    }

    #[test]
    fn a_filter_that_names_tokio_postgres_is_kept_as_it_is() {
        assert_eq!(
            log_filter(Some("debug,tokio_postgres=debug"), None),
            "debug,tokio_postgres=debug"
        );
        assert_eq!(
            log_filter(None, Some("info, tokio_postgres::query=trace")),
            "info, tokio_postgres::query=trace"
        );
    }

    #[test]
    fn the_built_filter_parses() {
        assert!(EnvFilter::try_new(log_filter(Some("bosun_control=debug"), None)).is_ok());
    }
}
