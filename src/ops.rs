//! The routes an application's own containers answer on for Brewless.
//!
//! They are answered by a global middleware and not by routes of the application: before the
//! framework checks the host (Brewless calls the container on the container's own address, not
//! on `APP_URL`), without a session, cookie or CSRF token, and outside the 30 seconds a route
//! gets. A request without the ops secret is passed on untouched, so what it gets is whatever
//! the application answers there: its own 404, or its own route. One with the secret on a route
//! the package does not have is passed on too, without the header that carried the secret.
//!
//! Every answer is JSON with `ok`, in the shapes of the PHP package `brewless/laravel`, and says
//! `Cache-Control: no-store`: nothing between Brewless and the container keeps one.

use std::sync::Arc;
use std::time::Instant;

use laravel::http::{HeaderValue, Json, Method, Middleware, Next, Request, Response, header};
use serde_json::{Map, Value, json};

use crate::cache::is_ops_path;
use crate::config::{BrewlessConfig, OPS_SECRET_HEADER, QUEUE_SECONDS};
use crate::runtime::{self, Failed, Ran};
use crate::signature::{self, Envelope};
use crate::{delivery, heartbeat, queue, secret};

/// Set on a request that carried the ops secret and is passed on to the application: a route
/// the package does not have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FromOps;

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

        // A queue trigger of the provider posts the message as it stands on the queue; what content
        // type it names is the provider's own affair, so only a form is left unread.
        if post && (in_header.is_some() || !trigger || !is_form(&request)) {
            if request.load_input().await.is_err() {
                return Ok(next.run(request).await);
            }
            body = request
                .content()
                .and_then(|bytes| serde_json::from_slice(bytes).ok())
                .unwrap_or(Value::Null);
        }

        let given = in_header.or_else(|| body.get("secret").and_then(Value::as_str).map(str::to_owned));

        // A job the provider's queue trigger delivers carries no secret of ours, only the signature
        // this application put on it. One whose signature does not hold, or that has none, is
        // answered and not run: an answer that is no 200 would have the trigger send it again
        // and again. An application that signs no jobs is sent none, so there a post to `/` is
        // the application's own, like any other.
        if trigger && given.is_none() {
            let message = request.content().map(|bytes| bytes.to_vec()).unwrap_or_default();
            let config = laravel::config();

            if queue::signs_jobs(&config)
                && let Some(envelope) = Envelope::read(&message)
            {
                let keys = signature::keys(config.app.key.as_deref(), &config.app.previous_keys);
                let (status, body) = delivery::receive(&message, &envelope, &keys).await;

                return Ok(answer(status, body));
            }

            // Neither a task nor a job: the application's own. Said once in the log of a container
            // that takes ops calls, because a trigger whose message cannot be read would keep coming.
            if body.get("task").is_none() && !message.is_empty() {
                tracing::debug!(
                    target: "brewless",
                    bytes = message.len(),
                    content_type = request.header(header::CONTENT_TYPE).unwrap_or(""),
                    "brewless: a post to / without a secret is not a job and goes to the application"
                );
            }
        }

        if !given.is_some_and(|given| secret::same(secret, &given)) {
            return Ok(next.run(request).await);
        }

        let method = request.method().clone();
        let path = request.path().trim_end_matches('/').to_owned();

        Ok(match (method, path.as_str()) {
            (Method::POST, "/_ops/migrate") => release(&body).await,
            (Method::POST, "/_ops/command") => command(&body).await,
            (Method::POST, "/_ops/schedule") => attempt(schedule().await),
            (Method::POST, "/_ops/queue") => match queues(&body) {
                Ok(queues) => attempt(work_queue(queues.as_deref()).await),
                Err(refused) => refused,
            },
            (Method::POST, "/_ops/queue/retry") => attempt(retry_failed().await),
            (Method::GET, "/_ops/status") => status(&self.config).await,
            (Method::POST, "") => trigger_task(&body).await,
            // The routes the package does not have (malware, mail-events). The secret has done
            // its job: the application is told who asked, not shown the secret.
            _ => {
                request.headers_mut().remove(OPS_SECRET_HEADER);
                request.extensions_mut().insert(FromOps);

                next.run(request).await
            }
        })
    }
}

