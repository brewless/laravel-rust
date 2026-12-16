//! A queue at Scaleway Queues whose jobs are signed, so the queue itself can call the worker.
//!
//! The provider puts this driver in the place of the framework's own `sqs` driver, under the same
//! connection name: the application changes nothing. It differs in two ways.
//!
//! - Every job it puts on the queue is signed ([`crate::signature`]).
//! - A worker started for one delivered job (`BREWLESS_QUEUE_DELIVERY` names the file with the
//!   message) is handed exactly that job and no other, the way the PHP package runs a job a
//!   queue trigger delivered. The provider takes the message off the queue once the request
//!   answers, so nothing is deleted there: a job that is tried again goes back on its queue as a
//!   new message that counts its attempts, signed again.
//!
//! A worker started without a delivery (`queue:work`, `POST /_ops/queue`, the `queue` and `tick`
//! tasks) reads the queue itself, with the queue's own key. What it reads there needs no
//! signature: only who holds that key can put a message on the queue. That is how jobs of a
//! release that did not sign yet are still run.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use aws_config::{BehaviorVersion, Region};
use aws_sdk_sqs::Client;
use aws_sdk_sqs::config::Credentials;
use aws_sdk_sqs::types::MessageSystemAttributeName;
use aws_smithy_http_client::tls::{Provider, rustls_provider::CryptoMode};
use laravel::config::queue::SqsQueue;
use laravel::queue::{Driver, Failed, LEASE, Reservation, ReservedJob};

use crate::signature::{self, Envelope, SigningKey};

/// The name of the driver; the connection keeps its own name (`sqs`).
pub const DRIVER: &str = "brewless-sqs";

pub use crate::delivery::DELIVERY;

/// The longest delay a queue at the provider takes on a message, in seconds.
pub const MAX_DELAY: u64 = 900;

/// The longest a message can stay hidden after it was received, in seconds (12 hours, less a
/// minute for the time already gone).
const MAX_HIDDEN: u64 = 12 * 60 * 60 - 60;

/// What the driver needs of the connection it stands in for, and the keys jobs are signed with.
#[derive(Clone)]
pub struct Settings {
    /// The connection as the framework read it, with the queue's own key and endpoint.
    pub sqs: SqsQueue,
    /// The signing keys: the one in force first.
    pub keys: Vec<SigningKey>,
}

/// Neither the queue's key nor the signing keys are printed.
impl std::fmt::Debug for Settings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Settings")
            .field("queue", &self.sqs.queue)
            .field("prefix", &self.sqs.prefix)
            .field("endpoint", &self.sqs.endpoint)
            .field("keys", &self.keys.len())
            .finish_non_exhaustive()
    }
}

struct Queue {
    client: Client,
    prefix: String,
    suffix: String,
    keys: Vec<SigningKey>,
}

impl Queue {
    async fn url(&self, queue: &str) -> laravel::Result<String> {
        if queue.starts_with("https://") || queue.starts_with("http://") {
            return Ok(queue.to_owned());
        }

        let name = format!("{queue}{}", self.suffix);

        if !self.prefix.is_empty() {
            return Ok(format!("{}/{name}", self.prefix));
        }

        self.client
            .get_queue_url()
            .queue_name(&name)
            .send()
            .await
            .map_err(|error| failed("find the address of", &name, &error))?
            .queue_url
            .ok_or_else(|| problem(format!("the provider has no address for the queue `{name}`")))
    }

    /// Put a job on its queue, signed for now, to run after the delay. A queue takes at most 15
    /// minutes of delay: a longer one is written in the message, and the job is put back for
    /// what is left when it arrives early.
    async fn send(&self, queue: &str, mut envelope: Envelope, delay: Duration) -> laravel::Result<()> {
        let url = self.url(queue).await?;
        let moment = signature::now();
        let seconds = delay.as_secs();

        envelope.queue = Some(queue.to_owned());
        envelope.available_at = if seconds > MAX_DELAY { moment + seconds } else { 0 };

        let envelope = match self.keys.first() {
            Some(key) => envelope.stamp(key, moment),
            // Without an application key nothing is signed; such a job only runs for a worker that reads the queue.
            None => envelope,
        };

        self.client
            .send_message()
            .queue_url(&url)
            .message_body(envelope.write())
            .set_delay_seconds((seconds > 0).then(|| i32::try_from(seconds.min(MAX_DELAY)).unwrap_or(900)))
            .send()
            .await
            .map_err(|error| failed("put a job on", &url, &error))?;

        Ok(())
    }

