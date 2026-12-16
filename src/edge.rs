//! Restores the visitor's hostname, scheme and address on requests that came through the edge.
//!
//! The edge (bunny.net) reaches the container on the container's own address and sends the
//! hostname the visitor asked for in `Cdn-Host` (or `X-Forwarded-Host`), together with the shared
//! edge secret in `X-Brewless-Edge`. Only with that secret is the hostname believed, and only for
//! the application's own domains and their subdomains. When the edge names the hostname in
//! `Cdn-Host`, that is the only name read: `X-Forwarded-Host` is the edge's word only when
//! `Cdn-Host` is not there.
//!
//! The container's own address answers too, for whoever knows it. With `BREWLESS_REQUIRE_EDGE`
//! it answers visitors only through the edge: see [`RequireEdge`].
//!
//! # What the framework made of the request, and what is done about it
//!
//! Laravel for Rust works out a request's origin (scheme and host) and the visitor's address
//! once, in its kernel, before any middleware runs, from the forwarded headers of the proxies
//! the application trusts. Generated URLs, redirects and signed URLs use that origin;
//! `Request::ip()` that address. At Scaleway every request reaches the container from a proxy
//! on `127.0.0.1`, whoever sent it, so "which proxy" says nothing: the edge secret does.
//!
//! [`TrustEdge`] is the first middleware. It compares what the kernel believed with what the
//! secret allows:
//!
//! 1. The same: the request goes on.
//! 2. Different, and the application handed over its router ([`run`](crate::run) or
//!    [`behind_edge`](crate::behind_edge)): the request is given the forwarded headers the
//!    secret allows and nothing else, and is sent through the application once more. The kernel
//!    then reads only what was checked. This is the complete answer.
//! 3. Different, without the router: a hostname that came from a forwarded header nobody
//!    vouched for is refused with a 400, because a link in a password mail would carry it.
//!    Anything else goes on with what the kernel made of it.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, OnceLock};

use laravel::axum::Router;
use laravel::axum::extract::ConnectInfo;
use laravel::http::{HeaderValue, Method, Middleware, Next, Request, Response, header};
use tower_service::Service;

use crate::config::{BrewlessConfig, EDGE_HOST_HEADER, EDGE_SECRET_HEADER, ORIGIN_TOKEN_HEADER, without_port};
use crate::ops::FromOps;
use crate::secret;

/// The proxies between a visitor and the application that are not the visitor: the container's
/// own network at the provider. The framework is told to read their forwarded headers.
pub const CONTAINER_NETWORKS: [&str; 7] = [
    "127.0.0.0/8",
    "::1/128",
    "100.64.0.0/10",
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "fc00::/7",
];

/// Set on a request that carried the edge secret: it came through the edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FromEdge;

/// Set on a request that came in on the test address Brewless gives an environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OnPreview;

/// The visitor's address as the package picked it from `X-Forwarded-For`.
///
/// With the application's router handed over ([`run`](crate::run)) this is also what
/// `Request::ip()` answers. Without it `Request::ip()` is the last proxy outside the container's
/// network (an edge server), and the visitor is offered here:
/// `request.extension::<VisitorAddress>()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisitorAddress(pub IpAddr);

/// Set on a request the package sent through the application a second time.
#[derive(Debug, Clone, Copy)]
struct Checked;

/// Where the application's router waits for the requests that pass the kernel a second time.
///
/// A config section of its own: the provider makes one, the middleware holds it, and
/// [`behind_edge`](crate::behind_edge) fills it once the application exists.
#[derive(Clone, Default)]
pub struct EdgeGate {
    router: Arc<OnceLock<Router>>,
}

impl EdgeGate {
    /// Hand over the router. The first one stays.
    pub fn open(&self, router: Router) {
        let _ = self.router.set(router);
    }

    /// Whether the router was handed over.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.router.get().is_some()
    }
}

impl std::fmt::Debug for EdgeGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EdgeGate").field("open", &self.is_open()).finish()
    }
}

/// The global middleware that believes the edge, and nobody else.
#[derive(Debug, Clone)]
pub struct TrustEdge {
    config: Arc<BrewlessConfig>,
    gate: EdgeGate,
}

impl TrustEdge {
    pub(crate) const fn new(config: Arc<BrewlessConfig>, gate: EdgeGate) -> Self {
        Self { config, gate }
    }
}

