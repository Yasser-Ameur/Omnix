//! A run id and a timestamp, with no `ulid` or `chrono` dependency: neither
//! is in this app's dependency list, and the run log only needs an id
//! unique enough to not collide within one machine's runs and a timestamp
//! string, not a parsed calendar type.

use std::time::{SystemTime, UNIX_EPOCH};

/// Seconds and nanoseconds of the epoch, hex-joined, never the same twice
/// in one process: the clock ticks in 100 ns steps on Windows, so two ids
/// asked for in one tick (two children of one batch) would match. An id
/// that would not be later than the last one handed out takes the last one
/// plus a nanosecond instead, so ids stay in time order.
pub fn new_run_id() -> String {
    static LAST: std::sync::Mutex<u128> = std::sync::Mutex::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut last = LAST.lock().unwrap_or_else(|p| p.into_inner());
    *last = now.max(*last + 1);
    format!("{:x}{:08x}", *last / 1_000_000_000, *last % 1_000_000_000)
}

/// Whether `id` has `new_run_id`'s shape: lowercase ASCII hex, nothing
/// else, so no other spelling of a run's folder name passes.
pub fn is_run_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A plain file or folder name: no separator, no leading dot, so `..` or an
/// encoded separator never resolves outside the folder it is joined to.
pub fn is_plain_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Seconds since the epoch, as a string: enough to order runs in `omnix
/// runs` without a date formatting dependency.
pub fn now_string() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ids made at once on several threads never repeat: a clock that ticks
    /// in 100 ns steps (Windows) gave two children of one batch the same
    /// session id.
    #[test]
    fn ids_made_at_once_on_several_threads_never_repeat() {
        let threads: Vec<_> = (0..8)
            .map(|_| std::thread::spawn(|| (0..2000).map(|_| new_run_id()).collect::<Vec<_>>()))
            .collect();
        let mut all: Vec<String> = threads
            .into_iter()
            .flat_map(|t| t.join().unwrap())
            .collect();
        let made = all.len();
        all.sort();
        all.dedup();
        assert_eq!(all.len(), made);
        assert!(all.iter().all(|id| is_run_id(id)));
    }
}