    async fn hide(&self, url: &str, receipt: &str, seconds: u64) -> laravel::Result<Reservation> {
        let hidden = self
            .client
            .change_message_visibility()
            .queue_url(url)
            .receipt_handle(receipt)
            .visibility_timeout(i32::try_from(seconds.min(MAX_HIDDEN)).unwrap_or(0))
            .send()
            .await;

        // A receipt the queue no longer knows: the reservation lapsed and the job is another worker's.
        Ok(if hidden.is_ok() {
            Reservation::Held
        } else {
            Reservation::Lost
        })
    }

    async fn delete(&self, url: &str, receipt: &str) -> laravel::Result<Reservation> {
        let deleted = self
            .client
            .delete_message()
            .queue_url(url)
            .receipt_handle(receipt)
            .send()
            .await;

        Ok(if deleted.is_ok() {
            Reservation::Held
        } else {
            Reservation::Lost
        })
    }

    /// The next job of a queue that may run now; a job that arrived before its long delay was
    /// over is put back for what is left.
    async fn receive(self: &Arc<Self>, queue: &str) -> laravel::Result<Option<SignedJob>> {
        let url = self.url(queue).await?;

        loop {
            let received = self
                .client
                .receive_message()
                .queue_url(&url)
                .max_number_of_messages(1)
                .visibility_timeout(i32::try_from(LEASE.as_secs()).unwrap_or(60))
                .message_system_attribute_names(MessageSystemAttributeName::ApproximateReceiveCount)
                .send()
                .await
                .map_err(|error| failed("receive a job from", &url, &error))?;
            let Some(message) = received.messages.and_then(|messages| messages.into_iter().next()) else {
                return Ok(None);
            };
            let receipt = message.receipt_handle.unwrap_or_default();
            let times: u32 = message
                .attributes
                .as_ref()
                .and_then(|attributes| attributes.get(&MessageSystemAttributeName::ApproximateReceiveCount))
                .and_then(|count| count.parse().ok())
                .unwrap_or(1);
            let body = message.body.unwrap_or_default();
            // What is no message of ours or the framework's is handed on whole, as the framework's driver does.
            let envelope = Envelope::read(body.as_bytes()).unwrap_or_else(|| Envelope::new(body, queue, 0));

            if envelope.cached {
                // The framework's own driver kept this job in its cache; only that driver can find it.
                tracing::warn!(target: "brewless", "brewless: a queue message whose job is kept in the cache was left on the queue");
                self.hide(&url, &receipt, MAX_DELAY).await?;
                continue;
            }

            let wait = envelope.available_at.saturating_sub(signature::now());

            if wait > 0 {
                self.send(queue, envelope, Duration::from_secs(wait)).await?;
                self.delete(&url, &receipt).await?;
                continue;
            }

            return Ok(Some(SignedJob {
                queue: queue.to_owned(),
                attempts: envelope.attempts.saturating_add(times.max(1)),
                envelope,
                from: From::Queue {
                    sqs: Arc::clone(self),
                    url,
                    receipt,
                },
            }));
        }
    }
}

/// The driver: the framework's `sqs` connection with every job signed.
pub struct SignedSqs {
    queue: Arc<Queue>,
    /// The one job this worker was started for, until it was handed out.
    delivery: Option<Mutex<Option<Envelope>>>,
    /// Where what became of that job is written.
    state: Option<PathBuf>,
}

