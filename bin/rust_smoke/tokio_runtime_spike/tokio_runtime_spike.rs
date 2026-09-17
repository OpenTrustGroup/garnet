// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Determines whether the tokio runtime works on this target, and in particular
//! whether its I/O reactor can drive a `zx::socket`.
//!
//! This decides how a zenoh node can run on Fuchsia. Upstream zenoh's transport
//! and link layers are built on tokio, while every Fuchsia vsock connection
//! arrives as a `zx::socket` from `fuchsia.virtualization.HostVsockEndpoint`.
//! tokio's reactor polls file descriptors, not Zircon handles, so the two only
//! meet if a `zx::socket` can be wrapped as a pollable fd. `fdio_create_fd()`
//! wraps a socket handle in an fdio pipe, whose ops supply `wait_begin`/
//! `wait_end` and therefore back `poll(2)` — which is the selector mio uses on
//! Fuchsia. Whether that composes end to end is what the third test answers.
//!
//! The tests ascend in what they prove, so a failure is attributable: the std
//! primitives underneath tokio, then the scheduler, then the time driver, then
//! the I/O driver, then the reactor over a `zx::socket`.
//!
//! mio is built here with `--cfg=mio_unsupported_force_waker_pipe` (see the
//! `[gn.package.mio]` block in //third_party/rust-crates/Cargo.toml): its
//! Fuchsia waker uses `eventfd`, which this tree's libc declares in
//! `sys/eventfd.h` but neither implements nor exports.

use fuchsia_zircon as zx;
use fuchsia_zircon::AsHandleRef;
use std::io;
use std::time::Duration;
use tokio::io::unix::AsyncFd;
use tokio::runtime::Builder;
use zx_socket_fd::{read_fd, socket_into_fd, write_fd};

/// Below tokio: plain `std::sync::Condvar` across threads, which is what tokio's
/// worker parking is built on. Both the runtime's `block_on` and its workers
/// block here via `__wrap_zx_futex_wait`, so if a notify does not wake a waiter
/// the deadlock is in this tree's std futex shim rather than anything tokio does.
#[test]
fn std_condvar_notify_wakes_a_waiter() {
    use std::sync::{Arc, Condvar, Mutex};

    let pair = Arc::new((Mutex::new(false), Condvar::new()));
    let signaller = Arc::clone(&pair);

    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        let (lock, cvar) = &*signaller;
        *lock.lock().unwrap() = true;
        cvar.notify_one();
    });

    let (lock, cvar) = &*pair;
    let (guard, timeout) = cvar
        .wait_timeout_while(lock.lock().unwrap(), Duration::from_secs(10), |ready| !*ready)
        .expect("condvar wait");
    assert!(!timeout.timed_out(), "Condvar::notify_one never woke the waiter");
    assert!(*guard);
}

/// Below Condvar: `thread::park`/`unpark`, the other std primitive that lands on
/// the futex shim.
#[test]
fn std_thread_unpark_wakes_a_parked_thread() {
    let parked = std::thread::current();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        parked.unpark();
    });

    let start = std::time::Instant::now();
    std::thread::park_timeout(Duration::from_secs(10));
    assert!(
        start.elapsed() < Duration::from_secs(9),
        "unpark never woke the parked thread (waited {:?})",
        start.elapsed()
    );
}

/// A single-threaded runtime with no drivers at all: pure task scheduling.
#[test]
fn current_thread_runtime_without_drivers() {
    let runtime = Builder::new_current_thread().build().expect("build current_thread runtime");
    let out = runtime.block_on(async {
        tokio::task::yield_now().await;
        7u32
    });
    assert_eq!(out, 7);
}

/// A single-threaded runtime with only the time driver. Isolates the timer from
/// both the I/O driver and the multi-threaded scheduler's driver handoff.
#[test]
fn current_thread_runtime_with_time_driver() {
    let runtime = Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("build current_thread runtime with time");
    runtime.block_on(async {
        tokio::time::sleep(Duration::from_millis(100)).await;
    });
}

