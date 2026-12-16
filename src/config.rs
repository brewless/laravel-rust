//! What the package reads from the environment, once, when the application is created.

use std::fmt;

use laravel::config::{Config, Env};

/// The header a release and a command carry the ops secret in.
pub const OPS_SECRET_HEADER: &str = "x-brewless-ops";
/// The header the edge carries the edge secret in.
pub const EDGE_SECRET_HEADER: &str = "x-brewless-edge";
/// The header the edge carries the visitor's hostname in.
pub const EDGE_HOST_HEADER: &str = "cdn-host";
/// Names the header in which the edge sends the token of a private web container
/// (`edge.private_origin`, `X-Auth-Token` at Scaleway).
pub const ORIGIN_TOKEN_HEADER: &str = "x-brewless-origin-token";

/// Seconds an ops request may take: the framework's own limit is 30 seconds per route.
pub const OPS_TIME_LIMIT: u64 = 900;

/// One call works the queue for at most this long: inside one trigger interval and one request.
pub const QUEUE_SECONDS: u64 = 45;

/// The test domains Brewless gives environments an address under, unless
/// `BREWLESS_PREVIEW_DOMAINS` says otherwise.
pub const PREVIEW_DOMAIN: &str = "brewless.dev";

/// Commands that never end by themselves, so they never run over HTTP.
pub const NEVER_ENDING: [&str; 10] = [
    "tinker",
    "serve",
    "queue:work",
    "queue:listen",
    "schedule:work",
    "pail",
    "reverb:start",
    "horizon",
    "octane:start",
    "dev",
];

/// Commands that throw data away, so they never run over HTTP.
pub const DESTRUCTIVE: [&str; 5] = [
    "db:wipe",
    "migrate:fresh",
    "migrate:refresh",
    "migrate:reset",
    "migrate:rollback",
];

/// The `brewless` config section: `laravel::config().section::<BrewlessConfig>()`.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct BrewlessConfig {
    /// `RELEASE`: the release this container runs, as Brewless numbered it.
    pub release: Option<String>,
    /// `BREWLESS_OPS_SECRET`. Without it the ops routes do not exist.
    pub ops_secret: Option<String>,
    /// `BREWLESS_EDGE_SECRET` and `BREWLESS_EDGE_SECRET_PREVIOUS`: the one in force and, while it
    /// is being replaced, the one before it. The same value given twice counts once.
    pub edge_secrets: Vec<String>,
    /// `BREWLESS_EDGE_HOPS` (2): how many entries the edge writes in `X-Forwarded-For`.
    pub edge_hops: usize,
    /// `BREWLESS_DOMAINS`, comma separated; without it the host of `APP_URL`.
    pub domains: Vec<String>,
    /// `BREWLESS_EDGE_CACHE` (3600): seconds the edge may keep a public page; 0 turns it off.
    pub edge_cache: u64,
    /// `BREWLESS_EDGE_VARY_QUERY`, comma separated, `-` for none: the query parameters the edge
    /// keeps a page under (`edge.vary_query`). `None` when Brewless gave none: every parameter counts.
    pub edge_vary_query: Option<Vec<String>>,
    /// `BREWLESS_EDGE_IGNORE_QUERY`, comma separated: the parameters the edge keeps an address
    /// without when the query string is one of them alone (`edge.ignore_query`).
    pub edge_ignore_query: Vec<String>,
    /// `BREWLESS_PREVIEW_DOMAINS` (`brewless.dev`), comma separated: a name under one of these
    /// is the test address Brewless gave the environment.
    pub preview_domains: Vec<String>,
    /// `BREWLESS_REQUIRE_EDGE` (off): with an edge secret, answer visitors only through the edge.
    pub require_edge: bool,
    /// `BREWLESS_QUEUES`, comma separated: the queues the application puts jobs on next to the
    /// one Brewless gave it. A signed job that names any other queue is not run.
    pub queues: Vec<String>,
    /// `BREWLESS_ENVIRONMENT`: the environment, as Brewless names it in every container. Mixed
    /// into the key jobs are signed with, so a job signed in one environment does not run in
    /// another that has the same `APP_KEY`.
    pub environment: Option<String>,
}

