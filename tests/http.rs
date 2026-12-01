//! The package as a request meets it: an application in production mode with the provider
//! registered, without a database.

use brewless_laravel::{BrewlessServiceProvider, FromEdge, VisitorAddress};
use laravel::Application;
use laravel::config::Env;
use laravel::http::{Json, Request};
use laravel::process;
use laravel::testing::prelude::*;
use serde_json::{Value, json};

const CONTAINER: &str = "acmeshopproduction-x1y2z3.functions.fnc.fr-par.scw.cloud";

fn app(extra: &[(&str, &str)]) -> Application {
    let mut vars = vec![
        ("APP_ENV", "production"),
        ("APP_KEY", ""),
        ("APP_URL", "http://proef.example.test"),
        ("BREWLESS_OPS_SECRET", "test-secret"),
        ("BREWLESS_EDGE_SECRET", "edge-secret"),
        ("BREWLESS_DOMAINS", "proef.example.test,other.example.org"),
    ];
    vars.retain(|(key, _)| !extra.iter().any(|(replaced, _)| replaced == key));
    vars.extend(extra.iter().filter(|(_, value)| *value != "(unset)"));

    Application::configure()
        .replace_env(Env::from_iter(vars))
        .with_providers(|providers| {
            providers.add(BrewlessServiceProvider);
        })
        .with_routing(|routing, _| {
            routing.api(|route| {
                route.get("/hello", || async { "hello" });
                route.get("/where", seen);
                route.post("/echo", echo);
            });
            // The application's own route on the address a trigger posts to.
            routing.routes(|route| {
                route.post("/", echo);
                route.get("/hello", || async { "hello" });
                route.get("/private", || async { ([("cache-control", "private")], "mine") });
            });
            routing.health("/up");
        })
        .create()
}