impl Middleware for TrustEdge {
    async fn handle(&self, mut request: Request, next: Next) -> laravel::Result<Response> {
        // The second time around the kernel read what was checked the first time.
        if request.extension::<Checked>().is_some() {
            return Ok(next.run(request).await);
        }

        // Nothing has touched the request since the kernel read it: this is what it believed.
        let kernel_origin = request.origin();
        let kernel_address = request.ip();
        let forwarded_host = first_value(&request, "x-forwarded-host");
        let peer = request
            .extension::<ConnectInfo<SocketAddr>>()
            .map(|peer| peer.0.ip().to_canonical());

        self.restore(&mut request);

        let origin = request.origin();
        let address = request
            .extension::<VisitorAddress>()
            .map(|visitor| visitor.0)
            .or(peer)
            .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));

        if kernel_origin == origin && kernel_address == address {
            return Ok(next.run(request).await);
        }

        if let Some(router) = self.gate.router.get() {
            // The kernel keeps the address it picked unless it is given one to pick again.
            if let Ok(value) = HeaderValue::try_from(address.to_string()) {
                request.headers_mut().insert("x-forwarded-for", value);
            }
            request.extensions_mut().insert(Checked);

            let mut router = router.clone();
            let response = match router.call(request.into_http()).await {
                Ok(response) => response,
                Err(never) => match never {},
            };

            return Ok(Response::from_http(response));
        }

        // A hostname from a forwarded header that the secret does not cover.
        if forwarded_host.is_some() && authority(&kernel_origin) != authority(&origin) {
            return Ok(Response::new("Bad Request").with_status(400));
        }

        Ok(next.run(request).await)
    }
}

impl TrustEdge {
    /// Leave on the request only what is believed: the hostname the edge names, HTTPS where
    /// nothing else gets through, and the one address in `X-Forwarded-For` that is the visitor's.
    fn restore(&self, request: &mut Request) {
        let config = &self.config;
        let forwarded_for = forwarded_for(request);

        let from_edge = !config.edge_secrets.is_empty()
            && request
                .header(EDGE_SECRET_HEADER)
                .is_some_and(|given| secret::accepted(&config.edge_secrets, given));

        // The edge names the visitor's hostname in a header of its own, or as a proxy does. Its
        // own header is the edge's word: with it there, what a proxy header says is never read,
        // whoever wrote it.
        let host = if from_edge {
            match request.header(EDGE_HOST_HEADER) {
                Some(named) => edge_host(named, &config.domains),
                None => first_value(request, "x-forwarded-host").and_then(|host| edge_host(&host, &config.domains)),
            }
        } else {
            None
        };

        if from_edge {
            request.extensions_mut().insert(FromEdge);
        }

        if let Some(host) = host.and_then(|host| HeaderValue::try_from(host).ok()) {
            request.headers_mut().insert(header::HOST, host);
        }

        let arrived_on = request.header(header::HOST).map(str::to_owned).unwrap_or_default();
        let on_preview = !from_edge && config.is_preview(&arrived_on);
        // Without an edge the provider's front end is the only proxy, and it says how it was reached.
        let front_end_says_https = config.edge_secrets.is_empty()
            && first_value(request, "x-forwarded-proto").is_some_and(|scheme| scheme.eq_ignore_ascii_case("https"));
        let secure = from_edge || on_preview || is_container_address(&arrived_on) || front_end_says_https;

        if on_preview {
            request.extensions_mut().insert(OnPreview);
        }

        // What a proxy says about the hostname and the scheme is never passed on as it came.
        let headers = request.headers_mut();
        for name in [
            "forwarded",
            "x-forwarded-host",
            "x-forwarded-port",
            "x-forwarded-prefix",
            "x-forwarded-proto",
        ] {
            headers.remove(name);
        }
        if secure {
            headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
            headers.insert("x-forwarded-port", HeaderValue::from_static("443"));
        }

        // Through the edge the visitor stands as many entries from the end as the edge writes.
        // Without the edge the provider's front end appended the address it saw itself, so the
        // last entry outside the container's network is whoever connected: never one a visitor
        // wrote in front.
        let hops = if from_edge { config.edge_hops.max(1) } else { 1 };
        keep_only(request, visitor_address(&forwarded_for, hops));

        drop_origin_token(request.headers_mut(), from_edge);

        // The secret has done its job; nothing further down needs to see it.
        request.headers_mut().remove(EDGE_SECRET_HEADER);
    }
}