/// Regression test for the flag `pipe2()` used to drop. It accepted O_NONBLOCK
/// in its allowed-flags check and then never applied it, so callers asking for a
/// non-blocking pipe silently got a blocking one.
///
/// That is what stopped tokio's I/O driver working here. mio's Fuchsia waker
/// would normally be `eventfd`, but this tree declares `eventfd` in
/// `sys/eventfd.h` without implementing or exporting it, so mio is built with
/// `--cfg=mio_unsupported_force_waker_pipe` and uses the pipe waker instead. The
/// pipe waker's `empty()` (`waker/pipe.rs:81`) drains by looping `read()` until
/// it errors, relying on `EWOULDBLOCK` from the non-blocking read end. With a
/// blocking pipe that read never returned, and since the `poll(2)` selector calls
/// `ack_and_reset()` on every `select()` (`selector/poll.rs:244`), the very
/// first `Poll::poll()` wedged permanently.
#[test]
fn pipe2_honours_o_nonblock() {
    let mut fds: [libc::c_int; 2] = [-1, -1];
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) };
    assert_eq!(rc, 0, "pipe2 failed: {}", io::Error::last_os_error());

    let flags = unsafe { libc::fcntl(fds[0], libc::F_GETFL, 0) };
    assert!(flags >= 0, "F_GETFL failed: {}", io::Error::last_os_error());

    let nonblocking = flags & libc::O_NONBLOCK != 0;
    unsafe {
        libc::close(fds[0]);
        libc::close(fds[1]);
    }
    assert!(
        nonblocking,
        "pipe2 dropped O_NONBLOCK (F_GETFL returned {:#x}); mio's pipe waker will block \
         forever draining an empty pipe and tokio's I/O driver cannot run",
        flags
    );
}

/// A single-threaded runtime with the I/O driver enabled, so `Poll::poll` is on
/// the park path.
#[test]
fn current_thread_runtime_with_io_driver() {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build current_thread runtime with all drivers");
    runtime.block_on(async {
        tokio::time::sleep(Duration::from_millis(100)).await;
    });
}

/// The multi-threaded scheduler stands up its workers and runs spawned tasks to
/// completion.
#[test]
fn multi_thread_runtime_spawns_across_workers() {
    let runtime = Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("build multi-threaded tokio runtime");

    let total: u64 = runtime.block_on(async {
        let handles: Vec<_> = (0..64u64)
            .map(|i| {
                tokio::spawn(async move {
                    // Yield so the task can resume on a different worker.
                    tokio::task::yield_now().await;
                    (i, std::thread::current().id())
                })
            })
            .collect();

        // Deliberately not asserting which threads ran the tasks: work stealing
        // only kicks in if a worker is still busy when another looks for work,
        // so under load one worker legitimately drains the whole queue. What
        // matters here is that every spawned task is scheduled and completes,
        // and that the runtime really did stand up its workers.
        let mut sum = 0;
        for handle in handles {
            let (i, _thread) = handle.await.expect("task panicked");
            sum += i;
        }
        assert_eq!(
            tokio::runtime::Handle::current().metrics().num_workers(),
            4,
            "multi-threaded runtime did not stand up the configured workers"
        );
        sum
    });

    assert_eq!(total, (0..64u64).sum::<u64>());
}

/// The time driver runs: sleeps elapse and timeouts fire.
#[test]
fn time_driver_sleeps_and_times_out() {
    // enable_time() only: enable_all() would bring up the I/O driver and
    // deadlock (see pipe2_honours_o_nonblock).
    let runtime = Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("build tokio runtime");

    runtime.block_on(async {
        let start = std::time::Instant::now();
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            start.elapsed() >= Duration::from_millis(150),
            "sleep returned early after {:?}",
            start.elapsed()
        );

        // A future that never completes must be cut off by the timeout.
        let timed_out =
            tokio::time::timeout(Duration::from_millis(150), futures_never_ready()).await;
        assert!(timed_out.is_err(), "timeout did not fire on a pending future");
    });
}

async fn futures_never_ready() {
    std::future::pending::<()>().await
}

