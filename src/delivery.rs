//! A job the provider's queue trigger delivered to the root of the worker container.
//!
//! The trigger posts the message as it stands on the queue and carries no secret of ours. What
//! lets the job in is the signature the application put on it ([`crate::signature`]). Whatever
//! happens to the job, the answer says it arrived: refused, the provider would deliver it again
//! and again. Only a delivery another request is still handling is answered with a `409`, and
//! one whose mark could not be taken with a `503`, so the provider tries it again later.
//!
//! A job runs only where it was queued: the queue it names (`brewless_queue`) has to be a queue
//! of this application ([`crate::queue::own_queues`]). The signing key comes from the application
//! key alone, so two environments that share one would otherwise run each other's jobs.
//!
//! Each delivery runs once. Its mark is taken in the application's cache before the job runs
//! (`busy`, for as long as a request may take) and becomes `done` afterwards, for as long as the
//! signature is good. The provider delivering a message again, or someone who saw it posting it
//! again, sends the same signature and is dropped. A job that goes back on its queue, and a
//! failed job that is retried, are signed again and are deliveries of their own. When the cache
//! cannot be reached nothing says whether a delivery ran before, so it does not run: the answer
//! is a `503` and the provider delivers it again, until the cache is back or the signature is
//! too old.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use laravel::time::ToSpan;
use serde_json::{Value, json};

use crate::config::OPS_TIME_LIMIT;
use crate::runtime::{self, Failed, Ran};
use crate::signature::{self, Envelope, SigningKey};

/// What to do with a delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Claim {
    /// Not seen before: run it.
    Run,
    /// Handled already: drop it.
    Done,
    /// Being handled by another request: let the provider try again later.
    Busy,
}

/// What a message that carries no secret is, before anything runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Signed by this application, recently: run it.
    Run,
    /// A job, but not one to run; the reason is for the log.
    Drop(&'static str),
}

/// Judge a delivered job by its signature and its moment.
#[must_use]
pub fn judge(envelope: &Envelope, keys: &[SigningKey], moment: u64, max_age: u64) -> Verdict {
    if envelope.signature.is_none() {
        return Verdict::Drop("it carries no signature");
    }

    if !envelope.holds(keys) {
        return Verdict::Drop("its signature does not hold");
    }

    // Signed by this application, but too long ago or ahead of the clock: a message someone kept.
    if !envelope.is_fresh(moment, max_age) {
        return Verdict::Drop("it was signed too long ago");
    }

    Verdict::Run
}

/// What the mark of a delivery says, given whether it could be taken and what stood there.
#[must_use]
pub fn claimed(taken: bool, standing: Option<&str>) -> Claim {
    match (taken, standing) {
        (true, _) => Claim::Run,
        (false, Some("done")) => Claim::Done,
        (false, _) => Claim::Busy,
    }
}

/// Take the mark of a delivery, and say what to do with it. `None` when the cache cannot be
/// reached: then nothing says whether it ran before.
async fn claim(signature: &str) -> Option<Claim> {
    let key = signature::delivery_key(signature);
    // As long as an ops request may run, and a minute.
    let running = i64::try_from(OPS_TIME_LIMIT + 60).unwrap_or(960).seconds();

    match laravel::cache::add(&key, "busy", running).await {
        Ok(true) => Some(Claim::Run),
        Ok(false) => Some(claimed(
            false,
            laravel::cache::get::<String>(&key).await.ok().flatten().as_deref(),
        )),
        Err(_) => None,
    }
}

/// Mark a delivery as handled, whatever became of its job.
async fn finish(signature: &str) {
    let kept = i64::try_from(signature::max_age() + signature::CLOCK_SKEW + 60)
        .unwrap_or(3720)
        .seconds();

    // When this fails its moment still runs out.
    let _ = laravel::cache::put(&signature::delivery_key(signature), "done", kept).await;
}