/// Take the token of a private web container off a request from the edge, and the header that
/// names it off every request. The edge adds the token to every request (`edge.private_origin`)
/// and Scaleway passes it on, so as a header that names a caller it kept every page off the edge
/// (BL-582). The edge writes it over whatever a visitor sent in that header, so nothing of the
/// visitor's is lost. Only with the edge secret, and never a header the package needs further down.
pub fn drop_origin_token(headers: &mut laravel::axum::http::HeaderMap, from_edge: bool) {
    let named = headers
        .remove(ORIGIN_TOKEN_HEADER)
        .and_then(|value| value.to_str().ok().map(str::to_ascii_lowercase));

    if let Some(named) = named.filter(|name| from_edge && is_token_header(name)) {
        headers.remove(named.as_str());
    }
}

/// A header the edge may name as the one that carries its token: a name, and none the package
/// needs further down.
fn is_token_header(name: &str) -> bool {
    let mut characters = name.chars();

    !name.is_empty()
        && name.len() <= 64
        && !matches!(name, "cookie" | "host" | EDGE_HOST_HEADER)
        && !name.starts_with("x-forwarded-")
        && !name.starts_with("x-brewless-")
        && characters.next().is_some_and(|first| first.is_ascii_alphabetic())
        && characters.all(|rest| rest.is_ascii_alphanumeric() || rest == '-')
}

/// The path the provider and Brewless ask on whether the container is up.
pub const HEALTH_PATH: &str = "/up";

/// The global middleware that answers visitors only through the edge, for an application that
/// asks for it with `BREWLESS_REQUIRE_EDGE=true` and has an edge secret.
///
/// Without it the container's own address answers whoever knows it, past the edge's firewall and
/// limits. With it a request that did not carry the edge secret gets a `421`, unless it is one of
/// the calls that never come through the edge:
///
/// - the health check on [`HEALTH_PATH`];
/// - a call with the ops secret, a trigger of the provider and a signed job on `POST /`:
///   [`OpsRoutes`](crate::OpsRoutes) stands in front of this middleware and answers those itself,
///   and marks the ones it passes on;
/// - a request on the test address Brewless gave the environment, which has no edge.
#[derive(Debug, Clone, Copy)]
pub struct RequireEdge;

impl Middleware for RequireEdge {
    async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
        let health = matches!(*request.method(), Method::GET | Method::HEAD) && request.path() == HEALTH_PATH;

        if health
            || request.extension::<FromEdge>().is_some()
            || request.extension::<OnPreview>().is_some()
            || request.extension::<FromOps>().is_some()
        {
            return Ok(next.run(request).await);
        }

        Ok(Response::new("Misdirected Request").with_status(421))
    }
}

