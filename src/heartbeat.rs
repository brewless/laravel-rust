//! When the scheduler last ticked and the queue was last looked at.
//!
//! Kept outside the database on purpose: it is written every minute, and a tick that finds
//! nothing to do should not touch the database to say so. A small file in the application's
//! `storage` directory, and the memory of this process when there is none or it cannot be
//! written. Either way it is this container's own: one that starts fresh has seen nothing yet.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};

/// The scheduler ticked.
pub const SCHEDULE: &str = "schedule";
/// The queue was looked at, whether or not there was work.
pub const QUEUE: &str = "queue";

static REMEMBERED: Mutex<Option<HashMap<PathBuf, String>>> = Mutex::new(None);

fn file(name: &str) -> PathBuf {
    laravel::config()
        .app
        .storage_path("framework")
        .join(format!("brewless-heartbeat-{name}"))
}

/// Write down that it happened now.
pub fn beat(name: &str) {
    let path = file(name);
    let moment = crate::runtime::now();

    // Only inside a `storage` directory that is there: the package makes none of its own.
    let written = laravel::config().app.storage_path("").is_dir()
        && path
            .parent()
            .is_some_and(|directory| std::fs::create_dir_all(directory).is_ok())
        && std::fs::write(&path, &moment).is_ok();

    if !written {
        REMEMBERED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert_with(HashMap::new)
            .insert(path, moment);
    }
}

/// When it last happened, as ISO 8601, or `None` when it never did on this container.
#[must_use]
pub fn last(name: &str) -> Option<String> {
    let path = file(name);

    std::fs::read_to_string(&path)
        .ok()
        .map(|moment| moment.trim().to_owned())
        .filter(|moment| is_moment(moment))
        .or_else(|| {
            REMEMBERED
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
                .and_then(|remembered| remembered.get(&path).cloned())
        })
}

/// `2026-12-01T20:15:00+00:00`: nothing else is read back from a file anyone could have written.
fn is_moment(text: &str) -> bool {
    let shape = b"0000-00-00T00:00:00+00:00";

    text.len() == shape.len()
        && text.bytes().zip(shape).all(|(byte, shape)| match shape {
            b'0' => byte.is_ascii_digit(),
            other => byte == *other,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_moment_is_read_back() {
        assert!(is_moment("2026-12-01T20:15:00+00:00"));
        assert!(!is_moment("2026-12-01 20:15:00"));
        assert!(!is_moment("<script>"));
        assert!(!is_moment(""));
    }
}
