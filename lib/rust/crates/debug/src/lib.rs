// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Debugging utilities for Rust programs on Fuchsia.

/// Prints a backtrace of every thread of this process to the kernel serial console.
///
/// The request is a software breakpoint carrying a magic value that the crash analyzer
/// recognizes.  The analyzer prints the process and then resumes the calling thread rather than
/// killing it, so the caller keeps running once the dump is done.
#[inline]
pub fn backtrace_request_all_threads() {
    unsafe { ext::backtrace_request_all_threads_for_rust() };
}

/// Prints a backtrace of the calling thread alone to the kernel serial console.
///
/// Cheaper and quieter than [`backtrace_request_all_threads`], and it suspends nothing.
#[inline]
pub fn backtrace_request_current_thread() {
    unsafe { ext::backtrace_request_current_thread_for_rust() };
}

mod ext {
    extern "C" {
        pub(crate) fn backtrace_request_all_threads_for_rust();
        pub(crate) fn backtrace_request_current_thread_for_rust();
    }
}

#[cfg(test)]
mod tests {
    use super::{backtrace_request_all_threads, backtrace_request_current_thread};
    use std::sync::mpsc::{channel, Receiver, Sender};
    use std::thread;

    /// Blocks until the sending end of `stop` is dropped, so a thread stays alive and off the
    /// run queue for as long as the test needs it.
    fn wait_for_stop(stop: Receiver<()>) {
        let _ = stop.recv();
    }

    /// Exercises the whole path: the breakpoint raises an exception, and the analyzer that
    /// takes it suspends every other thread of this process in turn, unwinds it, and writes the
    /// result to the serial console.
    ///
    /// The dump is only visible there, so what is checked here is that everything comes back
    /// afterwards.  The request cannot return if the analyzer fails to recognize the magic value
    /// and kills the process instead, and the joins cannot return if it leaves a thread it
    /// suspended for the dump suspended.  The threads exist so that there is something for it to
    /// suspend: the rest of the process is single-threaded at this point.
    #[test]
    fn backtrace_request_all_threads_returns() {
        const NUM_THREADS: usize = 4;

        let mut stops: Vec<Sender<()>> = Vec::with_capacity(NUM_THREADS);
        let mut threads: Vec<thread::JoinHandle<()>> = Vec::with_capacity(NUM_THREADS);
        for _ in 0..NUM_THREADS {
            let (stop_tx, stop_rx) = channel();
            let (ready_tx, ready_rx) = channel();
            threads.push(thread::spawn(move || {
                ready_tx.send(()).expect("the test outlives its threads");
                wait_for_stop(stop_rx);
            }));
            // Wait for the thread to reach its blocking point, so that it is running by the time
            // the request is made rather than racing to start.
            ready_rx.recv().expect("a spawned thread to report itself ready");
            stops.push(stop_tx);
        }

        backtrace_request_all_threads();

        drop(stops);
        for thread in threads {
            thread.join().expect("a spawned thread to exit cleanly");
        }
    }

    /// The two requests carry different magic values, and an analyzer that does not recognize
    /// the one it is given kills the process rather than resuming it.  So this covers the second
    /// value: returning at all is the result being checked.
    #[test]
    fn backtrace_request_current_thread_returns() {
        backtrace_request_current_thread();
    }
}
