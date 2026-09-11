// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The `EnclosedGuest` customization trait, concrete guest types, and the
//! `GuestInstance` runner. Rust mirror of F31 `enclosed_guest.{h,cc}`, launching
//! guests through `fuchsia.virtualization.GuestManager.Launch` as upstream does.

use crate::guest_console::GuestConsole;
use crate::openddk_manager::{OpenDdkGuestController, OpenDdkGuestManager, OpenDdkGuestStatus};
use crate::openddk_vsock::OpenDdkHostVsockEndpoint;
use anyhow::{anyhow, Context, Error};
use fidl::endpoints::{create_endpoints, create_proxy, ClientEnd, ServerEnd};
use fidl_fuchsia_io::FileMarker;
use fidl_fuchsia_virtualization::{
    BlockFormat, BlockMode, BlockSpec, GuestConfig, GuestError, GuestManagerMarker,
    GuestManagerProxy, GuestMarker, GuestProxy, GuestStatus, HostVsockEndpointMarker,
    HostVsockEndpointProxy, KernelType, DEFAULT_GUEST_CID,
};
use fuchsia_async as fasync;
use fuchsia_component::client::connect_to_protocol;
use fuchsia_fs::file;
use fuchsia_zircon as zx;
use std::time::{Duration, Instant};

/// Which kernel a guest runs (mirrors F31 `GuestKernel`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuestKernel {
    Zircon,
    Linux,
}

/// The kernel image and optional ramdisk for a guest, as `fuchsia.io.File`
/// handles, merged into the launch `GuestConfig` by [`GuestInstance::start`].
pub struct KernelFiles {
    pub kernel_type: KernelType,
    pub kernel: ClientEnd<FileMarker>,
    pub ramdisk: Option<ClientEnd<FileMarker>>,
}

/// Opens `path` from the component namespace as a read-only `fuchsia.io.File`,
/// the handle form `GuestConfig` carries for kernels, ramdisks and block
/// devices.
fn open_file(path: &str) -> Result<ClientEnd<FileMarker>, Error> {
    let (client, server) = fidl::Channel::create().map_err(|e| anyhow!("create channel: {}", e))?;
    file::open_readonly_in_namespace(path, ServerEnd::<FileMarker>::new(server))
        .with_context(|| format!("open {}", path))?;
    Ok(ClientEnd::<FileMarker>::new(client))
}

/// Per-kernel customization surface — the Rust mirror of F31's `EnclosedGuest`
/// virtual methods. Implement for each guest type; the generic [`GuestInstance`]
/// supplies the launch/console machinery so this trait stays free of async and
/// of the transport, keeping the framework extensible beyond any one device.
pub trait EnclosedGuest {
    /// The `GuestConfig` used to launch this guest (F31 `BuildLaunchInfo`). Built
    /// fresh on each call so resource fields (handles) are never aliased.
    ///
    /// Every guest here asks for a vsock device. Upstream gets that from the
    /// guest package, whose config the manager merges into the caller's, so its
    /// harness says nothing about vsock and only the block tests turn it off.
    /// The packages here answer the same way, but only for the vmm the open-ddk
    /// manager launches: the modern path configures the vmm entirely from this
    /// table, with no package config behind it, so a guest that wants the device
    /// on both paths has to say so.
    fn guest_config(&self) -> GuestConfig;

    /// Block devices to attach to the guest. Opened fresh on each call, which
    /// may perform namespace I/O (hence `Result`); the handle-bearing specs are
    /// kept out of the infallible [`guest_config`] and merged in by
    /// [`GuestInstance::start`]. Defaults to none.
    fn block_devices(&self) -> Result<Vec<BlockSpec>, Error> {
        Ok(Vec::new())
    }

    /// The kernel image (and optional ramdisk) to boot. Opened fresh on each
    /// call (namespace I/O, hence `Result`); like [`block_devices`] the
    /// handle-bearing fields are kept out of the infallible [`guest_config`] and
    /// merged in by [`GuestInstance::start`]. Defaults to none, which yields a
    /// control-path smoke that never boots a kernel.
    fn kernel_files(&self) -> Result<Option<KernelFiles>, Error> {
        Ok(None)
    }

