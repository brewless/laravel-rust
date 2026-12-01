//! Restores the visitor's hostname, scheme and address on requests that came through the edge.
//!
//! The edge (bunny.net) reaches the container on the container's own address and sends the
//! hostname the visitor asked for in `Cdn-Host`, together with the shared edge secret in
//! `X-Brewless-Edge`. Only with that secret is the hostname believed, and only for the
//! application's own domains and their subdomains.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use laravel::http::{HeaderValue, Middleware, Next, Request, Response, header};

use crate::config::{BrewlessConfig, EDGE_HOST_HEADER, EDGE_SECRET_HEADER};
use crate::secret;

/// Set on a request that carried the edge secret: it came through the edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FromEdge;

/// The visitor's address as the package picked it from `X-Forwarded-For`.
///
/// Laravel for Rust 0.1.2 keeps the address `Request::ip()` answers with in a type a package
/// cannot set, so the address is offered here: `request.extension::<VisitorAddress>()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisitorAddress(pub IpAddr);

/// The global middleware that believes the edge, and nobody else.
#[derive(Debug, Clone)]
pub struct TrustEdge {
    config: Arc<BrewlessConfig>,
}

impl TrustEdge {
    pub(crate) const fn new(config: Arc<BrewlessConfig>) -> Self {
        Self { config }
    }
}

impl Middleware for TrustEdge {
    async fn handle(&self, mut request: Request, next: Next) -> laravel::Result<Response> {
        let config = &self.config;
        let on_container_address = request.header(header::HOST).is_some_and(is_container_address);
        let forwarded_for = forwarded_for(&request);

        // No edge secret, so no edge in front: only the provider's own front end, which appends
        // the address it saw. What a visitor wrote in front of that is not believed.
        if config.edge_secrets.is_empty() {
            if on_container_address {
                mark_secure(&mut request);
            }
            keep_only(&mut request, visitor_address(&forwarded_for, 1));

            return Ok(next.run(request).await);
        }

        let from_edge = request
            .header(EDGE_SECRET_HEADER)
            .is_some_and(|given| secret::accepted(&config.edge_secrets, given));
        let host = if from_edge {
            request
                .header(EDGE_HOST_HEADER)
                .and_then(|host| edge_host(host, &config.domains))
        } else {
            None
        };

        if from_edge {
            request.extensions_mut().insert(FromEdge);
        }

        if let Some(host) = host.and_then(|host| HeaderValue::try_from(host).ok()) {
            request.headers_mut().insert(header::HOST, host);
            // A forwarded host the application chose to trust would win over Host.
            request.headers_mut().remove("x-forwarded-host");
        }

        if from_edge || on_container_address {
            mark_secure(&mut request);
        }

        let visitor = if from_edge {
            visitor_address(&forwarded_for, config.edge_hops.max(1))
        } else {
            None
        };
        keep_only(&mut request, visitor);

        // The secret has done its job; nothing further down needs to see it.
        request.headers_mut().remove(EDGE_SECRET_HEADER);

        Ok(next.run(request).await)
    }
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

/// HTTPS on port 443: the edge and the provider's front end let nothing else through, whatever
/// the container itself saw. `Request::origin()` reads these headers.
fn mark_secure(request: &mut Request) {
    let headers = request.headers_mut();
    headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
    headers.insert("x-forwarded-port", HeaderValue::from_static("443"));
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
    let host = host.rsplit_once(':').map_or(host, |(name, port)| {
        if port.bytes().all(|byte| byte.is_ascii_digit()) {
            name
        } else {
            host
        }
    });
    let host = host.trim_end_matches('.').to_ascii_lowercase();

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

/// `fr-par`, `nl-ams`, `pl-waw`: two letters, a dash, three letters.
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