/// The question this crate exists to answer: can tokio's reactor wake on a
/// `zx::socket` wrapped as an fdio fd, in both directions?
///
/// The peer writes only after a delay, so readiness cannot be satisfied by data
/// that was already buffered when the fd was registered — the reactor has to
/// deliver a genuine wakeup.
#[test]
fn reactor_wakes_on_zx_socket_wrapped_as_fd() {
    const HOST_TO_PEER: &[u8] = b"fuchsia->peer";
    const PEER_TO_HOST: &[u8] = b"peer->fuchsia";

    let runtime = Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("build tokio runtime");

    runtime.block_on(async {
        let (local, peer) = zx::Socket::create(zx::SocketOpts::STREAM).expect("create socket pair");
        let fd = socket_into_fd(local).expect("wrap the zx::socket as an fd");
        let async_fd = AsyncFd::new(fd).expect("register the fdio fd with the tokio reactor");

        // Peer end stays on a plain thread driven by raw zx syscalls, so the
        // only thing under test is tokio's side of the boundary.
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(250));
            peer.write(PEER_TO_HOST).expect("peer write");
            peer
        });

        // Read direction: the reactor must report readable once the peer writes.
        let mut buf = [0u8; 64];
        let read = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let mut guard = async_fd.readable().await.expect("await readable");
                match guard.try_io(|inner| read_fd(inner.get_ref(), &mut buf)) {
                    Ok(result) => return result.expect("read from the fdio fd"),
                    // Spurious readiness: clear it and wait again.
                    Err(_would_block) => continue,
                }
            }
        })
        .await
        .expect("tokio reactor never reported the zx::socket readable");
        assert_eq!(&buf[..read], PEER_TO_HOST, "payload mismatch on the read direction");

        let peer = writer.join().expect("peer writer thread panicked");

        // Write direction: the reactor must report writable, and bytes written
        // through the fd must arrive on the raw zx::socket end.
        let written = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let mut guard = async_fd.writable().await.expect("await writable");
                match guard.try_io(|inner| write_fd(inner.get_ref(), HOST_TO_PEER)) {
                    Ok(result) => return result.expect("write to the fdio fd"),
                    Err(_would_block) => continue,
                }
            }
        })
        .await
        .expect("tokio reactor never reported the zx::socket writable");
        assert_eq!(written, HOST_TO_PEER.len(), "short write to the fdio fd");

        // The peer is a plain handle, so wait on the Zircon signal rather than
        // spinning on read.
        // ZX_SOCKET_READABLE is ZX_OBJECT_READABLE; the shim exposes only the
        // generic name.
        peer.wait_handle(
            zx::Signals::OBJECT_READABLE,
            zx::Time::after(zx::Duration::from_seconds(10)),
        )
        .expect("peer socket never became readable");
        let mut peer_buf = [0u8; 64];
        let n = peer.read(&mut peer_buf).expect("peer read");
        assert_eq!(&peer_buf[..n], HOST_TO_PEER, "payload mismatch on the write direction");
    });
}

/// The architecture a zenoh vsock link needs, with no guest involved: a
/// `fuchsia_async` executor owning the control plane on one thread, a tokio
/// runtime owning the data plane on another, and a `zx::socket` handed between
/// them as a bare fd.
///
/// Two things are under test that the single-runtime cases above do not cover:
/// that the two reactors coexist in one process at all, and that an fd created
/// on the `fuchsia_async` thread can be registered and driven from tokio.
#[test]
fn fuchsia_async_and_tokio_share_a_process() {
    use std::os::unix::io::RawFd;
    use std::sync::mpsc;

    const PAYLOAD: &[u8] = b"control-plane-to-data-plane";

    let (local, peer) = zx::Socket::create(zx::SocketOpts::STREAM).expect("create socket pair");
    // The fd is produced on this thread, standing in for the control plane
    // wrapping a socket it just received over FIDL.
    let fd = socket_into_fd(local).expect("wrap the zx::socket as an fd");
    let raw: RawFd = fd.into_raw_fd();

    let (result_tx, result_rx) = mpsc::channel();

    // Data plane: tokio on its own thread, driving the fd it was handed.
    let data_plane = std::thread::spawn(move || {
        let runtime = Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build tokio runtime");
        let outcome = runtime.block_on(async {
            let owned = unsafe { zx_socket_fd::OwnedFd::from_raw_fd(raw) };
            let async_fd = AsyncFd::new(owned).expect("register the handed-over fd");
            let mut buf = [0u8; 64];
            let read = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let mut guard = async_fd.readable().await.expect("await readable");
                    match guard.try_io(|inner| read_fd(inner.get_ref(), &mut buf)) {
                        Ok(result) => return result.expect("read"),
                        Err(_would_block) => continue,
                    }
                }
            })
            .await
            .expect("tokio never saw the fd handed over by fuchsia_async become readable");
            buf[..read].to_vec()
        });
        result_tx.send(outcome).expect("report to the control plane");
    });

    // Control plane: a fuchsia_async executor on this thread, writing to the
    // peer end from inside an async task while tokio waits on the other side.
    let mut executor = fuchsia_async::LocalExecutor::new().expect("create fuchsia_async executor");
    executor.run_singlethreaded(async {
        fuchsia_async::Timer::new(fuchsia_async::Time::after(
            fuchsia_zircon::Duration::from_millis(250),
        ))
        .await;
        peer.write(PAYLOAD).expect("control plane write");
    });

    let got = result_rx.recv_timeout(Duration::from_secs(20)).expect("data plane never reported");
    data_plane.join().expect("data plane thread panicked");
    assert_eq!(got, PAYLOAD, "payload mismatch across the executor boundary");
}

