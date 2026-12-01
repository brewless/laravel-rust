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
    let queue = config.queue.connections.get(&connection)?.queue().to_owned();

    match laravel::queue::manager().sizes(&connection, &queue).await {
        Ok(sizes) => sizes.map(|sizes| sizes.total()),
        Err(error) => {
            laravel::report(error);
            None
        }
    }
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
