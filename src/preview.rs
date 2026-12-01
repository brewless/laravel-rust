//! The test address Brewless gives every environment.
//!
//! Brewless points `<organisation>-<application>-<environment>` under its own test domain
//! straight at the web container: no edge, no edge secret. The provider tells the framework's
//! host check to answer for those names, [`TrustEdge`](crate::TrustEdge) takes a request on one
//! as HTTPS, and this middleware keeps the address out of search engines: every answer on it
//! carries `X-Robots-Tag: noindex, nofollow`, and `robots.txt` disallows everything, whatever
//! the application serves there itself.
//!
//! The URLs the application generates keep the test address, so its pages load their assets
//! from where they came from.

use laravel::http::{HeaderValue, Method, Middleware, Next, Request, Response, header};

use crate::edge::OnPreview;

/// What robots.txt says on the test address.
pub const ROBOTS: &str = "User-agent: *\nDisallow: /\n";

/// The global middleware that keeps the test address out of search engines.
#[derive(Debug, Clone, Copy)]
pub struct PreviewHost;

impl Middleware for PreviewHost {
    async fn handle(&self, request: Request, next: Next) -> laravel::Result<Response> {
        if request.extension::<OnPreview>().is_none() {
            return Ok(next.run(request).await);
        }

        let mut response = if request.method() == Method::GET && request.path() == "/robots.txt" {
            let mut robots = Response::new(ROBOTS);
            robots.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=UTF-8"),
            );
            robots
        } else {
            next.run(request).await
        };

        response
            .headers_mut()
            .insert("x-robots-tag", HeaderValue::from_static("noindex, nofollow"));

        Ok(response)
    }
}
