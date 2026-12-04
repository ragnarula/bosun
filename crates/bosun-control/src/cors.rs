//! Cross-origin access to the client API, for a front end served from
//! another origin, such as a desktop shell.

use axum::http::HeaderName;
use axum::http::HeaderValue;
use axum::http::Method;
use axum::http::header;
use tower_http::cors::AllowOrigin;
use tower_http::cors::CorsLayer;

/// A `cors_origins` entry is not an origin a browser sends.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct CorsOriginError(String);

/// The CORS layer for the client API: it allows exactly `origins`, the
/// methods the client routes use, `content-type`, and the `last-event-id`
/// header an `EventSource` sends when it reconnects. No origins
/// means no layer, so only the control plane's own origin can call the API.
pub fn cors_layer(origins: &[String]) -> Result<Option<CorsLayer>, CorsOriginError> {
    if origins.is_empty() {
        return Ok(None);
    }
    let origins = origins
        .iter()
        .map(|origin| parse_origin(origin))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Some(
        CorsLayer::new()
            .allow_origin(AllowOrigin::list(origins))
            .allow_methods([
                Method::GET,
                Method::POST,
                Method::PUT,
                Method::PATCH,
                Method::DELETE,
            ])
            .allow_headers([
                header::CONTENT_TYPE,
                HeaderName::from_static("last-event-id"),
            ]),
    ))
}

/// A browser sends `Origin` as scheme, host and optional port, with no path
/// and no trailing slash, and the layer compares the bytes exactly. An entry
/// in any other form would never match, so it is an error. The check rebuilds
/// the origin by hand rather than with `Url::origin`, which makes the origin of
/// a custom scheme such as `tauri://localhost` opaque.
fn parse_origin(origin: &str) -> Result<HeaderValue, CorsOriginError> {
    let invalid = |reason: &str| {
        CorsOriginError(format!(
            "cors_origins entry {origin:?} is not an origin: {reason}"
        ))
    };
    let url = reqwest::Url::parse(origin).map_err(|error| invalid(&error.to_string()))?;
    let host = url.host_str().ok_or_else(|| invalid("it has no host"))?;
    let rebuilt = match url.port() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    };
    if rebuilt != origin {
        return Err(invalid(&format!("write it as {rebuilt}")));
    }
    HeaderValue::from_str(origin).map_err(|error| invalid(&error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_origins_builds_no_layer() {
        assert!(cors_layer(&[]).unwrap().is_none());
    }

    #[test]
    fn origins_a_browser_sends_build_a_layer() {
        for origin in [
            "http://localhost:1420",
            "https://example.com",
            "tauri://localhost",
        ] {
            assert!(cors_layer(&[origin.to_string()]).unwrap().is_some());
        }
    }

    #[test]
    fn an_entry_that_is_not_an_exact_origin_is_refused() {
        for entry in [
            "http://localhost:1420/",
            "https://example.com/app",
            "https://Example.com",
            "http://example.com:80",
            "example.com",
            "*",
        ] {
            let error = cors_layer(&[entry.to_string()]).unwrap_err();
            assert!(error.to_string().contains(entry), "{error}");
        }
    }
}