/// The answer to a delivered job: the status and the JSON.
pub async fn receive(body: &[u8], envelope: &Envelope, keys: &[SigningKey]) -> (u16, Value) {
    let dropped = (200, json!({ "ok": false, "dropped": true }));

    let verdict = match judge(envelope, keys, signature::now(), signature::max_age()) {
        Verdict::Run if !is_own_queue(envelope.queue.as_deref(), &crate::queue::own_queues(&laravel::config())) => {
            Verdict::Drop("it was put on a queue that is not this application's")
        }
        verdict => verdict,
    };

    if let Verdict::Drop(reason) = verdict {
        // Why, and nothing the message says itself: whoever sent it may have written anything in it.
        tracing::warn!(
            target: "brewless",
            bytes = body.len(),
            "brewless: a queue message was dropped: {reason}"
        );

        return dropped;
    }

    let signature = envelope.signature.as_deref().unwrap_or_default();

    // From here on the signature holds: the job is one this application queued.
    match claim(signature).await {
        Some(Claim::Done) => {
            tracing::warn!(target: "brewless", job = envelope.id().as_deref().unwrap_or(""), "brewless: a queue message that was handled already was dropped");
            return dropped;
        }
        Some(Claim::Busy) => return (409, json!({ "ok": false })),
        Some(Claim::Run) => {}
        None => {
            tracing::warn!(target: "brewless", "brewless: the cache could not be reached, so a queue message was not run: nothing says whether it ran before");
            return (503, json!({ "ok": false }));
        }
    }

    let started = Instant::now();
    let ran = run(body, envelope).await;

    finish(signature).await;
    crate::heartbeat::beat(crate::heartbeat::QUEUE);

    match ran {
        Ok(state) => (
            200,
            json!({
                "ok": true,
                "job": envelope.name(),
                "state": state,
                "seconds": runtime::seconds(started.elapsed()),
            }),
        ),
        Err(error) => {
            match error {
                Failed::Process(error) => laravel::report(error),
                Failed::Split(_) => {}
            }

            // Answered all the same: the provider would deliver it again and again.
            (200, json!({ "ok": false }))
        }
    }
}

/// Whether the queue a job names is one of the application's own.
#[must_use]
pub fn is_own_queue(named: Option<&str>, own: &[String]) -> bool {
    named.is_some_and(|named| own.iter().any(|queue| queue == named))
}

/// Run the one job with a worker of its own, the way `queue:work` runs a job: its tries, its
/// backoff, its `failed` hook and the failed jobs all apply. The worker is handed the message in
/// a file, and writes next to it what became of the job.
async fn run(body: &[u8], envelope: &Envelope) -> Result<String, Failed> {
    static NUMBER: AtomicU64 = AtomicU64::new(0);

    let file = directory().join(format!(
        "brewless-delivery-{}-{}",
        std::process::id(),
        NUMBER.fetch_add(1, Ordering::Relaxed)
    ));
    let state = state_file(&file);
    let written = std::fs::write(&file, body).map_err(|error| Failed::Process(laravel::Error::from(error)));
    let queue = envelope.queue.as_deref().filter(|queue| is_queue_name(queue));

    let ran = match written {
        Ok(()) => {
            let mut command = "queue:work --stop-when-empty".to_owned();

            if let Some(queue) = queue {
                command.push_str(" --queue=");
                command.push_str(queue);
            }

            runtime::run_with(&command, &[(DELIVERY, file.as_os_str())]).await
        }
        Err(error) => Err(error),
    };
    let became = std::fs::read_to_string(&state).ok();

    let _ = std::fs::remove_file(&file);
    let _ = std::fs::remove_file(&state);

    let Ran { exit_code, .. } = ran?;

    Ok(became.map_or_else(
        // The worker never said: it ended before it took the job.
        || {
            if exit_code == 0 {
                "done".to_owned()
            } else {
                "not run".to_owned()
            }
        },
        |state| state.trim().to_owned(),
    ))
}