    /// The kernel this guest runs.
    fn guest_kernel(&self) -> GuestKernel;

    /// The vmid of the open-ddk manager's configuration entry this guest maps
    /// onto, from `//garnet/bin/guest/guest_manager/data/guest_manager.pb.txt`.
    /// That client names a guest by vmid, so the default is the entry booting
    /// the same kernel; a guest wanting another of that entry's settings
    /// overrides this with the entry that carries them.
    fn openddk_vmid(&self) -> i8 {
        match self.guest_kernel() {
            GuestKernel::Zircon => 1,
            GuestKernel::Linux => 2,
        }
    }

    /// Shell prompt used to synchronize console reads (F31 `ShellPrompt`).
    fn shell_prompt(&self) -> &'static str;

    /// Command that runs the named test util with `argv` inside the guest
    /// (F31 `GetTestUtilCommand`).
    ///
    /// A Linux guest runs toybox's built-in shell, which splits the line on
    /// whitespace and execs it, honouring no quotes, `;` or `$?`. An argument
    /// containing a space therefore cannot be passed at all; give the utility a
    /// default instead.
    fn test_util_command(&self, util: &str, argv: &[&str]) -> Vec<String>;
}

/// Where a Zircon guest keeps its test utilities.
const ZIRCON_TEST_UTIL_DIR: &str = "/test";

/// A Zircon guest. Holds launch parameters; `guest_config` builds a fresh table.
pub struct ZirconGuest {
    cpus: u8,
    guest_memory: u64,
}

impl ZirconGuest {
    pub fn new() -> ZirconGuest {
        ZirconGuest { cpus: 1, guest_memory: 256 << 20 }
    }

    /// Overrides guest memory in bytes (builder style). Control-path smokes that
    /// never boot a kernel use a tiny value so the nested guest's committed
    /// guest-physical memory does not exhaust the emulated target under TCG.
    pub fn with_memory(mut self, bytes: u64) -> ZirconGuest {
        self.guest_memory = bytes;
        self
    }
}

/// The `zircon_guest` package's kernel image and ramdisk, reachable via pkgfs
/// (the harness component's sandbox grants `packages/zircon_guest/0`). Built by
/// `//garnet/bin/guest/pkg/zircon_guest`.
const ZIRCON_KERNEL_PATH: &str = "/pkgfs/packages/zircon_guest/0/data/kernel";
const ZIRCON_RAMDISK_PATH: &str = "/pkgfs/packages/zircon_guest/0/data/ramdisk";

/// Kernel command line for the `zircon_guest` image. Mirrors the `cmdline` in
/// `//garnet/bin/guest/pkg/zircon_guest`: it routes the guest console to the
/// virtio-console device, which the vmm bridges to the GuestController serial
/// socket the harness reads. Without it the guest console goes to the legacy
/// UART (host stdout) and never reaches `get_console()`.
const ZIRCON_CMDLINE: &str = "TERM=uart console.path=/dev/class/console/virtio-console";

impl EnclosedGuest for ZirconGuest {
    fn guest_config(&self) -> GuestConfig {
        GuestConfig {
            cpus: Some(self.cpus),
            guest_memory: Some(self.guest_memory),
            cmdline: Some(ZIRCON_CMDLINE.to_string()),
            virtio_vsock: Some(true),
            ..GuestConfig::EMPTY
        }
    }
    fn kernel_files(&self) -> Result<Option<KernelFiles>, Error> {
        Ok(Some(KernelFiles {
            kernel_type: KernelType::Zircon,
            kernel: open_file(ZIRCON_KERNEL_PATH)?,
            ramdisk: Some(open_file(ZIRCON_RAMDISK_PATH)?),
        }))
    }
    fn guest_kernel(&self) -> GuestKernel {
        GuestKernel::Zircon
    }
    fn shell_prompt(&self) -> &'static str {
        "$ "
    }
    fn test_util_command(&self, util: &str, argv: &[&str]) -> Vec<String> {
        let mut cmd = vec![format!("{}/{}", ZIRCON_TEST_UTIL_DIR, util)];
        cmd.extend(argv.iter().map(|arg| arg.to_string()));
        cmd
    }
}

