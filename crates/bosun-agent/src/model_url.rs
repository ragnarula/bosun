//! The check on a team connection's base URL, so no team can make the
//! control plane send requests into its own network.

use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::Ipv6Addr;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use reqwest::Url;
use reqwest::dns::Addrs;
use reqwest::dns::Name;
use reqwest::dns::Resolve;
use reqwest::dns::Resolving;
use reqwest::redirect;
use url::Host;

/// Why a base URL is refused. The message is for the person who set it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ModelUrlRefused {
    #[error("the base URL is not a valid URL")]
    CannotParse,
    #[error("the base URL must start with https://")]
    NotHttps,
    #[error("the base URL has no host")]
    NoHost,
    #[error("the base URL must not contain a user name or password")]
    HasUserInfo,
    #[error("the base URL must not contain a query")]
    HasQuery,
    #[error("the base URL must not contain a fragment")]
    HasFragment,
    #[error("the base URL's host could not be resolved")]
    CannotResolve,
    #[error("the base URL's host is a private or reserved address")]
    RefusedAddress,
}

/// Check the scheme and parts of `url`, and its host when the host is an
/// address. With `allow_private`, `http://` and refused addresses pass;
/// user names, passwords, queries and fragments never do.
pub fn check_form(url: &str, allow_private: bool) -> Result<Url, ModelUrlRefused> {
    let url = Url::parse(url).map_err(|_| ModelUrlRefused::CannotParse)?;
    match url.scheme() {
        "https" => {}
        "http" if allow_private => {}
        _ => return Err(ModelUrlRefused::NotHttps),
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ModelUrlRefused::HasUserInfo);
    }
    if url.query().is_some() {
        return Err(ModelUrlRefused::HasQuery);
    }
    if url.fragment().is_some() {
        return Err(ModelUrlRefused::HasFragment);
    }
    if let Some(address) = address_of(&url)?
        && !allow_private
        && is_refused(address)
    {
        return Err(ModelUrlRefused::RefusedAddress);
    }
    Ok(url)
}

/// How long the check when a connection is saved waits for the host to
/// resolve, so a slow name server cannot hold the request open.
const SAVE_RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);

/// Resolve `url`'s host once and fail when any of its addresses is
/// refused, for the check when a connection is saved. A host that does not
/// resolve within `SAVE_RESOLVE_TIMEOUT` cannot be resolved.
pub async fn check_resolves_public(url: &Url) -> Result<(), ModelUrlRefused> {
    resolves_public_with(url, SAVE_RESOLVE_TIMEOUT, |domain, port| async move {
        tokio::net::lookup_host((domain, port))
            .await
            .map(Iterator::collect)
    })
    .await
}

/// [`check_resolves_public`] with the time limit and the name lookup given.
async fn resolves_public_with<Lookup, Resolving>(
    url: &Url,
    timeout: Duration,
    lookup: Lookup,
) -> Result<(), ModelUrlRefused>
where
    Lookup: FnOnce(String, u16) -> Resolving,
    Resolving: Future<Output = std::io::Result<Vec<SocketAddr>>>,
{
    let port = url.port_or_known_default().unwrap_or(443);
    let addresses: Vec<SocketAddr> = match url.host() {
        None => return Err(ModelUrlRefused::NoHost),
        Some(Host::Domain(domain)) => {
            tokio::time::timeout(timeout, lookup(domain.to_string(), port))
                .await
                .map_err(|_| ModelUrlRefused::CannotResolve)?
                .map_err(|_| ModelUrlRefused::CannotResolve)?
        }
        Some(Host::Ipv4(address)) => vec![SocketAddr::new(IpAddr::V4(address), port)],
        Some(Host::Ipv6(address)) => vec![SocketAddr::new(IpAddr::V6(address), port)],
    };
    public_only(addresses).map(|_| ())
}

/// The address `url`'s host is, or None when the host is a name.
fn address_of(url: &Url) -> Result<Option<IpAddr>, ModelUrlRefused> {
    match url.host() {
        None => Err(ModelUrlRefused::NoHost),
        Some(Host::Domain(_)) => Ok(None),
        Some(Host::Ipv4(address)) => Ok(Some(IpAddr::V4(address))),
        Some(Host::Ipv6(address)) => Ok(Some(IpAddr::V6(address))),
    }
}

/// A resolver that refuses a name when any of its addresses is refused, so
/// a name that comes to resolve to a private address is refused at the
/// next connection.
pub struct PublicOnlyResolver;

impl Resolve for PublicOnlyResolver {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let addresses = tokio::net::lookup_host((name.as_str(), 0)).await?;
            let addresses = public_only(addresses)?;
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}

