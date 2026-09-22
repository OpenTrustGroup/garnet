// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The `EnclosedGuest` customization trait, concrete guest types, and the
//! `GuestInstance` runner. Rust mirror of F31 `enclosed_guest.{h,cc}`, launching
//! guests through the `GuestManager` this tree serves.

use crate::guest_console::GuestConsole;
use crate::openddk_manager::{OpenDdkGuestController, OpenDdkGuestManager, OpenDdkGuestStatus};
use crate::openddk_vsock::OpenDdkHostVsockEndpoint;
use anyhow::{anyhow, Context, Error};
use fidl::endpoints::{create_endpoints, create_proxy, ClientEnd};
use fidl_fuchsia_virtualization::{HostVsockEndpointMarker, HostVsockEndpointProxy};
use fuchsia_async as fasync;
use fuchsia_zircon as zx;
use std::time::{Duration, Instant};

/// The CID the open-ddk vmm gives the guest it starts.
///
/// The vmm serves `//garnet/public/lib/virtualization/fidl`, whose default guest
/// CID is this one, rather than the 3 that upstream's `fuchsia.virtualization`
/// names. A guest reached over the open-ddk manager therefore answers here.
const OPENDDK_GUEST_CID: u32 = 10;

/// The guest table entry the Linux guest tests use: tbox, the one guest the CI
/// image configures. It is not started at boot, so the first test to want it
/// launches it and every test after that attaches to the running guest.
///
/// It is the only entry these tests can use. The hypervisor knows exactly three
/// guests -- it maps a user vmid onto `Guest::VMID_SOS`, `VMID_ALPS` or
/// `VMID_TBOX` and indexes arrays of `MAX_VM_NUM` by the result -- and the CI
/// guest table gives only this one a Linux to boot under QEMU.
const OPENDDK_LINUX_VMID: i8 = 1;

/// A vmid the CI guest table does not carry, which is what a guest type that the
/// open-ddk manager cannot launch names. Every vmid the table does carry has a
/// guest behind it, so a guest type with no entry needs one that has none.
const OPENDDK_NO_VMID: i8 = -2;

/// How long a guest is given to reach the state a test can attach to.
const OPENDDK_RUNNING_TIMEOUT: Duration = Duration::from_secs(60);

/// Which kernel a guest runs (mirrors F31 `GuestKernel`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuestKernel {
    Zircon,
    Linux,
}

/// Per-kernel customization surface — the Rust mirror of F31's `EnclosedGuest`
/// virtual methods. Implement for each guest type; the generic [`GuestInstance`]
/// supplies the launch/console machinery so this trait stays free of async and
/// of the transport, keeping the framework extensible beyond any one device.
///
/// Upstream's guest types also describe the guest to launch -- memory, kernel
/// command line, kernel image, block devices -- because its manager takes that
/// description from the client. This tree's manager owns it (see
/// [`EnclosedGuest::openddk_vmid`]), so a guest type here names an entry in the
/// manager's table instead of building a configuration.
pub trait EnclosedGuest {
    /// The kernel this guest runs.
    fn guest_kernel(&self) -> GuestKernel;

