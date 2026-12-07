//! Lets the edge keep the answers that are the same for everybody.
//!
//! A serverless container sleeps only after a quiet spell. Behind an edge that caches nothing,
//! every visitor and every crawler wakes it. An answer that cannot depend on who asked gets
//! `Cache-Control: public, max-age=0, s-maxage=<seconds>`: kept at the edge, never in a browser.

use laravel::http::{HeaderMap, HeaderValue, Method, Middleware, Next, Request, Response, header};

/// Answers that are the same on every request for the same address.
const CACHEABLE: [u16; 5] = [200, 301, 308, 404, 410];

/// What an answer may vary on and still be the same for every GET.
const SAME_FOR_EVERY_GET: [&str; 3] = [
    "accept-encoding",
    "access-control-request-method",
    "access-control-request-headers",
];

/// The global middleware that marks public answers for the edge.
///
/// An answer to a request whose query string the edge does not keep apart is never kept
/// ([`query_kept_apart`]): the edge would give it to everybody who asks for the address without
/// the parameter it showed.
#[derive(Debug, Clone)]
pub struct CacheAtEdge {
    seconds: u64,
    vary_query: Option<Vec<String>>,
    ignore_query: Vec<String>,
}

impl CacheAtEdge {
    pub(crate) const fn new(seconds: u64, vary_query: Option<Vec<String>>, ignore_query: Vec<String>) -> Self {
        Self {
            seconds,
            vary_query,
            ignore_query,
        }
    }
}

impl Middleware for CacheAtEdge {
    async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
        let read = self.seconds > 0 && (request.method() == Method::GET || request.method() == Method::HEAD);
        let anonymous = read
            && anonymous(request.method(), request.path(), request.headers())
            && query_kept_apart(
                request.uri().query().unwrap_or(""),
                self.vary_query.as_deref(),
                &self.ignore_query,
            );
        let mut response = next.run(request).await;

        if !read {
            return Ok(response);
        }

        let status = response.status().as_u16();

        if anonymous && same_for_everybody(status, response.headers()) {
            if let Ok(value) = HeaderValue::try_from(header_value(lifetime(status, self.seconds))) {
                response.headers_mut().insert(header::CACHE_CONTROL, value);
            }
        } else if !response.headers().contains_key(header::CACHE_CONTROL) {
            // Not for everybody, and the application did not say: said here, so no setting of the
            // edge decides whether it is kept.
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static(NOT_KEPT));
        }

        Ok(response)
    }
}

/// What an answer to a GET or HEAD says when it is not kept and says nothing itself.
pub const NOT_KEPT: &str = "no-cache, private";

/// The longest a `404` is kept: an address that is not there yet may be there a minute later.
pub const NOT_FOUND_SECONDS: u64 = 60;

/// What a kept answer says.
#[must_use]
pub fn header_value(seconds: u64) -> String {
    format!("public, max-age=0, s-maxage={seconds}")
}

/// How long an answer of this status is kept.
#[must_use]
pub fn lifetime(status: u16, seconds: u64) -> u64 {
    if status == 404 {
        seconds.min(NOT_FOUND_SECONDS)
    } else {
        seconds
    }
}

/// Nothing in the request says who is asking: a GET or HEAD without cookies, without
/// `Authorization` and without any other header that names the caller, and not for the package's
/// own routes.
#[must_use]
pub fn anonymous(method: &Method, path: &str, headers: &HeaderMap) -> bool {
    (method == Method::GET || method == Method::HEAD)
        && !is_ops_path(path)
        && !headers.contains_key(header::COOKIE)
        && !headers.keys().any(|name| identifies(name.as_str()))
}

