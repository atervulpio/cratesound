//! A wrapper for values that only ever belong to the GTK main thread,
//! used where an API demands `Send + Sync` bounds that the usage does
//! not actually need.
//!
//! ## Why this exists
//!
//! `gio::DBusConnection::register_object` requires its callbacks to be
//! `Fn(...) + Send + Sync + 'static`. Both D-Bus services in this
//! application — MPRIS (`mpris.rs`) and the system tray (`tray.rs`) —
//! capture `Rc`-based state in those callbacks, which is neither `Send`
//! nor `Sync`. In practice GDBus dispatches every method-call and
//! property callback through the connection's thread-default main
//! context, which is the GTK main thread here, since `bus_own_name` is
//! called from it. Nothing in either module is ever touched from
//! another thread, so the bound is stricter than the usage.
//!
//! ## Why not an `unsafe impl`
//!
//! The usual shortcut is a copy of this in each module:
//!
//! ```ignore
//! struct MainThreadOnly<T>(T);
//! unsafe impl<T> Send for MainThreadOnly<T> {}
//! unsafe impl<T> Sync for MainThreadOnly<T> {}
//! impl<T> Deref for MainThreadOnly<T> { /* hands out &T */ }
//! ```
//!
//! That reasoning is correct about GDBus, but the assertion it makes
//! is not checkable. The impls are unconditional over every `T`, and
//! `Deref` hands out a `&T` from any thread, so soundness rests
//! entirely on "no future call site moves this value to another
//! thread" — a property the type does not encode and the compiler
//! cannot verify. Copied into two files, a fix in one would not fix
//! the other.
//!
//! ## What this does instead
//!
//! `glib::thread_guard::ThreadGuard` records the thread it was created
//! on and panics if the value is accessed from any other one. It is
//! `Send` but not `Sync`; a `Mutex<T>` is `Sync` whenever `T` is
//! `Send`, so `Mutex<ThreadGuard<T>>` satisfies both bounds using only
//! safe code. The same invariant is enforced at runtime rather than
//! asserted in a comment, and the crate contains no `unsafe` at all.
//!
//! `ThreadGuard` asserts in `Drop` as well as on access, so a value
//! that escapes to another thread and is dropped there aborts the
//! process rather than freeing non-thread-safe data off-thread. That is
//! a deliberately blunt outcome, and still strictly better than the
//! silent undefined behaviour an `unsafe impl` would permit.
//!
//! The mutex is never contended in practice — every access is from the
//! one thread that owns the value — so the cost is an uncontended lock
//! per callback, which is nothing next to a D-Bus round trip.

use gio::glib::thread_guard::ThreadGuard;
use std::sync::Mutex;

