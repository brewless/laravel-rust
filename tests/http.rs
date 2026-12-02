//! The package as a request meets it: an application in production mode with the provider
//! registered, without a database.

use brewless_laravel::{BrewlessServiceProvider, FromEdge, FromOps, VisitorAddress};
use laravel::Application;
use laravel::config::Env;
use laravel::http::{Json, Redirect, Request};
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
        // A connection that keeps nothing: the tests have no database.
        ("QUEUE_CONNECTION", "sync"),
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
                route.get("/away", || async { Redirect::to(laravel::url::to("/landed")) });
                route.post("/echo", echo);
            });
            // The application's own route on the address a trigger posts to.
            routing.routes(|route| {
                route.post("/", echo);
                // A route of the application's own under the ops address.
                route.post("/_ops/malware", asked_by);
                route.get("/hello", || async { "hello" });
                route.get("/private", || async { ([("cache-control", "private")], "mine") });
            });
            routing.health("/up");
        })
        .create()
}

/// The same application, started the way `brewless_laravel::run` starts it.
fn app_behind_edge(extra: &[(&str, &str)]) -> Application {
    let app = app(extra);
    brewless_laravel::behind_edge(&app);
    app
}

const SCHEDULE_LIST: &str = r#"[{"expression":"0 * * * *","command":"app inspire","description":null,"next_due_date":"2026-12-01 23:00:00 +00:00","next_due_date_human":"in 5 minutes","timezone":"UTC","has_mutex":false,"repeat_seconds":null,"environments":[],"on_one_server":false},{"expression":"30 7 * * 1-5","command":"reports:send --weekly","description":"Send the weekly report","next_due_date":"2026-12-02 07:30:00 +00:00","next_due_date_human":"in 8 hours","timezone":"UTC","has_mutex":false,"repeat_seconds":null,"environments":["production"],"on_one_server":true}]"#;

const FAILED_JOBS: &str = "ID                                    Queue             Job                 Failed at\n01a2337c-a30c-7364-9a05-5d9884ab548e  database:default  app::jobs::Explode  2026-12-01 21:04:11\n01a2337c-a54e-7a13-9690-fcd0747e20ab  database:mail     SendWelcome         2026-12-01 20:15:00\n";