impl SignedSqs {
    /// Connect with the settings of the connection.
    pub async fn connect(settings: &Settings) -> laravel::Result<Self> {
        let sqs = &settings.sqs;
        let mut loader = aws_config::defaults(BehaviorVersion::latest()).http_client(
            aws_smithy_http_client::Builder::new()
                .tls_provider(Provider::Rustls(CryptoMode::Ring))
                .build_https(),
        );

        if let Some(region) = &sqs.region {
            loader = loader.region(Region::new(region.clone()));
        }
        if let Some(endpoint) = &sqs.endpoint {
            loader = loader.endpoint_url(endpoint);
        }
        if let Some(credentials) = &sqs.credentials {
            loader = loader.credentials_provider(Credentials::new(
                &credentials.key,
                &credentials.secret,
                credentials.token.clone(),
                None,
                "brewless",
            ));
        }

        // A worker started for one delivered job is handed that job and never reads the queue.
        let file = std::env::var_os(DELIVERY).map(PathBuf::from);
        let delivery = match &file {
            Some(file) => {
                let body = std::fs::read(file)
                    .map_err(|error| problem(format!("the delivered job cannot be read: {error}")))?;
                let envelope =
                    Envelope::read(&body).ok_or_else(|| problem("the delivered message is not a job".to_owned()))?;

                // Checked where it arrived, and once more here: this process runs whatever it is handed.
                if !envelope.holds(&settings.keys) {
                    return Err(problem("the signature of the delivered job does not hold".to_owned()));
                }

                Some(Mutex::new(Some(envelope)))
            }
            None => None,
        };

        Ok(Self {
            queue: Arc::new(Queue {
                client: Client::new(&loader.load().await),
                prefix: sqs.prefix.trim_end_matches('/').to_owned(),
                suffix: sqs.suffix.clone(),
                keys: settings.keys.clone(),
            }),
            delivery,
            state: file.map(state_file),
        })
    }
}

/// Where a worker started for one job writes what became of it: next to the message.
#[must_use]
pub fn state_file(delivery: PathBuf) -> PathBuf {
    let mut name = delivery.into_os_string();
    name.push(".state");

    PathBuf::from(name)
}

impl Driver for SignedSqs {
    type Job = SignedJob;

    async fn push(&self, queue: &str, payload: String, delay: Duration) -> laravel::Result<()> {
        self.queue.send(queue, Envelope::new(payload, queue, 0), delay).await
    }

    async fn reserve(&self, queues: &[String]) -> laravel::Result<Option<SignedJob>> {
        if let Some(delivery) = &self.delivery {
            let Some(envelope) = delivery.lock().unwrap_or_else(PoisonError::into_inner).take() else {
                return Ok(None);
            };
            let queue = envelope
                .queue
                .clone()
                .or_else(|| queues.first().cloned())
                .unwrap_or_else(|| "default".to_owned());
            let wait = envelope.available_at.saturating_sub(signature::now());

            // Arrived before its long delay was over: back on the queue for what is left.
            if wait > 0 {
                self.queue.send(&queue, envelope, Duration::from_secs(wait)).await?;
                write_state(self.state.as_ref(), "delayed");

                return Ok(None);
            }

            return Ok(Some(SignedJob {
                queue,
                attempts: envelope.attempts.saturating_add(1),
                envelope,
                from: From::Delivery {
                    sqs: Arc::clone(&self.queue),
                    state: self.state.clone(),
                },
            }));
        }

        for queue in queues {
            if let Some(job) = self.queue.receive(queue).await? {
                return Ok(Some(job));
            }
        }

        Ok(None)
    }

    async fn clear(&self, queue: &str) -> laravel::Result<u64> {
        let url = self.queue.url(queue).await?;

        self.queue
            .client
            .purge_queue()
            .queue_url(&url)
            .send()
            .await
            .map_err(|error| failed("empty", &url, &error))?;

        // A queue at Scaleway Queues does not say how many jobs it held.
        Ok(0)
    }
}

