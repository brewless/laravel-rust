//! The signature on every job the application puts on a queue at the provider.
//!
//! A queue trigger of the provider delivers a message to the root of the worker container
//! without any secret of ours: it cannot send one. So every job this application queues is
//! signed with a key derived from the application key (`APP_KEY`), which every container of the
//! application has, and a delivered message is only ever run when its signature holds. The same
//! contract as the PHP package `brewless/laravel`, in the same names.
//!
//! On Brewless the key is derived from the application key and the environment
//! (`BREWLESS_ENVIRONMENT`, which Brewless gives every container of an environment), so a job
//! signed in one environment never holds in another, even when both have the same `APP_KEY` and
//! name their queue alike. Without that variable the key comes from the application key alone.
//!
//! A message on the queue is one JSON object:
//!
//! ```json
//! {
//!   "payload": "<the job as the framework wrote it, one string>",
//!   "brewless_queue": "default",
//!   "brewless_attempts": 0,
//!   "brewless_signed_at": 1764630000,
//!   "brewless_signature": "<64 hex characters>"
//! }
//! ```
//!
//! `payload` is where the framework's own `sqs` driver keeps the job too, so a message of an
//! earlier release reads the same way, only without a signature. The signature covers the job,
//! its queue, the attempts counted before and the moment it was signed, so a delivery is good for
//! [`max_age`] seconds only, and a job that goes back on its queue is signed again. The job is
//! carried as one string: a queue that writes the message again with another JSON encoder
//! changes nothing of what was signed.

use std::time::{SystemTime, UNIX_EPOCH};

use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Map, Value, json};
use sha2::Sha256;

use crate::secret;

/// What the application key is mixed with, so the signing key is a key of its own.
const PURPOSE: &str = "brewless/queue-signature";

/// The signature.
pub const KEY: &str = "brewless_signature";
/// The queue the job was put on, so a job that is tried again goes back to the same one.
pub const QUEUE: &str = "brewless_queue";
/// How often the job was tried before: the provider's trigger does not say.
pub const ATTEMPTS: &str = "brewless_attempts";
/// When the job was signed, in seconds since the epoch.
pub const SIGNED_AT: &str = "brewless_signed_at";
/// The job itself, as the framework wrote it.
pub const PAYLOAD: &str = "payload";
/// When a job with a long delay may run, as the framework's own driver writes it.
pub const AVAILABLE_AT: &str = "available_at";

/// How far a signing moment may lie ahead of this container's clock, in seconds.
pub const CLOCK_SKEW: u64 = 60;
/// How long a signed job is good for when `BREWLESS_JOB_MAX_AGE` does not say: longer than the
/// longest delay a queue at the provider takes (15 minutes) plus the wait for a container.
pub const MAX_AGE: u64 = 3600;

/// Seconds since the epoch.
#[must_use]
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// How long a signed job is good for, in seconds (`BREWLESS_JOB_MAX_AGE`, 3600).
#[must_use]
pub fn max_age() -> u64 {
    std::env::var("BREWLESS_JOB_MAX_AGE")
        .ok()
        .and_then(|seconds| seconds.trim().parse::<u64>().ok())
        .map_or(MAX_AGE, |seconds| seconds.max(1))
}

/// A message on the queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Envelope {
    /// The job, as the framework wrote it.
    pub payload: String,
    /// The queue it was put on; `None` in a message of the framework's own driver.
    pub queue: Option<String>,
    /// The attempts counted before this delivery.
    pub attempts: u32,
    /// When it was signed; `None` when it was not.
    pub signed_at: Option<u64>,
    /// The moment a job with a long delay may run, 0 for at once.
    pub available_at: u64,
    /// The signature; `None` when it carries none.
    pub signature: Option<String>,
    /// The framework kept the job in its cache and the message names where (`cached`).
    pub cached: bool,
}

impl Envelope {
    /// A job for a queue, not signed yet.
    #[must_use]
    pub fn new(payload: String, queue: &str, attempts: u32) -> Self {
        Self {
            payload,
            queue: Some(queue.to_owned()),
            attempts,
            signed_at: None,
            available_at: 0,
            signature: None,
            cached: false,
        }
    }

