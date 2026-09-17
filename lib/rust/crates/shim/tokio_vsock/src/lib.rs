// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A `tokio-vsock` work-alike backed by `fuchsia.virtualization.HostVsockEndpoint`.
//!
//! Upstream zenoh's vsock link is written against `tokio-vsock`, i.e. AF_VSOCK
//! sockets, which Fuchsia does not have: a vsock connection arrives as a
//! `zx::socket` handed out by `HostVsockEndpoint`. This crate presents the same
//! surface -- `VsockAddr`, `VsockStream`, `VsockListener` -- over that FIDL
//! protocol so upstream's `unicast.rs` compiles here unmodified.
//!
//! Two models have to be reconciled:
//!
//! * FIDL must be driven by `fuchsia_async`, while zenoh runs on tokio. A
//!   dedicated `fuchsia_async` thread owns every endpoint proxy and acceptor;
//!   the tokio side reaches it over channels and only ever receives plain
//!   `zx::socket` handles. Endpoints are installed as a `ClientEnd` rather than
//!   a proxy for the same reason: a proxy binds to whichever executor created
//!   it, so one built on the caller's thread would be registered with the wrong
//!   port. The control thread builds the proxy on its own executor.
//! * `Listen` is a push model -- the device calls `HostVsockAcceptor.Accept` on
//!   us -- whereas `VsockListener::accept()` is a pull. The acceptor task
//!   answers each `Accept` with one end of a fresh socket pair and queues the
//!   other for `accept()` to hand out.
//!
//! Bytes move with no copy: the `zx::socket` becomes an fd via
//! `zx_socket_fd::socket_into_fd` and is driven by tokio as a
//! `tokio::net::UnixStream`. It must be a `UnixStream` and not an `AsyncFd`;
//! see `tokio_runtime_spike` for why an `AsyncFd` registration fires once and
//! then goes silent.

use fidl::endpoints::{create_request_stream, ClientEnd};
use fidl_fuchsia_virtualization::{
    HostVsockAcceptorMarker, HostVsockAcceptorRequest, HostVsockAcceptorRequestStream,
    HostVsockEndpointMarker, HostVsockEndpointProxy,
};
use fuchsia_async as fasync;
use fuchsia_zircon as zx;
use futures::channel::{mpsc, oneshot};
use futures::future::{FutureExt, LocalBoxFuture};
use futures::stream::{FuturesUnordered, StreamExt};
use std::collections::HashMap;
use std::fmt;
use std::io;
use std::os::unix::io::FromRawFd;
use std::pin::Pin;
use std::sync::OnceLock;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::UnixStream;
use zx_socket_fd::socket_into_fd;

/// Well-known context IDs, matching `tokio-vsock`'s values (which are Linux's).
pub const VMADDR_CID_HYPERVISOR: u32 = 0;
pub const VMADDR_CID_LOCAL: u32 = 1;
pub const VMADDR_CID_HOST: u32 = 2;
pub const VMADDR_CID_ANY: u32 = u32::MAX;

/// "Any port", spelled as Linux spells it. Upstream takes this from `libc`,
/// which only defines it for Linux, so the Fuchsia build takes it from here.
pub const VMADDR_PORT_ANY: u32 = u32::MAX;

/// A vsock address: a context ID naming a VM, plus a port within it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct VsockAddr {
    cid: u32,
    port: u32,
}

impl VsockAddr {
    pub fn new(cid: u32, port: u32) -> VsockAddr {
        VsockAddr { cid, port }
    }

    pub fn cid(&self) -> u32 {
        self.cid
    }

    pub fn port(&self) -> u32 {
        self.port
    }
}

impl fmt::Display for VsockAddr {
    /// `cid:port`, the form zenoh parses back out of a locator.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.cid, self.port)
    }
}

fn other(msg: impl fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::Other, msg.to_string())
}

