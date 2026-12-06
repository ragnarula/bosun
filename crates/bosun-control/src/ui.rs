//! The web front end: the files `build.rs` builds with npm, embedded at
//! compile time by `include_dir!`.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use axum::http::Method;
use axum::http::StatusCode;
use axum::http::header;
use axum::response::IntoResponse;
use axum::response::Response;
use include_dir::Dir;
use include_dir::include_dir;

static DIST: Dir<'static> = include_dir!("$OUT_DIR/web-dist");

/// The top-level paths of the front end's client-side routes by name, read
/// from the file the front end builds its routes from.
static ROUTE_ROOTS: LazyLock<BTreeMap<String, String>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../../web/src/route-roots.json"))
        .expect("web/src/route-roots.json maps names to paths")
});

/// The client-side route paths, so the OAuth callback cannot take one.
static CLIENT_ROUTES: LazyLock<Vec<String>> =
    LazyLock::new(|| ROUTE_ROOTS.values().cloned().collect());

fn route_root(name: &str) -> &'static str {
    ROUTE_ROOTS
        .get(name)
        .unwrap_or_else(|| panic!("web/src/route-roots.json names the {name} route"))
}

/// `team`'s path in the front end, below which its screens sit, so a link
/// opens the same team.
fn team_path(team: &str) -> String {
    format!("{}/{}", route_root("team"), url_component(team))
}

/// `team`'s Work screen, below which each session's screen sits.
pub fn work_path(team: &str) -> String {
    format!("{}{}", team_path(team), route_root("work"))
}

/// `team`'s Setup screen, where the user manages MCP servers.
pub fn setup_path(team: &str) -> String {
    format!("{}{}", team_path(team), route_root("setup"))
}

/// `text` percent-encoded as one path segment.
pub fn url_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Vite names each file below `/assets/` by a hash of its content, so a
/// browser can keep one forever.
const ASSETS_PREFIX: &str = "/assets/";

/// The page with this build's version in its `bosun-version` meta tag. The
/// version is written in here because Vite builds before the binary knows it.
static INDEX_HTML: LazyLock<String> = LazyLock::new(|| {
    let page = DIST
        .get_file("index.html")
        .and_then(|file| file.contents_utf8())
        .expect("the front-end build holds index.html");
    page.replace("{{BOSUN_VERSION}}", bosun_common::version::VERSION)
});

/// The answer to a request outside `/api/` and `/node/`. A path with no file
/// serves the page, so a client-side route loads directly.
pub fn serve(method: &Method, path: &str) -> Response {
    if method != Method::GET && method != Method::HEAD {
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, "GET, HEAD")],
        )
            .into_response();
    }
    let Some(relative) = embedded_path(path) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match DIST.get_file(relative) {
        Some(file) if relative != "index.html" => {
            let cache = if path.starts_with(ASSETS_PREFIX) {
                "public, max-age=31536000, immutable"
            } else {
                "no-cache"
            };
            (
                [
                    (header::CONTENT_TYPE, content_type(relative)),
                    (header::CACHE_CONTROL, cache),
                ],
                file.contents(),
            )
                .into_response()
        }
        // A missing hashed file is a stale page asking for an old build's
        // file, which the page cannot stand in for.
        None if path.starts_with(ASSETS_PREFIX) => StatusCode::NOT_FOUND.into_response(),
        _ => page(),
    }
}

/// Whether the front end uses `path`: the page, a built file, or a
/// client-side route.
pub fn uses_path(path: &str) -> bool {
    path == "/"
        || path.starts_with(ASSETS_PREFIX)
        || embedded_path(path).is_some_and(|relative| DIST.get_file(relative).is_some())
        || CLIENT_ROUTES
            .iter()
            .any(|route| path == route || path.starts_with(&format!("{route}/")))
}

fn page() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            // A browser that kept the page would load an older build's hashed
            // files after an update.
            (header::CACHE_CONTROL, "no-store"),
        ],
        INDEX_HTML.as_str(),
    )
        .into_response()
}

/// `path` relative to the front-end build, or `None` when a segment could step outside
/// it. The embedded lookup matches whole paths only, but refusing here keeps
/// `..` from reaching the page fallback either.
fn embedded_path(path: &str) -> Option<&str> {
    let relative = path.strip_prefix('/')?;
    let safe = relative
        .split('/')
        .all(|segment| segment != ".." && segment != "." && !segment.contains('\\'));
    safe.then_some(relative)
}