/// The variable that names the file with the one message a worker is started for.
pub const DELIVERY: &str = "BREWLESS_QUEUE_DELIVERY";

fn state_file(delivery: &std::path::Path) -> PathBuf {
    let mut name = delivery.as_os_str().to_owned();
    name.push(".state");

    PathBuf::from(name)
}

/// Where the message is kept while its worker runs: the application's own `storage`, or the
/// container's temporary directory when there is none.
fn directory() -> PathBuf {
    let storage = laravel::config().app.storage_path("framework");

    if storage.is_dir() {
        storage
    } else {
        std::env::temp_dir()
    }
}

/// A queue's name as it may stand on a command line: letters, digits, `-`, `_` and `.`.
fn is_queue_name(queue: &str) -> bool {
    !queue.is_empty()
        && queue.len() <= 80
        && queue
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> SigningKey {
        SigningKey::derive("base64:an-application-key").unwrap()
    }

    fn signed(moment: u64) -> Envelope {
        Envelope::new(r#"{"id":"1","job":"app::jobs::Send"}"#.to_owned(), "default", 0).stamp(&key(), moment)
    }

    #[test]
    fn a_job_signed_by_this_application_just_now_runs() {
        assert_eq!(judge(&signed(1000), &[key()], 1010, 3600), Verdict::Run);
    }

    #[test]
    fn a_tampered_job_is_dropped() {
        let tampered = Envelope {
            payload: r#"{"id":"1","job":"app::jobs::Wipe"}"#.to_owned(),
            ..signed(1000)
        };

        assert_eq!(
            judge(&tampered, &[key()], 1010, 3600),
            Verdict::Drop("its signature does not hold")
        );
        assert_eq!(
            judge(&signed(1000), &[SigningKey::derive("another").unwrap()], 1010, 3600),
            Verdict::Drop("its signature does not hold")
        );
    }

    #[test]
    fn a_job_of_a_release_that_did_not_sign_is_dropped_here() {
        let left = Envelope::read(br#"{"payload":"{\"id\":\"1\",\"job\":\"app::jobs::Send\"}"}"#).unwrap();

        assert_eq!(
            judge(&left, &[key()], 1010, 3600),
            Verdict::Drop("it carries no signature")
        );
    }

    #[test]
    fn a_job_someone_kept_is_dropped() {
        assert_eq!(
            judge(&signed(1000), &[key()], 4601, 3600),
            Verdict::Drop("it was signed too long ago")
        );
        assert_eq!(
            judge(&signed(1000), &[key()], 900, 3600),
            Verdict::Drop("it was signed too long ago")
        );
    }

    #[test]
    fn a_delivery_that_comes_again_does_not_run_again() {
        assert_eq!(claimed(true, None), Claim::Run);
        assert_eq!(claimed(false, Some("done")), Claim::Done);
        assert_eq!(claimed(false, Some("busy")), Claim::Busy);
        // The mark ran out between the two looks: let the provider try again.
        assert_eq!(claimed(false, None), Claim::Busy);
    }

    #[test]
    fn a_job_of_another_queue_is_not_this_applications() {
        let own = ["acme-shop-test".to_owned(), "mail".to_owned()];

        assert!(is_own_queue(Some("acme-shop-test"), &own));
        assert!(is_own_queue(Some("mail"), &own));
        assert!(!is_own_queue(Some("acme-shop-production"), &own));
        assert!(!is_own_queue(Some("ACME-SHOP-TEST"), &own));
        assert!(!is_own_queue(Some(""), &own));
        assert!(!is_own_queue(None, &own));
        assert!(!is_own_queue(Some("default"), &[]));
    }

    #[test]
    fn only_a_plain_name_reaches_the_command_line() {
        assert!(is_queue_name("default") && is_queue_name("rust-proef_test.high"));
        assert!(!is_queue_name("") && !is_queue_name("a b") && !is_queue_name("x --queue=y") && !is_queue_name("a,b"));
    }
}
