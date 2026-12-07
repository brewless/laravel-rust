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
//! and start the application through the package in `src/main.rs`, so generated URLs, redirects
//! and `Request::ip()` follow the edge:
//!
//! ```no_run
//! fn main() -> std::process::ExitCode {
//!     brewless_laravel::run(laravel::Application::configure())
//! }
//! ```
//!
//! The provider adds these global middleware, in this order, in front of the framework's own:
//!
//! 1. [`TrustEdge`]: believes the hostname, scheme and address the edge reports, with the edge
//!    secret and only then.
//! 2. [`PreviewHost`]: keeps the test address of an environment out of search engines.
//! 3. [`OpsRoutes`]: answers the release, command, schedule, queue and status routes for
//!    Brewless, with the ops secret and only then.
//! 4. [`RequireEdge`], only with `BREWLESS_REQUIRE_EDGE=true`: answers visitors through the edge
//!    and nowhere else.
//! 5. [`CacheAtEdge`]: lets the edge keep the answers that are the same for everybody.
//!
//! It also hands the framework's `sqs` queue connection the key of a queue at Scaleway, and
//! (feature `mail`, on by default) adds the `smtp` mailer Scaleway Transactional Email needs.

pub mod cache;
pub mod config;
pub mod delivery;
pub mod edge;
#[cfg(feature = "s3")]
pub mod files;
pub mod heartbeat;
#[cfg(feature = "mail")]
pub mod mail;
pub mod ops;
pub mod preview;
pub mod queue;
pub mod runtime;
pub mod secret;
pub mod signature;
#[cfg(feature = "sqs")]
pub mod sqs;

use std::process::ExitCode;
use std::sync::Arc;

use laravel::Application;
use laravel::config::{Config, Env};
use laravel::container::Registrar;
use laravel::foundation::{ApplicationBuilder, ServiceProvider};

pub use crate::cache::CacheAtEdge;
pub use crate::config::BrewlessConfig;
pub use crate::edge::{EdgeGate, FromEdge, OnPreview, RequireEdge, TrustEdge, VisitorAddress};
pub use crate::ops::{FromOps, OpsRoutes};
pub use crate::preview::PreviewHost;

/// The version of this package.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The regions Scaleway runs Serverless Containers in. The framework's host check takes names
/// and `*.parent` patterns, so the container's own address is trusted per region.
const CONTAINER_REGIONS: [&str; 4] = ["fr-par", "nl-ams", "pl-waw", "it-mil"];

/// Everything an application needs to run on Brewless.
#[derive(Debug, Clone, Copy, Default)]
pub struct BrewlessServiceProvider;

impl ServiceProvider for BrewlessServiceProvider {
    fn config(&self, config: &mut Config, env: &Env) {
        let app_url = config.app.url.clone();

        config.set(BrewlessConfig::from_env(env, &app_url));
        config.set(EdgeGate::default());

        queue::configure(config, env);
        #[cfg(feature = "mail")]
        mail::configure(config, env);
    }

    fn register(&self, app: &mut Registrar) {
        let config = Arc::new(BrewlessConfig::of(app.config()));
        let gate = app.config().get::<EdgeGate>().cloned().unwrap_or_default();
        let hosts = trusted_hosts(&config, &app.config().app.url);

        #[cfg(feature = "mail")]
        mail::register(app);
        #[cfg(feature = "sqs")]
        queue::register(app);

        let middleware = app.middleware();

        // In production the framework answers only for the host of APP_URL and its subdomains.
        // An application on Brewless answers for every domain of the environment, for the
        // container's own address, and for the test address Brewless gave the environment.
        // Off Brewless it answers for its own domains and nothing the package adds.
        middleware.trust_hosts(hosts);

        // At Scaleway every request arrives from a proxy on 127.0.0.1, with the addresses of the
        // container's network behind the visitor's in X-Forwarded-For. The framework reads a
        // proxy's forwarded headers only when it trusts the proxy; whether they are believed is
        // decided by TrustEdge, with the edge secret. Off Brewless the application's own setting stays.
        if config.on_brewless() {
            middleware.trust_proxies(edge::CONTAINER_NETWORKS);
        }

        // Prepended in reverse: the edge first, then the test address, the ops routes, the edge
        // alone when that was asked for, the edge cache.
        middleware.prepend(CacheAtEdge::new(
            config.edge_cache,
            config.edge_vary_query.clone(),
            config.edge_ignore_query.clone(),
        ));
        if config.requires_edge() {
            middleware.prepend(RequireEdge);
        }
        middleware.prepend(OpsRoutes::new(Arc::clone(&config)));
        middleware.prepend(PreviewHost);
        middleware.prepend(TrustEdge::new(config, gate));
    }
}

