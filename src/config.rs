//! What the package reads from the environment, once, when the application is created.

use std::fmt;

use laravel::config::{Config, Env};

/// The header a release and a command carry the ops secret in.
pub const OPS_SECRET_HEADER: &str = "x-brewless-ops";
/// The header the edge carries the edge secret in.
pub const EDGE_SECRET_HEADER: &str = "x-brewless-edge";
/// The header the edge carries the visitor's hostname in.
pub const EDGE_HOST_HEADER: &str = "cdn-host";

/// Seconds an ops request may take: the framework's own limit is 30 seconds per route.
pub const OPS_TIME_LIMIT: u64 = 900;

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
            edge_cache: edge_cache_seconds(env.get::<String>("BREWLESS_EDGE_CACHE").as_deref()),
        }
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
            .finish()
    }
}

/// The application's own domains: `BREWLESS_DOMAINS`, or the host of `APP_URL`.
#[must_use]
pub fn domains(listed: Option<&str>, app_url: &str) -> Vec<String> {
    let listed = listed.map_or_else(|| host_of(app_url).to_owned(), str::to_owned);

    listed
        .split(',')
        .map(|domain| domain.trim().trim_matches('.').to_ascii_lowercase())
        .filter(|domain| !domain.is_empty())
        .collect()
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
