// SPDX-License-Identifier: BSD-3-Clause

#[path = "mount_root.rs"]
mod legacy_mount_root;

pub mod client {
    use fidl::endpoints::{create_proxy, DiscoverableProtocolMarker, ServerEnd};
    use fidl_fuchsia_io::{
        DirectoryProxy, NodeMarker, MODE_TYPE_SERVICE, OPEN_RIGHT_READABLE, OPEN_RIGHT_WRITABLE,
    };

    /// Connects to the discoverable `Protocol` exposed at `svc/<PROTOCOL_NAME>` of
    /// `directory`. A fresh channel pair is created, the server end is opened on the
    /// directory, and the bound client proxy is returned. This mirrors the modern
    /// fuchsia_component client so new-world services can connect out over the shim.
    pub fn connect_to_protocol_at_dir_svc<Protocol>(
        directory: &DirectoryProxy,
    ) -> Result<Protocol::Proxy, fidl::Error>
    where
        Protocol: DiscoverableProtocolMarker,
    {
        let (proxy, server_end) = create_proxy::<Protocol>()?;
        let path = format!("svc/{}", Protocol::PROTOCOL_NAME);
        directory.open(
            OPEN_RIGHT_READABLE | OPEN_RIGHT_WRITABLE,
            MODE_TYPE_SERVICE,
            &path,
            ServerEnd::<NodeMarker>::new(server_end.into_channel()),
        )?;
        Ok(proxy)
    }

    /// Connects to the discoverable `Protocol` at `/svc/<PROTOCOL_NAME>` in the
    /// component's incoming namespace, via fdio. Mirrors the modern
    /// fuchsia_component::client::connect_to_protocol for the CFv1 tree, where
    /// there is no ambient component framework routing.
    pub fn connect_to_protocol<Protocol>() -> Result<Protocol::Proxy, fidl::Error>
    where
        Protocol: DiscoverableProtocolMarker,
    {
        use fuchsia_zircon::HandleBased;
        let (proxy, server_end) = create_proxy::<Protocol>()?;
        let path = std::ffi::CString::new(format!("/svc/{}", Protocol::PROTOCOL_NAME))
            .expect("a protocol name never contains a nul byte");
        // SAFETY: fdio_service_connect takes ownership of the channel handle.
        let _ = unsafe {
            fdio_service_connect(path.as_ptr(), server_end.into_channel().into_raw())
        };
        Ok(proxy)
    }

    extern "C" {
        // zx_status_t fdio_service_connect(const char* path, zx_handle_t request);
        fn fdio_service_connect(
            path: *const std::os::raw::c_char,
            request: fuchsia_zircon::sys::zx_handle_t,
        ) -> fuchsia_zircon::sys::zx_status_t;
    }
}