fn content_type(path: &str) -> &'static str {
    match path.rsplit_once('.').map(|(_, extension)| extension) {
        Some("html") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json" | "map") => "application/json",
        Some("webmanifest") => "application/manifest+json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("ttf") => "font/ttf",
        Some("avif") => "image/avif",
        Some("txt") => "text/plain; charset=utf-8",
        Some("wasm") => "application/wasm",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use http_body_util::BodyExt;

    use super::*;

    async fn get(path: &str) -> (StatusCode, Option<String>, Option<String>, Vec<u8>) {
        let response = serve(&Method::GET, path);
        let header = |name| {
            response
                .headers()
                .get(name)
                .map(|value: &axum::http::HeaderValue| value.to_str().unwrap().to_string())
        };
        let content_type = header(header::CONTENT_TYPE);
        let cache = header(header::CACHE_CONTROL);
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, content_type, cache, body.to_vec())
    }

    fn hashed_script() -> String {
        let assets = DIST
            .get_dir("assets")
            .expect("the front-end build holds assets/");
        let script = assets
            .files()
            .find(|file| file.path().extension().is_some_and(|ext| ext == "js"))
            .expect("assets/ holds a script");
        format!("/{}", script.path().display())
    }

    #[tokio::test]
    async fn the_root_serves_the_page_unstored_with_the_version() {
        let (status, content_type, cache, body) = get("/").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(content_type.as_deref(), Some("text/html; charset=utf-8"));
        assert_eq!(cache.as_deref(), Some("no-store"));
        let page = String::from_utf8(body).unwrap();
        let meta = format!(
            r#"<meta name="bosun-version" content="{}" />"#,
            bosun_common::version::VERSION
        );
        assert!(page.contains(&meta), "{page}");
        assert_eq!(get("/index.html").await.3, page.into_bytes());
    }

    #[tokio::test]
    async fn a_hashed_asset_is_kept_forever_with_its_content_type() {
        let (status, content_type, cache, body) = get(&hashed_script()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            content_type.as_deref(),
            Some("text/javascript; charset=utf-8")
        );
        assert_eq!(
            cache.as_deref(),
            Some("public, max-age=31536000, immutable")
        );
        assert!(!body.is_empty());
    }

    #[tokio::test]
    async fn a_path_with_no_file_serves_the_page() {
        let page = get("/").await.3;
        for path in [
            "/t/team-1/work",
            "/t/team-1/work/s/abc/edits",
            "/t/team-1/setup",
            "/signin",
            "/invite/abc",
            "/work",
            "/setup",
            "/nothing",
        ] {
            let (status, _, cache, body) = get(path).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            assert_eq!(cache.as_deref(), Some("no-store"), "{path}");
            assert_eq!(body, page, "{path}");
        }
    }

    #[tokio::test]
    async fn a_missing_asset_or_a_path_that_steps_outside_is_not_found() {
        for path in [
            "/assets/index-gone.js",
            "/../Cargo.toml",
            "/assets/../../Cargo.toml",
            "/./index.html",
            "/assets/..\\..\\Cargo.toml",
            "",
        ] {
            let (status, _, _, body) = get(path).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
            assert!(body.is_empty(), "{path}");
        }
    }

    #[test]
    fn only_get_and_head_are_served() {
        assert_eq!(serve(&Method::HEAD, "/").status(), StatusCode::OK);
        let refused = serve(&Method::POST, "/work");
        assert_eq!(refused.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(refused.headers()[header::ALLOW], "GET, HEAD");
    }

    #[tokio::test]
    async fn the_worker_and_the_manifest_are_checked_on_each_load() {
        for (path, expected_type) in [
            ("/sw.js", "text/javascript; charset=utf-8"),
            ("/manifest.webmanifest", "application/manifest+json"),
        ] {
            let (status, content_type, cache, body) = get(path).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            assert_eq!(content_type.as_deref(), Some(expected_type), "{path}");
            assert_eq!(cache.as_deref(), Some("no-cache"), "{path}");
            assert!(!body.is_empty(), "{path}");
        }
    }

    #[tokio::test]
    async fn the_manifest_names_icons_the_build_serves() {
        let manifest: serde_json::Value =
            serde_json::from_slice(&get("/manifest.webmanifest").await.3).unwrap();
        assert_eq!(manifest["start_url"], "/");
        let icons = manifest["icons"].as_array().unwrap();
        assert!(!icons.is_empty());
        for icon in icons {
            let src = icon["src"].as_str().unwrap();
            let (status, content_type, _, _) = get(src).await;
            assert_eq!(status, StatusCode::OK, "{src}");
            assert_eq!(content_type.as_deref(), Some("image/png"), "{src}");
        }
    }

    #[test]
    fn a_teams_screens_sit_below_its_encoded_id() {
        assert_eq!(work_path("team-1"), "/t/team-1/work");
        assert_eq!(setup_path("team 1/x"), "/t/team%201%2Fx/setup");
    }

    #[test]
    fn the_front_end_uses_the_root_assets_built_files_and_client_routes() {
        for path in [
            "/",
            "/index.html",
            "/assets/anything.js",
            "/t/team-1/work",
            "/t/team-1/setup",
            "/signin",
            "/invite/abc",
            "/work",
            "/work/s/abc",
            "/setup",
            "/sw.js",
            "/manifest.webmanifest",
            "/icons/icon-192.png",
        ] {
            assert!(uses_path(path), "{path}");
        }
        for path in [
            "/mcp/oauth/callback",
            "/workshop",
            "/oauth/callback",
            "/team",
        ] {
            assert!(!uses_path(path), "{path}");
        }
    }
}