fn is_form(request: &Request) -> bool {
    request.header(header::CONTENT_TYPE).is_some_and(|kind| {
        let kind = kind.to_ascii_lowercase();

        kind.starts_with("multipart/") || kind.starts_with("application/x-www-form-urlencoded")
    })
}

/// An answer of the package itself: never kept by anything between Brewless and the container.
fn answer(status: u16, body: Value) -> Response {
    let mut response = Response::new(Json(body)).with_status(status);

    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));

    response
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

    // One that never ends or throws data away is refused before any runs. The name is read the
    // way the line is split when it runs; a line that does not split never runs at all.
    for line in &lines {
        let name = runtime::name(line).unwrap_or_default();

        if runtime::never_ends(&name) || runtime::destroys(&name) {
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
    // Read the way the line is split when it runs, so a quote or a backslash hides no name.
    let Ok(name) = runtime::name(line) else {
        return answer(200, does_not_split());
    };

    if name.is_empty() || runtime::never_ends(&name) {
        return answer(
            200,
            json!({ "ok": true, "exit_code": 1, "output": "", "seconds": 0.0, "refused": true }),
        );
    }

    if runtime::destroys(&name) {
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
        Err(Failed::Split(_)) => answer(200, does_not_split()),
        Err(error) => {
            report(error);
            answer(500, json!({ "ok": false }))
        }
    }
}

/// What a command that does not split into arguments is answered with.
fn does_not_split() -> Value {
    json!({
        "ok": true,
        "exit_code": 1,
        "output": "The command has a quote that never closes.",
        "seconds": 0.0,
        "refused": false,
    })
}

/// The answer of a task: its own keys next to `ok`, or a 500 without the reason, which may quote
/// the data it failed on. The reason is reported to the application's log.
fn attempt(result: Result<Value, Failed>) -> Response {
    match result {
        Ok(Value::Object(mut keys)) => {
            let mut body = Map::new();
            body.insert("ok".to_owned(), Value::Bool(true));
            body.append(&mut keys);
            answer(200, Value::Object(body))
        }
        Ok(other) => answer(200, json!({ "ok": true, "result": other })),
        Err(error) => {
            report(error);
            answer(500, json!({ "ok": false }))
        }
    }
}

/// One tick of the scheduler: what `schedule:run` does every minute on a server.
async fn schedule() -> Result<Value, Failed> {
    let started = Instant::now();
    let ran = runtime::run("schedule:run").await?;

    heartbeat::beat(heartbeat::SCHEDULE);

    Ok(json!({ "output": ran.output, "seconds": runtime::seconds(started.elapsed()) }))
}

/// Work the queue until it is empty or the time is up: the named queues, the first first, or
/// the application's default.
async fn work_queue(queues: Option<&[String]>) -> Result<Value, Failed> {
    let started = Instant::now();

    // The queue was looked at; that is the sign of life, whether or not there was work.
    heartbeat::beat(heartbeat::QUEUE);

    // Nothing due: do not start a worker.
    if !queue::has_work(queues).await {
        return Ok(json!({ "output": "", "seconds": runtime::seconds(started.elapsed()) }));
    }

    let ran = runtime::run(&runtime::queue_work(queues, QUEUE_SECONDS)).await?;

    Ok(json!({ "output": ran.output, "seconds": runtime::seconds(started.elapsed()) }))
}

/// Put every failed job back on the queue.
async fn retry_failed() -> Result<Value, Failed> {
    let failed = runtime::failed_jobs(&runtime::run("queue:failed").await?.output).len();

    if failed > 0 {
        runtime::run("queue:retry all").await?;
    }

    Ok(json!({ "retried": failed }))
}

/// `GET /_ops/status`: how the schedule and the queue are doing, in the keys of the PHP package.
/// Which jobs failed, not why: an error can quote the data it failed on.
///
/// `edge_secrets` says how many edge secrets this container holds, never which: one normally,
/// two while Brewless is replacing it.
///
/// `signed_jobs` says whether the application signs the jobs it queues (the Cargo feature `sqs`
/// with a queue Brewless gave). Then a queue at the provider may deliver them one by one, and the
/// `schedule` names the moments the scheduler has to be called. An application whose jobs wait on
/// such a queue without being signed leaves `schedule` out, as a version of the PHP package that
/// does not sign leaves it out, so Brewless keeps looking in every minute; the moments are then
/// listed under `tasks`.
///
/// Brewless asks for the status right before it lets the queue call the worker. The first time a
/// container that signs is asked, it works what waits on the queue itself, with the queue's own
/// key: jobs a release that did not sign yet left there are not taken as jobs once the queue
/// delivers them, because they carry no signature.
async fn status(config: &BrewlessConfig) -> Response {
    let failed = match runtime::run("queue:failed").await {
        Ok(ran) => runtime::failed_jobs(&ran.output),
        Err(error) => {
            report(error);
            Vec::new()
        }
    };
    let moments = match runtime::run("schedule:list --json").await {
        Ok(Ran { exit_code: 0, output }) => runtime::scheduled_moments(&output),
        Ok(_) => None,
        Err(error) => {
            report(error);
            None
        }
    };
    let signs = queue::signs_jobs(&laravel::config());
    let on_provider_queue = queue::waits_unsigned_at_provider(&laravel::config());

    if signs {
        work_what_was_left().await;
    }

    let mut body = json!({
        "ok": true,
        "release": config.release,
        "schedule_heartbeat": heartbeat::last(heartbeat::SCHEDULE),
        "queue_heartbeat": heartbeat::last(heartbeat::QUEUE),
        "jobs_waiting": queue::waiting().await.unwrap_or(0),
        "jobs_failed": failed.len(),
        "failed": failed.iter().take(20).map(runtime::FailedJob::to_json).collect::<Vec<_>>(),
        "signed_jobs": signs,
        "edge_secrets": config.edge_secrets.len(),
        "now": runtime::now(),
        "package": env!("CARGO_PKG_NAME"),
        "package_version": crate::VERSION,
        "framework": "laravel-rust",
        "framework_version": laravel::VERSION,
    });

    if let (Some(moments), Some(body)) = (moments, body.as_object_mut()) {
        body.insert(
            if on_provider_queue { "tasks" } else { "schedule" }.to_owned(),
            Value::Array(moments),
        );
    }

    answer(200, body)
}

/// Work what waits on the queue, once per container: see [`status`]. Short, because the caller
/// waits half a minute at most; what is left after it is delivered as it comes.
async fn work_what_was_left() {
    static WORKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    if WORKED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }

    if let Err(error) = runtime::run(&runtime::queue_work(None, LEFT_SECONDS)).await {
        report(error);
    }
}