/// A Linux guest, backed by the `linux_guest` package: the machina-tuned Linux
/// kernel (arm64 `Image`), a toybox initramfs, and the packaged ext2 root
/// filesystem attached as a block device. The package's static PID 1 (init.c)
/// reports readiness and block-device presence on the console, which the harness
/// synchronizes on instead of a shell prompt.
pub struct LinuxGuest {
    cpus: u8,
    guest_memory: u64,
    legacy_vsock: bool,
}

impl LinuxGuest {
    pub fn new() -> LinuxGuest {
        LinuxGuest { cpus: 1, guest_memory: 512 << 20, legacy_vsock: false }
    }

    /// Overrides guest memory in bytes (builder style).
    pub fn with_memory(mut self, bytes: u64) -> LinuxGuest {
        self.guest_memory = bytes;
        self
    }

    /// Asks for the in-process vsock device instead of the out-of-process one
    /// (builder style). Which device a guest gets is a property of the open-ddk
    /// manager's guest table rather than of a launch parameter, so this selects
    /// the table entry that names the in-process device and has no effect on the
    /// modern backend.
    pub fn with_legacy_vsock(mut self) -> LinuxGuest {
        self.legacy_vsock = true;
        self
    }
}

/// The `linux_guest` package's kernel image and toybox initramfs, reachable via
/// pkgfs. Built by `//garnet/bin/guest/pkg/linux_guest` (guest_package.gni names
/// the linux Image `data/kernel` and the initrd `data/ramdisk`).
const LINUX_KERNEL_PATH: &str = "/pkgfs/packages/linux_guest/0/data/kernel";
const LINUX_RAMDISK_PATH: &str = "/pkgfs/packages/linux_guest/0/data/ramdisk";

/// The `linux_guest` package's ext2 root-filesystem image (guest_package.gni
/// names it `data/filesystem.img`, matching `disk_name` in the package). Attached
/// as a block device; the guest exposes it as `/dev/vda`.
const LINUX_DISK_PATH: &str = "/pkgfs/packages/linux_guest/0/data/filesystem.img";
/// Block-device id for the linux_guest disk; the vmm references it by path
/// `/guest/data/<id>` (see `vmm_lifecycle_shim::config`).
const LINUX_BLOCK_ID: &str = "filesystem.img";

/// Where the guest's init mounts the utility image.
const LINUX_TEST_UTIL_DIR: &str = "/test_utils";

/// The test utilities, built by
/// `//garnet/bin/guest/pkg/linux_guest:test_utils` and delivered on their own
/// read-only disk rather than baked into the base initramfs.
///
/// Every Linux guest carries them, as upstream's do -- its debian_guest package
/// attaches an extras image unconditionally and its Termina guest does the same
/// in BuildLaunchInfo -- so a test names the utility it wants, never the image.
const LINUX_TEST_UTILS_PATH: &str = "/pkgfs/packages/linux_guest/0/data/test_utils.romfs";
const LINUX_TEST_UTILS_BLOCK_ID: &str = "test_utils.romfs";

/// Kernel command line for the `linux_guest` image. Routes the console to the
/// virtio-console (hvc0), which the vmm bridges to the GuestController serial the
/// harness reads; `earlycon` covers the boot before hvc0 comes up.
const LINUX_CMDLINE: &str = "earlycon=pl011,0xfff32000 console=hvc0 keep_bootcon";

