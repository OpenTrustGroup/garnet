// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <zircon/crashlogger.h>

namespace {

// Set while a request is outstanding.  A wedged process usually has several operations time out
// at once and one backtrace of it is enough, so the later requests return instead of asking for
// a dump that is already being made.
int g_dumping = 0;

}  // namespace

// Mirrors the entry point that upstream's debug library exports for its Rust bindings.
//
// Nothing is unwound here: the request is a software breakpoint, and the analyzer that handles
// the exception is what suspends the threads and prints them.  That matters for a Rust binary,
// which links LLVM's libunwind for panics.  Its `unw_*` symbols are defined in the executable
// and so take precedence over the ones zircon's inspector library needs from libngunwind.so,
// which leaves an in-process unwinder no way to reach the remote unwinding it depends on.
extern "C" void backtrace_request_all_threads_for_rust(void) {
    if (__atomic_exchange_n(&g_dumping, 1, __ATOMIC_ACQ_REL) != 0) {
        return;
    }

    // Returns once the analyzer has printed the process and resumed this thread.
    crashlogger_request_backtrace_all_threads();

    __atomic_store_n(&g_dumping, 0, __ATOMIC_RELEASE);
}

// Suspends nothing and prints one thread, so this needs no guard against
// concurrent requests: several at once cost several reports, not a set of analyzers
// contending over the same threads.
extern "C" void backtrace_request_current_thread_for_rust(void) {
    crashlogger_request_backtrace();
}