enum From {
    /// Read from the queue by this worker: the message is still there, hidden for a while.
    Queue {
        sqs: Arc<Queue>,
        url: String,
        receipt: String,
    },
    /// Delivered by the provider's trigger: the provider takes the message off once we answer.
    Delivery { sqs: Arc<Queue>, state: Option<PathBuf> },
}

/// One job a worker holds.
pub struct SignedJob {
    queue: String,
    attempts: u32,
    envelope: Envelope,
    from: From,
}

impl ReservedJob for SignedJob {
    fn queue(&self) -> &str {
        &self.queue
    }

    fn payload(&self) -> &str {
        &self.envelope.payload
    }

    fn attempts(&self) -> u32 {
        self.attempts
    }

    async fn renew(&self) -> laravel::Result<Reservation> {
        match &self.from {
            From::Queue { sqs, url, receipt } => sqs.hide(url, receipt, LEASE.as_secs()).await,
            From::Delivery { .. } => Ok(Reservation::Held),
        }
    }

    async fn delete(&self) -> laravel::Result<Reservation> {
        match &self.from {
            From::Queue { sqs, url, receipt } => sqs.delete(url, receipt).await,
            From::Delivery { state, .. } => {
                write_state(state.as_ref(), "done");
                Ok(Reservation::Held)
            }
        }
    }

    async fn release(&self, delay: Duration) -> laravel::Result<Reservation> {
        match &self.from {
            // Hidden for the delay, so the job keeps its place; the queue counts the attempt.
            From::Queue { sqs, url, receipt } => sqs.hide(url, receipt, delay.as_secs()).await,
            // A new message, one attempt further, signed again.
            From::Delivery { sqs, state } => {
                let again = Envelope::new(self.envelope.payload.clone(), &self.queue, self.attempts);

                sqs.send(&self.queue, again, delay).await?;
                write_state(state.as_ref(), "released");

                Ok(Reservation::Held)
            }
        }
    }

    async fn fail(&self, _error: &laravel::Error) -> laravel::Result<Failed> {
        match &self.from {
            From::Queue { sqs, url, receipt } => Ok(match sqs.delete(url, receipt).await? {
                Reservation::Held => Failed::Removed,
                Reservation::Lost => Failed::Lost,
            }),
            From::Delivery { state, .. } => {
                write_state(state.as_ref(), "failed");
                Ok(Failed::Removed)
            }
        }
    }
}

/// What became of the delivered job, for the request that waits for this worker. The first word
/// stands: a job that failed for good is not `done` because it was removed after.
fn write_state(file: Option<&PathBuf>, state: &str) {
    if let Some(file) = file.filter(|file| !file.exists()) {
        let _ = std::fs::write(file, state);
    }
}

fn problem(message: String) -> laravel::Error {
    laravel::Error::new(500, QueueFailed(message))
}

/// What went wrong, with the provider's own words, and never the queue's key.
fn failed(action: &str, queue: &str, error: &dyn std::error::Error) -> laravel::Error {
    let mut reason = error.to_string();
    let mut source = error.source();

    while let Some(cause) = source {
        reason.push_str(": ");
        reason.push_str(&cause.to_string());
        source = cause.source();
    }

    problem(format!("couldn't {action} the queue `{queue}`: {reason}"))
}

#[derive(Debug)]
struct QueueFailed(String);

impl std::fmt::Display for QueueFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "brewless: {}", self.0)
    }
}

impl std::error::Error for QueueFailed {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_became_of_a_job_is_written_once() {
        let file = std::env::temp_dir().join(format!("brewless-state-{}", std::process::id()));
        let _ = std::fs::remove_file(&file);

        write_state(Some(&file), "failed");
        write_state(Some(&file), "done");

        assert_eq!(std::fs::read_to_string(&file).unwrap(), "failed");
        let _ = std::fs::remove_file(&file);
        write_state(None, "done");
    }

    #[test]
    fn the_state_stands_next_to_the_message() {
        assert_eq!(
            state_file(PathBuf::from("/tmp/job-1")),
            PathBuf::from("/tmp/job-1.state")
        );
    }
}
