//! The routes an application's own containers answer on for Brewless.
//!
//! They are answered by a global middleware and not by routes of the application: before the
//! framework checks the host (Brewless calls the container on the container's own address, not
//! on `APP_URL`), without a session, cookie or CSRF token, and outside the 30 seconds a route
//! gets. A request without the ops secret is passed on untouched, so what it gets is whatever
//! the application answers there: its own 404, or its own route.
//!
//! Every answer is JSON with `ok`, in the shapes of the PHP package `brewless/laravel`.

use std::sync::Arc;
use std::time::Instant;

use laravel::http::{Json, Method, Middleware, Next, Request, Response, header};
use serde_json::{Map, Value, json};

use crate::cache::is_ops_path;
use crate::config::{BrewlessConfig, OPS_SECRET_HEADER};
use crate::runtime::{self, Failed, Ran};
use crate::secret;

/// The global middleware that answers the ops routes.
#[derive(Debug, Clone)]
pub struct OpsRoutes {
    config: Arc<BrewlessConfig>,
}

impl OpsRoutes {
    pub(crate) const fn new(config: Arc<BrewlessConfig>) -> Self {
        Self { config }
    }
}

impl Middleware for OpsRoutes {
    async fn handle(&self, mut request: Request, next: Next) -> laravel::Result<Response> {
        let post = request.method() == Method::POST;
        let trigger = post && request.path() == "/";

        // A container started without an ops secret has no ops routes.
        let Some(secret) = self.config.ops_secret.as_deref().filter(|secret| !secret.is_empty()) else {
            return Ok(next.run(request).await);
        };

        if !trigger && !is_ops_path(request.path()) {
            return Ok(next.run(request).await);
        }

        // The secret comes in a header (a release) or in the JSON body (a trigger of the provider
        // can only send a body). The root of the application is only read when it was sent JSON.
        let in_header = request.header(OPS_SECRET_HEADER).map(str::to_owned);
        let mut body = Value::Null;

        if post && (in_header.is_some() || !trigger || is_json(&request)) {
            if request.load_input().await.is_err() {
                return Ok(next.run(request).await);
            }
            body = request
                .content()
                .and_then(|bytes| serde_json::from_slice(bytes).ok())
                .unwrap_or(Value::Null);
        }

        let given = in_header.or_else(|| body.get("secret").and_then(Value::as_str).map(str::to_owned));

        if !given.is_some_and(|given| secret::same(secret, &given)) {
            return Ok(next.run(request).await);
        }

        let method = request.method().clone();
        let path = request.path().trim_end_matches('/').to_owned();

        Ok(match (method, path.as_str()) {
            (Method::POST, "/_ops/migrate") => release(&body).await,
            (Method::POST, "/_ops/command") => command(&body).await,
            (Method::GET, "/_ops/status") => status(&self.config),
            (Method::POST, "") => trigger_task(&body),
            // The routes this trial leaves out (schedule, queue, queue/retry, malware, mail-events).
            _ => next.run(request).await,
        })
    }
}

fn is_json(request: &Request) -> bool {
    request
        .header(header::CONTENT_TYPE)
        .is_some_and(|kind| kind.to_ascii_lowercase().contains("json"))
}

fn answer(status: u16, body: Value) -> Response {
    Response::new(Json(body)).with_status(status)
}

/// One command on one line.
fn is_line(command: &str) -> bool {
    !command.trim().is_empty() && command.len() <= 2000 && !command.contains(['\r', '\n'])
}

/// `POST /_ops/migrate`: the release commands. Brewless sends the ones of the project's
/// brewless.yml as `commands`; without them the application's own run (`migrate --force`).
async fn release(body: &Value) -> Response {
    let started = Instant::now();

    let Some(commands) = body.get("commands").filter(|commands| !commands.is_null()) else {
        return match runtime::run("migrate --force").await {
            Ok(Ran { exit_code: 0, output }) => answer(
                200,
                json!({ "ok": true, "migrate": output, "seconds": runtime::seconds(started.elapsed()) }),
            ),
            Ok(ran) => failed(format!(
                "Release command \"migrate --force\" ended with exit code {}.",
                ran.exit_code
            )),
            Err(error) => {
                report(error);
                failed("Release command \"migrate --force\" failed.".to_owned())
            }
        };
    };

    // A list of at most twenty commands, each one line. An empty list is a choice.
    let lines: Option<Vec<&str>> = commands
        .as_array()
        .filter(|commands| commands.len() <= 20)
        .and_then(|commands| {
            commands
                .iter()
                .map(|command| command.as_str().filter(|line| is_line(line)))
                .collect()
        });

    let Some(lines) = lines else {
        return answer(
            422,
            json!({ "ok": false, "error": "Give the release commands as a list, one command per line." }),
        );
    };

    // One that never ends or throws data away is refused before any runs.
    for line in &lines {
        let name = runtime::name_of(line);

        if runtime::never_ends(name) || runtime::destroys(name) {
            return failed(format!(
                "Release command \"{name}\" is refused: it never ends or throws data away."
            ));
        }
    }

    let mut printed = Map::new();

    for line in lines {
        let line = line.trim();

        match runtime::run(line).await {
            Ok(ran) => {
                printed.insert(line.to_owned(), Value::String(ran.output));

                if ran.exit_code != 0 {
                    return failed(format!(
                        "Release command \"{line}\" ended with exit code {}.",
                        ran.exit_code
                    ));
                }
            }
            Err(error) => {
                // Named, not explained: the error may quote the data it failed on. It is reported in full.
                report(error);
                return failed(format!("Release command \"{line}\" failed."));
            }
        }
    }

    // PHP writes an empty list of commands as `[]`.
    let commands = if printed.is_empty() {
        json!([])
    } else {
        Value::Object(printed)
    };

    answer(
        200,
        json!({ "ok": true, "commands": commands, "seconds": runtime::seconds(started.elapsed()) }),
    )
}

