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
#[derive(Debug, Clone, Copy)]
pub struct CacheAtEdge {
    seconds: u64,
}

impl CacheAtEdge {
    pub(crate) const fn new(seconds: u64) -> Self {
        Self { seconds }
    }
}

impl Middleware for CacheAtEdge {
    async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
        let anonymous = self.seconds > 0 && anonymous(request.method(), request.path(), request.headers());
        let mut response = next.run(request).await;

        if anonymous
            && same_for_everybody(response.status().as_u16(), response.headers())
            && let Ok(value) = HeaderValue::try_from(header_value(self.seconds))
        {
            response.headers_mut().insert(header::CACHE_CONTROL, value);
        }

        Ok(response)
    }
}

/// What a kept answer says.
#[must_use]
pub fn header_value(seconds: u64) -> String {
    format!("public, max-age=0, s-maxage={seconds}")
}

/// Nothing in the request says who is asking: a GET or HEAD without cookies and without
/// `Authorization`, and not for the package's own routes.
#[must_use]
pub fn anonymous(method: &Method, path: &str, headers: &HeaderMap) -> bool {
    (method == Method::GET || method == Method::HEAD)
        && !is_ops_path(path)
        && !headers.contains_key(header::COOKIE)
        && !headers.contains_key(header::AUTHORIZATION)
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