impl EnclosedGuest for LinuxGuest {
    fn guest_config(&self) -> GuestConfig {
        GuestConfig {
            cpus: Some(self.cpus),
            guest_memory: Some(self.guest_memory),
            cmdline: Some(LINUX_CMDLINE.to_string()),
            virtio_vsock: Some(true),
            ..GuestConfig::EMPTY
        }
    }
    fn block_devices(&self) -> Result<Vec<BlockSpec>, Error> {
        // Attach the packaged root filesystem so the guest exposes it at /dev/vda,
        // exercising the shim's File-backed block delivery. VolatileWrite overrides
        // the packaged block mode to give the guest a writable in-memory overlay
        // over the read-only backing image, so a mutable rootfs boots without
        // persisting to or disturbing the packaged image.
        let mut blocks = vec![BlockSpec {
            id: LINUX_BLOCK_ID.to_string(),
            mode: BlockMode::VolatileWrite,
            format: BlockFormat::File(open_file(LINUX_DISK_PATH)?),
        }];
        // /dev/vdb: the read-only utility romfs, which the guest's init mounts
        // at LINUX_TEST_UTIL_DIR and the host runs a utility from.
        blocks.push(BlockSpec {
            id: LINUX_TEST_UTILS_BLOCK_ID.to_string(),
            mode: BlockMode::ReadOnly,
            format: BlockFormat::File(open_file(LINUX_TEST_UTILS_PATH)?),
        });
        Ok(blocks)
    }
    fn kernel_files(&self) -> Result<Option<KernelFiles>, Error> {
        Ok(Some(KernelFiles {
            kernel_type: KernelType::Linux,
            kernel: open_file(LINUX_KERNEL_PATH)?,
            ramdisk: Some(open_file(LINUX_RAMDISK_PATH)?),
        }))
    }
    fn guest_kernel(&self) -> GuestKernel {
        GuestKernel::Linux
    }
    fn openddk_vmid(&self) -> i8 {
        // The "linux-legacy-vsock" entry boots the same kernel as the plain
        // Linux one and names the in-process vsock device.
        if self.legacy_vsock {
            3
        } else {
            2
        }
    }
    fn shell_prompt(&self) -> &'static str {
        "# "
    }
    fn test_util_command(&self, util: &str, argv: &[&str]) -> Vec<String> {
        let mut cmd = vec![format!("{}/{}", LINUX_TEST_UTIL_DIR, util)];
        cmd.extend(argv.iter().map(|arg| arg.to_string()));
        cmd
    }
}

/// Which guest management stack a test drives.
///
/// The two managers are different products, not two builds of one: the modern
/// one takes a `GuestConfig` from the client on every launch, while the open-ddk
/// one owns a table of guest configurations and lets the client name an entry.
/// A test therefore gets the same console and vsock surface from either, but
/// only the modern backend honours the launch parameters an [`EnclosedGuest`]
/// carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuestBackendKind {
    /// `fuchsia.virtualization.GuestManager`, served by `guest_manager_rs` on
    /// the modern wire.
    Modern,
    /// `virtualization.GuestManager`, served by the ported open-ddk C++
    /// `guest_manager` on the old wire.
    OpenDdk,
}

/// Every management stack a guest test covers, in the order it runs them.
///
/// The two managers reach the same vmm, the same devices and the same guest, but
/// each owns the launch, the control channel and the teardown for the guests it
/// starts. A scenario that passes on one is therefore no evidence for the other,
/// which is why every guest test runs against both rather than picking one.
pub const ALL_BACKENDS: [GuestBackendKind; 2] =
    [GuestBackendKind::Modern, GuestBackendKind::OpenDdk];

/// The live connection to whichever manager launched the guest, and the
/// per-guest control channel it handed back.
///
/// An enum rather than a trait object: `#[async_trait]` is unavailable to a
/// consumed library crate in this tree, and hand-writing the boxed-future trait
/// would buy nothing over matching on two known backends.
enum Backend {
    Modern { manager: GuestManagerProxy, guest: GuestProxy },
    OpenDdk { manager: OpenDdkGuestManager, controller: OpenDdkGuestController, vmid: i8 },
}

/// A running guest under test — the Rust mirror of an F31 `EnclosedGuest`
/// instance plus the `GuestTest` surface. Created via [`GuestInstance::start`]
/// or [`GuestInstance::start_with`].
///
/// `GuestManager.Launch` binds the `Guest` control channel to the vmm and returns
/// once the guest has started; the manager owns the vmm's run lifecycle. The
/// harness watches the bound `Guest` channel for peer-closed to detect a vmm that
/// dies, so a guest that never comes up cannot hang a test.
pub struct GuestInstance {
    backend: Backend,
    guest_cid: u32,
    kernel: GuestKernel,
}