/// The arguments a process got, and that it was this executable that was started.
fn arguments_of(invocation: &process::Invocation) -> String {
    assert_eq!(invocation.program(), std::env::current_exe().unwrap().as_os_str());

    invocation
        .arguments()
        .iter()
        .map(|argument| argument.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ")
}

async fn echo(request: Request) -> String {
    String::from_utf8_lossy(request.content().map_or(&[][..], |bytes| &bytes[..])).into_owned()
}

/// What the application sees of a request, once the package has looked at it.
async fn seen(request: Request) -> Json<Value> {
    Json(json!({
        "url": request.url(),
        "host": request.host(),
        "secure": request.is_secure(),
        "generated": laravel::url::to("/x"),
        "from_edge": request.extension::<FromEdge>().is_some(),
        "visitor": request.extension::<VisitorAddress>().map(|visitor| visitor.0.to_string()),
        "forwarded_for": request.header("x-forwarded-for"),
        "edge_secret_left": request.header("x-brewless-edge").is_some(),
    }))
}

#[tokio::test]
async fn without_the_secret_the_ops_routes_do_not_exist() {
    let app = app(&[]);

    app.get("/_ops/status").await.assert_status(404);
    app.get("/_ops/status")
        .header("x-brewless-ops", "wrong")
        .await
        .assert_status(404);
    app.get("/_ops/status")
        .header("x-brewless-ops", "test-secre")
        .await
        .assert_status(404);
    app.post("/_ops/migrate")
        .json(json!({ "secret": "wrong" }))
        .await
        .assert_status(404);
    app.post("/_ops/command")
        .json(json!({ "command": "route:list" }))
        .await
        .assert_status(404);
}

#[tokio::test]
async fn a_container_without_an_ops_secret_has_no_ops_routes() {
    for unset in [[("BREWLESS_OPS_SECRET", "(unset)")], [("BREWLESS_OPS_SECRET", "")]] {
        let app = app(&unset);

        app.get("/_ops/status").await.assert_status(404);
        app.get("/_ops/status")
            .header("x-brewless-ops", "")
            .await
            .assert_status(404);
        app.get("/_ops/status")
            .header("x-brewless-ops", "test-secret")
            .await
            .assert_status(404);
    }
}

#[tokio::test]
async fn the_status_has_the_keys_of_the_php_package() {
    let response = app(&[("RELEASE", "174")])
        .get("/_ops/status")
        .header("x-brewless-ops", "test-secret")
        .await;

    response.assert_ok().assert_json_fragment(json!({
        "ok": true,
        "release": "174",
        "schedule_heartbeat": null,
        "queue_heartbeat": null,
        "jobs_waiting": 0,
        "jobs_failed": 0,
        "failed": [],
        "schedule": [],
        "edge_secrets": 1,
        "package": "brewless-laravel",
        "package_version": brewless_laravel::VERSION,
        "framework": "laravel-rust",
        "framework_version": laravel::VERSION,
    }));
    assert!(
        response.json()["now"]
            .as_str()
            .is_some_and(|now| now.ends_with("+00:00"))
    );
    response.assert_header_missing("cache-control");
}

#[tokio::test]
async fn the_status_counts_the_edge_secrets_it_holds() {
    let count = async |extra: &[(&str, &str)]| {
        app(extra)
            .get("/_ops/status")
            .header("x-brewless-ops", "test-secret")
            .await
            .json()["edge_secrets"]
            .clone()
    };

    assert_eq!(count(&[("BREWLESS_EDGE_SECRET", "(unset)")]).await, 0);
    assert_eq!(count(&[]).await, 1);
    assert_eq!(count(&[("BREWLESS_EDGE_SECRET_PREVIOUS", "before")]).await, 2);
    assert_eq!(count(&[("BREWLESS_EDGE_SECRET_PREVIOUS", "edge-secret")]).await, 1);
}

#[tokio::test]
async fn the_ops_routes_answer_on_the_containers_own_address_and_on_any_host() {
    let app = app(&[]);

    for host in [CONTAINER, "10.0.0.5:8080", "anything.invalid"] {
        app.get("/_ops/status")
            .header("host", host)
            .header("x-brewless-ops", "test-secret")
            .await
            .assert_ok();
    }

    // Everything else is still checked by the framework.
    app.get("/api/hello")
        .header("host", "anything.invalid")
        .await
        .assert_status(400);
    app.get("/_ops/status")
        .header("host", "anything.invalid")
        .await
        .assert_status(400);
}

#[tokio::test]
async fn release_commands_run_in_order_and_are_named_in_the_answer() {
    let app = app(&[]);
    let processes = app
        .scope(async || {
            process::fake()
                .with("* migrate --force --no-interaction", "   INFO  Nothing to migrate.\n")
                .with("* db:seed --force --no-interaction", "seeded\n")
                .prevent_stray_processes()
        })
        .await;

    let response = app
        .post("/_ops/migrate")
        .header("x-brewless-ops", "test-secret")
        .json(json!({ "commands": ["php artisan migrate --force", " db:seed --force "] }))
        .await;

    response.assert_ok().assert_json_fragment(json!({
        "ok": true,
        "commands": {
            "php artisan migrate --force": "   INFO  Nothing to migrate.\n",
            "db:seed --force": "seeded\n",
        },
    }));
    assert!(response.json()["seconds"].is_f64());
    let ran: Vec<String> = processes.ran().iter().map(arguments_of).collect();
    assert_eq!(
        ran,
        ["migrate --force --no-interaction", "db:seed --force --no-interaction"]
    );
}

#[tokio::test]
async fn without_commands_the_applications_own_release_runs() {
    let app = app(&[]);
    let processes = app
        .scope(async || {
            process::fake()
                .with("* migrate --force --no-interaction", "migrated\n")
                .prevent_stray_processes()
        })
        .await;

    // The secret may come in the body too, as a trigger sends it.
    let response = app.post("/_ops/migrate").json(json!({ "secret": "test-secret" })).await;

    response
        .assert_ok()
        .assert_json_fragment(json!({ "ok": true, "migrate": "migrated\n" }));
    response.assert_json_missing_path("commands");
    let ran: Vec<String> = processes.ran().iter().map(arguments_of).collect();
    assert_eq!(ran, ["migrate --force --no-interaction"]);
}

#[tokio::test]
async fn a_release_stops_at_the_first_command_that_fails() {
    let app = app(&[]);
    let processes = app
        .scope(async || {
            process::fake()
                .with(
                    "* migrate --force --no-interaction",
                    process::result().output("boom\n").exit_code(1),
                )
                .prevent_stray_processes()
        })
        .await;

    app.post("/_ops/migrate")
        .header("x-brewless-ops", "test-secret")
        .json(json!({ "commands": ["migrate --force", "db:seed --force"] }))
        .await
        .assert_status(500)
        .assert_exact_json(
            json!({ "ok": false, "error": "Release command \"migrate --force\" ended with exit code 1." }),
        );

    assert_eq!(processes.ran().len(), 1);
}

#[tokio::test]
async fn a_release_refuses_what_never_ends_or_destroys_before_anything_runs() {
    let app = app(&[]);
    let processes = app.scope(async || process::fake().prevent_stray_processes()).await;

    for (commands, name) in [
        (
            json!(["migrate --force", "php artisan migrate:fresh --seed"]),
            "migrate:fresh",
        ),
        (json!(["queue:work"]), "queue:work"),
    ] {
        app.post("/_ops/migrate")
            .header("x-brewless-ops", "test-secret")
            .json(json!({ "commands": commands }))
            .await
            .assert_status(500)
            .assert_exact_json(json!({
                "ok": false,
                "error": format!("Release command \"{name}\" is refused: it never ends or throws data away."),
            }));
    }

    processes.assert_nothing_ran();
}

#[tokio::test]
async fn release_commands_are_a_list_of_lines() {
    let app = app(&[]);

    for commands in [
        json!("migrate"),
        json!(["a\nb"]),
        json!([" "]),
        json!([1]),
        json!(vec!["list"; 21]),
    ] {
        app.post("/_ops/migrate")
            .header("x-brewless-ops", "test-secret")
            .json(json!({ "commands": commands }))
            .await
            .assert_status(422)
            .assert_exact_json(json!({
                "ok": false,
                "error": "Give the release commands as a list, one command per line.",
            }));
    }

    // An empty list is a choice: an application without a database has nothing to run.
    app.post("/_ops/migrate")
        .header("x-brewless-ops", "test-secret")
        .json(json!({ "commands": [] }))
        .await
        .assert_ok()
        .assert_json_fragment(json!({ "ok": true, "commands": [] }));
}

#[tokio::test]
async fn one_command_runs_and_reports_how_it_ended() {
    let app = app(&[]);
    let processes = app
        .scope(async || {
            process::fake()
                .with(
                    "* route:list --no-interaction",
                    process::result().output("GET /\n").exit_code(0),
                )
                .with(
                    "* nope --no-interaction",
                    process::result().error_output("unknown\n").exit_code(2),
                )
                .prevent_stray_processes()
        })
        .await;

    let response = app
        .post("/_ops/command")
        .header("x-brewless-ops", "test-secret")
        .json(json!({ "command": "php artisan route:list" }))
        .await;
    response
        .assert_ok()
        .assert_json_fragment(json!({ "ok": true, "exit_code": 0, "output": "GET /\n", "refused": false }));
    assert!(response.json()["seconds"].is_f64());

    app.post("/_ops/command")
        .header("x-brewless-ops", "test-secret")
        .json(json!({ "command": "nope" }))
        .await
        .assert_ok()
        .assert_json_fragment(json!({ "ok": true, "exit_code": 2, "output": "unknown\n", "refused": false }));

    let ran: Vec<String> = processes.ran().iter().map(arguments_of).collect();
    assert_eq!(ran, ["route:list --no-interaction", "nope --no-interaction"]);
}

#[tokio::test]
async fn a_command_that_never_ends_or_destroys_is_refused() {
    let app = app(&[]);
    let processes = app.scope(async || process::fake().prevent_stray_processes()).await;
    let run = async |command: &str| {
        app.post("/_ops/command")
            .header("x-brewless-ops", "test-secret")
            .json(json!({ "command": command }))
            .await
    };

    for never_ending in [
        "serve",
        "php artisan queue:work --tries=3",
        "schedule:work",
        "php artisan",
    ] {
        run(never_ending).await.assert_ok().assert_exact_json(json!({
            "ok": true, "exit_code": 1, "output": "", "seconds": 0.0, "refused": true,
        }));
    }

    run("migrate:fresh --force").await.assert_ok().assert_exact_json(json!({
        "ok": true,
        "exit_code": 1,
        "output": "Command \"migrate:fresh\" throws data away and does not run over HTTP. Run it at the console, on purpose.",
        "seconds": 0.0,
        "refused": true,
    }));

    for invalid in [
        json!({}),
        json!({ "command": " " }),
        json!({ "command": "a\nb" }),
        json!({ "command": 5 }),
    ] {
        app.post("/_ops/command")
            .header("x-brewless-ops", "test-secret")
            .json(invalid)
            .await
            .assert_status(422)
            .assert_exact_json(json!({ "ok": false, "error": "Give one command on one line." }));
    }

    processes.assert_nothing_ran();
}

#[tokio::test]
async fn a_trigger_names_its_task_in_the_body() {
    let app = app(&[]);
    let nothing = json!({ "output": "", "seconds": 0.0 });

    app.post("/")
        .json(json!({ "secret": "test-secret", "task": "tick" }))
        .await
        .assert_ok()
        .assert_exact_json(json!({ "ok": true, "schedule": nothing, "queue": nothing }));

    for task in ["schedule", "queue"] {
        app.post("/")
            .json(json!({ "secret": "test-secret", "task": task, "queues": ["default"] }))
            .await
            .assert_ok()
            .assert_exact_json(json!({ "ok": true, "output": "", "seconds": 0.0 }));
    }

    app.post("/")
        .json(json!({ "secret": "test-secret", "task": "dance" }))
        .await
        .assert_status(422)
        .assert_exact_json(json!({ "ok": false, "error": "unknown task" }));

    app.post("/")
        .json(json!({ "secret": "test-secret", "task": "queue", "queues": [] }))
        .await
        .assert_status(422)
        .assert_exact_json(json!({ "ok": false, "error": "Name the queues as a list of names." }));
}

#[tokio::test]
async fn a_post_without_the_secret_is_the_applications_own() {
    let app = app(&[]);

    // A body the package read to look for the secret reaches the application whole.
    for body in [
        json!({ "secret": "wrong", "task": "tick" }),
        json!({ "task": "tick" }),
        json!([1, 2]),
    ] {
        app.post("/")
            .json(&body)
            .await
            .assert_ok()
            .assert_see(&body.to_string());
    }

    app.post("/")
        .form([("secret", "test-secret")])
        .await
        .assert_ok()
        .assert_see("secret=test-secret");
    app.post("/_ops/nowhere")
        .json(json!({ "secret": "wrong" }))
        .await
        .assert_status(404);
    app.post("/_ops/schedule")
        .header("x-brewless-ops", "test-secret")
        .await
        .assert_status(404);
}

#[tokio::test]
async fn the_edge_is_believed_with_its_secret() {
    let response = app(&[])
        .get("/api/where")
        .header("host", CONTAINER)
        .header("cdn-host", "Proef.Example.Test")
        .header("x-brewless-edge", "edge-secret")
        .await;

    response.assert_ok().assert_json_fragment(json!({
        "url": "https://proef.example.test/api/where",
        "host": "proef.example.test",
        "secure": true,
        "from_edge": true,
        "edge_secret_left": false,
    }));
}

#[tokio::test]
async fn the_secret_before_it_is_believed_while_it_is_being_replaced() {
    let app = app(&[
        ("BREWLESS_EDGE_SECRET", "new"),
        ("BREWLESS_EDGE_SECRET_PREVIOUS", "edge-secret"),
    ]);

    for secret in ["new", "edge-secret"] {
        app.get("/api/where")
            .header("host", CONTAINER)
            .header("cdn-host", "other.example.org")
            .header("x-brewless-edge", secret)
            .await
            .assert_ok()
            .assert_json_fragment(json!({ "host": "other.example.org", "from_edge": true }));
    }
}

#[tokio::test]
async fn nobody_else_is_believed() {
    let app = app(&[]);

    for secret in [None, Some("wrong"), Some("")] {
        let mut request = app
            .get("/api/where")
            .header("host", CONTAINER)
            .header("cdn-host", "proef.example.test")
            .header("x-forwarded-for", "203.0.113.7");
        if let Some(secret) = secret {
            request = request.header("x-brewless-edge", secret);
        }

        // The container's own address is HTTPS for the visitor; the hostname stays what it was.
        request.await.assert_ok().assert_json_fragment(json!({
            "url": format!("https://{CONTAINER}/api/where"),
            "from_edge": false,
            "visitor": null,
            "forwarded_for": null,
            "edge_secret_left": false,
        }));
    }

    // With the secret, a hostname that is not the application's own is not taken over either.
    app.get("/api/where")
        .header("host", CONTAINER)
        .header("cdn-host", "evil.example.net")
        .header("x-brewless-edge", "edge-secret")
        .await
        .assert_ok()
        .assert_json_fragment(json!({ "host": CONTAINER, "from_edge": true }));
}

#[tokio::test]
async fn a_host_that_is_not_the_applications_is_refused_by_the_framework() {
    let app = app(&[]);

    app.get("/api/hello")
        .header("host", "evil.example.net")
        .await
        .assert_status(400);
    app.get("/api/hello")
        .header("host", "proef.example.test")
        .await
        .assert_ok();
    app.get("/api/hello")
        .header("host", "www.other.example.org")
        .await
        .assert_ok();
    app.get("/api/hello").header("host", CONTAINER).await.assert_ok();
    app.get("/up").header("host", "evil.example.net").await.assert_ok();
}

#[tokio::test]
async fn public_answers_are_kept_at_the_edge() {
    let app = app(&[]);

    app.get("/hello")
        .await
        .assert_ok()
        .assert_header("cache-control", "public, max-age=0, s-maxage=3600");
    app.get("/nowhere")
        .await
        .assert_status(404)
        .assert_header("cache-control", "public, max-age=0, s-maxage=3600");

    app.get("/hello")
        .header("cookie", "a=b")
        .await
        .assert_ok()
        .assert_header_missing("cache-control");
    app.get("/hello")
        .token("abc")
        .await
        .assert_ok()
        .assert_header_missing("cache-control");
    app.get("/private")
        .await
        .assert_ok()
        .assert_header("cache-control", "private");
    app.post("/api/echo").await.assert_header_missing("cache-control");

    // An `api` route varies on the preflight headers only, which no GET carries.
    app.get("/api/where")
        .await
        .assert_ok()
        .assert_header("vary", "access-control-request-method, access-control-request-headers")
        .assert_header("cache-control", "public, max-age=0, s-maxage=3600");
}

#[tokio::test]
async fn the_edge_cache_takes_its_seconds_from_the_environment() {
    app(&[("BREWLESS_EDGE_CACHE", "300")])
        .get("/hello")
        .await
        .assert_header("cache-control", "public, max-age=0, s-maxage=300");

    for off in ["0", "off", "-1"] {
        app(&[("BREWLESS_EDGE_CACHE", off)])
            .get("/hello")
            .await
            .assert_ok()
            .assert_header_missing("cache-control");
    }

    // The framework reads a variable that is set to nothing as one that is not set.
    app(&[("BREWLESS_EDGE_CACHE", "")])
        .get("/hello")
        .await
        .assert_header("cache-control", "public, max-age=0, s-maxage=3600");
}