/// `addresses` when there is at least one and none is refused.
fn public_only(
    addresses: impl IntoIterator<Item = SocketAddr>,
) -> Result<Vec<SocketAddr>, ModelUrlRefused> {
    let addresses: Vec<SocketAddr> = addresses.into_iter().collect();
    if addresses.is_empty() {
        return Err(ModelUrlRefused::CannotResolve);
    }
    if addresses.iter().any(|address| is_refused(address.ip())) {
        return Err(ModelUrlRefused::RefusedAddress);
    }
    Ok(addresses)
}

/// Whether `address` is one a team's base URL must not reach: loopback,
/// private, link-local, unique local, shared address space, unspecified,
/// multicast, broadcast, reserved or documentation, or an IPv6 form that
/// carries one of those IPv4 addresses (IPv4-mapped, IPv4-compatible,
/// NAT64 and 6to4).
pub fn is_refused(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => is_refused_v4(address),
        IpAddr::V6(address) => is_refused_v6(address),
    }
}

fn is_refused_v4(address: Ipv4Addr) -> bool {
    let [a, b, _, _] = address.octets();
    address.is_unspecified()
        || a == 0
        || address.is_loopback()
        || address.is_private()
        || address.is_link_local()
        || (a == 100 && (64..128).contains(&b))
        || address.is_multicast()
        || address.is_documentation()
        // 192.0.0.0/24 is for protocol assignments, 198.18.0.0/15 for
        // benchmarks.
        || (a == 192 && b == 0 && address.octets()[2] == 0)
        || (a == 198 && (b & 0xfe) == 18)
        // 240.0.0.0/4 is reserved and holds the broadcast address.
        || a >= 240
}

fn is_refused_v6(address: Ipv6Addr) -> bool {
    let segments = address.segments();
    if address.is_unspecified() || address.is_loopback() || address.is_multicast() {
        return true;
    }
    // fc00::/7 unique local, fe80::/10 link-local and fec0::/10 site-local.
    if (segments[0] & 0xfe00) == 0xfc00 || (segments[0] & 0xff80) == 0xfe80 {
        return true;
    }
    // 64:ff9b:1::/48 is local-use NAT64 and 100::/64 discards.
    if segments[..3] == [0x64, 0xff9b, 1] || segments[..4] == [0x100, 0, 0, 0] {
        return true;
    }
    // 2001:db8::/32 and 3fff::/20 are for documentation.
    if (segments[0] == 0x2001 && segments[1] == 0x0db8) || (segments[0] & 0xfff0) == 0x3ff0 {
        return true;
    }
    embedded_v4(address).is_some_and(is_refused_v4)
}

/// The IPv4 address an IPv6 address carries: IPv4-mapped (::ffff:0:0/96),
/// IPv4-compatible (::/96), IPv4-translated (::ffff:0:0:0/96), NAT64
/// (64:ff9b::/96) or 6to4 (2002::/16).
fn embedded_v4(address: Ipv6Addr) -> Option<Ipv4Addr> {
    let segments = address.segments();
    let octets = address.octets();
    let last = Ipv4Addr::new(octets[12], octets[13], octets[14], octets[15]);
    if let Some(mapped) = address.to_ipv4() {
        return Some(mapped);
    }
    if segments[..6] == [0x64, 0xff9b, 0, 0, 0, 0] || segments[..6] == [0, 0, 0, 0, 0xffff, 0] {
        return Some(last);
    }
    if segments[0] == 0x2002 {
        return Some(Ipv4Addr::new(octets[2], octets[3], octets[4], octets[5]));
    }
    None
}

/// The reason a team call was refused, when `error` or one of its sources
/// is the team client's refusal.
pub fn refusal_in(error: &(dyn std::error::Error + 'static)) -> Option<ModelUrlRefused> {
    let mut source = Some(error);
    while let Some(error) = source {
        if let Some(reason) = error.downcast_ref::<ModelUrlRefused>() {
            return Some(reason.clone());
        }
        source = error.source();
    }
    None
}

/// The HTTP client team connections send through, and whether private
/// base URLs are allowed.
#[derive(Clone)]
pub struct TeamHttp {
    client: reqwest::Client,
    allow_private: bool,
}

impl TeamHttp {
    /// With `allow_private`, team connections share `shared`, as the
    /// operator's defaults do. Otherwise they get their own client that
    /// resolves names through `PublicOnlyResolver`, sends only `https://`,
    /// follows no redirects and uses no proxy, because a proxy resolves the
    /// host itself and the resolver would never see it. The client does not
    /// resolve a host that is an address, so `check` covers those.
    pub fn new(shared: &reqwest::Client, allow_private: bool) -> reqwest::Result<Self> {
        let client = if allow_private {
            shared.clone()
        } else {
            unchecked_builder()
                .dns_resolver(Arc::new(PublicOnlyResolver))
                .https_only(true)
                .build()?
        };
        Ok(Self {
            client,
            allow_private,
        })
    }

    /// Check a stored base URL under this client's setting. Every team call
    /// must pass its base URL through this before the call, because the
    /// client checks only names and the setting may have changed since the
    /// URL was saved.
    pub fn check(&self, url: &str) -> Result<Url, ModelUrlRefused> {
        check_form(url, self.allow_private)
    }

    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }

    pub fn allow_private(&self) -> bool {
        self.allow_private
    }
}