/// Run the application: `brewless_laravel::run(app::configure())` in `src/main.rs`, in place of
/// `app::configure().run()`.
///
/// It is the framework's own `run()` (the server and every console command, unchanged) for an
/// application that first handed its router to the package: see [`behind_edge`].
#[must_use = "return the exit code from `main`"]
pub fn run(builder: ApplicationBuilder) -> ExitCode {
    match builder.try_create() {
        Ok(application) => {
            behind_edge(&application);
            application.run()
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

/// Hand the application's router to the package, so a request whose forwarded headers the
/// framework read before they were checked passes through the application once more, with only
/// the headers the edge secret allows. Generated URLs, redirects, signed URLs and `Request::ip()`
/// then follow the edge.
///
/// [`run`] calls it. Call it yourself on an application you create in a test or serve yourself.
/// Without the provider registered it does nothing.
pub fn behind_edge(application: &Application) {
    if let Some(gate) = application.config().get::<EdgeGate>() {
        gate.open(application.clone().into_router());
    }
}

/// The hosts the application answers for: its own domains and the host of `APP_URL`, each with
/// its subdomains, and on Brewless ([`BrewlessConfig::on_brewless`]) the container's own address
/// at Scaleway and the names under the test domains. An application that runs somewhere else
/// answers only for what it named itself.
#[must_use]
pub fn trusted_hosts(config: &BrewlessConfig, app_url: &str) -> Vec<String> {
    let mut hosts = Vec::new();
    let mut trust = |host: String| {
        if !host.is_empty() && !hosts.contains(&host) {
            hosts.push(host);
        }
    };

    for domain in config.domains.iter().cloned().chain(config::domains(None, app_url)) {
        trust(format!("*.{domain}"));
        trust(domain);
    }

    if config.on_brewless() {
        for region in CONTAINER_REGIONS {
            trust(format!("*.functions.fnc.{region}.scw.cloud"));
        }

        for domain in &config.preview_domains {
            trust(format!("*.{domain}"));
        }
    }

    hosts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(domains: &[&str]) -> BrewlessConfig {
        BrewlessConfig {
            release: Some("174".to_owned()),
            domains: domains.iter().map(|domain| (*domain).to_owned()).collect(),
            preview_domains: vec!["brewless.dev".to_owned()],
            ..BrewlessConfig::default()
        }
    }

    #[test]
    fn every_domain_is_trusted_with_its_subdomains() {
        let hosts = trusted_hosts(&config(&["example.com"]), "https://app.example.org");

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
                "*.functions.fnc.it-mil.scw.cloud",
                "*.brewless.dev",
            ]
        );
    }

    #[test]
    fn off_brewless_only_the_applications_own_domains_are_trusted() {
        let elsewhere = BrewlessConfig {
            release: None,
            ..config(&["example.com"])
        };

        assert!(!elsewhere.on_brewless());
        assert_eq!(
            trusted_hosts(&elsewhere, "https://app.example.org"),
            ["*.example.com", "example.com", "*.app.example.org", "app.example.org"]
        );
    }

    #[test]
    fn a_domain_listed_twice_is_trusted_once() {
        let hosts = trusted_hosts(&config(&["example.com"]), "https://example.com");

        assert_eq!(hosts.iter().filter(|host| *host == "example.com").count(), 1);
    }
}