impl BrewlessConfig {
    /// Read the section from the environment.
    #[must_use]
    pub fn from_env(env: &Env, app_url: &str) -> Self {
        let text = |key: &str| env.get::<String>(key).filter(|value| !value.is_empty());

        let mut edge_secrets = Vec::new();
        for secret in [text("BREWLESS_EDGE_SECRET"), text("BREWLESS_EDGE_SECRET_PREVIOUS")]
            .into_iter()
            .flatten()
        {
            if !edge_secrets.contains(&secret) {
                edge_secrets.push(secret);
            }
        }

        Self {
            release: text("RELEASE"),
            ops_secret: text("BREWLESS_OPS_SECRET"),
            edge_secrets,
            edge_hops: env
                .get::<String>("BREWLESS_EDGE_HOPS")
                .map_or(2, |hops| usize::try_from(php_int(&hops)).unwrap_or(0)),
            domains: domains(text("BREWLESS_DOMAINS").as_deref(), app_url),
            edge_cache: edge_cache_seconds(set_or_empty(env, "BREWLESS_EDGE_CACHE").as_deref()),
            edge_vary_query: set_or_empty(env, "BREWLESS_EDGE_VARY_QUERY").map(|value| query_names(&value)),
            edge_ignore_query: set_or_empty(env, "BREWLESS_EDGE_IGNORE_QUERY")
                .map_or_else(Vec::new, |value| query_names(&value)),
            preview_domains: listed(
                &env.get::<String>("BREWLESS_PREVIEW_DOMAINS")
                    .unwrap_or_else(|| PREVIEW_DOMAIN.to_owned()),
            ),
            require_edge: text("BREWLESS_REQUIRE_EDGE").is_some_and(|value| is_on(&value)),
            queues: text("BREWLESS_QUEUES").map_or_else(Vec::new, |queues| {
                queues
                    .split(',')
                    .map(|queue| queue.trim().to_owned())
                    .filter(|queue| !queue.is_empty())
                    .collect()
            }),
            environment: text("BREWLESS_ENVIRONMENT")
                .map(|environment| environment.trim().to_owned())
                .filter(|environment| !environment.is_empty()),
        }
    }

    /// Whether visitors are answered only through the edge: asked for with
    /// `BREWLESS_REQUIRE_EDGE`, and there is an edge secret to tell the edge by.
    #[must_use]
    pub fn requires_edge(&self) -> bool {
        self.require_edge && !self.edge_secrets.is_empty()
    }

    /// Whether the application runs on Brewless: it was given a secret or a release number.
    #[must_use]
    pub fn on_brewless(&self) -> bool {
        self.ops_secret.is_some() || !self.edge_secrets.is_empty() || self.release.is_some()
    }

    /// Whether a hostname is the test address of the environment: a name under one of the test
    /// domains. Scaleway sends a request to a container only for names attached to it, so
    /// nobody reaches this container with a test address Brewless did not give it.
    #[must_use]
    pub fn is_preview(&self, host: &str) -> bool {
        let host = without_port(host).trim_end_matches('.').to_ascii_lowercase();

        self.preview_domains.iter().any(|domain| {
            host.strip_suffix(domain.as_str())
                .is_some_and(|name| name.len() > 1 && name.ends_with('.'))
        })
    }

    /// The section of the application being configured.
    pub(crate) fn of(config: &Config) -> Self {
        config.get::<Self>().cloned().unwrap_or_default()
    }
}

/// The secrets stay out of logs and panics: only whether and how many.
impl fmt::Debug for BrewlessConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BrewlessConfig")
            .field("release", &self.release)
            .field("ops_secret", &self.ops_secret.as_ref().map(|_| "set"))
            .field("edge_secrets", &self.edge_secrets.len())
            .field("edge_hops", &self.edge_hops)
            .field("domains", &self.domains)
            .field("edge_cache", &self.edge_cache)
            .field("edge_vary_query", &self.edge_vary_query)
            .field("edge_ignore_query", &self.edge_ignore_query)
            .field("preview_domains", &self.preview_domains)
            .field("require_edge", &self.require_edge)
            .field("queues", &self.queues)
            .field("environment", &self.environment)
            .finish()
    }
}

