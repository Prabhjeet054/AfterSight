//! Runs an OS call that can hang (a keystore prompt, a D-Bus round trip) on
//! its own thread, and stops waiting at a deadline.

use std::sync::mpsc;
use std::time::Instant;

/// `Some(result)` when `call` returned before `deadline`, `None` otherwise.
///
/// On timeout the thread is detached and its result dropped when it finishes.
/// A call that was already past its deadline is not started.
pub(crate) fn run_before<T: Send + 'static>(
    deadline: Instant,
    call: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let now = Instant::now();
    if deadline <= now {
        return None;
    }
    let (tx, rx) = mpsc::sync_channel(1);
    let spawned =
        std::thread::Builder::new().name("aftersight-platform-call".to_owned()).spawn(move || {
            let _ = tx.send(call());
        });
    if spawned.is_err() {
        return None;
    }
    rx.recv_timeout(deadline.saturating_duration_since(now)).ok()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn a_fast_call_returns_and_a_slow_one_times_out() {
        let soon = Instant::now() + Duration::from_secs(5);
        assert_eq!(run_before(soon, || 7), Some(7));
        let short = Instant::now() + Duration::from_millis(50);
        let started = Instant::now();
        assert_eq!(
            run_before(short, || {
                std::thread::sleep(Duration::from_secs(2));
                1
            }),
            None
        );
        assert!(started.elapsed() < Duration::from_secs(1), "waited past the deadline");
        assert_eq!(run_before(Instant::now(), || 1), None, "a passed deadline starts nothing");
    }
}
