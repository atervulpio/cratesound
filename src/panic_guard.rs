//! A small helper used by every background scan or write loop that
//! calls into `lofty` (tag reading/writing) or GStreamer's Discoverer
//! (media probing) on a file whose contents aren't controlled by this
//! application. A real-world library can contain something malformed
//! enough to trip a genuine bug in either library, even though both are
//! expected to return a `Result` rather than panic on bad input.
//!
//! This does **not** protect against a native crash — a segfault or
//! abort originating in a C library doesn't unwind, so `catch_unwind`
//! can't catch it. What it does do: one malformed file panicking
//! partway through a batch operation does not silently end that whole
//! background thread — the rest of the batch continues past it, with
//! the failure logged instead of swallowed.

use std::fmt;

/// Runs `f`, turning a panic into `None` instead of tearing down the
/// calling thread. `context` is a short description — typically the
/// file path and operation — included in the printed diagnostic so a
/// recurring problem file can actually be identified from the terminal,
/// not just "something, somewhere, failed".
pub fn guard<T>(context: impl fmt::Display, f: impl FnOnce() -> T + std::panic::UnwindSafe) -> Option<T> {
    match std::panic::catch_unwind(f) {
        Ok(value) => Some(value),
        Err(_) => {
            eprintln!("cratesound: recovered from a panic while processing {context} — skipping it and continuing");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn returns_the_value_when_the_closure_does_not_panic() {
        assert_eq!(guard("test", || 1 + 1), Some(2));
    }

    #[test]
    fn catches_a_panic_and_returns_none_instead_of_propagating_it() {
        // Quietly: the panic is still genuinely caught by `guard`, this
        // only keeps its message off the test output.
        let result = crate::main_thread::quietly(|| guard("test", || -> i32 { panic!("simulated parser failure") }));
        assert_eq!(result, None);
    }
}