/// The team client's settings that do not depend on the address.
fn unchecked_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .redirect(redirect::Policy::none())
        .no_proxy()
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use axum::response::IntoResponse;

    use super::*;
    use crate::test_support::FakeProvider;

    fn refused(address: &str) -> bool {
        is_refused(address.parse().unwrap())
    }

    #[test]
    fn each_refused_ipv4_range_is_refused() {
        for address in [
            "0.0.0.0",
            "0.1.2.3",
            "127.0.0.1",
            "127.255.255.254",
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "100.127.255.255",
            "224.0.0.1",
            "239.255.255.255",
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.1",
            "192.0.0.8",
            "198.18.0.1",
            "198.19.255.255",
            "240.0.0.1",
            "255.255.255.255",
        ] {
            assert!(refused(address), "{address}");
        }
    }

    #[test]
    fn each_refused_ipv6_range_is_refused() {
        for address in [
            "::",
            "::1",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "febf::1",
            "fec0::1",
            "ff02::1",
            "2001:db8::1",
            "3fff::1",
            "64:ff9b:1::1",
            "100::1",
        ] {
            assert!(refused(address), "{address}");
        }
    }

    #[test]
    fn ipv6_forms_of_refused_ipv4_addresses_are_refused() {
        for address in [
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:100.64.0.1",
            "::127.0.0.1",
            "::ffff:0:7f00:1",
            "::ffff:0:a00:5",
            "64:ff9b::a9fe:a9fe",
            "2002:a00:1::1",
        ] {
            assert!(refused(address), "{address}");
        }
    }

    #[test]
    fn public_addresses_pass() {
        for address in [
            "1.1.1.1",
            "8.8.8.8",
            "100.63.255.255",
            "100.128.0.0",
            "172.15.255.255",
            "172.32.0.0",
            "192.0.1.1",
            "198.17.255.255",
            "198.20.0.0",
            "2606:4700:4700::1111",
            "::ffff:1.1.1.1",
            "64:ff9b::808:808",
            "2002:808:808::1",
        ] {
            assert!(!refused(address), "{address}");
        }
    }

    #[test]
    fn https_url_with_a_name_passes() {
        let url = check_form("https://api.example.com/v1", false).unwrap();
        assert_eq!(url.host_str(), Some("api.example.com"));
    }

    #[test]
    fn http_is_refused() {
        assert_eq!(
            check_form("http://api.example.com", false),
            Err(ModelUrlRefused::NotHttps)
        );
    }

    #[test]
    fn other_schemes_are_refused_even_when_private_is_allowed() {
        assert_eq!(
            check_form("file:///etc/passwd", true),
            Err(ModelUrlRefused::NotHttps)
        );
    }

    #[test]
    fn a_url_that_does_not_parse_is_refused() {
        assert_eq!(
            check_form("not a url", false),
            Err(ModelUrlRefused::CannotParse)
        );
    }

    #[test]
    fn user_name_password_query_and_fragment_are_refused_even_when_private_is_allowed() {
        for allow_private in [false, true] {
            for (url, reason) in [
                ("https://me@api.example.com", ModelUrlRefused::HasUserInfo),
                (
                    "https://me:secret@api.example.com",
                    ModelUrlRefused::HasUserInfo,
                ),
                (
                    "https://:secret@api.example.com",
                    ModelUrlRefused::HasUserInfo,
                ),
                ("https://api.example.com/?a=b", ModelUrlRefused::HasQuery),
                ("https://api.example.com/?", ModelUrlRefused::HasQuery),
                ("https://api.example.com/#top", ModelUrlRefused::HasFragment),
            ] {
                assert_eq!(check_form(url, allow_private), Err(reason), "{url}");
            }
        }
    }

    #[test]
    fn a_refused_literal_address_is_refused() {
        for url in [
            "https://127.0.0.1",
            "https://169.254.169.254/latest",
            "https://[::1]:8443",
            "https://[::ffff:10.0.0.1]",
            "https://2130706433",
            "https://127.1",
            "https://0x7f.1",
            "https://0177.0.0.1",
            "https://127.0.0.1.",
        ] {
            assert_eq!(
                check_form(url, false),
                Err(ModelUrlRefused::RefusedAddress),
                "{url}"
            );
        }
    }

    #[test]
    fn a_public_literal_address_passes() {
        assert!(check_form("https://1.1.1.1", false).is_ok());
    }

    #[test]
    fn allow_private_allows_http_to_loopback() {
        assert!(check_form("http://127.0.0.1:8080/v1", true).is_ok());
        assert!(check_form("http://[::1]", true).is_ok());
    }

    fn at(address: &str) -> SocketAddr {
        SocketAddr::new(address.parse().unwrap(), 443)
    }

    #[test]
    fn a_name_with_only_public_addresses_passes() {
        let addresses = vec![at("1.1.1.1"), at("2606:4700:4700::1111")];
        assert_eq!(public_only(addresses.clone()), Ok(addresses));
    }

    #[test]
    fn a_name_with_a_public_and_a_private_address_is_refused() {
        assert_eq!(
            public_only([at("1.1.1.1"), at("10.0.0.1")]),
            Err(ModelUrlRefused::RefusedAddress)
        );
    }

    #[test]
    fn a_name_with_no_address_is_refused() {
        assert_eq!(public_only([]), Err(ModelUrlRefused::CannotResolve));
    }

    #[tokio::test]
    async fn a_literal_refused_address_does_not_resolve_public() {
        let url = Url::parse("https://10.0.0.1").unwrap();
        assert_eq!(
            check_resolves_public(&url).await,
            Err(ModelUrlRefused::RefusedAddress)
        );
    }

    #[tokio::test]
    async fn localhost_does_not_resolve_public() {
        let url = Url::parse("https://localhost").unwrap();
        assert_eq!(
            check_resolves_public(&url).await,
            Err(ModelUrlRefused::RefusedAddress)
        );
    }

    #[tokio::test]
    async fn a_name_that_does_not_resolve_in_time_cannot_be_resolved() {
        let url = Url::parse("https://slow.example").unwrap();
        assert_eq!(
            resolves_public_with(&url, Duration::from_millis(10), |_, _| {
                std::future::pending()
            })
            .await,
            Err(ModelUrlRefused::CannotResolve)
        );
    }

    async fn redirecting_server() -> FakeProvider {
        FakeProvider::start(|_| {
            (
                StatusCode::FOUND,
                [("location", "http://169.254.169.254/latest")],
            )
                .into_response()
        })
        .await
    }

    // The server is on loopback, which the resolver refuses, so this uses
    // the team client's settings without the resolver.
    #[tokio::test]
    async fn the_team_client_does_not_follow_a_redirect() {
        let server = redirecting_server().await;
        let client = unchecked_builder().build().unwrap();
        let response = client
            .post(server.url())
            .json(&serde_json::json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FOUND);
    }

    #[tokio::test]
    async fn the_resolver_refuses_a_name_for_loopback_at_connection() {
        let server = FakeProvider::start(|_| StatusCode::OK.into_response()).await;
        let client = unchecked_builder()
            .dns_resolver(Arc::new(PublicOnlyResolver))
            .build()
            .unwrap();
        let url = format!("http://localhost:{}", server.addr.port());
        let error = client
            .post(url)
            .json(&serde_json::json!({}))
            .send()
            .await
            .unwrap_err();
        assert_eq!(refusal_in(&error), Some(ModelUrlRefused::RefusedAddress));
    }

    #[test]
    fn the_team_check_refuses_a_stored_private_address() {
        let team = TeamHttp::new(&reqwest::Client::new(), false).unwrap();
        for url in ["https://127.0.0.1:8443", "https://10.0.0.5"] {
            assert_eq!(
                team.check(url),
                Err(ModelUrlRefused::RefusedAddress),
                "{url}"
            );
        }
    }

    #[tokio::test]
    async fn the_team_client_refuses_http() {
        let server = FakeProvider::start(|_| StatusCode::OK.into_response()).await;
        let team = TeamHttp::new(&reqwest::Client::new(), false).unwrap();
        let result = team
            .client()
            .post(server.url())
            .json(&serde_json::json!({}))
            .send()
            .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn allow_private_sends_team_connections_to_loopback() {
        let server = FakeProvider::start(|_| StatusCode::OK.into_response()).await;
        let team = TeamHttp::new(&reqwest::Client::new(), true).unwrap();
        let response = team
            .client()
            .post(server.url())
            .json(&serde_json::json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
}