/// A variable as the container was given it, where set to nothing is not the same as not set.
///
/// The framework reads a variable that is set to nothing as one that is not set. Brewless
/// writes `BREWLESS_EDGE_CACHE=` for "off", as the PHP package reads it, so when the framework
/// has no value the process's own environment is asked whether the name is there at all.
#[must_use]
pub fn set_or_empty(env: &Env, key: &str) -> Option<String> {
    env.get::<String>(key)
        .or_else(|| std::env::var_os(key).map(|value| value.to_string_lossy().trim().to_owned()))
}

/// Whether a switch is on: `true`, `1`, `on` or `yes`. Anything else leaves it off.
#[must_use]
pub fn is_on(value: &str) -> bool {
    matches!(value.trim().to_ascii_lowercase().as_str(), "true" | "1" | "on" | "yes")
}

/// The application's own domains: `BREWLESS_DOMAINS`, or the host of `APP_URL`.
#[must_use]
pub fn domains(named: Option<&str>, app_url: &str) -> Vec<String> {
    listed(named.unwrap_or_else(|| host_of(app_url)))
}

/// Hostnames from a comma separated list, lower case, without dots around them.
#[must_use]
pub fn listed(names: &str) -> Vec<String> {
    names
        .split(',')
        .map(|domain| domain.trim().trim_matches('.').to_ascii_lowercase())
        .filter(|domain| !domain.is_empty())
        .collect()
}

/// A list of query parameters as Brewless gives it: comma separated, case kept, `-` for none.
#[must_use]
pub fn query_names(value: &str) -> Vec<String> {
    if value.trim() == "-" {
        return Vec::new();
    }

    value
        .split(',')
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .collect()
}

/// A `Host` without the port behind it.
#[must_use]
pub fn without_port(host: &str) -> &str {
    match host.rsplit_once(':') {
        Some((name, port)) if !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()) => name,
        _ => host,
    }
}

/// The host of a URL, without scheme, port or path.
fn host_of(url: &str) -> &str {
    let authority = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = authority.split(['/', '?', '#']).next().unwrap_or_default();
    let authority = authority.rsplit_once('@').map_or(authority, |(_, host)| host);

    if authority.starts_with('[') {
        return authority.split_inclusive(']').next().unwrap_or_default();
    }

    authority.split(':').next().unwrap_or_default()
}

/// Seconds for `s-maxage`, the way the PHP package reads `BREWLESS_EDGE_CACHE`:
/// `(int) env('BREWLESS_EDGE_CACHE', 3600)`. Not set is an hour; anything PHP's integer cast
/// makes zero or less turns the edge cache off.
#[must_use]
pub fn edge_cache_seconds(value: Option<&str>) -> u64 {
    value.map_or(3600, |value| u64::try_from(php_int(value)).unwrap_or(0))
}

