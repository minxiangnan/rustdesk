//! One lock and one exception handler for every access to the general pasteboard.
//!
//! `NSPasteboard` is not thread safe. AppKit caches the types of the items and
//! rebuilds the cache whenever the pasteboard changed. A second thread reading
//! while the first is rebuilding that cache ends in a trap or an `NSException`
//! inside `-[NSPasteboard _updateTypeCacheIfNeeded]`, which takes the process
//! down. Every session polls the pasteboard from its own thread, the file
//! clipboard writes to it, and AppKit calls the file URL data provider back on
//! a thread of its own, so all of them go through this lock.

use std::{
    cell::Cell,
    ffi::{c_char, c_void, CStr},
    marker::PhantomData,
    sync::{Mutex, MutexGuard},
};

use crate::CliprdrError;

thread_local! {
    // Guards the current thread holds. AppKit answers a read of this process's
    // own lazy file URL by calling the data provider back on the thread that
    // is reading, so a thread that already holds the lock gets in again.
    static GUARDS_HELD: Cell<usize> = const { Cell::new(0) };
}

static PASTEBOARD_LOCK: Mutex<()> = Mutex::new(());

pub struct PasteboardGuard {
    // `None` when this thread already holds the lock through an outer guard.
    _lock: Option<MutexGuard<'static, ()>>,
    // The count above is kept per thread, so a guard stays on the thread that took it.
    _not_send: PhantomData<*const ()>,
}

impl Drop for PasteboardGuard {
    fn drop(&mut self) {
        GUARDS_HELD.with(|held| held.set(held.get() - 1));
    }
}

pub fn lock_pasteboard() -> PasteboardGuard {
    let held_by_this_thread = GUARDS_HELD.with(|held| {
        let nested = held.get() > 0;
        held.set(held.get() + 1);
        nested
    });
    PasteboardGuard {
        // Nothing of the pasteboard is left behind by a thread that panicked
        // while reading it, so the lock is taken over instead of failing.
        _lock: (!held_by_this_thread).then(|| {
            PASTEBOARD_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        }),
        _not_send: PhantomData,
    }
}

extern "C" {
    fn rustdesk_call_catching_appkit_exceptions(
        body: extern "C" fn(*mut c_void),
        context: *mut c_void,
        description: *mut c_char,
        description_capacity: usize,
    ) -> bool;
}

extern "C" fn call_body<F: FnOnce()>(context: *mut c_void) {
    // SAFETY: `run_catching_appkit_exceptions` lends the address of its own
    // `body` for exactly this call.
    let body = unsafe { &mut *(context.cast::<Option<F>>()) };
    if let Some(body) = body.take() {
        body();
    }
}

fn run_catching_appkit_exceptions<F: FnOnce()>(body: F) -> Result<(), CliprdrError> {
    let mut body = Some(body);
    let mut description = [0 as c_char; 512];
    let completed = unsafe {
        rustdesk_call_catching_appkit_exceptions(
            call_body::<F>,
            (&mut body as *mut Option<F>).cast(),
            description.as_mut_ptr(),
            description.len(),
        )
    };
    if completed {
        return Ok(());
    }
    // SAFETY: the callee wrote a string that ends before the end of the buffer,
    // or left its leading zero in place.
    let description = unsafe { CStr::from_ptr(description.as_ptr()) }.to_string_lossy();
    Err(CliprdrError::CommonError {
        description: format!("AppKit raised an exception: {description}"),
    })
}

/// Runs `body` and reports the `NSException` AppKit raised on the way as an
/// error. In a `panic = "abort"` build, which is every build that ships, no
/// Rust frame on the way out has a handler, and the exception ends the process.
/// A debug build ends the same way with or without this call, because Rust
/// aborts a foreign exception that unwinds through its frames.
///
/// Destructors of what `body` creates do not run when an exception is caught,
/// so take locks and other state that has to be released outside of it.
pub fn catch_appkit_exceptions<R>(body: impl FnOnce() -> R) -> Result<R, CliprdrError> {
    let mut result = None;
    run_catching_appkit_exceptions(|| result = Some(body()))?;
    match result {
        Some(result) => Ok(result),
        None => Err(CliprdrError::CommonError {
            description: "AppKit did not run the pasteboard access".to_owned(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, thread, time::Duration};

    #[test]
    fn a_thread_that_holds_the_lock_takes_it_again() {
        let _outer = lock_pasteboard();
        // Returning at all shows the inner guard did not wait on the outer one.
        let inner = catch_appkit_exceptions(|| {
            let _inner = lock_pasteboard();
            42
        });
        assert_eq!(inner.ok(), Some(42));
    }

    #[test]
    fn another_thread_waits_until_the_lock_is_released() {
        let outer = lock_pasteboard();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _guard = lock_pasteboard();
            tx.send(()).ok();
        });
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
        drop(outer);
        assert!(rx.recv_timeout(Duration::from_secs(30)).is_ok());
    }
}