/// The first value of a header that lists one value per proxy.
fn first_value(request: &Request, name: &str) -> Option<String> {
    request
        .header(name)
        .and_then(|value| value.split(',').next())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// The host (and port) of an origin, lower case.
fn authority(origin: &str) -> String {
    origin
        .split_once("://")
        .map_or(origin, |(_, authority)| authority)
        .to_ascii_lowercase()
}

/// Every `X-Forwarded-For` the request still carries, as one list.
fn forwarded_for(request: &Request) -> String {
    request
        .headers()
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .collect::<Vec<_>>()
        .join(",")
}

/// `X-Forwarded-For` as only this address, or without it.
fn keep_only(request: &mut Request, address: Option<IpAddr>) {
    match address.and_then(|address| {
        HeaderValue::try_from(address.to_string())
            .ok()
            .map(|value| (address, value))
    }) {
        Some((address, value)) => {
            request.headers_mut().insert("x-forwarded-for", value);
            request.extensions_mut().insert(VisitorAddress(address));
        }
        None => {
            request.headers_mut().remove("x-forwarded-for");
        }
    }
}

/// Whether a hostname is the container's own address at Scaleway:
/// `<name>.functions.fnc.<region>.scw.cloud`, one name under the region's functions domain.
#[must_use]
pub fn is_container_address(host: &str) -> bool {
    let host = without_port(host).trim_end_matches('.').to_ascii_lowercase();

    let Some(rest) = host.strip_suffix(".scw.cloud") else {
        return false;
    };
    let Some((rest, region)) = rest.rsplit_once('.') else {
        return false;
    };
    let Some(name) = rest.strip_suffix(".functions.fnc") else {
        return false;
    };

    is_region(region) && is_label(name)
}

/// `fr-par`, `nl-ams`, `pl-waw`, `it-mil`: two letters, a dash, three letters.
fn is_region(region: &str) -> bool {
    let bytes = region.as_bytes();

    bytes.len() == 6 && bytes[2] == b'-' && bytes[..2].iter().chain(&bytes[3..]).all(u8::is_ascii_lowercase)
}

/// One DNS label of lowercase letters, digits and dashes, not starting or ending with a dash.
fn is_label(label: &str) -> bool {
    let bytes = label.as_bytes();
    let plain = |byte: &u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();

    (1..=63).contains(&bytes.len())
        && bytes.first().is_some_and(plain)
        && bytes.last().is_some_and(plain)
        && bytes.iter().all(|byte| plain(byte) || *byte == b'-')
}

/// The hostname the edge names, when it is one of the application's own domains or a subdomain
/// of one. Anything else keeps the Host it arrived with.
#[must_use]
pub fn edge_host(named: &str, domains: &[String]) -> Option<String> {
    let host = named.to_ascii_lowercase();
    let bytes = host.as_bytes();
    let plain = |byte: &u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();

    let well_formed = (1..=253).contains(&bytes.len())
        && bytes.first().is_some_and(plain)
        && bytes.last().is_some_and(plain)
        && bytes.iter().all(|byte| plain(byte) || *byte == b'.' || *byte == b'-');

    if !well_formed {
        return None;
    }

    domains
        .iter()
        .any(|domain| {
            !domain.is_empty()
                && (host == *domain
                    || host
                        .strip_suffix(domain.as_str())
                        .is_some_and(|subdomain| subdomain.ends_with('.')))
        })
        .then_some(host)
}

/// The address the first proxy saw: behind it sit `hops` entries, once the container network's
/// own entries are taken off the end. `None` when the header is too short to hold it, or when
/// what stands there is not an address.
///
/// Measured through bunny.net with Origin Shield and Scaleway:
/// `visitor, edge, 100.96.2.162, 100.96.34.92`, so two hops name the visitor.
#[must_use]
pub fn visitor_address(forwarded_for: &str, hops: usize) -> Option<IpAddr> {
    let mut forwarded: Vec<&str> = forwarded_for.split(',').map(str::trim).collect();

    while forwarded
        .last()
        .and_then(|entry| entry.parse::<IpAddr>().ok())
        .is_some_and(in_container_network)
    {
        forwarded.pop();
    }

    if hops == 0 || forwarded.len() < hops {
        return None;
    }

    forwarded[forwarded.len() - hops].parse().ok()
}

/// Whether an address is one of the network the container runs in: the provider's own
/// (100.64.0.0/10 at Scaleway), private or loopback. No visitor on the internet has one.
#[must_use]
pub fn in_container_network(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => in_container_network_v4(address),
        IpAddr::V6(address) => address
            .to_ipv4_mapped()
            .map_or_else(|| in_container_network_v6(address), in_container_network_v4),
    }
}

fn in_container_network_v4(address: Ipv4Addr) -> bool {
    let [a, b, ..] = address.octets();

    // 100.64.0.0/10, 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 127.0.0.0/8
    (a == 100 && (64..=127).contains(&b)) || address.is_private() || address.is_loopback()
}

