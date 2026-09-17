// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Provides utilities for working with asynchronous code.

pub mod traits;
pub use traits::PollExt;

pub mod event {
    use futures::future::{FusedFuture, Future};
    use slab::Slab;
    use std::fmt;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll, Waker};

    const NULL_WAKER_KEY: usize = usize::MAX;

    #[derive(Clone)]
    pub struct Event {
        inner: Arc<EventSignaler>,
    }

    impl Event {
        pub fn new() -> Self {
            Self {
                inner: Arc::new(EventSignaler {
                    inner: Arc::new(Mutex::new(EventState {
                        state: State::Waiting,
                        wakers: Slab::new(),
                    })),
                }),
            }
        }

        pub fn signal(&self) -> bool {
            self.inner.set(State::Signaled)
        }

        pub fn signaled(&self) -> bool {
            self.inner.inner.lock().unwrap().state == State::Signaled
        }

        pub fn wait(&self) -> EventWait {
            EventWait { inner: self.wait_or_dropped() }
        }

        pub fn wait_or_dropped(&self) -> EventWaitResult {
            EventWaitResult {
                inner: (*self.inner).inner.clone(),
                waker_key: NULL_WAKER_KEY,
                terminated: false,
            }
        }
    }

    impl fmt::Debug for Event {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "Event {{ state: {:?} }}", self.inner.inner.lock().unwrap().state)
        }
    }

    #[derive(Copy, Clone, PartialEq, Eq, Debug)]
    enum State {
        Waiting,
        Signaled,
        Dropped,
    }

    struct EventState {
        state: State,
        wakers: Slab<Waker>,
    }

    struct EventSignaler {
        inner: Arc<Mutex<EventState>>,
    }

    impl EventSignaler {
        fn set(&self, state: State) -> bool {
            assert!(state != State::Waiting, "Cannot reset the state to Waiting");
            let mut guard = self.inner.lock().unwrap();
            if let State::Signaled = guard.state {
                if !std::thread::panicking() {
                    assert!(
                        guard.wakers.is_empty(),
                        "If there are wakers, a race condition is present"
                    );
                }
                false
            } else {
                let mut wakers = std::mem::replace(&mut guard.wakers, Slab::new());
                guard.state = state;
                drop(guard);
                for waker in wakers.drain() {
                    waker.wake();
                }
                true
            }
        }
    }

    impl Drop for EventSignaler {
        fn drop(&mut self) {
            self.set(State::Dropped);
        }
    }

    #[must_use = "futures do nothing unless polled"]
    pub struct EventWaitResult {
        inner: Arc<Mutex<EventState>>,
        waker_key: usize,
        terminated: bool,
    }

    impl Future for EventWaitResult {
        type Output = Result<(), Dropped>;

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            let this = self.get_mut();
            let mut guard = this.inner.lock().unwrap();
            match guard.state {
                State::Waiting => {
                    let mut new_key = None;
                    if this.waker_key == NULL_WAKER_KEY || !guard.wakers.contains(this.waker_key) {
                        new_key = Some(guard.wakers.insert(cx.waker().clone()));
                    } else {
                        guard.wakers[this.waker_key] = cx.waker().clone();
                    }
                    if let Some(key) = new_key {
                        this.waker_key = key;
                    }
                    Poll::Pending
                }
                State::Signaled => {
                    this.terminated = true;
                    this.waker_key = NULL_WAKER_KEY;
                    Poll::Ready(Ok(()))
                }
                State::Dropped => {
                    this.terminated = true;
                    this.waker_key = NULL_WAKER_KEY;
                    Poll::Ready(Err(Dropped))
                }
            }
        }
    }

    impl FusedFuture for EventWaitResult {
        fn is_terminated(&self) -> bool {
            self.terminated
        }
    }

    impl Unpin for EventWaitResult {}

    impl Drop for EventWaitResult {
        fn drop(&mut self) {
            if self.waker_key != NULL_WAKER_KEY {
                let mut guard = self.inner.lock().unwrap();
                if guard.wakers.contains(self.waker_key) {
                    let _ = guard.wakers.remove(self.waker_key);
                }
            }
        }
    }

    #[must_use = "futures do nothing unless polled"]
    pub struct EventWait {
        inner: EventWaitResult,
    }

    impl Future for EventWait {
        type Output = ();

        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            match Pin::new(&mut self.inner).poll(cx) {
                Poll::Ready(Ok(())) => Poll::Ready(()),
                _ => Poll::Pending,
            }
        }
    }

    impl FusedFuture for EventWait {
        fn is_terminated(&self) -> bool {
            self.inner.is_terminated()
        }
    }

    impl Unpin for EventWait {}

    #[derive(Debug, Eq, PartialEq, Clone, Copy)]
    pub struct Dropped;

    impl fmt::Display for Dropped {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "event dropped")
        }
    }

    impl std::error::Error for Dropped {}
}

#[cfg(test)]
mod tests {
    use super::event::Event;
    use futures::executor::block_on;
    use futures::future::{poll_fn, FutureExt, FusedFuture};
    use std::task::Poll;

    #[test]
    fn wait_completes_after_signal() {
        let event = Event::new();
        let mut wait = event.wait();

        assert!(poll_fn(|context| Poll::Ready(wait.poll_unpin(context).is_pending()))
            .now_or_never()
            .unwrap());
        assert!(event.signal());
        block_on(wait);
        assert!(event.signaled());
    }

    #[test]
    fn wait_or_dropped_reports_drop() {
        let event = Event::new();
        let mut wait = event.wait_or_dropped();

        assert!(poll_fn(|context| Poll::Ready(wait.poll_unpin(context).is_pending()))
            .now_or_never()
            .unwrap());
        drop(event);

        assert!(block_on(wait).is_err());
    }

    #[test]
    fn repeated_signal_reports_existing_state() {
        let event = Event::new();

        assert!(event.signal());
        assert!(!event.signal());
    }

    #[test]
    fn wait_result_tracks_termination() {
        let event = Event::new();
        let mut wait = event.wait_or_dropped();

        assert!(!wait.is_terminated());
        assert!(event.signal());
        block_on(&mut wait).unwrap();
        assert!(wait.is_terminated());
    }
}