/// Work handed to the `fuchsia_async` control thread. Everything crossing this
/// boundary is `Send`; proxies and responders never leave that thread.
enum Command {
    Install {
        cid: u32,
        endpoint: ClientEnd<HostVsockEndpointMarker>,
    },
    Connect {
        addr: VsockAddr,
        reply: oneshot::Sender<io::Result<zx::Socket>>,
    },
    Listen {
        addr: VsockAddr,
        accepted: mpsc::UnboundedSender<(zx::Socket, VsockAddr)>,
        reply: oneshot::Sender<io::Result<()>>,
    },
}

/// Registers the endpoint that serves guests with context ID `cid`.
///
/// The embedder calls this once per guest, before any link to that guest is
/// created. Nothing here reaches for `guest_manager`, so a test can install a
/// fake endpoint instead.
pub fn install_endpoint(cid: u32, endpoint: ClientEnd<HostVsockEndpointMarker>) {
    // Delivery failure means the control thread is gone, which only happens if
    // the process is shutting down; a later connect reports it properly.
    let _ = control().unbounded_send(Command::Install { cid, endpoint });
}

fn control() -> &'static mpsc::UnboundedSender<Command> {
    static CONTROL: OnceLock<mpsc::UnboundedSender<Command>> = OnceLock::new();
    CONTROL.get_or_init(|| {
        let (tx, rx) = mpsc::unbounded();
        std::thread::Builder::new()
            .name("vsock-fidl".to_string())
            .spawn(move || {
                let mut executor = fasync::LocalExecutor::new()
                    .expect("vsock control thread needs a fuchsia_async executor");
                executor.run_singlethreaded(control_loop(rx));
            })
            .expect("spawn the vsock control thread");
        tx
    })
}

/// Owns every endpoint proxy and acceptor for the process.
///
/// Long-running work (a Connect round trip, an acceptor's whole lifetime) is
/// pushed into `tasks` rather than awaited inline, so one slow guest cannot stop
/// the loop from serving another.
async fn control_loop(rx: mpsc::UnboundedReceiver<Command>) {
    let mut rx = rx.fuse();
    let mut endpoints: HashMap<u32, HostVsockEndpointProxy> = HashMap::new();
    let mut tasks: FuturesUnordered<LocalBoxFuture<'static, ()>> = FuturesUnordered::new();

    loop {
        futures::select! {
            command = rx.next() => match command {
                Some(command) => dispatch(command, &mut endpoints, &mut tasks),
                None => return,
            },
            () = tasks.select_next_some() => {}
        }
    }
}

fn dispatch(
    command: Command,
    endpoints: &mut HashMap<u32, HostVsockEndpointProxy>,
    tasks: &mut FuturesUnordered<LocalBoxFuture<'static, ()>>,
) {
    match command {
        // An endpoint stays installed for the life of the process: nothing
        // prunes a proxy whose guest has departed, so a stale entry surfaces as
        // a FIDL error on the next Connect or Listen rather than as a missing
        // endpoint. Guests are long-lived and the map is small, so this trades
        // a worse error message for not having to watch every channel.
        Command::Install { cid, endpoint } => match endpoint.into_proxy() {
            Ok(proxy) => {
                endpoints.insert(cid, proxy);
            }
            Err(err) => {
                log_err(format!("vsock: endpoint for cid {} is unusable: {}", cid, err));
            }
        },
        Command::Connect { addr, reply } => {
            let proxy = match endpoints.get(&addr.cid()) {
                Some(proxy) => proxy.clone(),
                None => {
                    let _ = reply.send(Err(other(format!(
                        "no vsock endpoint installed for cid {}; call install_endpoint first",
                        addr.cid()
                    ))));
                    return;
                }
            };
            tasks.push(
                async move {
                    let _ = reply.send(connect(&proxy, addr.port()).await);
                }
                .boxed_local(),
            );
        }
        Command::Listen { addr, accepted, reply } => {
            // A listen on VMADDR_CID_ANY means "from any guest", but Listen is
            // per-endpoint here, so register one acceptor per installed guest
            // and let them share the accepted queue. Only the guests installed
            // by the time bind() runs are covered; a guest installed later is
            // not accepted from until something binds again.
            let targets: Vec<HostVsockEndpointProxy> = if addr.cid() == VMADDR_CID_ANY {
                endpoints.values().cloned().collect()
            } else {
                endpoints.get(&addr.cid()).cloned().into_iter().collect()
            };
            if targets.is_empty() {
                let _ = reply.send(Err(other(format!(
                    "no vsock endpoint installed for cid {}; call install_endpoint first",
                    addr.cid()
                ))));
                return;
            }
            let mut reply = Some(reply);
            for proxy in targets {
                let accepted = accepted.clone();
                let reply = reply.take();
                let port = addr.port();
                tasks.push(
                    async move {
                        listen(&proxy, port, accepted, reply).await;
                    }
                    .boxed_local(),
                );
            }
        }
    }
}