/// Waking a tokio task from a thread tokio does not own.
///
/// The reactor test above covers readiness arriving on an fd; this covers the
/// other half, where a plain channel send has to schedule a parked tokio task.
/// A vsock link needs both: connections are announced over a channel by the
/// control plane, and only their bytes arrive through the reactor.
#[test]
fn foreign_thread_wakes_a_parked_tokio_task() {
    let runtime = Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("build tokio runtime");

    runtime.block_on(async {
        let (tx, mut rx) = futures::channel::mpsc::unbounded::<u32>();

        std::thread::spawn(move || {
            // Sleep so the receiving task is genuinely parked before the send.
            std::thread::sleep(Duration::from_millis(250));
            tx.unbounded_send(99).expect("send from a foreign thread");
        });

        let got = tokio::time::timeout(Duration::from_secs(10), futures::StreamExt::next(&mut rx))
            .await
            .expect("a send from a foreign thread never woke the parked tokio task");
        assert_eq!(got, Some(99));
    });
}

/// Draining a socket through an fdio fd must re-assert the peer's writable
/// signal, exactly as reading the handle directly does.
///
/// The virtio_vsock device only grants the guest more credit when its own end of
/// the host socket becomes writable again
/// (`connection_states.rs::send_credit_update_when_credit_available`). So if
/// reads through an fd drain the buffer without the writer's ZX_SOCKET_WRITABLE
/// coming back, a guest transfer stalls after exactly one credit window.
#[test]
fn draining_through_an_fd_reasserts_peer_writable() {
    let (writer, reader) = zx::Socket::create(zx::SocketOpts::STREAM).expect("create socket pair");
    let capacity = writer.info().expect("socket info").tx_buf_max;
    let fd = socket_into_fd(reader).expect("wrap the reader as an fd");

    // Fill the socket until the writer is refused, so WRITABLE is deasserted.
    let chunk = vec![0u8; 4096];
    let mut written = 0usize;
    loop {
        match writer.write(&chunk) {
            Ok(n) => written += n,
            Err(zx::Status::SHOULD_WAIT) => break,
            Err(err) => panic!("unexpected write error: {:?}", err),
        }
        assert!(written <= 64 * 1024 * 1024, "socket never filled (capacity {})", capacity);
    }
    assert!(written > 0, "socket refused the very first write");

    // Drain it all back out through the fd.
    let mut buf = vec![0u8; 65536];
    let mut drained = 0usize;
    loop {
        match read_fd(&fd, &mut buf) {
            Ok(0) => break,
            Ok(n) => drained += n,
            Err(ref err) if err.kind() == io::ErrorKind::WouldBlock => break,
            Err(err) => panic!("unexpected read error: {}", err),
        }
    }
    assert_eq!(drained, written, "fd did not drain everything that was written");

    // With the buffer empty the writer must be writable again. Without this the
    // device never learns the host consumed anything.
    writer
        .wait_handle(zx::Signals::OBJECT_WRITABLE, zx::Time::after(zx::Duration::from_seconds(5)))
        .unwrap_or_else(|err| {
            panic!(
                "peer never became writable after draining {} bytes through the fd \
                 (socket capacity {}): {:?}",
                drained, capacity, err
            )
        });
}