impl GuestInstance {
    /// Launches `guest_type` on the modern manager and returns the running
    /// instance. Mirrors F31 `EnclosedGuest::Start` -> `LaunchInternal`.
    pub async fn start<G: EnclosedGuest>(guest_type: &G) -> Result<GuestInstance, Error> {
        GuestInstance::start_with(GuestBackendKind::Modern, guest_type).await
    }

    /// Launches `guest_type` on the named manager.
    pub async fn start_with<G: EnclosedGuest>(
        backend: GuestBackendKind,
        guest_type: &G,
    ) -> Result<GuestInstance, Error> {
        let backend = match backend {
            GuestBackendKind::Modern => GuestInstance::launch_modern(guest_type).await?,
            GuestBackendKind::OpenDdk => GuestInstance::launch_openddk(guest_type).await?,
        };
        Ok(GuestInstance {
            backend,
            guest_cid: DEFAULT_GUEST_CID,
            kernel: guest_type.guest_kernel(),
        })
    }

    /// Drives the `fuchsia.virtualization.GuestManager.Launch` control path
    /// served by `guest_manager_rs`, which creates the vmm and binds the `Guest`
    /// control channel returned here.
    async fn launch_modern<G: EnclosedGuest>(guest_type: &G) -> Result<Backend, Error> {
        let manager =
            connect_to_protocol::<GuestManagerMarker>().context("connect to GuestManager")?;

        // A guest outlives the client that launched it: the manager owns the vmm,
        // so a client may disconnect and reconnect without disturbing it, and only
        // an explicit stop returns the manager to idle. Sequential guest tests
        // share one `guest_manager_rs`, so a test that fails before its own
        // teardown leaves its guest running and every later `Launch` is rejected
        // with `AlreadyRunning`. These binaries build with `-Zpanic_abort_tests`,
        // so a failing test aborts without unwinding and cannot clean up after
        // itself. Stop whatever is still running first; `ForceShutdown` responds
        // immediately when no guest is started.
        manager
            .force_shutdown()
            .await
            .context("ForceShutdown to return the manager to idle before Launch")?;

        let mut config = guest_type.guest_config();
        let blocks = guest_type.block_devices().context("build block devices")?;
        if !blocks.is_empty() {
            config.block_devices = Some(blocks);
        }
        if let Some(kernel) = guest_type.kernel_files().context("open kernel files")? {
            config.kernel_type = Some(kernel.kernel_type);
            config.kernel = Some(kernel.kernel);
            config.ramdisk = kernel.ramdisk;
        }

        // Launch binds `guest_server` to the vmm and returns once the guest has
        // started; the manager holds the vmm's Run future internally.
        let (guest, guest_server) = create_proxy::<GuestMarker>()?;
        manager
            .launch(config, guest_server)
            .await
            .context("Launch FIDL call")?
            .map_err(|err| anyhow!("Launch returned {:?}", err))?;

        Ok(Backend::Modern { manager, guest })
    }

    /// Drives the ported open-ddk manager: `Launch(vmid)` starts the guest its
    /// configuration table describes and returns once the vmm is serving, then
    /// `Connect(vmid)` binds the per-guest `GuestController`.
    ///
    /// The launch parameters an [`EnclosedGuest`] carries — memory, kernel
    /// command line, kernel image, block devices — are the manager's to choose
    /// here, so everything but the kernel selection is ignored. That is the
    /// interface, not a gap in the client: `Launch` takes only a vmid.
    async fn launch_openddk<G: EnclosedGuest>(guest_type: &G) -> Result<Backend, Error> {
        let manager = OpenDdkGuestManager::connect().context("connect to GuestManager")?;
        let vmid = guest_type.openddk_vmid();

        // As on the modern backend, the manager keeps a guest running past the
        // client that launched it, so return it to idle first.
        manager
            .force_shutdown(vmid)
            .await
            .context("ForceShutdown to return the manager to idle before Launch")?;
        manager.launch(vmid).await.context("Launch")?;
        let controller = manager.connect_controller(vmid).await.context("Connect")?;

        Ok(Backend::OpenDdk { manager, controller, vmid })
    }

