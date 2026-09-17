// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.

use std::sync::{Condvar as StdCondvar, Mutex as StdMutex, MutexGuard};
use std::time::Duration;

pub struct Mutex<T: ?Sized> {
    inner: StdMutex<T>,
}

impl<T> Mutex<T> {
    pub fn new(value: T) -> Self {
        Mutex { inner: StdMutex::new(value) }
    }
}

impl<T: ?Sized> Mutex<T> {
    pub fn lock(&self) -> MutexGuard<'_, T> {
        self.inner.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Non-blocking lock, mirroring `parking_lot::Mutex::try_lock`. Returns
    /// `None` if the lock is already held. A poisoned mutex is treated as
    /// recoverable, like the rest of this shim.
    pub fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
        match self.inner.try_lock() {
            Ok(guard) => Some(guard),
            Err(std::sync::TryLockError::Poisoned(error)) => Some(error.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }
}

impl<T: Default> Default for Mutex<T> {
    fn default() -> Self {
        Mutex::new(T::default())
    }
}

impl<T: ?Sized + std::fmt::Debug> std::fmt::Debug for Mutex<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Mirror parking_lot's Debug, but never block: use try_lock so that
        // formatting a value that already holds this Mutex (e.g. the FIDL client
        // derives Debug) cannot deadlock. Show "<locked>" when it is held.
        match self.try_lock() {
            Some(guard) => f.debug_struct("Mutex").field("data", &&*guard).finish(),
            None => {
                f.debug_struct("Mutex").field("data", &format_args!("<locked>")).finish()
            }
        }
    }
}

/// A condition variable that mirrors the subset of `parking_lot::Condvar` used
/// by the ported `fuchsia_async` executor. Backed by `std::sync::Condvar`, it
/// re-acquires the guard in place (like `parking_lot`) rather than returning a
/// new one, and treats a poisoned mutex as recoverable.
pub struct Condvar {
    inner: StdCondvar,
}

impl Condvar {
    pub fn new() -> Self {
        Condvar { inner: StdCondvar::new() }
    }

    /// Blocks the current thread until this condition variable is notified,
    /// re-acquiring `guard` in place.
    pub fn wait<T>(&self, guard: &mut MutexGuard<'_, T>) {
        // Move the guard out of the `&mut`, hand it to the std condvar (which
        // consumes and returns the guard), and write the re-acquired guard
        // back. The bitwise read is balanced by the write on the normal path,
        // and mutex poisoning is recovered without unwinding.
        //
        // Safety invariant: this Condvar must only ever be waited on paired with
        // a single Mutex. `std::sync::Condvar::wait` panics if used with two
        // different mutexes, and that unwind would drop both the moved-in copy
        // and the caller's `*guard`, double-unlocking the Mutex. The ported
        // SendExecutor pairs this Condvar with exactly one Mutex, so that panic
        // cannot occur.
        unsafe {
            let g = std::ptr::read(guard);
            let g = self.inner.wait(g).unwrap_or_else(|error| error.into_inner());
            std::ptr::write(guard, g);
        }
    }

    /// Blocks the current thread until this condition variable is notified or
    /// `timeout` elapses, re-acquiring `guard` in place. The same safety
    /// invariant as `wait` applies: this Condvar must only ever be waited on
    /// paired with a single Mutex.
    pub fn wait_for<T>(&self, guard: &mut MutexGuard<'_, T>, timeout: Duration) {
        unsafe {
            let g = std::ptr::read(guard);
            let (g, _) = self
                .inner
                .wait_timeout(g, timeout)
                .unwrap_or_else(|error| error.into_inner());
            std::ptr::write(guard, g);
        }
    }

    pub fn notify_one(&self) {
        self.inner.notify_one();
    }

    pub fn notify_all(&self) {
        self.inner.notify_all();
    }
}

impl Default for Condvar {
    fn default() -> Self {
        Condvar::new()
    }
}
