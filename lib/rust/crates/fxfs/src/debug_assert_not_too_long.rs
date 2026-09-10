// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

/// How long an operation may run before it is reported.
pub(crate) const TIMEOUT_SECONDS: u64 = 60;

/// Reports an operation that has exceeded the timeout on the kernel serial console.
///
/// Anything written to stderr only reaches libtest, which holds it in a pipe that it does not
/// drain until the test process has exited.  A timeout usually means the process is wedged, so
/// that pipe is never drained and the report is lost.  The serial console is the one channel
/// that still gets through, so the operation is named there.
pub(crate) fn report_timeout(file: &str, line: u32, operation: &str) {
    let message = format!(
        "fxfs: {}:{}: `{}` did not complete within {} seconds\n",
        file, line, operation, TIMEOUT_SECONDS
    );
    write_to_debug_console(&message);
}

#[cfg(target_os = "fuchsia")]
fn write_to_debug_console(message: &str) {
    // The kernel truncates a single write at 256 bytes, and a file name plus a stringified
    // expression can easily run past that, so the message goes out in chunks.
    for chunk in message.as_bytes().chunks(256) {
        // The syscall reads `chunk.len()` bytes from the pointer and writes them to the serial
        // console, arbitrating with the kernel's own output.
        unsafe {
            fuchsia_zircon::sys::zx_debug_write(chunk.as_ptr(), chunk.len());
        }
    }
}

#[cfg(not(target_os = "fuchsia"))]
fn write_to_debug_console(message: &str) {
    eprint!("{}", message);
}

#[macro_export]
macro_rules! debug_assert_not_too_long {
    ($future:expr $(, $arg:tt)*) => {
        {
            #[cfg(debug_assertions)]
            {
                use futures::future::FutureExt;
                let future = $future.fuse();
                futures::pin_mut!(future);
                loop {
                    futures::select! {
                        () = fuchsia_async::Timer::new(std::time::Duration::from_secs(
                            $crate::debug_assert_not_too_long::TIMEOUT_SECONDS)).fuse() => {
                            $crate::debug_assert_not_too_long::report_timeout(
                                file!(), line!(), stringify!($future));
                            #[cfg(target_os = "fuchsia")]
                            ::debug::backtrace_request_all_threads();
                            #[cfg(not(target_os = "fuchsia"))]
                            panic!($($arg),*);
                        }
                        result = future => break result,
                    }
                }
            }
            #[cfg(not(debug_assertions))]
            $future.await
        }
    }
}