    /// The guest's vsock context id.
    pub fn guest_cid(&self) -> u32 {
        self.guest_cid
    }

    /// The guest's kernel type.
    pub fn guest_kernel(&self) -> GuestKernel {
        self.kernel
    }

    /// Obtains the guest console for command execution. A vmm that never serves
    /// the console is bounded by the caller's timeout (each call site wraps this
    /// in `on_timeout`); if the vmm dies and closes the control channel,
    /// `GetConsole` returns a transport error rather than hanging.
    pub async fn console(&mut self) -> Result<GuestConsole, Error> {
        let socket = match &self.backend {
            Backend::Modern { guest, .. } => guest
                .get_console()
                .await
                .context("GetConsole FIDL call")?
                .map_err(|err| anyhow!("GetConsole returned {:?}", err))?,
            Backend::OpenDdk { controller, .. } => {
                controller.get_console().await.context("GetConsole FIDL call")?
            }
        };
        GuestConsole::new(socket)
    }

    /// Connects to the guest's `HostVsockEndpoint`, used to register host
    /// listeners and initiate host-to-guest vsock connections. The endpoint is
    /// served by the out-of-process vsock device and routed through the guest's
    /// control channel.
    pub async fn get_host_vsock_endpoint(&self) -> Result<HostVsockEndpointProxy, Error> {
        let (endpoint, server) = create_proxy::<HostVsockEndpointMarker>()?;
        self.route_host_vsock_endpoint(server.into_channel()).await?;
        Ok(endpoint)
    }

    /// The same endpoint, handed back unbound as a `ClientEnd`.
    ///
    /// A proxy binds to whichever executor created it, so a caller that runs the
    /// endpoint on an executor of its own -- the zenoh vsock link does, on a
    /// thread it owns -- has to build the proxy there rather than receive one
    /// built here.
    pub async fn get_host_vsock_endpoint_client(
        &self,
    ) -> Result<ClientEnd<HostVsockEndpointMarker>, Error> {
        let (client, server) = create_endpoints::<HostVsockEndpointMarker>()?;
        self.route_host_vsock_endpoint(server.into_channel()).await?;
        Ok(client)
    }

    /// The in-process vsock device's endpoint, which speaks the old wire and
    /// has no `Connect` (see `openddk_vsock`). A guest gets that device by
    /// naming it in the open-ddk manager's guest table, so the endpoint is
    /// reachable on that backend only.
    pub async fn get_openddk_host_vsock_endpoint(
        &self,
    ) -> Result<OpenDdkHostVsockEndpoint, Error> {
        match &self.backend {
            Backend::OpenDdk { .. } => (),
            Backend::Modern { .. } => {
                return Err(anyhow!(
                    "the in-process vsock device is selected by the open-ddk manager's guest table"
                ))
            }
        }
        let (client, server) = zx::Channel::create()?;
        self.route_host_vsock_endpoint(server.into()).await?;
        OpenDdkHostVsockEndpoint::new(client)
    }

    /// Asks the guest's control channel to route `server` to the vsock device's
    /// endpoint. The request channel is forwarded verbatim to whichever device
    /// the vmm built, so what the caller binds to it has to match that device's
    /// wire: the out-of-process device serves the modern endpoint and the
    /// in-process one the old-wire endpoint.
    async fn route_host_vsock_endpoint(&self, server: fidl::Channel) -> Result<(), Error> {
        match &self.backend {
            Backend::Modern { guest, .. } => {
                guest
                    .get_host_vsock_endpoint(ServerEnd::<HostVsockEndpointMarker>::new(server))
                    .await
                    .context("GetHostVsockEndpoint FIDL call")?
                    .map_err(|err| anyhow!("GetHostVsockEndpoint returned {:?}", err))?;
            }
            Backend::OpenDdk { controller, .. } => {
                // One-way on this interface, so a routing failure surfaces as
                // the endpoint channel being closed rather than as an error
                // here.
                controller
                    .get_host_vsock_endpoint(server)
                    .await
                    .context("GetHostVsockEndpoint FIDL call")?;
            }
        }
        Ok(())
    }