    /// The vmid of the open-ddk manager's configuration entry this guest maps
    /// onto, from `//garnet/bin/guest_manager/data/guest_manager_ci.pb.txt`.
    /// That client names a guest by vmid, so the default is the entry booting
    /// the same kernel; a guest wanting another of that entry's settings
    /// overrides this with the entry that carries them.
    fn openddk_vmid(&self) -> i8 {
        match self.guest_kernel() {
            GuestKernel::Zircon => OPENDDK_NO_VMID,
            GuestKernel::Linux => OPENDDK_LINUX_VMID,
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

/// A Zircon guest: the manager's zircon entry, which boots the
/// `zircon_guest` package's kernel and ramdisk.
pub struct ZirconGuest;

impl ZirconGuest {
    pub fn new() -> ZirconGuest {
        ZirconGuest
    }
}

impl EnclosedGuest for ZirconGuest {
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
pub struct LinuxGuest;

impl LinuxGuest {
    pub fn new() -> LinuxGuest {
        LinuxGuest
    }
}

/// Where the guest's init mounts the utility image.
///
/// The test utilities are built by the linux_arm64 toolchain and packed into a
/// read-only romfs image by `//garnet/bin/guest/sos:test_utils`, which the vmm
/// attaches as a block device to a guest whose configuration names one. They
/// are delivered that way rather than baked into the base initramfs, which is
/// one archive shared by every guest of every venue.
///
/// Every guest a test launches carries them, as upstream's do -- its
/// debian_guest package attaches an extras image unconditionally and its
/// Termina guest does the same in BuildLaunchInfo -- so a test names the
/// utility it wants, never the image.
const LINUX_TEST_UTIL_DIR: &str = "/test_utils";

impl EnclosedGuest for LinuxGuest {
    fn guest_kernel(&self) -> GuestKernel {
        GuestKernel::Linux
    }
    fn openddk_vmid(&self) -> i8 {
        OPENDDK_LINUX_VMID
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuestBackendKind {
    /// `virtualization.GuestManager`, served by the open-ddk C++
    /// `guest_manager` on the old wire.
    OpenDdk,
}

/// Every management stack a guest test covers, in the order it runs them.
///
/// A manager owns the launch, the control channel and the teardown for the
/// guests it starts, so a scenario that passes on one is no evidence for
/// another. That is why a guest test runs against every entry here rather than
/// picking one, even while this tree serves a single manager: listing a second
/// one is then a one-line change.
pub const ALL_BACKENDS: [GuestBackendKind; 1] = [GuestBackendKind::OpenDdk];

/// The live connection to the manager that launched the guest, and the
/// per-guest control channel it handed back.
///
/// An enum rather than a trait object: `#[async_trait]` is unavailable to a
/// consumed library crate in this tree, and hand-writing the boxed-future trait
/// would buy nothing over matching on a known backend.
enum Backend {
    OpenDdk { manager: OpenDdkGuestManager, controller: OpenDdkGuestController, vmid: i8 },
}

/// A running guest under test — the Rust mirror of an F31 `EnclosedGuest`
/// instance plus the `GuestTest` surface. Created via [`GuestInstance::start`]
/// or [`GuestInstance::start_with`].
///
/// `GuestManager.Launch` returns once the guest has started and `Connect` binds
/// the per-guest control channel; the manager owns the vmm's run lifecycle.
pub struct GuestInstance {
    backend: Backend,
    guest_cid: u32,
    kernel: GuestKernel,
}

impl GuestInstance {
    /// Launches `guest_type` on the first manager in [`ALL_BACKENDS`] and
    /// returns the running instance. Mirrors F31 `EnclosedGuest::Start` ->
    /// `LaunchInternal`.
    pub async fn start<G: EnclosedGuest>(guest_type: &G) -> Result<GuestInstance, Error> {
        GuestInstance::start_with(ALL_BACKENDS[0], guest_type).await
    }

    /// Launches `guest_type` on the named manager.
    pub async fn start_with<G: EnclosedGuest>(
        backend: GuestBackendKind,
        guest_type: &G,
    ) -> Result<GuestInstance, Error> {
        let (backend, guest_cid) = match backend {
            GuestBackendKind::OpenDdk => {
                (GuestInstance::launch_openddk(guest_type).await?, OPENDDK_GUEST_CID)
            }
        };
        Ok(GuestInstance { backend, guest_cid, kernel: guest_type.guest_kernel() })
    }

    /// Drives the ported open-ddk manager: `Launch(vmid)` starts the guest its
    /// configuration table describes and returns once the vmm is serving, then
    /// `Connect(vmid)` binds the per-guest `GuestController`.
    ///
    /// A guest's memory, kernel command line, kernel image and block devices are
    /// the manager's to choose here, so a guest type names a table entry rather
    /// than describing a guest. That is the interface, not a gap in the client:
    /// `Launch` takes only a vmid.
    async fn launch_openddk<G: EnclosedGuest>(guest_type: &G) -> Result<Backend, Error> {
        let manager = OpenDdkGuestManager::connect().context("connect to GuestManager")?;
        let vmid = guest_type.openddk_vmid();

        Self::wait_until_openddk_guest_running(&manager, vmid)
            .await
            .with_context(|| format!("vmid {} to be running", vmid))?;
        let controller = manager.connect_controller(vmid).await.context("Connect")?;

        Ok(Backend::OpenDdk { manager, controller, vmid })
    }

    /// Waits until the open-ddk manager reports the guest `vmid` names as
    /// running, launching it if nothing has.
    ///
    /// The guest is shared: the first test to want it launches it, every test
    /// after that attaches to the one already running, and none of them stops it.
    /// That is not a convenience: under QEMU the secure call the vmm makes as it
    /// destroys a guest -- `VM_DESTROYED`, for a VM that has actually run --
    /// never returns, so the vmm never finishes its destructor, the manager never
    /// sees the guest stop, and the cpu that made the call is lost to the rest of
    /// the suite.
    async fn wait_until_openddk_guest_running(
        manager: &OpenDdkGuestManager,
        vmid: i8,
    ) -> Result<(), Error> {
        let deadline = Instant::now() + OPENDDK_RUNNING_TIMEOUT;
        let mut launched = false;
        loop {
            let status = manager.status(vmid).await.context("Show FIDL call")?;
            match status {
                OpenDdkGuestStatus::Running => return Ok(()),
                // Nothing has launched this guest, or it has stopped and the
                // manager is waiting for a client to start it again.
                OpenDdkGuestStatus::NotStarted | OpenDdkGuestStatus::Stopped if !launched => {
                    manager.launch(vmid).await.context("Launch")?;
                    launched = true;
                }
                _ => {}
            }
            if Instant::now() >= deadline {
                return Err(anyhow!(
                    "vmid {} is {:?} {} seconds after the test asked for it",
                    vmid,
                    status,
                    OPENDDK_RUNNING_TIMEOUT.as_secs()
                ));
            }
            fasync::Timer::new(Instant::now() + Duration::from_millis(100)).await;
        }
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
    /// naming it in the manager's guest table.
    pub async fn get_openddk_host_vsock_endpoint(
        &self,
    ) -> Result<OpenDdkHostVsockEndpoint, Error> {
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

    /// Waits for the manager to report the guest stopped.
    ///
    /// The manager learns that a guest stopped when the vmm's `Run` call answers,
    /// which is not observable from here, so the status is polled. The caller
    /// bounds the wait with its own timeout.
    ///
    /// The old-wire `GuestInfo` the manager reports over `Show` carries a status
    /// and no stop reason, so this reports that a guest stopped but not why.
    pub async fn wait_until_stopped(&self) -> Result<(), Error> {
        loop {
            match &self.backend {
                Backend::OpenDdk { manager, vmid, .. } => {
                    if manager.status(*vmid).await.context("Show FIDL call")?
                        == OpenDdkGuestStatus::Stopped
                    {
                        return Ok(());
                    }
                }
            }
            fasync::Timer::new(Instant::now() + Duration::from_millis(100)).await;
        }
    }

    /// Waits for the manager to have relaunched the guest, rebinds the control
    /// channel to the new one, and returns its console.
    ///
    /// The manager relaunches a guest on its own: the vmm reports a guest that
    /// reset itself as `REBOOT_REQUIRED`, which the manager answers by launching
    /// the same configuration again.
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
        };
        let controller = loop {
            let manager = match &self.backend {
                Backend::OpenDdk { manager, .. } => manager,
            };
            if let Ok(controller) = manager.connect_controller(vmid).await {
                break controller;
            }
            fasync::Timer::new(Instant::now() + Duration::from_millis(100)).await;
        };
        let socket = controller.get_console().await.context("GetConsole FIDL call")?;
        match &mut self.backend {
            Backend::OpenDdk { controller: bound, .. } => *bound = controller,
        }
        GuestConsole::new(socket)
    }

    /// Stops the guest. `GuestManager.ForceShutdown` tells the vmm to stop and
    /// returns once shutdown completes (F31 `EnclosedGuest` teardown).
    ///
    /// A test that shares the guest with the tests run after it -- every Linux
    /// guest test here does -- must not call this: see
    /// `wait_until_openddk_guest_running` for what stopping a guest costs under
    /// QEMU.
    pub async fn stop(self) -> Result<(), Error> {
        match &self.backend {
            Backend::OpenDdk { manager, vmid, .. } => {
                manager.force_shutdown(*vmid).await.context("ForceShutdown FIDL call")?;
            }
        }
        Ok(())
    }
}