pub mod server {
    use crate::legacy_mount_root;
    use fidl::endpoints::{DiscoverableProtocolMarker, Proxy, RequestStream};
    use fidl_fuchsia_io::DirectoryProxy;
    use futures::stream::Stream;
    use fuchsia_zircon::{self as zx, HandleBased};
    use std::collections::{BTreeSet, VecDeque};
    use std::error::Error;
    use std::fmt;
    use std::marker::PhantomData;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll};
    use std::task::Waker;

    /// Queue of items handed from incoming service connections to the `ServiceFs`
    /// stream. Filled from the zxrio serving thread and read on the executor
    /// thread, so it carries its own waker.
    struct ServiceQueue<Output> {
        incoming: Mutex<VecDeque<Output>>,
        waker: Mutex<Option<Waker>>,
    }

    impl<Output> ServiceQueue<Output> {
        fn new() -> Self {
            Self { incoming: Mutex::new(VecDeque::new()), waker: Mutex::new(None) }
        }

        fn push(&self, output: Output) {
            self.incoming.lock().unwrap().push_back(output);
            if let Some(waker) = self.waker.lock().unwrap().take() {
                waker.wake();
            }
        }

        fn pop(&self) -> Option<Output> {
            self.incoming.lock().unwrap().pop_front()
        }

        fn set_waker(&self, waker: &Waker) {
            *self.waker.lock().unwrap() = Some(waker.clone());
        }
    }

    #[derive(Debug)]
    pub struct MissingStartupHandle;

    impl fmt::Display for MissingStartupHandle {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(formatter, "missing startup handle")
        }
    }

    impl Error for MissingStartupHandle {}

    pub trait ServiceObjTrait {
        type Output;
    }

    pub struct ServiceObj<Output> {
        _output: PhantomData<Output>,
    }

    impl<Output> ServiceObjTrait for ServiceObj<Output> {
        type Output = Output;
    }

    pub struct ServiceFs<ServiceObjTy: ServiceObjTrait> {
        services: BTreeSet<&'static str>,
        remotes: BTreeSet<String>,
        root_remote: Option<DirectoryProxy>,
        connections: Arc<Mutex<Vec<Arc<ConnectionState>>>>,
        handlers: Vec<(&'static str, legacy_mount_root::ServiceConnector)>,
        // Raw channels handed over by the zxrio serving thread, tagged with the
        // index of the builder that turns them into request streams. The stream
        // is built on the executor thread (poll_next), not here, because the real
        // fuchsia_async AsyncChannel binds to the creating thread's executor.
        channel_queue: Arc<ServiceQueue<(usize, zx::Channel)>>,
        builders: Vec<Box<dyn Fn(zx::Channel) -> ServiceObjTy::Output + Send + Sync>>,
        service_mode: bool,
        served: bool,
        _service_obj: PhantomData<ServiceObjTy>,
    }

    #[derive(Clone)]
    pub struct UnmountCompleter {
        connections: Arc<Mutex<Vec<Arc<ConnectionState>>>>,
    }

    struct ConnectionState {
        closed: AtomicBool,
        unmount_requested: AtomicBool,
        unmount_complete: Mutex<Option<mpsc::Sender<zx::Status>>>,
        waker: Mutex<Option<Waker>>,
    }

    impl ConnectionState {
        fn new(unmount_complete: mpsc::Sender<zx::Status>) -> Self {
            Self {
                closed: AtomicBool::new(false),
                unmount_requested: AtomicBool::new(false),
                unmount_complete: Mutex::new(Some(unmount_complete)),
                waker: Mutex::new(None),
            }
        }

        fn close(&self) {
            self.closed.store(true, Ordering::SeqCst);
            self.wake();
        }

        fn request_unmount(&self) {
            self.unmount_requested.store(true, Ordering::SeqCst);
            self.wake();
        }

        fn complete_unmount(&self, status: zx::Status) {
            if let Some(sender) = self.unmount_complete.lock().unwrap().take() {
                let _ = sender.send(status);
            }
        }

        fn wake(&self) {
            if let Some(waker) = self.waker.lock().unwrap().take() {
                waker.wake();
            }
        }

        fn is_closed(&self) -> bool {
            self.closed.load(Ordering::SeqCst)
        }

        fn is_unmount_requested(&self) -> bool {
            self.unmount_requested.load(Ordering::SeqCst)
        }

        fn set_waker(&self, waker: &Waker) {
            *self.waker.lock().unwrap() = Some(waker.clone());
        }
    }

    pub struct ServiceFsDir<'a, ServiceObjTy: ServiceObjTrait> {
        fs: &'a mut ServiceFs<ServiceObjTy>,
        path: String,
    }

    impl<Output> ServiceFs<ServiceObj<Output>> {
        pub fn new() -> Self {
            Self {
                services: BTreeSet::new(),
                remotes: BTreeSet::new(),
                root_remote: None,
                connections: Arc::new(Mutex::new(Vec::new())),
                handlers: Vec::new(),
                channel_queue: Arc::new(ServiceQueue::new()),
                builders: Vec::new(),
                service_mode: false,
                served: false,
                _service_obj: PhantomData,
            }
        }
    }

    impl<ServiceObjTy: ServiceObjTrait> ServiceFs<ServiceObjTy> {
        pub fn add_remote(
            &mut self,
            name: impl Into<String>,
            proxy: DirectoryProxy,
        ) {
            let name = name.into();
            if name == "root" {
                self.root_remote = Some(proxy);
            }
            self.remotes.insert(name);
        }

        pub fn dir<'a>(
            &'a mut self,
            path: impl Into<String>,
        ) -> ServiceFsDir<'a, ServiceObjTy> {
            ServiceFsDir { fs: self, path: path.into() }
        }

        pub fn serve_connection(
            &mut self,
            outgoing_chan: zx::Channel,
        ) -> Result<(), fidl::Error> {
            let (unmount_complete, unmount_wait) = mpsc::channel();
            let state = Arc::new(ConnectionState::new(unmount_complete));
            let thread_state = state.clone();
            let unmount_state = state.clone();
            // Hand the serving thread the raw root channel rather than a proxy. A
            // real (v2) fuchsia_async proxy binds to the executor of the thread that
            // created it, so the proxy must be built on the serving thread; recover
            // the underlying channel here and rewrap it there.
            let root_remote_channel = self.root_remote.take().map(|proxy| {
                proxy
                    .into_channel()
                    .expect("mount root proxy has outstanding clones")
                    .into_zx_channel()
            });
            std::thread::spawn(move || {
                let on_unmount = move || {
                    unmount_state.request_unmount();
                    unmount_wait.recv().unwrap_or(zx::Status::PEER_CLOSED)
                };
                let result = match root_remote_channel {
                    Some(root_channel) => {
                        legacy_mount_root::serve_mount_root_with_root_and_unmount(
                            outgoing_chan,
                            root_channel,
                            on_unmount,
                        )
                    }
                    None => legacy_mount_root::serve_mount_root_with_unmount(
                        outgoing_chan,
                        on_unmount,
                    ),
                };
                let _ = result;
                thread_state.close();
            });
            self.connections.lock().unwrap().push(state);
            self.served = true;
            Ok(())
        }

        pub fn take_and_serve_directory_handle(
            &mut self,
        ) -> Result<&mut Self, MissingStartupHandle> {
            let startup = fuchsia_runtime::take_startup_handle(
                fuchsia_runtime::HandleType::DirectoryRequest,
            )
            .ok_or(MissingStartupHandle)?;
            self.serve_service_connection(zx::Channel::from_handle(startup));
            Ok(self)
        }

        fn serve_service_connection(&mut self, channel: zx::Channel) {
            let services = legacy_mount_root::ServiceDir::new(
                std::mem::take(&mut self.handlers)
                    .into_iter()
                    .map(|(name, connector)| (name.to_string(), connector))
                    .collect(),
            );
            let services = Arc::new(services);
            std::thread::spawn(move || {
                let _ = legacy_mount_root::serve_service_dir(channel, services);
            });
            self.service_mode = true;
            self.served = true;
        }

        pub fn service_names(&self) -> Vec<&'static str> {
            self.services.iter().cloned().collect()
        }

        pub fn remote_names(&self) -> Vec<String> {
            self.remotes.iter().cloned().collect()
        }

        pub fn unmount_completer(&self) -> UnmountCompleter {
            UnmountCompleter { connections: self.connections.clone() }
        }
    }

    impl UnmountCompleter {
        pub fn complete(&self, status: zx::Status) {
            for connection in self.connections.lock().unwrap().iter() {
                connection.complete_unmount(status);
            }
        }
    }

    impl<ServiceObjTy: ServiceObjTrait> Unpin for ServiceFs<ServiceObjTy> {}

    impl<'a, ServiceObjTy: ServiceObjTrait> ServiceFsDir<'a, ServiceObjTy> {
        pub fn add_fidl_service<F, RS>(&mut self, service: F) -> &mut Self
        where
            F: Fn(RS) -> ServiceObjTy::Output + Send + Sync + 'static,
            RS: RequestStream,
            RS::Protocol: DiscoverableProtocolMarker,
            ServiceObjTy::Output: Send + 'static,
        {
            let _ = &self.path;
            let name = RS::Protocol::PROTOCOL_NAME;
            self.fs.services.insert(name);
            // The builder runs on the executor thread (poll_next): it wraps the
            // channel in a real fuchsia_async AsyncChannel and hands the request
            // stream to the user's service function.
            let index = self.fs.builders.len();
            self.fs.builders.push(Box::new(move |channel: zx::Channel| {
                let async_channel = fidl::AsyncChannel::from_channel(channel)
                    .expect("binding a channel requires the local fuchsia_async executor");
                service(RS::from_channel(async_channel))
            }));
            // The connector runs on the zxrio serving thread, which has no
            // executor, so it only enqueues the raw channel for poll_next.
            let channel_queue = self.fs.channel_queue.clone();
            let connector: legacy_mount_root::ServiceConnector =
                Box::new(move |channel: zx::Channel| channel_queue.push((index, channel)));
            self.fs.handlers.push((name, connector));
            self
        }
    }

    impl<ServiceObjTy: ServiceObjTrait> Stream for ServiceFs<ServiceObjTy> {
        type Item = ServiceObjTy::Output;

        fn poll_next(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Option<Self::Item>> {
            let this = self.as_mut().get_mut();
            // Service mode: yield request streams from incoming connections and
            // stay pending otherwise; the device daemon runs for the process
            // lifetime rather than ending when connections drain.
            if let Some((index, channel)) = this.channel_queue.pop() {
                // Build the request stream here, on the executor thread, so the
                // real fuchsia_async AsyncChannel registers with this executor
                // (the one that then polls the returned stream).
                let output = (this.builders[index])(channel);
                return Poll::Ready(Some(output));
            }
            if this.service_mode {
                // Register the waker before the final queue check to avoid a
                // lost wakeup. A push() landing between the pop above and this
                // set_waker would otherwise enqueue an item and take a still
                // empty waker slot, leaving the stream pending forever. Re-check
                // the queue after registering so such a push is observed here.
                this.channel_queue.set_waker(cx.waker());
                if let Some((index, channel)) = this.channel_queue.pop() {
                    let output = (this.builders[index])(channel);
                    return Poll::Ready(Some(output));
                }
                return Poll::Pending;
            }
            let mut connections = this.connections.lock().unwrap();
            connections.retain(|connection| !connection.is_closed());
            let all_connections_ended = connections
                .iter()
                .all(|connection| connection.is_closed() || connection.is_unmount_requested());
            if this.served && all_connections_ended {
                return Poll::Ready(None);
            }
            for connection in connections.iter() {
                connection.set_waker(cx.waker());
            }
            Poll::Pending
        }
    }
}