    /// Read a message. `None` when it is not a job at all: no JSON object with the job as a
    /// string in `payload`.
    #[must_use]
    pub fn read(body: &[u8]) -> Option<Self> {
        let message: Map<String, Value> = serde_json::from_slice(body).ok()?;
        let number = |key: &str| message.get(key).and_then(Value::as_u64);

        Some(Self {
            payload: message.get(PAYLOAD)?.as_str()?.to_owned(),
            queue: message.get(QUEUE).and_then(Value::as_str).map(str::to_owned),
            attempts: number(ATTEMPTS)
                .and_then(|attempts| u32::try_from(attempts).ok())
                .unwrap_or(0),
            signed_at: number(SIGNED_AT),
            available_at: number(AVAILABLE_AT).unwrap_or(0),
            signature: message.get(KEY).and_then(Value::as_str).map(str::to_owned),
            cached: message.get("cached").and_then(Value::as_bool).unwrap_or(false),
        })
    }

    /// Mark the job with this moment and sign it. A job that is put on the queue again is signed
    /// again: its attempts and its moment are part of what is signed.
    #[must_use]
    pub fn stamp(mut self, key: &SigningKey, moment: u64) -> Self {
        self.signed_at = Some(moment);
        self.signature = Some(key.sign(&self.subject()));
        self
    }

    /// The message as it goes on the queue.
    #[must_use]
    pub fn write(&self) -> String {
        let mut message = json!({ PAYLOAD: self.payload, ATTEMPTS: self.attempts });

        if let Some(message) = message.as_object_mut() {
            if let Some(queue) = &self.queue {
                message.insert(QUEUE.to_owned(), json!(queue));
            }
            if self.available_at > 0 {
                message.insert(AVAILABLE_AT.to_owned(), json!(self.available_at));
            }
            if let Some(signed_at) = self.signed_at {
                message.insert(SIGNED_AT.to_owned(), json!(signed_at));
            }
            if let Some(signature) = &self.signature {
                message.insert(KEY.to_owned(), json!(signature));
            }
        }

        message.to_string()
    }

    /// Whether the signature holds under one of the keys: the application key, or one it had
    /// before a rotation.
    #[must_use]
    pub fn holds(&self, keys: &[SigningKey]) -> bool {
        let Some(given) = self.signature.as_deref() else {
            return false;
        };
        let subject = self.subject();

        keys.iter().any(|key| secret::same(&key.sign(&subject), given))
    }

    /// Whether the job was signed within `max_age` seconds, and not later than a minute from
    /// `moment`. A job without the moment is not.
    #[must_use]
    pub fn is_fresh(&self, moment: u64, max_age: u64) -> bool {
        self.signed_at
            .is_some_and(|signed_at| signed_at <= moment + CLOCK_SKEW && moment.saturating_sub(signed_at) <= max_age)
    }

    /// What is signed: everything the worker acts on. Each part on a line of its own, the job
    /// last, so no two messages write the same text.
    fn subject(&self) -> String {
        format!(
            "brewless-queue-v1\n{}\n{}\n{}\n{}\n{}",
            self.queue.as_deref().unwrap_or(""),
            self.attempts,
            self.signed_at.unwrap_or(0),
            self.available_at,
            self.payload,
        )
    }

    /// What the framework calls the job (`display_name`, else `job`), for an answer and a log
    /// line. Never what the job carries.
    #[must_use]
    pub fn name(&self) -> Option<String> {
        let job: Value = serde_json::from_str(&self.payload).ok()?;

        ["display_name", "job"]
            .iter()
            .find_map(|key| job.get(*key).and_then(Value::as_str))
            .map(str::to_owned)
    }

    /// The id the framework gave the job.
    #[must_use]
    pub fn id(&self) -> Option<String> {
        let job: Value = serde_json::from_str(&self.payload).ok()?;

        job.get("id")
            .map(|id| id.as_str().map_or_else(|| id.to_string(), str::to_owned))
    }
}