fn in_container_network_v6(address: Ipv6Addr) -> bool {
    let first = address.segments()[0];

    // ::1/128, fc00::/7, fe80::/10
    address.is_loopback() || (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
}

#[cfg(test)]
mod tests {
    use super::*;

    fn address(text: &str) -> Option<IpAddr> {
        Some(text.parse().unwrap())
    }

    fn headers(pairs: &[(&'static str, &'static str)]) -> laravel::axum::http::HeaderMap {
        let mut map = laravel::axum::http::HeaderMap::new();
        for (name, value) in pairs {
            map.insert(*name, HeaderValue::from_static(value));
        }
        map
    }

    #[test]
    fn the_edge_token_of_a_private_origin_goes_no_further() {
        let mut map = headers(&[
            (ORIGIN_TOKEN_HEADER, "X-Auth-Token"),
            ("x-auth-token", "scaleway-secret-key"),
        ]);
        drop_origin_token(&mut map, true);

        assert!(map.get("x-auth-token").is_none());
        assert!(map.get(ORIGIN_TOKEN_HEADER).is_none());
        assert!(!map.keys().any(|name| crate::cache::identifies(name.as_str())));
    }

    #[test]
    fn only_the_edge_names_its_token_header() {
        for (from_edge, named, visitor_kept) in [
            (false, "X-Auth-Token", true),
            (true, "cdn-host", true),
            (true, "x-forwarded-for", true),
        ] {
            let mut map = headers(&[
                ("x-auth-token", "a visitor's own"),
                ("cdn-host", "shop.example"),
                ("x-forwarded-for", "203.0.113.7"),
            ]);
            map.insert(ORIGIN_TOKEN_HEADER, HeaderValue::from_static(named));
            drop_origin_token(&mut map, from_edge);

            assert!(map.get(ORIGIN_TOKEN_HEADER).is_none());
            assert!(map.get("cdn-host").is_some() && map.get("x-forwarded-for").is_some());
            assert_eq!(map.get("x-auth-token").is_some(), visitor_kept);
        }
    }

    #[test]
    fn two_hops_name_the_visitor_behind_origin_shield() {
        let measured = "203.0.113.7,198.51.100.20, 100.96.2.162, 100.96.34.92";

        assert_eq!(visitor_address(measured, 2), address("203.0.113.7"));
    }

    #[test]
    fn what_a_visitor_wrote_in_front_is_not_believed() {
        let forged = "1.2.3.4, 203.0.113.7, 198.51.100.20, 100.96.2.162";

        assert_eq!(visitor_address(forged, 2), address("203.0.113.7"));
        assert_eq!(
            visitor_address("1.2.3.4, 203.0.113.7, 100.96.2.162", 1),
            address("203.0.113.7")
        );
    }

    #[test]
    fn a_header_too_short_names_nobody() {
        assert_eq!(visitor_address("203.0.113.7, 100.96.2.162", 2), None);
        assert_eq!(visitor_address("100.96.2.162, 10.0.0.1", 1), None);
        assert_eq!(visitor_address("203.0.113.7", 0), None);
    }

    #[test]
    fn an_empty_header_names_nobody() {
        assert_eq!(visitor_address("", 1), None);
        assert_eq!(visitor_address("unknown, 198.51.100.20", 2), None);
    }

    #[test]
    fn ipv6_visitors_are_named_too() {
        assert_eq!(
            visitor_address("2001:db8::7, 198.51.100.20, fd00::1, ::1", 2),
            address("2001:db8::7")
        );
    }

    #[test]
    fn container_networks_are_the_providers_private_and_loopback() {
        for inside in [
            "100.64.0.1",
            "100.127.255.255",
            "10.1.2.3",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "127.0.0.1",
            "::1",
            "fc00::1",
            "fdff::1",
            "fe80::1",
            "::ffff:10.0.0.1",
        ] {
            assert!(in_container_network(inside.parse().unwrap()), "{inside}");
        }

        for outside in [
            "100.63.255.255",
            "100.128.0.0",
            "172.32.0.1",
            "8.8.8.8",
            "2001:db8::1",
            "fec0::1",
        ] {
            assert!(!in_container_network(outside.parse().unwrap()), "{outside}");
        }
    }

    #[test]
    fn the_container_address_is_one_name_under_a_regions_functions_domain() {
        assert!(is_container_address(
            "acmeshopprod-abc123.functions.fnc.fr-par.scw.cloud"
        ));
        assert!(is_container_address("X1.functions.fnc.nl-ams.scw.cloud."));
        assert!(is_container_address("x1.functions.fnc.pl-waw.scw.cloud:443"));
        assert!(is_container_address("x1.functions.fnc.it-mil.scw.cloud"));

        for other in [
            "functions.fnc.fr-par.scw.cloud",
            "a.b.functions.fnc.fr-par.scw.cloud",
            "-a.functions.fnc.fr-par.scw.cloud",
            "a.functions.fnc.paris.scw.cloud",
            "a.functions.fnc.fr-par.scw.cloud.evil.test",
            "a.functions.fnc.fr-par.scw.cloud@evil.test",
            "proef.example.test",
            "",
        ] {
            assert!(!is_container_address(other), "{other}");
        }
    }

    #[test]
    fn the_edge_names_only_the_applications_own_domains() {
        let domains = vec!["example.com".to_owned(), "shop.test".to_owned()];

        assert_eq!(edge_host("Example.com", &domains).as_deref(), Some("example.com"));
        assert_eq!(
            edge_host("www.example.com", &domains).as_deref(),
            Some("www.example.com")
        );
        assert_eq!(edge_host("a.b.shop.test", &domains).as_deref(), Some("a.b.shop.test"));

        for other in [
            "evilexample.com",
            "example.com.evil.test",
            "example.com:8080",
            "example.com/",
            ".example.com",
            "example.com.",
            "",
        ] {
            assert_eq!(edge_host(other, &domains), None, "{other}");
        }

        assert_eq!(edge_host("example.com", &[]), None);
    }
}