/// **The one thread GTK is allowed on, for the whole test binary.**
///
/// `cargo test` gives every test a thread of its own, and GTK remembers which
/// thread woke it: a second `gtk::init()` from another one panics with
/// *Attempted to initialize GTK from two different threads*, and two racing at
/// once take the whole binary down with a signal 11. Either happens as soon as
/// two tests need a display.
///
/// **`--test-threads=1` does not fix it**: libtest still runs each test on a thread of its own, so the second
/// `gtk::init()` is still the second thread.
///
/// So the tests that need GTK do not run where they were put; they hand their
/// body to this thread, which wakes GTK once and then does as it is told, one
/// body at a time. A panic is carried back and raised again in the test's own
/// thread, so a failing assertion still fails its own test rather than killing
/// the runner.
#[cfg(test)]
pub(crate) fn on_the_gtk_thread<R: Send + 'static>(job: impl FnOnce() -> R + Send + 'static) -> R {
    use std::sync::mpsc;
    type Job = Box<dyn FnOnce() + Send>;
    static ITS_DOOR: std::sync::OnceLock<Mutex<mpsc::Sender<Job>>> = std::sync::OnceLock::new();

    let door = ITS_DOOR.get_or_init(|| {
        let (say, hear) = mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("the-gtk-thread".into())
            .spawn(move || {
                // A machine with no display says so here, once; every body then
                // asks `gtk::is_initialized()` and skips itself.
                let _ = gtk4::init();
                while let Ok(job) = hear.recv() {
                    job();
                }
            })
            .expect("could not start the one thread GTK is allowed on");
        Mutex::new(say)
    });

    let (done, wait) = mpsc::channel();
    let carried: Job = Box::new(move || {
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
        let _ = done.send(outcome);
    });
    door.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .send(carried)
        .expect("the GTK thread is gone");
    match wait.recv().expect("the GTK thread died holding this test") {
        Ok(value) => value,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

/// Runs `f`, which is expected to panic, with the panic's message kept
/// off the test output.
///
/// The panic hook is one for the whole test binary, and several tests
/// swap it from their own threads: take the hook, set a silent one, put
/// back what was taken. Two of them overlapping would put the *silent*
/// one back last, and every later failing test in the run would die
/// without a word. The lock makes the swap one at a time.
#[cfg(test)]
pub(crate) fn quietly<R>(f: impl FnOnce() -> R) -> R {
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let result = f();
    std::panic::set_hook(previous);
    result
}

/// Holds a value that belongs to the thread it was created on, while
/// still satisfying `Send + Sync` bounds.
///
/// Accessing the value from a different thread panics rather than
/// producing undefined behaviour. See the module documentation for why
/// that trade is the right one here.
pub struct MainThreadOnly<T>(Mutex<ThreadGuard<T>>);

impl<T> MainThreadOnly<T> {
    /// Wraps `value`, binding it to the calling thread.
    pub fn new(value: T) -> Self {
        MainThreadOnly(Mutex::new(ThreadGuard::new(value)))
    }

    /// Runs `f` with a reference to the wrapped value.
    ///
    /// # Panics
    ///
    /// Panics if called from a thread other than the one that created
    /// this wrapper. That is the whole point: it converts a silent
    /// soundness violation into an immediate, located failure.
    pub fn with<R>(&self, f: impl FnOnce(&T) -> R) -> R {
        // A poisoned mutex here would mean a previous callback panicked
        // while holding it. The guarded value is not left in a broken
        // intermediate state by that — `ThreadGuard` has no invariant a
        // panic could half-update — so recovering is strictly better
        // than making every later callback panic in turn.
        let guard = self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        f(guard.get_ref())
    }
}

impl<T: Clone> Clone for MainThreadOnly<T> {
    /// # Panics
    ///
    /// Panics if called from a thread other than the one that created
    /// this wrapper, for the same reason as [`MainThreadOnly::with`].
    fn clone(&self) -> Self {
        MainThreadOnly::new(self.with(|value| value.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    fn assert_send_sync<T: Send + Sync>() {}

    /// The property the whole module exists for: a wrapper around a
    /// deliberately thread-unsafe value still satisfies the `Send +
    /// Sync` bounds `register_object` demands — with no `unsafe`.
    #[test]
    fn wrapping_an_rc_still_satisfies_send_and_sync() {
        assert_send_sync::<MainThreadOnly<Rc<RefCell<u32>>>>();
    }

    #[test]
    fn the_value_is_reachable_from_its_own_thread() {
        let wrapped = MainThreadOnly::new(Rc::new(RefCell::new(41u32)));
        wrapped.with(|v| *v.borrow_mut() += 1);
        assert_eq!(wrapped.with(|v| *v.borrow()), 42);
    }

    #[test]
    fn cloning_shares_the_underlying_rc() {
        let wrapped = MainThreadOnly::new(Rc::new(RefCell::new(1u32)));
        let copy = wrapped.clone();
        copy.with(|v| *v.borrow_mut() = 7);
        assert_eq!(wrapped.with(|v| *v.borrow()), 7, "the clone must share state, not snapshot it");
    }

    /// Access from the wrong thread fails loudly instead of being
    /// undefined behaviour. This is the check an `unsafe impl` cannot
    /// make.
    ///
    /// The wrapper is *borrowed* into the other thread rather than
    /// moved, because `ThreadGuard` also asserts in `Drop`: moving it
    /// would make the failing thread panic in `with`, then panic again
    /// while unwinding, which aborts the process and cannot be
    /// observed from a test. Borrowing leaves the drop on the owning
    /// thread, so only the access panics — which is exactly the case
    /// under test.
    #[test]
    fn access_from_another_thread_fails_loudly_instead_of_being_undefined() {
        let wrapped = MainThreadOnly::new(7i32);
        let result = quietly(|| std::thread::scope(|scope| scope.spawn(|| wrapped.with(|v| *v)).join()));
        assert!(result.is_err(), "reading the value from another thread must panic");
        // Still perfectly usable from its own thread afterwards.
        assert_eq!(wrapped.with(|v| *v), 7);
    }
}