/// Repeated wakeups on one fd, which is what a real transfer needs.
///
/// Ignored: this is a genuine limitation of `AsyncFd` on this platform, not a
/// bug in the test. mio's `poll(2)` selector de-arms an fd's interest as soon as
/// it reports an event — `selector/poll.rs`:
///
/// ```text
/// // Remove the interest which just got triggered the IoSourceState's do_io
/// // wrapper used with this selector will add back the interest using reregister.
/// poll_fd.events &= !poll_fd.revents;
/// ```
///
/// Re-arming is the job of mio's own `IoSource::do_io` wrapper, which
/// `tokio::io::unix::AsyncFd` does not use: it registers a raw fd directly. So
/// the fd fires exactly once and then goes silent, which is what this test
/// observes: one 4096-byte chunk out of 163840.
///
/// Making the selector level-triggered is not the answer: WRITABLE is almost
/// always ready, so leaving interest armed would spin the reactor. The answer is
/// to use a registration that re-arms, which is what
/// `reactor_wakes_repeatedly_through_a_unix_stream` below does. This test stays
/// ignored to document the `AsyncFd` limitation itself, which is a property of
/// mio and tokio rather than something this tree can fix.
#[test]
#[ignore]
fn reactor_wakes_repeatedly_on_one_fd() {
    const ROUNDS: usize = 40;
    const CHUNK: usize = 4096;

    let runtime = Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("build tokio runtime");

    runtime.block_on(async {
        let (local, peer) = zx::Socket::create(zx::SocketOpts::STREAM).expect("create socket pair");
        let fd = socket_into_fd(local).expect("wrap the zx::socket as an fd");
        let async_fd = AsyncFd::new(fd).expect("register with the tokio reactor");

        let writer = std::thread::spawn(move || {
            let chunk = vec![0xABu8; CHUNK];
            for _ in 0..ROUNDS {
                // A gap each round forces the reader to drain, hit EWOULDBLOCK
                // and genuinely park before the next chunk lands.
                std::thread::sleep(Duration::from_millis(20));
                let mut sent = 0;
                while sent < chunk.len() {
                    match peer.write(&chunk[sent..]) {
                        Ok(n) => sent += n,
                        Err(zx::Status::SHOULD_WAIT) => std::thread::sleep(Duration::from_millis(1)),
                        Err(err) => panic!("peer write failed: {:?}", err),
                    }
                }
            }
            peer
        });

        let want = ROUNDS * CHUNK;
        let mut got = 0usize;
        let mut buf = vec![0u8; CHUNK * 4];
        let outcome = tokio::time::timeout(Duration::from_secs(60), async {
            while got < want {
                let mut guard = async_fd.readable().await.expect("await readable");
                match guard.try_io(|inner| read_fd(inner.get_ref(), &mut buf)) {
                    Ok(Ok(0)) => break,
                    Ok(Ok(n)) => got += n,
                    Ok(Err(err)) => panic!("read failed: {}", err),
                    Err(_would_block) => continue,
                }
            }
            got
        })
        .await;

        let _peer = writer.join().expect("writer thread panicked");
        let got = outcome.unwrap_or_else(|_| {
            panic!("reactor stopped waking: got {} of {} bytes over {} rounds", got, want, ROUNDS)
        });
        assert_eq!(got, want, "short transfer across repeated wakeups");
    });
}