async fn connect(proxy: &HostVsockEndpointProxy, port: u32) -> io::Result<zx::Socket> {
    proxy
        .connect(port)
        .await
        .map_err(|err| other(format!("Connect({}) FIDL call: {}", port, err)))?
        .map_err(|raw| other(format!("Connect({}) returned {:?}", port, zx::Status::from_raw(raw))))
}

/// Registers an acceptor for `port` and serves it until the endpoint goes away.
///
/// `reply` answers `bind()` as soon as the `Listen` round trip has, before the
/// accept loop starts. It cannot wait for this function to return: `accept()`
/// awaits that reply before it will drain a single connection, and this function
/// returns only once the acceptor stream closes, so deferring the reply would
/// stall every listener until it was torn down.
async fn listen(
    proxy: &HostVsockEndpointProxy,
    port: u32,
    accepted: mpsc::UnboundedSender<(zx::Socket, VsockAddr)>,
    reply: Option<oneshot::Sender<io::Result<()>>>,
) {
    let mut requests = match register(proxy, port).await {
        Ok(requests) => requests,
        Err(err) => {
            answer(reply, Err(err), port);
            return;
        }
    };
    answer(reply, Ok(()), port);

    while let Some(request) = requests.next().await {
        let HostVsockAcceptorRequest::Accept { src_cid, src_port, responder, .. } = match request {
            Ok(request) => request,
            Err(err) => {
                log_err(format!("vsock: acceptor stream on port {} failed: {}", port, err));
                break;
            }
        };
        // The acceptor supplies the connection's socket: keep the host end and
        // hand the device the other.
        let (host_end, device_end) = match zx::Socket::create(zx::SocketOpts::STREAM) {
            Ok(pair) => pair,
            Err(status) => {
                log_err(format!("vsock: cannot create a socket pair: {:?}", status));
                continue;
            }
        };
        if let Err(err) = responder.send(&mut Ok(device_end)) {
            log_err(format!("vsock: Accept response on port {} failed: {}", port, err));
            continue;
        }
        if accepted.unbounded_send((host_end, VsockAddr::new(src_cid, src_port))).is_err() {
            // The listener was dropped, so stop accepting for it.
            break;
        }
    }
}

/// Performs the `Listen` round trip and returns the acceptor's request stream.
async fn register(
    proxy: &HostVsockEndpointProxy,
    port: u32,
) -> io::Result<HostVsockAcceptorRequestStream> {
    let (acceptor, requests) = create_request_stream::<HostVsockAcceptorMarker>()
        .map_err(|err| other(format!("acceptor request stream: {}", err)))?;
    proxy
        .listen(port, acceptor)
        .await
        .map_err(|err| other(format!("Listen({}) FIDL call: {}", port, err)))?
        .map_err(|raw| other(format!("Listen({}) returned {:?}", port, zx::Status::from_raw(raw))))?;
    Ok(requests)
}

