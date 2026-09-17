// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Minimal `futures-test` facade providing the `task::new_count_waker` helper
//! used by upstream fuchsia-async tests, so those tests build byte-identical
//! without vendoring the full `futures-test` crate.

pub mod task {
    use futures::task::{waker, ArcWake, Waker};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct CountWaker(AtomicUsize);

    impl ArcWake for CountWaker {
        fn wake_by_ref(arc_self: &Arc<Self>) {
            arc_self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// The number of times the paired `Waker` has been awoken. Compares
    /// directly against `usize`, matching `futures_test::task::AwokenCount`.
    pub struct AwokenCount {
        inner: Arc<CountWaker>,
    }

    impl AwokenCount {
        /// Returns the current wakeup count.
        pub fn get(&self) -> usize {
            self.inner.0.load(Ordering::SeqCst)
        }
    }

    impl PartialEq<usize> for AwokenCount {
        fn eq(&self, other: &usize) -> bool {
            self.get() == *other
        }
    }

    impl std::fmt::Debug for AwokenCount {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            std::fmt::Debug::fmt(&self.get(), f)
        }
    }

    /// Creates a `Waker` and an `AwokenCount` that tracks how many times it has
    /// been woken, mirroring `futures_test::task::new_count_waker`.
    pub fn new_count_waker() -> (Waker, AwokenCount) {
        let inner = Arc::new(CountWaker(AtomicUsize::new(0)));
        (waker(inner.clone()), AwokenCount { inner })
    }
}