/// Whether the edge keeps the answer to this query string under an address of its own.
///
/// Not when it leaves a parameter of it out of the address it keeps a page under: one that `vary`
/// does not name (when Brewless gave `edge.vary_query`), one given twice, or a query string that is
/// one parameter of `ignore` (`edge.ignore_query`) alone, which the edge matches as `ref=*` or
/// `utm_*` against the whole query string. The same rule as `brewless/laravel` 1.16.0.
#[must_use]
pub fn query_kept_apart(query: &str, vary: Option<&[String]>, ignore: &[String]) -> bool {
    if query.is_empty() {
        return true;
    }

    if !query.contains('&') {
        let query = query.to_ascii_lowercase();
        let ignored = ignore.iter().any(|parameter| {
            let parameter = parameter.to_ascii_lowercase();
            parameter.strip_suffix('*').map_or_else(
                || query.starts_with(&format!("{parameter}=")),
                |prefix| query.starts_with(prefix),
            )
        });

        if ignored {
            return false;
        }
    }

    let Some(vary) = vary else {
        return true;
    };

    let mut seen: Vec<&str> = Vec::new();

    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let name = pair.split_once('=').map_or(pair, |(name, _)| name);

        // A name the edge leaves out, or one given twice, of which the edge and the application may read another value.
        if !vary.iter().any(|kept| kept == name) || seen.contains(&name) {
            return false;
        }

        seen.push(name);
    }

    true
}

/// Whether a request header says who is asking, or asks for another form of the same address.
///
/// `Authorization` and `Proxy-Authorization`, and the names applications give a key or a token of
/// their own (`X-Api-Key`, `X-Auth-Token`, `X-Session-Id`, `X-XSRF-TOKEN`, `X-Tenant`). Also
/// `X-Requested-With` and `X-Inertia`, with which a script asks for data where a visitor gets a
/// page. Header names arrive in lower case.
#[must_use]
pub fn identifies(name: &str) -> bool {
    const PARTS: [&str; 9] = [
        "auth",
        "token",
        "api-key",
        "apikey",
        "secret",
        "session",
        "signature",
        "tenant",
        "xsrf",
    ];
    const WHOLE: [&str; 2] = ["x-requested-with", "x-inertia"];

    // The edge's own proof is the edge's, not the visitor's.
    if name.starts_with("x-brewless-") {
        return false;
    }

    WHOLE.contains(&name) || PARTS.iter().any(|part| name.contains(part))
}

/// The answer is one of the kept statuses, sets no cookie, carries no `Cache-Control` of the
/// application's own and varies on nothing but `Accept-Encoding`.
///
/// The framework's CORS middleware puts `Vary: access-control-request-method,
/// access-control-request-headers` on every answer of an `api` route. Only a preflight (`OPTIONS`)
/// carries those headers and only a GET or HEAD is kept, so they do not count either.
#[must_use]
pub fn same_for_everybody(status: u16, headers: &HeaderMap) -> bool {
    CACHEABLE.contains(&status)
        && !headers.contains_key(header::SET_COOKIE)
        && !headers.contains_key(header::CACHE_CONTROL)
        && varies_on_encoding_only(headers)
}

fn varies_on_encoding_only(headers: &HeaderMap) -> bool {
    headers.get_all(header::VARY).iter().all(|value| {
        value.to_str().is_ok_and(|value| {
            value
                .split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .all(|name| SAME_FOR_EVERY_GET.iter().any(|same| name.eq_ignore_ascii_case(same)))
        })
    })
}