/// The key every container of the application signs its jobs with.
///
/// Not the ops secret: Brewless gives that only to the containers that do ops work, and the
/// container that serves visitors queues jobs too. Derived from the application key, so knowing
/// a signature, or this key, tells nothing about the application key's other uses.
#[derive(Clone, PartialEq, Eq)]
pub struct SigningKey(String);

/// The key stays out of logs and panics.
impl std::fmt::Debug for SigningKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SigningKey(set)")
    }
}

impl SigningKey {
    /// Derive the signing key from an application key alone, as off Brewless; `None` from an
    /// empty one.
    #[must_use]
    pub fn derive(application_key: &str) -> Option<Self> {
        Self::derive_for(application_key, None)
    }

    /// Derive the signing key of one environment from an application key: the environment is
    /// mixed in, so two environments with the same application key sign differently. Without an
    /// environment (or an empty one) the key is the one [`SigningKey::derive`] gives. `None` from
    /// an empty application key.
    #[must_use]
    pub fn derive_for(application_key: &str, environment: Option<&str>) -> Option<Self> {
        let application_key = application_key.trim();
        let purpose = match environment.map(str::trim).filter(|environment| !environment.is_empty()) {
            Some(environment) => format!("{PURPOSE}\nenvironment:{environment}"),
            None => PURPOSE.to_owned(),
        };

        (!application_key.is_empty()).then(|| Self(hmac_hex(application_key.as_bytes(), purpose.as_bytes())))
    }

    fn sign(&self, subject: &str) -> String {
        hmac_hex(self.0.as_bytes(), subject.as_bytes())
    }
}

/// The keys of an application in one environment (`BREWLESS_ENVIRONMENT`, `None` off Brewless):
/// the one in force first, then the ones before a rotation (`APP_PREVIOUS_KEYS`). Empty without
/// an application key: then no job is signed.
#[must_use]
pub fn keys(current: Option<&str>, previous: &[String], environment: Option<&str>) -> Vec<SigningKey> {
    let Some(current) = current.and_then(|key| SigningKey::derive_for(key, environment)) else {
        return Vec::new();
    };

    std::iter::once(current)
        .chain(
            previous
                .iter()
                .filter_map(|key| SigningKey::derive_for(key, environment)),
        )
        .collect()
}

/// The keys of the application being configured or run: its application keys, in its
/// environment. What the signing driver signs with and what a delivered job is checked against,
/// so both sides always agree.
#[must_use]
pub fn keys_of(config: &laravel::config::Config) -> Vec<SigningKey> {
    let environment = crate::config::BrewlessConfig::of(config).environment;

    keys(
        config.app.key.as_deref(),
        &config.app.previous_keys,
        environment.as_deref(),
    )
}