/// Hands a listen result to `bind()`, or logs it when this acceptor is one of
/// the extra ones a `VMADDR_CID_ANY` listen registered: bind() has a single
/// result to give, so only the first acceptor carries the reply.
fn answer(reply: Option<oneshot::Sender<io::Result<()>>>, result: io::Result<()>, port: u32) {
    match reply {
        Some(reply) => {
            let _ = reply.send(result);
        }
        None => {
            if let Err(err) = result {
                log_err(format!("vsock: extra listen on {} failed: {}", port, err));
            }
        }
    }
}

// The control thread runs before syslog is necessarily initialized and has no
// caller to return an error to, so it reports on the debug console.
fn log_err(message: String) {
    eprintln!("{}", message);
}

/// A connected vsock stream, driven by the tokio reactor.
pub struct VsockStream {
    inner: UnixStream,
    local_addr: VsockAddr,
    peer_addr: VsockAddr,
}

impl VsockStream {
    /// Opens a connection to `addr` through that guest's endpoint.
    pub async fn connect(addr: VsockAddr) -> io::Result<VsockStream> {
        let (reply_tx, reply_rx) = oneshot::channel();
        control()
            .unbounded_send(Command::Connect { addr, reply: reply_tx })
            .map_err(|_| other("the vsock control thread has stopped"))?;
        let socket = reply_rx.await.map_err(|_| other("vsock connect was abandoned"))??;
        // Fuchsia is the host end of every connection it originates, and the
        // local port is assigned by the device rather than reported back.
        VsockStream::from_socket(socket, VsockAddr::new(VMADDR_CID_HOST, VMADDR_PORT_ANY), addr)
    }

    fn from_socket(
        socket: zx::Socket,
        local_addr: VsockAddr,
        peer_addr: VsockAddr,
    ) -> io::Result<VsockStream> {
        let fd = socket_into_fd(socket)?;
        // SAFETY: `into_raw_fd` releases ownership, so only the UnixStream
        // closes the descriptor.
        let std_stream = unsafe { std::os::unix::net::UnixStream::from_raw_fd(fd.into_raw_fd()) };
        let inner = UnixStream::from_std(std_stream)?;
        Ok(VsockStream { inner, local_addr, peer_addr })
    }

    pub fn local_addr(&self) -> io::Result<VsockAddr> {
        Ok(self.local_addr)
    }

    pub fn peer_addr(&self) -> io::Result<VsockAddr> {
        Ok(self.peer_addr)
    }
}

impl AsyncRead for VsockStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for VsockStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// A listening vsock socket.
///
/// `bind` does not wait for the `Listen` round trip, because upstream calls it
/// synchronously from async context and blocking there would stall a tokio
/// worker. The result is delivered to the first `accept()` instead, so a refused
/// registration still surfaces -- just at the first accept rather than at bind.
pub struct VsockListener {
    addr: VsockAddr,
    bound: Option<oneshot::Receiver<io::Result<()>>>,
    accepted: mpsc::UnboundedReceiver<(zx::Socket, VsockAddr)>,
}

impl VsockListener {
    pub fn bind(addr: VsockAddr) -> io::Result<VsockListener> {
        let (accepted_tx, accepted_rx) = mpsc::unbounded();
        let (reply_tx, reply_rx) = oneshot::channel();
        control()
            .unbounded_send(Command::Listen { addr, accepted: accepted_tx, reply: reply_tx })
            .map_err(|_| other("the vsock control thread has stopped"))?;
        Ok(VsockListener { addr, bound: Some(reply_rx), accepted: accepted_rx })
    }

    pub fn local_addr(&self) -> io::Result<VsockAddr> {
        Ok(self.addr)
    }

    pub async fn accept(&mut self) -> io::Result<(VsockStream, VsockAddr)> {
        if let Some(bound) = self.bound.take() {
            bound.await.map_err(|_| other("vsock listen was abandoned"))??;
        }
        let (socket, peer_addr) = self
            .accepted
            .next()
            .await
            .ok_or_else(|| other("the vsock listener was closed"))?;
        let stream = VsockStream::from_socket(socket, self.addr, peer_addr)?;
        Ok((stream, peer_addr))
    }
}