fn failed(error: String) -> Response {
    answer(500, json!({ "ok": false, "error": error }))
}

fn report(error: Failed) {
    match error {
        Failed::Split(error) => laravel::report(laravel::Error::new(500, SplitFailed(error))),
        Failed::Process(error) => laravel::report(error),
    }
}

#[derive(Debug)]
struct SplitFailed(runtime::SplitError);

impl std::fmt::Display for SplitFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "brewless: a command does not split into arguments: {:?}", self.0)
    }
}

impl std::error::Error for SplitFailed {}

/// `POST /_ops/command`: run one console command. It never asks a question; one that never ends
/// by itself and one that throws data away are refused.
async fn command(body: &Value) -> Response {
    let Some(line) = body.get("command").and_then(Value::as_str).filter(|line| is_line(line)) else {
        return answer(422, json!({ "ok": false, "error": "Give one command on one line." }));
    };

    let started = Instant::now();
    let name = runtime::name_of(line);

    if name.is_empty() || runtime::never_ends(name) {
        return answer(
            200,
            json!({ "ok": true, "exit_code": 1, "output": "", "seconds": 0.0, "refused": true }),
        );
    }

    if runtime::destroys(name) {
        return answer(
            200,
            json!({
                "ok": true,
                "exit_code": 1,
                "output": format!("Command \"{name}\" throws data away and does not run over HTTP. Run it at the console, on purpose."),
                "seconds": 0.0,
                "refused": true,
            }),
        );
    }

    match runtime::run(line).await {
        Ok(ran) => answer(
            200,
            json!({
                "ok": true,
                "exit_code": ran.exit_code,
                "output": ran.output,
                "seconds": runtime::seconds(started.elapsed()),
                "refused": false,
            }),
        ),
        Err(Failed::Split(_)) => answer(
            200,
            json!({
                "ok": true,
                "exit_code": 1,
                "output": "The command has a quote that never closes.",
                "seconds": 0.0,
                "refused": false,
            }),
        ),
        Err(error) => {
            report(error);
            answer(500, json!({ "ok": false }))
        }
    }
}

/// `GET /_ops/status`: how the application is doing, in the keys of the PHP package. What this
/// trial does not have (schedule, workers, failed jobs) is empty, of the right type.
///
/// `edge_secrets` says how many edge secrets this container holds, never which: one normally,
/// two while Brewless is replacing it.
fn status(config: &BrewlessConfig) -> Response {
    answer(
        200,
        json!({
            "ok": true,
            "release": config.release,
            "schedule_heartbeat": null,
            "queue_heartbeat": null,
            "jobs_waiting": 0,
            "jobs_failed": 0,
            "failed": [],
            "schedule": [],
            "edge_secrets": config.edge_secrets.len(),
            "now": runtime::now(),
            "package": env!("CARGO_PKG_NAME"),
            "package_version": crate::VERSION,
            "framework": "laravel-rust",
            "framework_version": laravel::VERSION,
        }),
    )
}

/// `POST /` with the secret in the body: a trigger of the provider posts its JSON arguments to
/// the root of the container and cannot choose a path, so the task is named in the body. This
/// trial has no schedule and no queue to run: each task answers as one that had nothing to do.
fn trigger_task(body: &Value) -> Response {
    if !queues_are_names(body.get("queues")) {
        return answer(
            422,
            json!({ "ok": false, "error": "Name the queues as a list of names." }),
        );
    }

    let nothing = || json!({ "output": "", "seconds": 0.0 });

    match body.get("task").and_then(Value::as_str) {
        Some("schedule" | "queue") => answer(200, json!({ "ok": true, "output": "", "seconds": 0.0 })),
        // The usual tick: plan first, then work what was planned.
        Some("tick") => answer(200, json!({ "ok": true, "schedule": nothing(), "queue": nothing() })),
        _ => answer(422, json!({ "ok": false, "error": "unknown task" })),
    }
}

/// `queues` is absent, or a list of one to twenty queue names.
fn queues_are_names(queues: Option<&Value>) -> bool {
    let Some(queues) = queues.filter(|queues| !queues.is_null()) else {
        return true;
    };

    queues.as_array().is_some_and(|queues| {
        (1..=20).contains(&queues.len()) && queues.iter().all(|queue| queue.as_str().is_some_and(is_queue_name))
    })
}

/// `^[A-Za-z0-9][A-Za-z0-9_.:-]{0,79}$`
fn is_queue_name(name: &str) -> bool {
    let bytes = name.as_bytes();

    (1..=80).contains(&bytes.len())
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.:-".contains(byte))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_is_one_line() {
        assert!(is_line("migrate --force"));
        assert!(!is_line("   "));
        assert!(!is_line("migrate\nserve"));
        assert!(!is_line(&"a".repeat(2001)));
    }

    #[test]
    fn queues_are_a_list_of_names() {
        assert!(queues_are_names(None));
        assert!(queues_are_names(Some(&Value::Null)));
        assert!(queues_are_names(Some(&json!(["default", "mail.high:1"]))));
        assert!(!queues_are_names(Some(&json!([]))));
        assert!(!queues_are_names(Some(&json!("default"))));
        assert!(!queues_are_names(Some(&json!(["-x"]))));
        assert!(!queues_are_names(Some(&json!([1]))));
    }
}
