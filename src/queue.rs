//! A queue at Scaleway Queues, and what the package asks of the application's queue.
//!
//! Scaleway's queues speak SQS but take a key of their own, not the key the application's files
//! in Object Storage are read with. The framework's `sqs` connection reads the same `AWS_*`
//! names as its `s3` disk, so Brewless hands the queue's key over under names of its own
//! (`SQS_ACCESS_KEY_ID`, `SQS_SECRET_ACCESS_KEY`, `SQS_ENDPOINT`), and they are given to that
//! connection here. `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY` stay what they were, for the
//! files. Without the queue's own names the connection is left as the framework read it.

use laravel::config::queue::ConnectionConfig;
use laravel::config::{Config, Env};

/// Give the `sqs` connection the queue's own key and endpoint.
pub fn configure(config: &mut Config, env: &Env) {
    let text = |key: &str| env.get::<String>(key).filter(|value| !value.is_empty());
    let Some(ConnectionConfig::Sqs(sqs)) = config.queue.connections.get_mut("sqs") else {
        return;
    };

    if let (Some(key), Some(secret)) = (text("SQS_ACCESS_KEY_ID"), text("SQS_SECRET_ACCESS_KEY")) {
        *sqs = sqs.clone().credentials(key, secret);
    }

    if let Some(endpoint) = text("SQS_ENDPOINT") {
        sqs.endpoint = Some(endpoint);
    }

    if let Some(region) = text("SQS_REGION") {
        sqs.region = Some(region);
    }

    #[cfg(feature = "sqs")]
    sign(config, env);
}

/// Put the signing driver in the place of the framework's own, under the same connection name,
/// for the queue Brewless gave the application (`SQS_ENDPOINT`). Not without an application key
/// (nothing could be signed), not for a FIFO queue (the framework's driver groups its messages)
/// and not with `BREWLESS_SIGNED_JOBS=false`.
#[cfg(feature = "sqs")]
fn sign(config: &mut Config, env: &Env) {
    let text = |key: &str| env.get::<String>(key).filter(|value| !value.is_empty());
    let off = text("BREWLESS_SIGNED_JOBS").is_some_and(|value| matches!(value.trim(), "false" | "0" | "off" | "no"));
    let keys = crate::signature::keys(config.app.key.as_deref(), &config.app.previous_keys);
    let Some(ConnectionConfig::Sqs(sqs)) = config.queue.connections.get("sqs").cloned() else {
        return;
    };

    if off || keys.is_empty() || text("SQS_ENDPOINT").is_none() || sqs.queue.ends_with(".fifo") {
        return;
    }

    let connection = ConnectionConfig::custom(crate::sqs::DRIVER)
        .queue(sqs.queue.clone())
        .settings(crate::sqs::Settings { sqs, keys });

    config.queue.connections.insert("sqs".to_owned(), connection.into());
}

/// Register the driver the signed connection uses.
#[cfg(feature = "sqs")]
pub fn register(app: &mut laravel::container::Registrar) {
    app.queue().extend(crate::sqs::DRIVER, async |_app, connection| {
        crate::sqs::SignedSqs::connect(connection.settings::<crate::sqs::Settings>()?).await
    });
}

/// The name of the signing driver, whether or not it is compiled in.
pub const SIGNED_DRIVER: &str = "brewless-sqs";

/// Does the application sign the jobs it queues? Then the queue at the provider may deliver
/// them to the worker one by one.
#[must_use]
pub fn signs_jobs(config: &Config) -> bool {
    default_driver(config) == SIGNED_DRIVER
}

/// The queues that are this application's own: the queue of the connection jobs go to when they
/// name none (`SQS_QUEUE`, which Brewless gives every environment under a name of its own), and
/// the names in `BREWLESS_QUEUES` (comma separated) for an application that puts jobs on more
/// queues than that one. A job delivered to the worker runs only when the queue it names is one
/// of these.
#[must_use]
pub fn own_queues(config: &Config) -> Vec<String> {
    let mut queues = Vec::new();

    if let Some(connection) = config.queue.connections.get(&config.queue.default) {
        queues.push(connection.queue().to_owned());
    }

    queues.retain(|queue| !queue.is_empty());
    queues.extend(crate::config::BrewlessConfig::of(config).queues);
    queues
}

/// Do the application's jobs wait on a queue at the provider that cannot deliver them, because
/// they are not signed?
#[must_use]
pub fn waits_unsigned_at_provider(config: &Config) -> bool {
    default_driver(config) == "sqs"
}

/// The driver of the connection jobs go to when they name none: `database`, `sqs`, `sync`, ...
#[must_use]
pub fn default_driver(config: &Config) -> &str {
    config
        .queue
        .connections
        .get(&config.queue.default)
        .map_or("", ConnectionConfig::driver)
}

/// How many jobs wait on the application's default queue: waiting, delayed and being worked.
/// `None` when the queue cannot say (a connection that keeps nothing, or one out of reach).
pub async fn waiting() -> Option<u64> {
    let config = laravel::config();
    let connection = config.queue.default.clone();
    let settings = config.queue.connections.get(&connection)?;

    if !can_count(settings) {
        return None;
    }

    let queue = settings.queue().to_owned();

    match laravel::queue::manager().sizes(&connection, &queue).await {
        Ok(sizes) => sizes.map(|sizes| sizes.total()),
        Err(error) => {
            laravel::report(error);
            None
        }
    }
}