/// The same repeated-wakeup transfer as above, but with the fd handed to
/// `tokio::net::UnixStream` rather than `AsyncFd`.
///
/// The difference is which mio type owns the registration. `AsyncFd` registers a
/// bare `mio::unix::SourceFd`, which nothing re-arms. `tokio::net::UnixStream`
/// wraps `mio::net::UnixStream`, whose every read and write goes through
/// `IoSource::do_io`; that re-registers the fd as soon as an operation reports
/// `EWOULDBLOCK`, which is exactly the protocol the `poll(2)` selector expects.
/// So this path should keep firing where the `AsyncFd` one goes silent after the
/// first event.
///
/// Nothing here is Unix-domain-specific: `std::os::unix::net::UnixStream` reads
/// and writes with plain `read`/`write`, which is what an fdio pipe supports.
/// The type is only a vehicle for the re-arming registration.
#[test]
fn reactor_wakes_repeatedly_through_a_unix_stream() {
    use std::os::unix::io::FromRawFd;
    use tokio::io::AsyncReadExt;

    const ROUNDS: usize = 40;
    const CHUNK: usize = 4096;

    let runtime = Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("build tokio runtime");

    runtime.block_on(async {
        let (local, peer) = zx::Socket::create(zx::SocketOpts::STREAM).expect("create socket pair");
        let fd = socket_into_fd(local).expect("wrap the zx::socket as an fd");
        // from_raw_fd takes ownership, so release it from OwnedFd rather than
        // letting both close the descriptor.
        let std_stream = unsafe { std::os::unix::net::UnixStream::from_raw_fd(fd.into_raw_fd()) };
        let mut stream =
            tokio::net::UnixStream::from_std(std_stream).expect("register with the tokio reactor");

        let writer = std::thread::spawn(move || {
            let chunk = vec![0xABu8; CHUNK];
            for _ in 0..ROUNDS {
                // A gap each round forces the reader to drain, hit EWOULDBLOCK
                // and genuinely park before the next chunk lands.
                std::thread::sleep(Duration::from_millis(20));
                let mut sent = 0;
                while sent < chunk.len() {
                    match peer.write(&chunk[sent..]) {
                        Ok(n) => sent += n,
                        Err(zx::Status::SHOULD_WAIT) => std::thread::sleep(Duration::from_millis(1)),
                        Err(err) => panic!("peer write failed: {:?}", err),
                    }
                }
            }
            peer
        });

        let want = ROUNDS * CHUNK;
        let mut got = 0usize;
        let mut buf = vec![0u8; CHUNK * 4];
        let outcome = tokio::time::timeout(Duration::from_secs(60), async {
            while got < want {
                match stream.read(&mut buf).await {
                    Ok(0) => break,
                    Ok(n) => got += n,
                    Err(err) => panic!("read failed: {}", err),
                }
            }
            got
        })
        .await;

        let _peer = writer.join().expect("writer thread panicked");
        let got = outcome.unwrap_or_else(|_| {
            panic!("reactor stopped waking: got {} of {} bytes over {} rounds", got, want, ROUNDS)
        });
        assert_eq!(got, want, "short transfer across repeated wakeups");
    });
}

/// Minimal reproduction of the OT-161 RX readable-signal hang, with no device
/// and no bridge: does `TestExecutor` deliver a socket's OBJECT_READABLE packet
/// and wake the task waiting on it?
///
/// `RWHandle` starts optimistically assuming the handle is readable and only
/// arms a real `wait_async` for OBJECT_READABLE after a read fails, so the read
/// below must pend once before the peer writes.
#[test]
fn test_executor_wakes_a_pending_socket_read() {
    use std::task::Poll;

    let mut exec = fuchsia_async::TestExecutor::new().expect("create TestExecutor");
    let (local, peer) = zx::Socket::create(zx::SocketOpts::STREAM).expect("create socket pair");
    let sock = fuchsia_async::Socket::from_socket(local);

    let mut buf = [0u8; 8];
    let mut sock_ref = &sock;
    let read_fut = futures::io::AsyncReadExt::read(&mut sock_ref, &mut buf);
    futures::pin_mut!(read_fut);

    // Nothing to read yet: this both pends and arms the readable wait.
    assert!(
        exec.run_until_stalled(&mut read_fut).is_pending(),
        "read completed before the peer wrote anything"
    );

    peer.write(&[1, 2, 3]).expect("peer write");

    match exec.run_until_stalled(&mut read_fut) {
        Poll::Ready(Ok(n)) => assert_eq!(n, 3, "wrong byte count after peer write"),
        Poll::Ready(Err(err)) => panic!("read failed: {:?}", err),
        Poll::Pending => panic!(
            "TestExecutor never delivered OBJECT_READABLE after the peer wrote \
             (this is the OT-161 hang, isolated from the device)"
        ),
    }
}

