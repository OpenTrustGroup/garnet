// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Minimal Rust bridge from the `log` facade to the 2018 C `syslog` backend.
//!
//! This supersedes the earlier no-op stub: `init` installs a `log::Log`
//! implementation that forwards records to `fx_logger_log`, so the
//! out-of-process virtio devices' `log::{info,warn,error}!` calls actually reach
//! the system log. Structured key-value pairs (the `key:? = value` form) are
//! rendered into the flat message string the C backend accepts, since that
//! backend has no structured wire format.
//!
//! The C backend logs to the process's stderr, which a component launched by
//! appmgr does not necessarily have. Where it cannot be initialized, records go
//! to the kernel debug log instead, so a device component still keeps its
//! logging and, above all, still runs.

use std::ffi::CString;
use std::fmt::Write as _;
use std::os::raw::c_char;

use fuchsia_zircon_sys::zx_debug_write;
use log::{Level, LevelFilter, Metadata, Record};

// The 2018 syslog C ABI carries only a flat message string; there is no
// structured-record entry point, so key-value pairs are formatted into `msg`.
#[allow(non_camel_case_types)]
type zx_status_t = i32;
const ZX_OK: zx_status_t = 0;

#[allow(non_camel_case_types)]
type fx_log_severity_t = i32;

const FX_LOG_INFO: fx_log_severity_t = 0;
const FX_LOG_WARN: fx_log_severity_t = 1;
const FX_LOG_ERROR: fx_log_severity_t = 2;

#[must_use = "pointers to this type should never be dereferenced"]
enum fx_logger_t {}

#[link(name = "syslog")]
extern "C" {
    fn fx_log_init() -> zx_status_t;
    fn fx_log_get_logger() -> *mut fx_logger_t;
    fn fx_logger_get_min_severity(logger: *mut fx_logger_t) -> fx_log_severity_t;
    fn fx_logger_log(
        logger: *mut fx_logger_t,
        severity: fx_log_severity_t,
        tag: *const c_char,
        msg: *const c_char,
    ) -> zx_status_t;
}

// Maps `log` levels onto the C backend's severities. Debug and Trace have no
// dedicated C severities and are carried as negative verbosities, matching the
// upstream `fuchsia_syslog` convention.
fn severity_of(level: Level) -> fx_log_severity_t {
    match level {
        Level::Error => FX_LOG_ERROR,
        Level::Warn => FX_LOG_WARN,
        Level::Info => FX_LOG_INFO,
        Level::Debug => -1,
        Level::Trace => -2,
    }
}

// Where records are written. The C backend is preferred; the kernel debug log is
// the fallback, because it needs neither a namespace entry nor a file
// descriptor.
enum Sink {
    Syslog(*mut fx_logger_t),
    DebugLog,
}

struct Logger {
    sink: Sink,
}

// The raw pointer is a process-global handle owned by the C syslog library; it is
// only ever passed back into that library, so sharing it across threads is sound.
unsafe impl Send for Logger {}
unsafe impl Sync for Logger {}

/// Writes `line` to the kernel debug log, which reaches the serial console
/// whether or not the process has stderr.
pub fn debug_write(line: &str) {
    unsafe {
        zx_debug_write(line.as_ptr(), line.len());
    }
}

// Renders a severity the way the C backend does, for the debug log fallback.
fn severity_name(level: Level) -> &'static str {
    match level {
        Level::Error => "ERROR",
        Level::Warn => "WARNING",
        Level::Info => "INFO",
        Level::Debug => "DEBUG",
        Level::Trace => "TRACE",
    }
}

// Appends ` key=value` to the formatted message for each structured field.
struct KvVisitor<'a> {
    buf: &'a mut String,
}

impl<'kvs> log::kv::VisitSource<'kvs> for KvVisitor<'_> {
    fn visit_pair(
        &mut self,
        key: log::kv::Key<'kvs>,
        value: log::kv::Value<'kvs>,
    ) -> Result<(), log::kv::Error> {
        let _ = write!(self.buf, " {}={}", key, value);
        Ok(())
    }
}

impl Logger {
    fn is_enabled(&self, severity: fx_log_severity_t) -> bool {
        match self.sink {
            Sink::Syslog(logger) => {
                if logger.is_null() {
                    return false;
                }
                unsafe { fx_logger_get_min_severity(logger) <= severity }
            }
            // The debug log has no severity of its own; `log`'s max level is the
            // only filter.
            Sink::DebugLog => true,
        }
    }
}

impl log::Log for Logger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        self.is_enabled(severity_of(metadata.level()))
    }

    fn log(&self, record: &Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let mut msg = String::new();
        if record.level() == Level::Error {
            let _ = write!(
                msg,
                "{}({}): {}",
                record.file().unwrap_or("??"),
                record.line().unwrap_or(0),
                record.args()
            );
        } else {
            let _ = write!(msg, "{}", record.args());
        }
        // Render structured key-value pairs into the flat message. The 2018 C
        // backend has no structured entry point, so the pairs are appended as
        // ` key=value` text rather than carried as distinct fields.
        let mut visitor = KvVisitor { buf: &mut msg };
        let _ = record.key_values().visit(&mut visitor);

        let logger = match self.sink {
            Sink::Syslog(logger) => logger,
            Sink::DebugLog => {
                debug_write(&format!(
                    "[{}] {}: {}\n",
                    record.target(),
                    severity_name(record.level()),
                    msg
                ));
                return;
            }
        };

        let c_tag = CString::new(record.target()).unwrap_or_default();
        // An interior NUL byte cannot be handed to the C backend; drop such a
        // record rather than panic.
        let c_msg = match CString::new(msg) {
            Ok(m) => m,
            Err(_) => return,
        };
        unsafe {
            fx_logger_log(
                logger,
                severity_of(record.level()),
                c_tag.as_ptr(),
                c_msg.as_ptr(),
            );
        }
    }

    fn flush(&self) {}
}

/// Initializes the syslogger and installs it as the global `log` sink.
///
/// The error type is `std::io::Error` (rather than `()`) so callers can attach
/// `anyhow` context via `?`, matching the upstream `fuchsia_syslog::init`
/// signature. Initialization does not fail: `#[fuchsia::main]` expands to an
/// `expect` on this call, and a component that cannot reach a log sink should
/// still do its work, so an unusable backend falls back to the kernel debug log.
pub fn init() -> Result<(), std::io::Error> {
    let status = unsafe { fx_log_init() };
    let sink = if status == ZX_OK {
        Sink::Syslog(unsafe { fx_log_get_logger() })
    } else {
        // The C backend duplicates stderr when it is given neither a socket nor a
        // file descriptor, and a component launched by appmgr may have no stderr
        // to duplicate.
        debug_write(&format!(
            "fuchsia_syslog: fx_log_init failed: {}; logging to the debug log\n",
            status
        ));
        Sink::DebugLog
    };
    // A logger that is already installed is not an error: a process may
    // initialize logging more than once (test binaries do), and the first logger
    // stays in place.
    if log::set_boxed_logger(Box::new(Logger { sink })).is_ok() {
        log::set_max_level(LevelFilter::Info);
    }
    Ok(())
}

// The rng device logs fatal errors through this macro before the async runtime
// is torn down. It writes straight to the kernel debug log so a message still
// surfaces even if `init` was never called (e.g. a failure before logger
// installation).
#[macro_export]
macro_rules! fx_log_err {
    ($($arg:tt)*) => {{
        $crate::debug_write(&format!("{}\n", format_args!($($arg)*)));
    }};
}
