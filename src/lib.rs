//! Runs a [Laravel for Rust](https://laravel.com/rust) application on Brewless.
//!
//! Register the provider in `src/app.rs`:
//!
//! ```no_run
//! laravel::Application::configure().with_providers(|providers| {
//!     providers.add(brewless_laravel::BrewlessServiceProvider);
//! });
//! ```
//!
//! It adds three global middleware, in this order, in front of the framework's own:
//!
//! 1. [`TrustEdge`]: believes the hostname, scheme and address the edge reports, with the edge
//!    secret and only then.
//! 2. [`OpsRoutes`]: answers `/_ops/migrate`, `/_ops/command`, `/_ops/status` and the trigger on
//!    `POST /` for Brewless, with the ops secret and only then.
//! 3. [`CacheAtEdge`]: lets the edge keep the answers that are the same for everybody.

pub mod cache;
pub mod config;
pub mod edge;
pub mod ops;
pub mod runtime;
pub mod secret;

use std::sync::Arc;

use laravel::config::{Config, Env};
use laravel::container::Registrar;
use laravel::foundation::ServiceProvider;

pub use crate::cache::CacheAtEdge;
pub use crate::config::BrewlessConfig;
pub use crate::edge::{FromEdge, TrustEdge, VisitorAddress};
pub use crate::ops::OpsRoutes;

/// The version of this package.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The regions Scaleway runs Serverless Containers in. The framework's host check takes names
/// and `*.parent` patterns, so the container's own address is trusted per region.
const CONTAINER_REGIONS: [&str; 3] = ["fr-par", "nl-ams", "pl-waw"];

/// Everything an application needs to run on Brewless.
#[derive(Debug, Clone, Copy, Default)]
pub struct BrewlessServiceProvider;

impl ServiceProvider for BrewlessServiceProvider {
    fn config(&self, config: &mut Config, env: &Env) {
        let app_url = config.app.url.clone();

        config.set(BrewlessConfig::from_env(env, &app_url));
    }

    fn register(&self, app: &mut Registrar) {
        let config = Arc::new(BrewlessConfig::of(app.config()));
        let hosts = trusted_hosts(&config.domains, &app.config().app.url);
        let middleware = app.middleware();

        // In production the framework answers only for the host of APP_URL and its subdomains.
        // An application on Brewless answers for every domain of the environment, and for the
        // container's own address, where an environment without an edge is visited.
        middleware.trust_hosts(hosts);

        // Prepended in reverse: the edge's hostname first, then the ops routes, then the edge cache.
        middleware.prepend(CacheAtEdge::new(config.edge_cache));
        middleware.prepend(OpsRoutes::new(Arc::clone(&config)));
        middleware.prepend(TrustEdge::new(config));
    }
}

/// The hosts the application answers for: its own domains and the host of `APP_URL`, each with
/// its subdomains, and the container's own address at Scaleway.
#[must_use]
pub fn trusted_hosts(domains: &[String], app_url: &str) -> Vec<String> {
    let mut hosts = Vec::new();
    let mut trust = |host: String| {
        if !host.is_empty() && !hosts.contains(&host) {
            hosts.push(host);
        }
    };

    for domain in domains.iter().cloned().chain(config::domains(None, app_url)) {
        trust(format!("*.{domain}"));
        trust(domain);
    }

    for region in CONTAINER_REGIONS {
        trust(format!("*.functions.fnc.{region}.scw.cloud"));
    }

    hosts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_domain_is_trusted_with_its_subdomains() {
        let hosts = trusted_hosts(&["example.com".to_owned()], "https://app.example.org");

        assert_eq!(
            hosts,
            [
                "*.example.com",
                "example.com",
                "*.app.example.org",
                "app.example.org",
                "*.functions.fnc.fr-par.scw.cloud",
                "*.functions.fnc.nl-ams.scw.cloud",
                "*.functions.fnc.pl-waw.scw.cloud",
            ]
        );
    }

    #[test]
    fn a_domain_listed_twice_is_trusted_once() {
        let hosts = trusted_hosts(&["example.com".to_owned()], "https://example.com");

        assert_eq!(hosts.iter().filter(|host| *host == "example.com").count(), 1);
    }
}