    /// Waits for the manager to report the guest stopped, and returns the reason
    /// it recorded -- `None` when the guest stopped without one, as a guest that
    /// powers itself off does.
    ///
    /// The manager learns that a guest stopped when its `GuestLifecycle.Run` call
    /// answers, which is not observable from here, so the status is polled. The
    /// caller bounds the wait with its own timeout.
    ///
    /// The open-ddk manager reports status over `GuestManager.Show`, which the
    /// hand-written client in `openddk_manager` does not decode yet, so this is
    /// available on the modern backend only.
    pub async fn wait_until_stopped(&self) -> Result<Option<GuestError>, Error> {
        loop {
            match &self.backend {
                Backend::Modern { manager, .. } => {
                    let info = manager.get_info().await.context("GetInfo FIDL call")?;
                    if info.guest_status == Some(GuestStatus::Stopped) {
                        return Ok(info.stop_error);
                    }
                }
                Backend::OpenDdk { manager, vmid, .. } => {
                    // The old-wire GuestInfo carries a status and no stop reason,
                    // so this backend can report that a guest stopped but not why.
                    if manager.status(*vmid).await.context("Show FIDL call")?
                        == OpenDdkGuestStatus::Stopped
                    {
                        return Ok(None);
                    }
                }
            }
            fasync::Timer::new(Instant::now() + Duration::from_millis(100)).await;
        }
    }

    /// Waits for the manager to have relaunched the guest, rebinds the control
    /// channel to the new one, and returns its console.
    ///
    /// Only the open-ddk manager relaunches a guest: the vmm reports a guest
    /// that reset itself as `REBOOT_REQUIRED`, which that manager answers by
    /// launching the same configuration again. The modern manager records the
    /// stop and waits for a client to launch the next guest, so there is nothing
    /// to wait for there and this is an error.
    ///
    /// The vmm destroys the stopped guest before it tells its manager, so a
    /// client whose console has just closed can be ahead of the relaunch and be
    /// told there is no guest to bind. Retrying until `Connect` succeeds is what
    /// orders this rather than timing it: the vmm answers a bind on the same
    /// dispatch loop that destroys the old guest and creates its replacement, so
    /// the answer comes from one side of that or the other and never from the
    /// middle.
    pub async fn wait_for_relaunched_guest(&mut self) -> Result<GuestConsole, Error> {
        let vmid = match &self.backend {
            Backend::OpenDdk { vmid, .. } => *vmid,
            Backend::Modern { .. } => {
                return Err(anyhow!("the modern manager does not relaunch a guest"))
            }
        };
        let controller = loop {
            let manager = match &self.backend {
                Backend::OpenDdk { manager, .. } => manager,
                Backend::Modern { .. } => unreachable!("checked above"),
            };
            if let Ok(controller) = manager.connect_controller(vmid).await {
                break controller;
            }
            fasync::Timer::new(Instant::now() + Duration::from_millis(100)).await;
        };
        let socket = controller.get_console().await.context("GetConsole FIDL call")?;
        match &mut self.backend {
            Backend::OpenDdk { controller: bound, .. } => *bound = controller,
            Backend::Modern { .. } => unreachable!("checked above"),
        }
        GuestConsole::new(socket)
    }

    /// Stops the guest. `GuestManager.ForceShutdown` tells the vmm to stop and
    /// returns once shutdown completes (F31 `EnclosedGuest` teardown).
    pub async fn stop(self) -> Result<(), Error> {
        match &self.backend {
            Backend::Modern { manager, .. } => {
                manager.force_shutdown().await.context("ForceShutdown FIDL call")?;
            }
            Backend::OpenDdk { manager, vmid, .. } => {
                manager.force_shutdown(*vmid).await.context("ForceShutdown FIDL call")?;
            }
        }
        Ok(())
    }
}