/// Can the connection be asked how many jobs it holds? A queue at Scaleway Queues cannot: it
/// refuses the question (`InvalidQueryParameter`, seen live on 1 December 2026), and every
/// `/_ops/status` would write that refusal to the application's log as an error. A queue at AWS
/// itself, which has no endpoint of its own or one at `amazonaws.com`, answers it.
#[must_use]
pub fn can_count(settings: &ConnectionConfig) -> bool {
    let sqs = match settings {
        ConnectionConfig::Sqs(sqs) => sqs,
        // The signing driver stands in for a queue Brewless gave: at Scaleway.
        ConnectionConfig::Custom(custom) => return custom.driver != SIGNED_DRIVER,
        _ => return true,
    };

    sqs.endpoint
        .as_deref()
        .is_none_or(|endpoint| !host_of(endpoint).ends_with(".scaleway.com"))
}

/// The host of an address: what stands between `://` and the next `/` or `:`.
fn host_of(address: &str) -> String {
    let rest = address.split_once("://").map_or(address, |(_, rest)| rest);

    rest.split(['/', ':', '?']).next().unwrap_or("").to_ascii_lowercase()
}

/// Is there a job to run now? Only the database queue is asked: it answers from the table the
/// worker would read anyway. With any other queue the worker is started and finds out.
pub async fn has_work(queues: Option<&[String]>) -> bool {
    let config = laravel::config();
    let connection = config.queue.default.clone();
    let Some(settings) = config.queue.connections.get(&connection) else {
        return true;
    };

    if settings.driver() != "database" {
        return true;
    }

    let default = [settings.queue().to_owned()];
    let manager = laravel::queue::manager();

    for queue in queues.unwrap_or(&default) {
        match manager.sizes(&connection, queue).await {
            Ok(Some(sizes)) if sizes.pending == 0 => {}
            // Work, or a queue that cannot be asked: let the worker look.
            _ => return true,
        }
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use laravel::config::queue::Queue;

    fn sqs(vars: &[(&str, &str)]) -> laravel::config::queue::SqsQueue {
        let env = Env::from_iter(vars.iter().copied());
        let mut config = Config::from_env(&env);
        config.queue = Queue::from_env(&env);
        configure(&mut config, &env);

        match config.queue.connections.remove("sqs") {
            Some(ConnectionConfig::Sqs(sqs)) => sqs,
            other => panic!("the sqs connection is {other:?}"),
        }
    }

    #[test]
    fn the_queue_gets_its_own_key_and_the_files_keep_theirs() {
        let sqs = sqs(&[
            ("AWS_ACCESS_KEY_ID", "files-key"),
            ("AWS_SECRET_ACCESS_KEY", "files-secret"),
            ("AWS_DEFAULT_REGION", "fr-par"),
            ("SQS_ACCESS_KEY_ID", "queue-key"),
            ("SQS_SECRET_ACCESS_KEY", "queue-secret"),
            ("SQS_ENDPOINT", "https://sqs.mnq.fr-par.scaleway.com"),
            ("SQS_PREFIX", "https://sqs.mnq.fr-par.scaleway.com/project-1"),
            ("SQS_QUEUE", "acme-shop-test"),
        ]);

        assert_eq!(sqs.credentials.as_ref().map(|key| key.key.as_str()), Some("queue-key"));
        assert_eq!(sqs.endpoint.as_deref(), Some("https://sqs.mnq.fr-par.scaleway.com"));
        assert_eq!(sqs.region.as_deref(), Some("fr-par"));
        assert_eq!(sqs.prefix, "https://sqs.mnq.fr-par.scaleway.com/project-1");
        assert_eq!(sqs.queue, "acme-shop-test");
    }

    #[test]
    fn a_queue_at_scaleway_is_not_asked_how_many_jobs_it_holds() {
        let at_scaleway = sqs(&[
            ("AWS_DEFAULT_REGION", "fr-par"),
            ("SQS_ACCESS_KEY_ID", "queue-key"),
            ("SQS_SECRET_ACCESS_KEY", "queue-secret"),
            ("SQS_ENDPOINT", "https://sqs.mnq.fr-par.scaleway.com"),
        ]);
        let at_aws = sqs(&[("AWS_DEFAULT_REGION", "eu-west-1")]);
        let local = sqs(&[("AWS_ENDPOINT_URL_SQS", "http://localhost:4566")]);

        assert!(!can_count(&ConnectionConfig::Sqs(at_scaleway)));
        assert!(can_count(&ConnectionConfig::Sqs(at_aws)));
        assert!(can_count(&ConnectionConfig::Sqs(local)));
        assert_eq!(host_of("https://SQS.mnq.nl-ams.scaleway.com:443/project-1"), "sqs.mnq.nl-ams.scaleway.com");
    }

    #[test]
    fn without_a_key_of_its_own_the_connection_is_left_alone() {
        let sqs = sqs(&[
            ("AWS_ACCESS_KEY_ID", "files-key"),
            ("AWS_SECRET_ACCESS_KEY", "files-secret"),
            ("AWS_ENDPOINT_URL_SQS", "http://localhost:4566"),
            ("SQS_ACCESS_KEY_ID", "half-a-key"),
        ]);

        assert_eq!(sqs.credentials.as_ref().map(|key| key.key.as_str()), Some("files-key"));
        assert_eq!(sqs.endpoint.as_deref(), Some("http://localhost:4566"));
    }
}