/// PHP's `(int)` on a string: leading whitespace, a sign and the digits that follow; anything
/// else is 0. `"300"` is 300, `"5m"` is 5, `"off"` and `""` are 0.
#[must_use]
pub fn php_int(value: &str) -> i64 {
    let value = value.trim_start_matches([' ', '\t', '\n', '\r', '\x0b', '\x0c']);
    let (negative, digits) = match value.as_bytes().first() {
        Some(b'-') => (true, &value[1..]),
        Some(b'+') => (false, &value[1..]),
        _ => (false, value),
    };

    let mut number: i64 = 0;
    for digit in digits.bytes().take_while(u8::is_ascii_digit) {
        number = number.saturating_mul(10).saturating_add(i64::from(digit - b'0'));
    }

    if negative { -number } else { number }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_edge_cache_is_an_hour_unless_set() {
        assert_eq!(edge_cache_seconds(None), 3600);
        assert_eq!(edge_cache_seconds(Some("300")), 300);
        assert_eq!(edge_cache_seconds(Some(" 60")), 60);
        assert_eq!(edge_cache_seconds(Some("+60")), 60);
    }

    #[test]
    fn zero_and_what_is_not_a_number_turn_it_off() {
        for off in ["0", "", "off", "false", "-5", "abc", "h1"] {
            assert_eq!(edge_cache_seconds(Some(off)), 0, "{off:?}");
        }
    }

    #[test]
    fn a_number_with_a_tail_counts_as_php_counts_it() {
        assert_eq!(edge_cache_seconds(Some("5m")), 5);
        assert_eq!(edge_cache_seconds(Some("1.5")), 1);
        assert_eq!(edge_cache_seconds(Some("12 hours")), 12);
        assert_eq!(php_int("-12abc"), -12);
        assert_eq!(php_int("99999999999999999999999"), i64::MAX);
    }

    #[test]
    fn the_domains_are_listed_or_come_from_the_app_url() {
        assert_eq!(
            domains(Some("Example.com, shop.example.org ,,"), "https://ignored.test"),
            ["example.com", "shop.example.org"]
        );
        assert_eq!(
            domains(None, "https://proef.example.test:8443/path"),
            ["proef.example.test"]
        );
        assert_eq!(domains(None, "http://localhost"), ["localhost"]);
        assert!(domains(None, "").is_empty());
    }

    #[test]
    fn the_same_edge_secret_twice_counts_once() {
        let env = Env::from_iter([
            ("BREWLESS_EDGE_SECRET", "one"),
            ("BREWLESS_EDGE_SECRET_PREVIOUS", "one"),
            ("BREWLESS_OPS_SECRET", ""),
        ]);
        let config = BrewlessConfig::from_env(&env, "https://example.com");

        assert_eq!(config.edge_secrets, ["one"]);
        assert_eq!(config.ops_secret, None);
        assert_eq!(config.edge_hops, 2);
        assert_eq!(config.edge_cache, 3600);
        assert_eq!(config.domains, ["example.com"]);
    }

    #[test]
    fn a_name_under_a_test_domain_is_the_test_address() {
        let config = BrewlessConfig::from_env(&Env::from_iter([("APP_URL", "https://example.com")]), "");

        assert_eq!(config.preview_domains, ["brewless.dev"]);
        assert!(config.is_preview("acme-shop-test.brewless.dev"));
        assert!(config.is_preview("Acme-Shop-Test.Brewless.dev.:443"));

        for other in [
            "brewless.dev",
            ".brewless.dev",
            "evilbrewless.dev",
            "brewless.dev.evil.test",
            "",
        ] {
            assert!(!config.is_preview(other), "{other}");
        }

        let own = BrewlessConfig::from_env(
            &Env::from_iter([("BREWLESS_PREVIEW_DOMAINS", "Preview.test, x.dev")]),
            "",
        );
        assert_eq!(own.preview_domains, ["preview.test", "x.dev"]);
        assert!(own.is_preview("a.preview.test") && !own.is_preview("a.brewless.dev"));
    }

    #[test]
    fn a_container_without_anything_of_brewless_is_not_on_brewless() {
        assert!(!BrewlessConfig::from_env(&Env::from_iter([("APP_KEY", "")]), "").on_brewless());
        assert!(BrewlessConfig::from_env(&Env::from_iter([("RELEASE", "12")]), "").on_brewless());
        assert!(BrewlessConfig::from_env(&Env::from_iter([("BREWLESS_OPS_SECRET", "x")]), "").on_brewless());
    }

    #[test]
    fn the_edge_is_required_only_when_asked_and_with_a_secret() {
        let config = |vars: &[(&str, &str)]| BrewlessConfig::from_env(&Env::from_iter(vars.iter().copied()), "");

        assert!(!config(&[("BREWLESS_EDGE_SECRET", "one")]).requires_edge());
        assert!(!config(&[("BREWLESS_REQUIRE_EDGE", "true")]).requires_edge());
        assert!(!config(&[("BREWLESS_EDGE_SECRET", "one"), ("BREWLESS_REQUIRE_EDGE", "false")]).requires_edge());
        assert!(!config(&[("BREWLESS_EDGE_SECRET", "one"), ("BREWLESS_REQUIRE_EDGE", "maybe")]).requires_edge());

        for on in ["true", "TRUE", "1", "on", "yes"] {
            assert!(
                config(&[("BREWLESS_EDGE_SECRET", "one"), ("BREWLESS_REQUIRE_EDGE", on)]).requires_edge(),
                "{on}"
            );
        }
    }

    #[test]
    fn debug_never_prints_a_secret() {
        let env = Env::from_iter([
            ("BREWLESS_EDGE_SECRET", "edge-value"),
            ("BREWLESS_OPS_SECRET", "ops-value"),
        ]);
        let printed = format!("{:?}", BrewlessConfig::from_env(&env, ""));

        assert!(
            !printed.contains("edge-value") && !printed.contains("ops-value"),
            "{printed}"
        );
    }
}
