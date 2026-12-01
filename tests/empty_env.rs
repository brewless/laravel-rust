//! `BREWLESS_EDGE_CACHE=` (set to nothing) turns the edge cache off, as in the PHP package.
//!
//! The framework reads a variable set to nothing as one that is not set, so the package asks
//! the process's own environment. That is shared by every test of a binary, which is why this
//! test has a binary to itself.

use brewless_laravel::BrewlessServiceProvider;
use laravel::Application;
use laravel::config::Env;
use laravel::testing::prelude::*;

fn app() -> Application {
    Application::configure()
        .replace_env(Env::from_process())
        .with_env("APP_KEY", "")
        .with_providers(|providers| {
            providers.add(BrewlessServiceProvider);
        })
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route.get("/hello", || async { "hello" });
            });
        })
        .create()
}

#[tokio::test]
async fn set_to_nothing_is_off_and_not_set_is_an_hour() {
    // SAFETY: the only test of this binary; nothing else reads the environment meanwhile.
    unsafe { std::env::remove_var("BREWLESS_EDGE_CACHE") };
    app()
        .get("/hello")
        .await
        .assert_ok()
        .assert_header("cache-control", "public, max-age=0, s-maxage=3600");

    // SAFETY: as above.
    unsafe { std::env::set_var("BREWLESS_EDGE_CACHE", "") };
    app()
        .get("/hello")
        .await
        .assert_ok()
        .assert_header_missing("cache-control");

    // SAFETY: as above.
    unsafe { std::env::set_var("BREWLESS_EDGE_CACHE", "120") };
    app()
        .get("/hello")
        .await
        .assert_ok()
        .assert_header("cache-control", "public, max-age=0, s-maxage=120");
}