/// `/_ops` and everything under it.
#[must_use]
pub fn is_ops_path(path: &str) -> bool {
    path == "/_ops" || path.starts_with("/_ops/")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.append(*name, HeaderValue::from_static(value));
        }
        headers
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn only_a_query_string_the_edge_keeps_apart_is_kept() {
        let vary = names(&["repository", "page"]);
        let ignore = names(&["ref", "utm_*"]);

        assert!(query_kept_apart("", Some(&vary), &ignore));
        assert!(query_kept_apart("q=x", None, &[]));
        assert!(query_kept_apart("repository=laravel&page=2", Some(&vary), &[]));
        assert!(!query_kept_apart("q=x", Some(&vary), &[]));
        assert!(!query_kept_apart("repository=laravel&q=x", Some(&vary), &[]));
        assert!(!query_kept_apart("Page=2", Some(&vary), &[]));
        assert!(!query_kept_apart("page=1&page=2", Some(&vary), &[]));
        assert!(!query_kept_apart("page%5B%5D=1", Some(&vary), &[]));
        assert!(!query_kept_apart("page=2", Some(&[]), &[]));
        assert!(!query_kept_apart("ref=directory", None, &ignore));
        assert!(!query_kept_apart("utm_source=mail", None, &ignore));
        assert!(!query_kept_apart("REF=x", None, &ignore));
        assert!(query_kept_apart("ref=directory&page=2", None, &ignore));
        assert!(query_kept_apart("referrer=x", None, &ignore));
    }

    #[test]
    fn a_plain_get_is_anonymous() {
        assert!(anonymous(&Method::GET, "/", &headers(&[])));
        assert!(anonymous(&Method::HEAD, "/hello", &headers(&[("accept", "text/html")])));
    }

    #[test]
    fn a_request_that_says_who_asks_is_not() {
        assert!(!anonymous(&Method::POST, "/", &headers(&[])));
        assert!(!anonymous(&Method::GET, "/", &headers(&[("cookie", "a=b")])));
        assert!(!anonymous(
            &Method::GET,
            "/",
            &headers(&[("authorization", "Bearer x")])
        ));
    }

    #[test]
    fn a_key_or_a_token_under_a_name_of_the_applications_own_says_who_asks() {
        for name in [
            "x-api-key",
            "x-auth-token",
            "proxy-authorization",
            "x-csrf-token",
            "x-xsrf-token",
            "x-session-id",
            "x-tenant",
            "x-hub-signature-256",
            "x-requested-with",
            "x-inertia",
        ] {
            assert!(identifies(name), "{name}");
            assert!(!anonymous(&Method::GET, "/api/me", &headers(&[(name, "x")])), "{name}");
        }
    }

    #[test]
    fn what_every_browser_and_the_edge_send_does_not() {
        for name in [
            "accept",
            "accept-language",
            "user-agent",
            "referer",
            "cdn-host",
            "cdn-requestid",
            "x-forwarded-for",
            "x-brewless-edge",
            "x-brewless-edge-token",
            "if-none-match",
        ] {
            assert!(!identifies(name), "{name}");
        }
    }

    #[test]
    fn a_page_that_is_not_there_is_kept_for_a_minute_at_most() {
        assert_eq!(lifetime(404, 3600), 60);
        assert_eq!(lifetime(404, 30), 30);
        assert_eq!(lifetime(200, 3600), 3600);
        assert_eq!(lifetime(410, 3600), 3600);
    }

    #[test]
    fn the_ops_routes_are_never_kept() {
        assert!(!anonymous(&Method::GET, "/_ops/status", &headers(&[])));
        assert!(!anonymous(&Method::GET, "/_ops", &headers(&[])));
        assert!(anonymous(&Method::GET, "/_opsy", &headers(&[])));
    }

    #[test]
    fn an_answer_without_a_cookie_or_a_choice_is_kept() {
        assert!(same_for_everybody(200, &headers(&[("content-type", "text/html")])));
        assert!(same_for_everybody(404, &headers(&[("vary", "Accept-Encoding")])));
        assert!(same_for_everybody(301, &headers(&[])));
        assert!(same_for_everybody(
            200,
            &headers(&[("vary", "access-control-request-method, access-control-request-headers")])
        ));
        assert!(!same_for_everybody(
            200,
            &headers(&[("vary", "origin, access-control-request-method")])
        ));
    }

    #[test]
    fn an_answer_for_one_visitor_is_not() {
        assert!(!same_for_everybody(200, &headers(&[("set-cookie", "s=1")])));
        assert!(!same_for_everybody(200, &headers(&[("cache-control", "no-store")])));
        assert!(!same_for_everybody(200, &headers(&[("cache-control", "max-age=60")])));
        assert!(!same_for_everybody(200, &headers(&[("vary", "X-Inertia")])));
        assert!(!same_for_everybody(
            200,
            &headers(&[("vary", "Accept-Encoding, Cookie")])
        ));
        assert!(!same_for_everybody(200, &headers(&[("vary", "*")])));
        assert!(!same_for_everybody(302, &headers(&[])));
        assert!(!same_for_everybody(500, &headers(&[])));
    }

    #[test]
    fn the_header_keeps_it_out_of_the_browser() {
        assert_eq!(header_value(3600), "public, max-age=0, s-maxage=3600");
    }
}