/// HMAC-SHA256 as lowercase hex.
fn hmac_hex(key: &[u8], message: &[u8]) -> String {
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(key).expect("HMAC takes a key of any length");
    mac.update(message);

    mac.finalize()
        .into_bytes()
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            use std::fmt::Write as _;
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

/// The name a delivery is marked under: its signature names it. A job that goes back on its
/// queue is signed again and is a delivery of its own.
#[must_use]
pub fn delivery_key(signature: &str) -> String {
    use sha2::Digest as _;

    let digest = Sha256::digest(signature.as_bytes());
    let hex = digest.iter().fold(String::with_capacity(64), |mut hex, byte| {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
        hex
    });

    format!("brewless-delivery:{hex}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> SigningKey {
        SigningKey::derive("base64:c2VjcmV0LXNlY3JldC1zZWNyZXQtc2VjcmV0LXNlY3I=").unwrap()
    }

    fn job() -> String {
        r#"{"version":1,"id":"01a2337c-a30c-7364-9a05-5d9884ab548e","job":"app::jobs::Send","display_name":"Send","data":{"to":"é/ü"},"dispatched_at":1764630000}"#.to_owned()
    }

    fn signed() -> Envelope {
        Envelope::new(job(), "default", 0).stamp(&key(), 1_764_630_000)
    }

    /// The vectors the PHP package, this crate and the Go module share.
    #[test]
    fn the_shared_vectors_hold() {
        let vectors: Value = serde_json::from_str(include_str!("../testdata/signatures.json")).unwrap();
        let text = |item: &Value, key: &str| item[key].as_str().unwrap().to_owned();

        for item in vectors["derivations"].as_array().unwrap() {
            let environment = text(item, "environment");
            let key = SigningKey::derive_for(&text(item, "application_key"), Some(environment.as_str())).unwrap();
            assert_eq!(key.0, text(item, "signing_key"));
        }
        for item in vectors["envelopes"].as_array().unwrap() {
            let environment = text(item, "environment");
            let key = SigningKey::derive_for(&text(item, "application_key"), Some(environment.as_str())).unwrap();
            let queue = text(item, "queue");
            let mut envelope = Envelope::new(
                text(item, "payload"),
                &queue,
                u32::try_from(item["attempts"].as_u64().unwrap()).unwrap(),
            );
            if queue.is_empty() {
                envelope.queue = None;
            }
            envelope.available_at = item["available_at"].as_u64().unwrap();
            let signed = envelope.stamp(&key, item["signed_at"].as_u64().unwrap());
            assert_eq!(signed.signature.as_deref(), Some(text(item, "signature").as_str()));
        }
    }

    #[test]
    fn hmac_sha256_is_the_known_one() {
        // RFC 4231, test case 2.
        assert_eq!(
            hmac_hex(b"Jefe", b"what do ya want for nothing?"),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn a_signed_job_holds_and_reads_back_as_it_was_written() {
        let read = Envelope::read(signed().write().as_bytes()).unwrap();

        assert_eq!(read, signed());
        assert!(read.holds(&[key()]));
        assert_eq!(read.queue.as_deref(), Some("default"));
        assert_eq!(read.name().as_deref(), Some("Send"));
        assert_eq!(read.id().as_deref(), Some("01a2337c-a30c-7364-9a05-5d9884ab548e"));
        assert_eq!(read.signature.as_ref().map(String::len), Some(64));
    }

    #[test]
    fn a_message_written_again_by_another_encoder_still_holds() {
        // Other key order, other whitespace, slashes and non-ASCII escaped another way.
        let written = signed().write();
        let message: Map<String, Value> = serde_json::from_str(&written).unwrap();
        let mut again = String::from("{\n");
        for (index, (name, value)) in message.iter().rev().enumerate() {
            let value = value.to_string().replace('/', "\\/").replace('é', "\\u00e9");
            again.push_str(&format!(
                "{}  \"{name}\" : {value}",
                if index == 0 { "" } else { ",\n" }
            ));
        }
        again.push_str("\n}");

        assert_ne!(again, written);
        assert!(Envelope::read(again.as_bytes()).unwrap().holds(&[key()]));
    }

    #[test]
    fn anything_changed_breaks_the_signature() {
        let tampered = [
            Envelope {
                payload: job().replace("Send", "Wipe"),
                ..signed()
            },
            Envelope {
                queue: Some("high".to_owned()),
                ..signed()
            },
            Envelope {
                attempts: 1,
                ..signed()
            },
            Envelope {
                signed_at: Some(1_764_630_001),
                ..signed()
            },
            Envelope {
                available_at: 1,
                ..signed()
            },
            Envelope {
                signature: Some("0".repeat(64)),
                ..signed()
            },
            Envelope {
                signature: None,
                ..signed()
            },
        ];

        for envelope in tampered {
            assert!(!envelope.holds(&[key()]), "{envelope:?}");
        }
    }

    #[test]
    fn another_application_key_does_not_hold_but_a_previous_one_does() {
        let other = SigningKey::derive("base64:another-key").unwrap();

        assert!(!signed().holds(std::slice::from_ref(&other)));
        assert!(signed().holds(&[other, key()]));
        assert!(!signed().holds(&[]));
    }

    #[test]
    fn a_job_signed_in_another_environment_does_not_hold_with_the_same_application_key() {
        let application_key = "base64:c2VjcmV0LXNlY3JldC1zZWNyZXQtc2VjcmV0LXNlY3I=";
        let test = SigningKey::derive_for(application_key, Some("01kbtest")).unwrap();
        let production = SigningKey::derive_for(application_key, Some("01kbproduction")).unwrap();
        let on_test = Envelope::new(job(), "default", 0).stamp(&test, 1_764_630_000);

        assert!(on_test.holds(std::slice::from_ref(&test)));
        assert!(!on_test.holds(std::slice::from_ref(&production)));
        // Nor where the environment is not known, nor the other way round.
        assert!(!on_test.holds(&[key()]));
        assert!(!signed().holds(&[test]));
    }

    #[test]
    fn without_an_environment_the_key_is_the_application_keys_alone() {
        assert_eq!(SigningKey::derive_for("new", None), SigningKey::derive("new"));
        assert_eq!(SigningKey::derive_for("new", Some(" ")), SigningKey::derive("new"));
        assert_eq!(
            SigningKey::derive_for("new", Some(" env ")),
            SigningKey::derive_for("new", Some("env"))
        );
        assert_ne!(SigningKey::derive_for("new", Some("env")), SigningKey::derive("new"));
        assert_eq!(SigningKey::derive_for("", Some("env")), None);
    }

    #[test]
    fn the_keys_before_a_rotation_are_bound_to_the_environment_too() {
        let keys = keys(Some("new"), &["old".to_owned()], Some("env"));

        let bound = |key: &str| SigningKey::derive_for(key, Some("env")).unwrap();

        assert_eq!(keys, [bound("new"), bound("old")]);
        assert!(!keys.contains(&SigningKey::derive("old").unwrap()));
    }

    #[test]
    fn the_keys_are_the_one_in_force_and_those_before_it() {
        assert_eq!(keys(None, &["old".to_owned()], None), []);
        assert_eq!(keys(Some(" "), &[], Some("env")), []);
        assert_eq!(keys(Some("new"), &["old".to_owned(), String::new()], None).len(), 2);
        assert_ne!(SigningKey::derive("new"), SigningKey::derive("old"));
        assert!(!format!("{:?}", key()).contains("c2Vj"));
    }

    #[test]
    fn a_job_is_good_for_an_hour_and_never_from_the_future() {
        let envelope = signed();

        assert!(envelope.is_fresh(1_764_630_000, 3600));
        assert!(envelope.is_fresh(1_764_633_600, 3600));
        assert!(!envelope.is_fresh(1_764_633_601, 3600));
        assert!(envelope.is_fresh(1_764_629_940, 3600));
        assert!(!envelope.is_fresh(1_764_629_939, 3600));
        assert!(
            !Envelope {
                signed_at: None,
                ..envelope
            }
            .is_fresh(1_764_630_000, 3600)
        );
    }

    #[test]
    fn a_job_that_goes_back_is_a_delivery_of_its_own() {
        let first = signed();
        let again = Envelope::new(job(), "default", 1).stamp(&key(), 1_764_630_030);

        assert!(again.holds(&[key()]));
        assert_ne!(first.signature, again.signature);
        assert_ne!(
            delivery_key(first.signature.as_deref().unwrap()),
            delivery_key(again.signature.as_deref().unwrap())
        );
        assert!(delivery_key("x").starts_with("brewless-delivery:"));
    }

    #[test]
    fn a_message_of_the_frameworks_own_driver_is_a_job_without_a_signature() {
        let left =
            Envelope::read(br#"{"payload":"{\"id\":\"1\",\"job\":\"app::jobs::Send\"}","available_at":1764630900}"#)
                .unwrap();

        assert_eq!(left.signature, None);
        assert_eq!(left.queue, None);
        assert_eq!(left.available_at, 1_764_630_900);
        assert!(!left.holds(&[key()]));
    }

    #[test]
    fn what_is_not_a_job_is_not_read_as_one() {
        for body in [
            &br#"{"secret":"x","task":"tick"}"#[..],
            br#"{"payload":{"nested":true}}"#,
            br#"["payload"]"#,
            b"payload=1",
            b"",
        ] {
            assert_eq!(Envelope::read(body), None);
        }
    }
}