/// Same as above, but first forcing a fresh readable signal the way the
/// virtio_vsock device does:
///
/// ```ignore
/// let _ = self.socket.need_readable(&mut Context::from_waker(Waker::noop()))?;
/// ```
///
/// `need_signal` registers the waker it is handed, so this registers the *noop*
/// waker and clears the cached signal bit. It only schedules a fresh packet if
/// the bit was set. If that interacts badly with the real task registering
/// afterwards, the wakeup is lost — which is the shape of the OT-161 hang.
#[test]
fn test_executor_wakes_after_a_fresh_readable_request() {
    use fuchsia_async::ReadableHandle;
    use std::task::{Context, Poll, Waker};

    let mut exec = fuchsia_async::TestExecutor::new().expect("create TestExecutor");
    let (local, peer) = zx::Socket::create(zx::SocketOpts::STREAM).expect("create socket pair");
    let sock = fuchsia_async::Socket::from_socket(local);

    // The device demands a fresh signal rather than a cached one.
    let _ = sock.need_readable(&mut Context::from_waker(Waker::noop()));

    let mut buf = [0u8; 8];
    let mut sock_ref = &sock;
    let read_fut = futures::io::AsyncReadExt::read(&mut sock_ref, &mut buf);
    futures::pin_mut!(read_fut);
    assert!(
        exec.run_until_stalled(&mut read_fut).is_pending(),
        "read completed before the peer wrote anything"
    );

    peer.write(&[1, 2, 3]).expect("peer write");

    match exec.run_until_stalled(&mut read_fut) {
        Poll::Ready(Ok(n)) => assert_eq!(n, 3, "wrong byte count after peer write"),
        Poll::Ready(Err(err)) => panic!("read failed: {:?}", err),
        Poll::Pending => panic!(
            "wakeup lost after a noop-waker need_readable (OT-161: the device's \
             fresh-signal request drops the subsequent real registration)"
        ),
    }
}

/// `outstanding_read_bytes()` must report the bytes actually waiting to be read.
///
/// The device's `get_rx_socket_state` loop treats a readable socket reporting
/// zero outstanding bytes as a spurious signal: it re-arms `need_readable` and
/// loops. If this property under-reports, that loop never terminates, which is
/// the shape of the OT-161 hang. The 2018 shim implements it with
/// `ZX_PROP_SOCKET_RX_BUF_SIZE`, so this checks that mapping is right.
#[test]
fn outstanding_read_bytes_reports_available_data() {
    let (local, peer) = zx::Socket::create(zx::SocketOpts::STREAM).expect("create socket pair");

    assert_eq!(
        local.outstanding_read_bytes().expect("outstanding_read_bytes"),
        0,
        "a fresh socket should report nothing to read"
    );

    assert_eq!(peer.write(&[1, 2, 3, 4, 5]).expect("peer write"), 5);

    let outstanding = local.outstanding_read_bytes().expect("outstanding_read_bytes");
    assert_eq!(
        outstanding, 5,
        "socket has 5 bytes to read but outstanding_read_bytes reported {}; the device's \
         get_rx_socket_state loop treats this as a spurious signal and re-arms forever",
        outstanding
    );
}

/// The device's `get_rx_socket_state` loop, replicated without the device.
///
/// `connection_states.rs` re-arms and loops whenever the socket reports
/// readable with zero outstanding bytes, treating that as a spurious signal.
/// This reproduces that exact loop against a bare socket, so an OT-161 hang can
/// be attributed to the readiness machinery rather than to device logic.
#[test]
fn device_rx_readable_loop_wakes_on_write() {
    use fuchsia_async::{ReadableHandle, ReadableState};
    use futures::future::poll_fn;
    use futures::ready;
    use std::task::Poll;

    let mut exec = fuchsia_async::TestExecutor::new().expect("create TestExecutor");
    let (client, device) = zx::Socket::create(zx::SocketOpts::STREAM).expect("create socket pair");
    let sock = fuchsia_async::Socket::from_socket(device);

    let wants_chain = poll_fn(|cx| loop {
        let result = ready!(sock.poll_readable(cx));
        let outstanding = sock.as_ref().outstanding_read_bytes();
        match result {
            Ok(ReadableState::Readable) => {
                if outstanding.unwrap_or(0) == 0 {
                    // Spurious readable: demand a fresh signal and go round again.
                    let _ = ready!(sock.need_readable(cx));
                    continue;
                }
                return Poll::Ready(outstanding.unwrap_or(0));
            }
            _ => return Poll::Ready(outstanding.unwrap_or(0)),
        }
    });
    futures::pin_mut!(wants_chain);

    assert!(
        exec.run_until_stalled(&mut wants_chain).is_pending(),
        "loop reported data before anything was written"
    );

    assert_eq!(client.write(&[0u8; 5]).expect("client write"), 5);

    match exec.run_until_stalled(&mut wants_chain) {
        Poll::Ready(n) => assert_eq!(n, 5, "wrong outstanding count"),
        Poll::Pending => panic!(
            "the rx readable loop never woke after a 5-byte write (OT-161, isolated \
             from the virtio_vsock device)"
        ),
    }
}