/// How long the worker may take for what an earlier release left on the queue, in seconds.
const LEFT_SECONDS: u64 = 10;

/// `POST /` with the secret in the body: a trigger of the provider posts its JSON arguments to
/// the root of the container and cannot choose a path, so the task is named in the body.
async fn trigger_task(body: &Value) -> Response {
    let queues = match queues(body) {
        Ok(queues) => queues,
        Err(refused) => return refused,
    };

    match body.get("task").and_then(Value::as_str) {
        Some("schedule") => attempt(schedule().await),
        Some("queue") => attempt(work_queue(queues.as_deref()).await),
        // The usual tick: plan first, then work what was planned.
        Some("tick") => {
            let planned = match schedule().await {
                Ok(planned) => planned,
                Err(error) => return attempt(Err(error)),
            };

            attempt(
                work_queue(queues.as_deref())
                    .await
                    .map(|worked| json!({ "schedule": planned, "queue": worked })),
            )
        }
        _ => answer(422, json!({ "ok": false, "error": "unknown task" })),
    }
}

/// The queues to work, as the trigger names them (`queues`), the first first; `None` when it
/// names none and the application's default is meant. A 422 when what it sent is not a list of
/// one to twenty names.
fn queues(body: &Value) -> Result<Option<Vec<String>>, Response> {
    let named = body.get("queues");

    if !queues_are_names(named) {
        return Err(answer(
            422,
            json!({ "ok": false, "error": "Name the queues as a list of names." }),
        ));
    }

    Ok(named.and_then(Value::as_array).map(|queues| {
        queues
            .iter()
            .filter_map(|queue| queue.as_str().map(str::to_owned))
            .collect()
    }))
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