/// What the console commands the status asks print, without starting them.
async fn fake_console(app: &Application, failed: &'static str) -> process::ProcessFake {
    app.scope(async || {
        process::fake()
            .with("* queue:failed --no-interaction", failed)
            .with("* schedule:list --json --no-interaction", format!("{SCHEDULE_LIST}\n"))
            .with("* schedule:run --no-interaction", "No scheduled tasks are due.\n")
            .with(
                "* queue:work *",
                "Processing jobs from `sync:default`. Press Ctrl+C to stop.\n",
            )
            .with(
                "* queue:retry all --no-interaction",
                "Failed job `01a2337c-a30c-7364-9a05-5d9884ab548e` retried.\n",
            )
            .prevent_stray_processes()
    })
    .await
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

/// Who the application sees asking on an ops route of its own.
async fn asked_by(request: Request) -> Json<Value> {
    Json(json!({
        "from_ops": request.extension::<FromOps>().is_some(),
        "ops_secret_left": request.header("x-brewless-ops").is_some(),
    }))
}

/// What the application sees of a request, once the package has looked at it.
async fn seen(request: Request) -> Json<Value> {
    Json(json!({
        "url": request.url(),
        "host": request.host(),
        "secure": request.is_secure(),
        "generated": laravel::url::to("/x"),
        "ip": request.ip().to_string(),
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
    let app = app(&[("RELEASE", "174")]);
    let _console = fake_console(&app, FAILED_JOBS).await;

    let response = app.get("/_ops/status").header("x-brewless-ops", "test-secret").await;

    response.assert_ok().assert_json_fragment(json!({
        "ok": true,
        "release": "174",
        "jobs_waiting": 0,
        "jobs_failed": 2,
        "failed": [
            { "id": "01a2337c-a30c-7364-9a05-5d9884ab548e", "name": "app::jobs::Explode", "queue": "default", "failed_at": "2026-12-01T21:04:11+00:00" },
            { "id": "01a2337c-a54e-7a13-9690-fcd0747e20ab", "name": "SendWelcome", "queue": "mail", "failed_at": "2026-12-01T20:15:00+00:00" },
        ],
        "schedule": [
            { "expression": "0 * * * *", "timezone": "UTC", "task": "inspire" },
            { "expression": "30 7 * * 1-5", "timezone": "UTC", "task": "Send the weekly report" },
        ],
        "signed_jobs": false,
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
    assert!(response.json().get("tasks").is_none());
    // Never kept by anything on the way.
    response.assert_header("cache-control", "no-store");
}

#[tokio::test]
async fn jobs_on_a_queue_at_the_provider_keep_brewless_looking_in_every_minute() {
    // Brewless calls the worker from the queue itself once the status names the schedule's
    // moments; this package cannot take one job from such a call, so it leaves `schedule` out.
    let app = app(&[
        ("QUEUE_CONNECTION", "sqs"),
        ("SQS_PREFIX", "https://sqs.mnq.fr-par.scaleway.com/project-1"),
        ("SQS_QUEUE", "acme-shop-test"),
    ]);
    let _console = fake_console(&app, "No failed jobs found.\n").await;

    let response = app.get("/_ops/status").header("x-brewless-ops", "test-secret").await;
    let status = response.json();

    response.assert_ok();
    assert!(status.get("schedule").is_none(), "{status}");
    assert_eq!(status["signed_jobs"], json!(false));
    assert_eq!(status["tasks"][0]["expression"], json!("0 * * * *"));
    assert_eq!(status["jobs_failed"], json!(0));
    assert_eq!(status["failed"], json!([]));
}

#[tokio::test]
async fn a_schedule_that_cannot_be_listed_is_left_out() {
    let app = app(&[]);
    let _console = app
        .scope(async || {
            process::fake()
                .with("* queue:failed *", "No failed jobs found.\n")
                .with(
                    "* schedule:list *",
                    process::result()
                        .exit_code(1)
                        .output("scheduled task `x` has no occurrence within four years\n"),
                )
        })
        .await;

    let status = app
        .get("/_ops/status")
        .header("x-brewless-ops", "test-secret")
        .await
        .json();

    assert!(
        status.get("schedule").is_none() && status.get("tasks").is_none(),
        "{status}"
    );
    assert_eq!(status["ok"], json!(true));
}

#[tokio::test]
async fn the_status_counts_the_edge_secrets_it_holds() {
    let count = async |extra: &[(&str, &str)]| {
        let app = app(extra);
        let _console = fake_console(&app, "").await;

        app.get("/_ops/status")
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
                .with("* migrate --force --no-interaction", "Nothing to migrate.\n")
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
            "php artisan migrate --force": "Nothing to migrate.\n",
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
        // Written the way the command line reads it: a quote, a backslash, an option in front.
        (
            json!(["migrate --force", r#""migrate:fresh" --force"#]),
            "migrate:fresh",
        ),
        (json!(["'db:wipe'"]), "db:wipe"),
        (json!([r"migrate\:fresh"]), "migrate:fresh"),
        (json!(["php artisan --quiet migrate:reset"]), "migrate:reset"),
        (json!(["-n 'queue:work'"]), "queue:work"),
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
        // A quote, a backslash or an option in front hides no name.
        "'serve'",
        r#""queue:work" --tries=3"#,
        r"queue\:work",
        "--quiet tinker",
        "--quiet",
    ] {
        run(never_ending).await.assert_ok().assert_exact_json(json!({
            "ok": true, "exit_code": 1, "output": "", "seconds": 0.0, "refused": true,
        }));
    }

    for (destructive, name) in [
        (r#""migrate:fresh" --force"#, "migrate:fresh"),
        ("'db:wipe'", "db:wipe"),
        (r"migrate\:fresh", "migrate:fresh"),
        (r"php artisan mig'rate:roll'back", "migrate:rollback"),
        ("-n --quiet migrate:refresh", "migrate:refresh"),
    ] {
        run(destructive).await.assert_ok().assert_exact_json(json!({
            "ok": true,
            "exit_code": 1,
            "output": format!("Command \"{name}\" throws data away and does not run over HTTP. Run it at the console, on purpose."),
            "seconds": 0.0,
            "refused": true,
        }));
    }

    // A line that does not split is not run either.
    run("'migrate:fresh").await.assert_ok().assert_exact_json(json!({
        "ok": true,
        "exit_code": 1,
        "output": "The command has a quote that never closes.",
        "seconds": 0.0,
        "refused": false,
    }));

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
    let processes = fake_console(&app, "").await;

    let tick = app
        .post("/")
        .json(json!({ "secret": "test-secret", "task": "tick" }))
        .await;
    tick.assert_ok().assert_json_fragment(json!({
        "ok": true,
        "schedule": { "output": "No scheduled tasks are due.\n" },
        "queue": { "output": "Processing jobs from `sync:default`. Press Ctrl+C to stop.\n" },
    }));
    assert!(tick.json()["schedule"]["seconds"].is_f64() && tick.json()["queue"]["seconds"].is_f64());

    app.post("/")
        .json(json!({ "secret": "test-secret", "task": "schedule" }))
        .await
        .assert_ok()
        .assert_json_fragment(json!({ "ok": true, "output": "No scheduled tasks are due.\n" }));
    app.post("/")
        .json(json!({ "secret": "test-secret", "task": "queue", "queues": ["high", "default"] }))
        .await
        .assert_ok()
        .assert_json_fragment(
            json!({ "ok": true, "output": "Processing jobs from `sync:default`. Press Ctrl+C to stop.\n" }),
        );

    // Plan first, then work what was planned; a call works the queue for 45 seconds at most.
    let ran: Vec<String> = processes.ran().iter().map(arguments_of).collect();
    assert_eq!(
        ran,
        [
            "schedule:run --no-interaction",
            "queue:work --stop-when-empty --max-time=45 --no-interaction",
            "schedule:run --no-interaction",
            "queue:work --stop-when-empty --max-time=45 --queue=high,default --no-interaction",
        ]
    );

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
async fn the_schedule_and_the_queue_have_routes_of_their_own() {
    let app = app(&[]);
    let processes = fake_console(&app, FAILED_JOBS).await;

    app.post("/_ops/schedule")
        .header("x-brewless-ops", "test-secret")
        .await
        .assert_ok()
        .assert_json_fragment(json!({ "ok": true, "output": "No scheduled tasks are due.\n" }));
    app.post("/_ops/queue")
        .header("x-brewless-ops", "test-secret")
        .json(json!({ "queues": ["mail"] }))
        .await
        .assert_ok()
        .assert_json_fragment(
            json!({ "ok": true, "output": "Processing jobs from `sync:default`. Press Ctrl+C to stop.\n" }),
        );
    app.post("/_ops/queue")
        .header("x-brewless-ops", "test-secret")
        .json(json!({ "queues": "mail" }))
        .await
        .assert_status(422);
    app.post("/_ops/queue/retry")
        .header("x-brewless-ops", "test-secret")
        .await
        .assert_ok()
        .assert_exact_json(json!({ "ok": true, "retried": 2 }));

    let ran: Vec<String> = processes.ran().iter().map(arguments_of).collect();
    assert_eq!(
        ran,
        [
            "schedule:run --no-interaction",
            "queue:work --stop-when-empty --max-time=45 --queue=mail --no-interaction",
            "queue:failed --no-interaction",
            "queue:retry all --no-interaction",
        ]
    );

    // Both leave their sign of life for the status.
    let status = app
        .get("/_ops/status")
        .header("x-brewless-ops", "test-secret")
        .await
        .json();
    for beat in ["schedule_heartbeat", "queue_heartbeat"] {
        assert!(
            status[beat].as_str().is_some_and(|moment| moment.ends_with("+00:00")),
            "{status}"
        );
    }
}

#[tokio::test]
async fn nothing_failed_means_nothing_is_retried() {
    let app = app(&[]);
    let processes = fake_console(&app, "No failed jobs found.\n").await;

    app.post("/_ops/queue/retry")
        .header("x-brewless-ops", "test-secret")
        .await
        .assert_ok()
        .assert_exact_json(json!({ "ok": true, "retried": 0 }));

    assert_eq!(processes.ran().len(), 1);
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
    app.post("/_ops/schedule").await.assert_status(404);
    app.get("/_ops/schedule")
        .header("x-brewless-ops", "test-secret")
        .await
        .assert_status(404);
}

#[tokio::test]
async fn an_ops_route_of_the_applications_own_is_told_who_asks_and_never_sees_the_secret() {
    let app = app(&[]);

    app.post("/_ops/malware")
        .header("x-brewless-ops", "test-secret")
        .await
        .assert_ok()
        .assert_exact_json(json!({ "from_ops": true, "ops_secret_left": false }));

    // Without the secret, or with another, the request is passed on as it came.
    app.post("/_ops/malware")
        .await
        .assert_ok()
        .assert_exact_json(json!({ "from_ops": false, "ops_secret_left": false }));
    app.post("/_ops/malware")
        .header("x-brewless-ops", "wrong")
        .await
        .assert_ok()
        .assert_exact_json(json!({ "from_ops": false, "ops_secret_left": true }));
}

#[tokio::test]
async fn the_packages_own_ops_answers_are_never_kept() {
    let app = app(&[]);
    let _console = fake_console(&app, "No failed jobs found.\n").await;

    app.post("/_ops/schedule")
        .header("x-brewless-ops", "test-secret")
        .await
        .assert_ok()
        .assert_header("cache-control", "no-store");
    app.post("/_ops/command")
        .header("x-brewless-ops", "test-secret")
        .json(json!({}))
        .await
        .assert_status(422)
        .assert_header("cache-control", "no-store");
    app.post("/")
        .json(json!({ "secret": "test-secret", "task": "nothing" }))
        .await
        .assert_status(422)
        .assert_header("cache-control", "no-store");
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
            .header("x-forwarded-for", "1.2.3.4, 203.0.113.7, 100.96.2.162");
        if let Some(secret) = secret {
            request = request.header("x-brewless-edge", secret);
        }

        // The container's own address is HTTPS for the visitor; the hostname stays what it was.
        // The address is the one the provider's front end saw, never one written in front of it.
        request.await.assert_ok().assert_json_fragment(json!({
            "url": format!("https://{CONTAINER}/api/where"),
            "from_edge": false,
            "visitor": "203.0.113.7",
            "forwarded_for": "203.0.113.7",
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
async fn with_the_edges_own_header_a_proxy_header_names_no_host() {
    let app = app_behind_edge(&[]);

    // Cdn-Host is there and names nothing of the application: X-Forwarded-Host does not stand in.
    for named in ["evil.example.net", ""] {
        app.get("/api/where")
            .header("host", CONTAINER)
            .header("cdn-host", named)
            .header("x-forwarded-host", "other.example.org")
            .header("x-brewless-edge", "edge-secret")
            .await
            .assert_ok()
            .assert_json_fragment(json!({ "host": CONTAINER, "from_edge": true }));
    }

    // Without Cdn-Host the edge names the host as a proxy does.
    app.get("/api/where")
        .header("host", CONTAINER)
        .header("x-forwarded-host", "other.example.org")
        .header("x-brewless-edge", "edge-secret")
        .await
        .assert_ok()
        .assert_json_fragment(json!({ "host": "other.example.org", "from_edge": true }));
}

#[tokio::test]
async fn by_default_the_containers_own_address_answers_without_the_edge() {
    for app in [app(&[]), app(&[("BREWLESS_REQUIRE_EDGE", "false")])] {
        app.get("/api/hello").header("host", CONTAINER).await.assert_ok();
        app.post("/").header("host", CONTAINER).body("mine").await.assert_ok();
    }

    // Asked for, but without an edge secret there is no edge to tell by.
    app(&[("BREWLESS_REQUIRE_EDGE", "true"), ("BREWLESS_EDGE_SECRET", "(unset)")])
        .get("/api/hello")
        .header("host", CONTAINER)
        .await
        .assert_ok();
}

#[tokio::test]
async fn with_require_edge_a_visitor_is_answered_through_the_edge_only() {
    for app in [
        app(&[("BREWLESS_REQUIRE_EDGE", "true")]),
        app_behind_edge(&[("BREWLESS_REQUIRE_EDGE", "true")]),
    ] {
        let _console = fake_console(&app, "No failed jobs found.\n").await;

        // Around the edge: the container's own address, or one of the application's own names.
        for host in [CONTAINER, "proef.example.test"] {
            app.get("/api/hello").header("host", host).await.assert_status(421);
        }
        app.get("/api/hello")
            .header("host", CONTAINER)
            .header("x-brewless-edge", "wrong")
            .await
            .assert_status(421);
        app.post("/")
            .header("host", CONTAINER)
            .body("mine")
            .await
            .assert_status(421);
        app.post("/")
            .header("host", CONTAINER)
            .json(json!({ "secret": "wrong", "task": "tick" }))
            .await
            .assert_status(421);
        app.get("/_ops/status")
            .header("host", CONTAINER)
            .await
            .assert_status(421);
        app.post("/_ops/malware")
            .header("host", CONTAINER)
            .header("x-brewless-ops", "wrong")
            .await
            .assert_status(421);

        // Through the edge.
        app.get("/api/hello")
            .header("host", CONTAINER)
            .header("cdn-host", "proef.example.test")
            .header("x-brewless-edge", "edge-secret")
            .await
            .assert_ok();

        // What never comes through the edge: the health check, Brewless with the ops secret, a
        // trigger of the provider, and the test address.
        app.get("/up").header("host", CONTAINER).await.assert_ok();
        app.get("/_ops/status")
            .header("host", CONTAINER)
            .header("x-brewless-ops", "test-secret")
            .await
            .assert_ok();
        app.post("/_ops/malware")
            .header("host", CONTAINER)
            .header("x-brewless-ops", "test-secret")
            .await
            .assert_ok()
            .assert_exact_json(json!({ "from_ops": true, "ops_secret_left": false }));
        app.post("/")
            .header("host", CONTAINER)
            .json(json!({ "secret": "test-secret", "task": "schedule" }))
            .await
            .assert_ok();
        app.get("/api/hello")
            .header("host", "acme-shop-test.brewless.dev")
            .await
            .assert_ok()
            .assert_header("x-robots-tag", "noindex, nofollow");
    }
}

/// A request as Scaleway hands it to the container: from its proxy on 127.0.0.1, with the
/// addresses of its own network behind the ones the edge wrote.
const THROUGH_EDGE: &str = "203.0.113.7, 198.51.100.20, 100.96.2.162, 100.96.34.92";

#[tokio::test]
async fn behind_the_edge_generated_urls_redirects_and_the_address_follow_the_visitor() {
    let app = app_behind_edge(&[]);

    let through_edge = || {
        app.get("/api/where")
            .header("host", CONTAINER)
            .header("cdn-host", "proef.example.test")
            .header("x-forwarded-proto", "https")
            .header("x-forwarded-for", THROUGH_EDGE)
            .header("x-brewless-edge", "edge-secret")
    };

    through_edge().await.assert_ok().assert_json_fragment(json!({
        "url": "https://proef.example.test/api/where",
        "generated": "https://proef.example.test/x",
        "ip": "203.0.113.7",
        "visitor": "203.0.113.7",
        "from_edge": true,
        "edge_secret_left": false,
    }));

    app.get("/api/away")
        .header("host", CONTAINER)
        .header("cdn-host", "proef.example.test")
        .header("x-forwarded-for", THROUGH_EDGE)
        .header("x-brewless-edge", "edge-secret")
        .await
        .assert_header("location", "https://proef.example.test/landed");

    // What a visitor writes in front of the edge's own entries is not the visitor.
    through_edge()
        .header("x-forwarded-for", format!("1.2.3.4, {THROUGH_EDGE}"))
        .await
        .assert_json_fragment(json!({ "ip": "203.0.113.7" }));
}

#[tokio::test]
async fn behind_the_edge_a_request_keeps_its_body_and_the_ops_routes_keep_working() {
    let app = app_behind_edge(&[]);
    let _console = fake_console(&app, "").await;

    // The second pass through the application hands the body on unread.
    app.post("/api/echo")
        .header("host", CONTAINER)
        .header("cdn-host", "proef.example.test")
        .header("x-forwarded-for", THROUGH_EDGE)
        .header("x-brewless-edge", "edge-secret")
        .json(json!({ "kept": "whole" }))
        .await
        .assert_ok()
        .assert_see(r#"{"kept":"whole"}"#);

    // Brewless calls the container itself, as Scaleway hands it over: no edge, no edge secret.
    app.post("/")
        .header("host", CONTAINER)
        .header("x-forwarded-proto", "https")
        .header("x-forwarded-for", "198.51.100.9, 100.96.2.162, 100.96.34.92")
        .json(json!({ "secret": "test-secret", "task": "schedule" }))
        .await
        .assert_ok()
        .assert_json_fragment(json!({ "ok": true, "output": "No scheduled tasks are due.\n" }));
    app.get("/up").header("host", CONTAINER).await.assert_ok();
}

#[tokio::test]
async fn behind_the_edge_nothing_is_believed_without_the_secret() {
    let app = app_behind_edge(&[]);

    for secret in [None, Some("wrong")] {
        let mut request = app
            .get("/api/where")
            .header("host", CONTAINER)
            .header("cdn-host", "proef.example.test")
            .header("x-forwarded-host", "evil.example.net")
            .header("x-forwarded-proto", "http")
            .header("forwarded", "host=evil.example.net;proto=http")
            .header("x-forwarded-for", "9.9.9.9, 203.0.113.99, 100.96.2.162, 100.96.34.92");
        if let Some(secret) = secret {
            request = request.header("x-brewless-edge", secret);
        }

        // The container's own address, over HTTPS, and whoever connected to the provider.
        request.await.assert_ok().assert_json_fragment(json!({
            "url": format!("https://{CONTAINER}/api/where"),
            "generated": format!("https://{CONTAINER}/x"),
            "ip": "203.0.113.99",
            "from_edge": false,
        }));
    }

    app.get("/api/away")
        .header("host", CONTAINER)
        .header("x-forwarded-host", "evil.example.net")
        .await
        .assert_header("location", &format!("https://{CONTAINER}/landed"));
}

#[tokio::test]
async fn without_the_router_a_forged_hostname_is_refused() {
    // The provider alone: the framework read the forwarded headers before anything could check
    // them, so a hostname nobody vouched for is not served at all.
    let app = app(&[]);

    app.get("/api/where")
        .header("host", CONTAINER)
        .header("x-forwarded-host", "evil.example.net")
        .await
        .assert_status(400);
    app.get("/api/away")
        .header("host", CONTAINER)
        .header("x-forwarded-host", "evil.example.net")
        .header("x-brewless-edge", "wrong")
        .await
        .assert_status(400);

    // Through the edge, a hostname a visitor slipped in next to the edge's own is refused too.
    app.get("/api/where")
        .header("host", CONTAINER)
        .header("cdn-host", "proef.example.test")
        .header("x-forwarded-host", "evil.example.net")
        .header("x-brewless-edge", "edge-secret")
        .await
        .assert_status(400);

    // The same name as the request's own is no forgery.
    app.get("/api/where")
        .header("host", CONTAINER)
        .header("x-forwarded-host", CONTAINER)
        .await
        .assert_ok();
}

#[tokio::test]
async fn without_the_router_the_edge_can_name_the_host_as_a_proxy_does() {
    // What Brewless can make the edge send: X-Forwarded-Host next to (or instead of) Cdn-Host.
    let app = app(&[]);

    let response = app
        .get("/api/where")
        .header("host", CONTAINER)
        .header("x-forwarded-host", "proef.example.test")
        .header("x-forwarded-proto", "https")
        .header("x-forwarded-for", THROUGH_EDGE)
        .header("x-brewless-edge", "edge-secret")
        .await;

    // The hostname and scheme are right everywhere. The address the framework picked is the
    // last proxy outside the container's network; the visitor is offered next to it.
    response.assert_ok().assert_json_fragment(json!({
        "url": "https://proef.example.test/api/where",
        "generated": "https://proef.example.test/x",
        "ip": "198.51.100.20",
        "visitor": "203.0.113.7",
    }));

    app.get("/api/away")
        .header("host", CONTAINER)
        .header("x-forwarded-host", "proef.example.test")
        .header("x-forwarded-proto", "https")
        .header("x-brewless-edge", "edge-secret")
        .await
        .assert_header("location", "https://proef.example.test/landed");
}

#[tokio::test]
async fn the_test_address_is_answered_over_https_and_kept_out_of_search_engines() {
    let app = app_behind_edge(&[]);
    let preview = "acme-shop-test.brewless.dev";

    app.get("/api/where")
        .header("host", preview)
        .header("x-forwarded-for", "203.0.113.7, 100.96.2.162")
        .await
        .assert_ok()
        .assert_header("x-robots-tag", "noindex, nofollow")
        .assert_json_fragment(json!({
            "url": format!("https://{preview}/api/where"),
            "generated": format!("https://{preview}/x"),
            "ip": "203.0.113.7",
            "from_edge": false,
        }));

    app.get("/robots.txt")
        .header("host", preview)
        .await
        .assert_ok()
        .assert_header("x-robots-tag", "noindex, nofollow")
        .assert_see("Disallow: /");

    // The application's own domains are not kept out.
    app.get("/api/hello")
        .header("host", "proef.example.test")
        .await
        .assert_ok()
        .assert_header_missing("x-robots-tag");
    app.get("/api/hello")
        .header("host", "evil.brewless.dev.example.net")
        .await
        .assert_status(400);

    let other = app_behind_edge(&[("BREWLESS_PREVIEW_DOMAINS", "preview.example.test")]);
    other.get("/api/hello").header("host", preview).await.assert_status(400);
    other
        .get("/api/hello")
        .header("host", "x.preview.example.test")
        .await
        .assert_ok()
        .assert_header("x-robots-tag", "noindex, nofollow");
}

#[tokio::test]
async fn off_brewless_the_applications_own_proxies_stay() {
    // No secret and no release: a developer's machine. Nothing is trusted on the package's word.
    let app = app(&[
        ("BREWLESS_OPS_SECRET", "(unset)"),
        ("BREWLESS_EDGE_SECRET", "(unset)"),
        ("APP_ENV", "local"),
    ]);

    app.get("/api/where")
        .header("host", "proef.example.test")
        .header("x-forwarded-host", "evil.example.net")
        .header("x-forwarded-for", "9.9.9.9")
        .await
        .assert_ok()
        .assert_json_fragment(
            json!({ "generated": "http://proef.example.test/x", "ip": "127.0.0.1", "visitor": null }),
        );
}

#[tokio::test]
async fn off_brewless_only_the_applications_own_hosts_are_answered() {
    // In production somewhere else: the container's address and the test address are nobody's.
    let elsewhere = app(&[("BREWLESS_OPS_SECRET", "(unset)"), ("BREWLESS_EDGE_SECRET", "(unset)")]);

    elsewhere
        .get("/api/hello")
        .header("host", "proef.example.test")
        .await
        .assert_ok();
    elsewhere
        .get("/api/hello")
        .header("host", "www.other.example.org")
        .await
        .assert_ok();

    for host in [CONTAINER, "acme-shop-test.brewless.dev"] {
        elsewhere
            .get("/api/hello")
            .header("host", host)
            .await
            .assert_status(400);
    }

    // A release number is enough to be on Brewless.
    let on_brewless = app(&[
        ("BREWLESS_OPS_SECRET", "(unset)"),
        ("BREWLESS_EDGE_SECRET", "(unset)"),
        ("RELEASE", "174"),
    ]);

    for host in [CONTAINER, "acme-shop-test.brewless.dev"] {
        on_brewless.get("/api/hello").header("host", host).await.assert_ok();
    }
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
    app.get("/api/hello")
        .header("host", "x1.functions.fnc.it-mil.scw.cloud")
        .await
        .assert_ok();
    app.get("/up").header("host", "evil.example.net").await.assert_ok();
}

#[tokio::test]
async fn public_answers_are_kept_at_the_edge() {
    let app = app(&[]);

    app.get("/hello")
        .await
        .assert_ok()
        .assert_header("cache-control", "public, max-age=0, s-maxage=3600");
    // An address that is not there may be there a minute later.
    app.get("/nowhere")
        .await
        .assert_status(404)
        .assert_header("cache-control", "public, max-age=0, s-maxage=60");

    // Whoever says who they are gets an answer the edge may not keep, said out loud.
    app.get("/hello")
        .header("cookie", "a=b")
        .await
        .assert_ok()
        .assert_header("cache-control", "no-cache, private");
    app.get("/hello")
        .token("abc")
        .await
        .assert_ok()
        .assert_header("cache-control", "no-cache, private");
    for name in ["x-api-key", "x-auth-token", "x-requested-with"] {
        app.get("/hello")
            .header(name, "abc")
            .await
            .assert_ok()
            .assert_header("cache-control", "no-cache, private");
    }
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
}

#[tokio::test]
async fn the_queue_at_scaleway_gets_its_own_key() {
    use laravel::config::queue::ConnectionConfig;

    let app = app(&[
        ("AWS_ACCESS_KEY_ID", "files-key"),
        ("AWS_SECRET_ACCESS_KEY", "files-secret"),
        ("AWS_DEFAULT_REGION", "fr-par"),
        ("SQS_ACCESS_KEY_ID", "queue-key"),
        ("SQS_SECRET_ACCESS_KEY", "queue-secret"),
        ("SQS_ENDPOINT", "https://sqs.mnq.fr-par.scaleway.com"),
    ]);

    let Some(ConnectionConfig::Sqs(sqs)) = app.config().queue.connections.get("sqs") else {
        panic!("the sqs connection uses the sqs driver");
    };
    assert_eq!(sqs.credentials.as_ref().map(|key| key.key.as_str()), Some("queue-key"));
    assert_eq!(sqs.endpoint.as_deref(), Some("https://sqs.mnq.fr-par.scaleway.com"));
}

#[cfg(feature = "mail")]
#[tokio::test]
async fn the_variables_of_transactional_email_start_an_application() {
    use laravel::config::mail::MailerConfig;

    let app = app(&[
        ("MAIL_MAILER", "smtp"),
        ("MAIL_HOST", "smtp.tem.scaleway.com"),
        ("MAIL_PORT", "587"),
        ("MAIL_USERNAME", "project-id"),
        ("MAIL_PASSWORD", "secret-key"),
    ]);

    assert_eq!(app.config().mail.default, "smtp");
    assert!(matches!(
        app.config().mail.mailers.get("smtp"),
        Some(MailerConfig::Custom(_))
    ));
    app.get("/api/hello").header("host", CONTAINER).await.assert_ok();
}

#[cfg(feature = "sqs")]
mod signed_jobs {
    use super::*;
    use brewless_laravel::signature::{Envelope, SigningKey};

    const APP_KEY: &str = "base64:c2VjcmV0LXNlY3JldC1zZWNyZXQtc2VjcmV0LXNlY3I=";
    const JOB: &str = r#"{"version":1,"id":"01a2337c-a30c-7364-9a05-5d9884ab548e","job":"app::jobs::Send","display_name":"Send","data":{},"dispatched_at":1764630000}"#;

    /// An application whose jobs wait on a queue Brewless gave it.
    fn signing(extra: &[(&str, &str)]) -> Application {
        let mut vars = vec![
            ("APP_KEY", APP_KEY),
            ("CACHE_STORE", "memory"),
            ("QUEUE_CONNECTION", "sqs"),
            ("AWS_DEFAULT_REGION", "fr-par"),
            ("SQS_ACCESS_KEY_ID", "queue-key"),
            ("SQS_SECRET_ACCESS_KEY", "queue-secret"),
            ("SQS_ENDPOINT", "https://sqs.mnq.fr-par.scaleway.com"),
            ("SQS_PREFIX", "https://sqs.mnq.fr-par.scaleway.com/project-1"),
            ("SQS_QUEUE", "acme-shop-test"),
        ];
        vars.retain(|(key, _)| !extra.iter().any(|(replaced, _)| replaced == key));
        vars.extend(extra);

        app(&vars)
    }

    fn signed(attempts: u32) -> Envelope {
        let moment = brewless_laravel::signature::now();

        Envelope::new(JOB.to_owned(), "acme-shop-test", attempts).stamp(&SigningKey::derive(APP_KEY).unwrap(), moment)
    }

    fn workers(processes: &process::ProcessFake) -> Vec<String> {
        processes
            .ran()
            .iter()
            .map(arguments_of)
            .filter(|arguments| arguments.starts_with("queue:work"))
            .collect()
    }

    #[tokio::test]
    async fn the_signing_driver_stands_in_under_the_same_connection_name() {
        use laravel::config::queue::ConnectionConfig;

        let app = signing(&[]);
        let Some(ConnectionConfig::Custom(connection)) = app.config().queue.connections.get("sqs") else {
            panic!("the sqs connection signs its jobs");
        };

        assert_eq!(connection.driver, "brewless-sqs");
        assert_eq!(connection.queue, "acme-shop-test");
        assert_eq!(app.config().queue.default, "sqs");
        // Nothing of the queue's key or the signing key is printed.
        let printed = format!("{:?}", app.config().queue);
        assert!(
            !printed.contains("queue-secret") && !printed.contains("c2Vj"),
            "{printed}"
        );
    }

    #[tokio::test]
    async fn nothing_is_signed_without_an_application_key_a_given_queue_or_when_switched_off() {
        use laravel::config::queue::ConnectionConfig;

        for extra in [
            [("APP_KEY", "")],
            [("SQS_ENDPOINT", "")],
            [("BREWLESS_SIGNED_JOBS", "false")],
            [("SQS_QUEUE", "acme-shop-test.fifo")],
        ] {
            let app = signing(&extra);

            assert!(
                matches!(
                    app.config().queue.connections.get("sqs"),
                    Some(ConnectionConfig::Sqs(_))
                ),
                "{extra:?}"
            );
        }
    }

    #[tokio::test]
    async fn an_application_that_signs_names_its_schedule_and_first_works_what_was_left() {
        let app = signing(&[]);
        let processes = fake_console(&app, "No failed jobs found.\n").await;

        for _ in 0..2 {
            let response = app.get("/_ops/status").header("x-brewless-ops", "test-secret").await;
            let status = response.json();

            response.assert_ok();
            assert_eq!(status["signed_jobs"], json!(true));
            assert_eq!(
                status["schedule"][0],
                json!({ "expression": "0 * * * *", "timezone": "UTC", "task": "inspire" })
            );
            assert!(status.get("tasks").is_none(), "{status}");
            assert_eq!(status["jobs_waiting"], json!(0));
        }

        // Once per container: jobs of a release that did not sign yet are read from the queue itself.
        assert_eq!(
            workers(&processes),
            ["queue:work --stop-when-empty --max-time=10 --no-interaction"]
        );
    }

    #[tokio::test]
    async fn a_delivered_job_runs_once_with_a_worker_of_its_own() {
        let app = signing(&[]);
        let processes = fake_console(&app, "").await;
        let message = signed(0).write();

        let first = app
            .post("/")
            .header("content-type", "application/json")
            .body(message.clone())
            .await;
        first
            .assert_ok()
            .assert_json_fragment(json!({ "ok": true, "job": "Send", "state": "done" }));
        assert!(first.json()["seconds"].is_f64());

        // The provider delivering it again, or someone posting what they saw.
        app.post("/")
            .header("content-type", "text/plain")
            .body(message)
            .await
            .assert_ok()
            .assert_json(json!({ "ok": false, "dropped": true }));

        // A job that went back on its queue is signed again and is a delivery of its own.
        app.post("/")
            .body(signed(1).write())
            .await
            .assert_ok()
            .assert_json_fragment(json!({ "ok": true, "state": "done" }));

        assert_eq!(
            workers(&processes),
            [
                "queue:work --stop-when-empty --queue=acme-shop-test --no-interaction",
                "queue:work --stop-when-empty --queue=acme-shop-test --no-interaction",
            ]
        );
        assert!(
            processes.ran()[0].env("BREWLESS_QUEUE_DELIVERY").is_some(),
            "the worker is handed the message"
        );
    }

    #[tokio::test]
    async fn a_job_whose_signature_does_not_hold_is_answered_and_never_run() {
        let app = signing(&[]);
        let processes = fake_console(&app, "").await;
        let tampered = Envelope {
            payload: JOB.replace("Send", "Wipe"),
            ..signed(0)
        };
        let another = Envelope::new(JOB.to_owned(), "acme-shop-test", 0).stamp(
            &SigningKey::derive("base64:another-key").unwrap(),
            brewless_laravel::signature::now(),
        );
        let old = Envelope::new(JOB.to_owned(), "acme-shop-test", 0).stamp(
            &SigningKey::derive(APP_KEY).unwrap(),
            brewless_laravel::signature::now() - 3700,
        );

        for message in [tampered.write(), another.write(), old.write()] {
            app.post("/")
                .body(message)
                .await
                .assert_ok()
                .assert_header("cache-control", "no-store")
                .assert_json(json!({ "ok": false, "dropped": true }));
        }

        assert_eq!(workers(&processes), Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_message_without_a_signature_is_answered_and_never_run() {
        let app = signing(&[]);
        let processes = fake_console(&app, "").await;
        // What a release that did not sign yet left on the queue, as the framework's own driver
        // wrote it, or what anybody posts. Answered with a 200, so the trigger does not send it
        // again and again; never run.
        for unsigned in [
            json!({ "payload": JOB }).to_string(),
            json!({ "payload": JOB, "brewless_signature": 5 }).to_string(),
        ] {
            app.post("/")
                .body(unsigned)
                .await
                .assert_ok()
                .assert_header("cache-control", "no-store")
                .assert_json(json!({ "ok": false, "dropped": true }));
        }

        assert_eq!(workers(&processes), Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_job_signed_for_a_queue_of_another_environment_is_dropped() {
        // The same application key in two environments: the signature holds, the queue is not ours.
        let app = signing(&[]);
        let processes = fake_console(&app, "").await;
        let sign = |queue: &str| {
            Envelope::new(JOB.to_owned(), queue, 0)
                .stamp(
                    &SigningKey::derive(APP_KEY).unwrap(),
                    brewless_laravel::signature::now(),
                )
                .write()
        };

        for queue in ["acme-shop-production", "default", ""] {
            app.post("/")
                .body(sign(queue))
                .await
                .assert_ok()
                .assert_json(json!({ "ok": false, "dropped": true }));
        }

        assert_eq!(workers(&processes), Vec::<String>::new());

        // A queue the application names as its own next to the one Brewless gave it.
        let more = signing(&[("BREWLESS_QUEUES", "mail, reports")]);
        let processes = fake_console(&more, "").await;

        for queue in ["mail", "reports", "acme-shop-test"] {
            more.post("/")
                .body(sign(queue))
                .await
                .assert_ok()
                .assert_json_fragment(json!({ "ok": true, "state": "done" }));
        }
        more.post("/")
            .body(sign("acme-shop-production"))
            .await
            .assert_ok()
            .assert_json(json!({ "ok": false, "dropped": true }));

        assert_eq!(workers(&processes).len(), 3);
    }

    #[tokio::test]
    async fn a_job_signed_in_another_environment_with_the_same_key_and_queue_is_dropped() {
        // Test and production with one APP_KEY and a queue of the same name: only the
        // environment Brewless names in every container tells them apart.
        let app = signing(&[("BREWLESS_ENVIRONMENT", "01kbproduction")]);
        let processes = fake_console(&app, "").await;
        let sign = |key: SigningKey| {
            Envelope::new(JOB.to_owned(), "acme-shop-test", 0)
                .stamp(&key, brewless_laravel::signature::now())
                .write()
        };

        for foreign in [
            SigningKey::derive_for(APP_KEY, Some("01kbtest")).unwrap(),
            // Signed where the environment was not known: a release of the package before it.
            SigningKey::derive(APP_KEY).unwrap(),
        ] {
            app.post("/")
                .body(sign(foreign))
                .await
                .assert_ok()
                .assert_json(json!({ "ok": false, "dropped": true }));
        }

        assert_eq!(workers(&processes), Vec::<String>::new());

        app.post("/")
            .body(sign(SigningKey::derive_for(APP_KEY, Some("01kbproduction")).unwrap()))
            .await
            .assert_ok()
            .assert_json_fragment(json!({ "ok": true, "state": "done" }));

        assert_eq!(workers(&processes).len(), 1);
    }

    #[tokio::test]
    async fn a_job_does_not_run_while_the_cache_cannot_say_whether_it_ran_before() {
        // A cache in a database that is not there.
        let app = signing(&[("CACHE_STORE", "database")]);
        let processes = fake_console(&app, "").await;

        // Not a 200: the provider delivers it again.
        app.post("/")
            .body(signed(0).write())
            .await
            .assert_status(503)
            .assert_json(json!({ "ok": false }));

        assert_eq!(workers(&processes), Vec::<String>::new());
    }

    #[tokio::test]
    async fn with_require_edge_a_signed_job_still_reaches_the_worker() {
        let app = signing(&[("BREWLESS_REQUIRE_EDGE", "true")]);
        let _console = fake_console(&app, "").await;

        app.post("/")
            .header("host", CONTAINER)
            .body(signed(0).write())
            .await
            .assert_ok()
            .assert_json_fragment(json!({ "ok": true, "state": "done" }));
        // One that was not signed is answered by the package as well, and not run.
        app.post("/")
            .header("host", CONTAINER)
            .body(json!({ "payload": JOB }).to_string())
            .await
            .assert_ok()
            .assert_json(json!({ "ok": false, "dropped": true }));
    }

    #[tokio::test]
    async fn a_job_signed_with_a_key_from_before_a_rotation_still_runs() {
        let app = signing(&[("APP_KEY", "base64:the-new-key"), ("APP_PREVIOUS_KEYS", APP_KEY)]);
        let _console = fake_console(&app, "").await;

        app.post("/")
            .body(signed(0).write())
            .await
            .assert_ok()
            .assert_json_fragment(json!({ "ok": true, "state": "done" }));
    }

    #[tokio::test]
    async fn the_web_container_takes_no_deliveries_and_a_trigger_keeps_its_tasks() {
        // No ops secret: the container that serves visitors. The post is the application's own.
        let web = signing(&[("BREWLESS_OPS_SECRET", "")]);
        let message = signed(0).write();
        web.post("/")
            .body(message.clone())
            .await
            .assert_ok()
            .assert_see("brewless_signature");

        let worker = signing(&[]);
        let _console = fake_console(&worker, "").await;
        worker
            .post("/")
            .json(json!({ "secret": "test-secret", "task": "schedule" }))
            .await
            .assert_ok()
            .assert_json_fragment(json!({ "ok": true, "output": "No scheduled tasks are due.\n" }));
    }
}

#[tokio::test]
async fn a_job_posted_to_an_application_that_does_not_sign_is_the_applications_own() {
    // No queue calls the worker of an application that signs nothing, so the package has no
    // answer of its own here: the post reaches the application as it came.
    let app = app(&[]);
    let processes = fake_console(&app, "").await;

    app.post("/")
        .body(
            json!({ "payload": "{\"id\":\"1\",\"job\":\"app::jobs::Send\"}", "brewless_signature": "0".repeat(64) })
                .to_string(),
        )
        .await
        .assert_ok()
        .assert_header_missing("cache-control")
        .assert_see("brewless_signature");
    processes.assert_nothing_ran();
}
