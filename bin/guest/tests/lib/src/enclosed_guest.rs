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
///
/// Every guest calls itself this, whatever vmid it runs under: the host tells
/// two guests apart by which vmm's `HostVsockEndpoint` it holds, not by a CID on
/// the wire. [`GuestInstance::guest_cid`] therefore hands out a distinct value
/// per vmid, as a key for the host side to demux by, and this is the first of
/// them.
const OPENDDK_GUEST_CID: u32 = 10;

/// The guest table entry the single-guest Linux tests use: `sos`, which the CI
/// image leaves stopped, so each test launches the guest it needs and destroys
/// it again.
///
/// The hypervisor knows exactly three guests -- it maps a user vmid onto
/// `Guest::VMID_SOS`, `VMID_ALPS` or `VMID_TBOX` and indexes arrays of
/// `MAX_VM_NUM` by the result. `sos` runs in the SOS slot, user vmid -1, and
/// plays the SOS: it is the guest that hosts user VMs (the crosvm and HSM
/// tests), whose own vmid is then the ALPS slot's.
const OPENDDK_LINUX_VMID: i8 = -1;

/// The federated-learning aggregator's guest table entry, `tbox2`, in the ALPS
/// slot (user vmid 0): the common test configuration in a reserved memory region
/// of its own, so a test that needs two guests at once can hold it beside
/// either of the others.
const OPENDDK_LINUX_VMID_2: i8 = 0;

/// The federated-learning edge's guest table entry, `tbox`, in the TBox slot
/// (user vmid 1): the common test configuration with the edge's identity, and no
/// VHM, as it hosts no user VM.
const OPENDDK_FL_EDGE_VMID: i8 = 1;

/// A vmid no guest table entry carries, for a guest the open-ddk manager cannot
/// launch. The three the hypervisor knows are -1, 0 and 1.
const OPENDDK_NO_VMID: i8 = -2;

/// The host-side CID for the guest at `vmid`.
///
/// Every guest answers at `OPENDDK_GUEST_CID`, so this is not what either end
/// puts on the wire: it is the key the host demuxes by, one per vmm, which is
/// what lets a test hold two guests at once. The three vmids -1, 0 and 1 map to
/// three consecutive CIDs.
fn openddk_guest_cid(vmid: i8) -> u32 {
    OPENDDK_GUEST_CID + (vmid + 1) as u32
}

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
    ///
    /// Every entry in that table boots Linux, so a Zircon guest gets a vmid no
    /// entry uses and its `Launch` fails by name rather than booting somebody
    /// else's kernel.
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
pub struct LinuxGuest {
    vmid: i8,
}

impl LinuxGuest {
    pub fn new() -> LinuxGuest {
        LinuxGuest { vmid: OPENDDK_LINUX_VMID }
    }

    /// The second guest table entry, `tbox2`. The guest it launches is the same
    /// in every respect a test can observe from inside it; what differs is the
    /// vmm that runs it, which is why a test can hold this one and
    /// [`LinuxGuest::new`] at the same time and reach each over its own vsock
    /// endpoint.
    pub fn second() -> LinuxGuest {
        LinuxGuest { vmid: OPENDDK_LINUX_VMID_2 }
    }

    /// The federated-learning edge, `tbox`, in the TBox slot: the guest a
    /// federated-learning test runs the edge in beside [`LinuxGuest::second`],
    /// the aggregator.
    pub fn edge() -> LinuxGuest {
        LinuxGuest { vmid: OPENDDK_FL_EDGE_VMID }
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
        self.vmid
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
                let backend = GuestInstance::launch_openddk(guest_type).await?;
                let cid = openddk_guest_cid(guest_type.openddk_vmid());
                (backend, cid)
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
    /// The CI guest table starts nothing at boot, so ordinarily this is the call
    /// that launches the guest, and [`GuestInstance::stop`] destroys it again
    /// when the test ends.
    ///
    /// A guest that is already running is destroyed first rather than attached
    /// to. Every test is then handed a guest that has just booted, however the
    /// test before it ended -- including one that panicked before it could stop
    /// the guest it had.
    async fn wait_until_openddk_guest_running(
        manager: &OpenDdkGuestManager,
        vmid: i8,
    ) -> Result<(), Error> {
        let deadline = Instant::now() + OPENDDK_RUNNING_TIMEOUT;
        let mut launched = false;
        let mut stopped = false;
        loop {
            let status = manager.status(vmid).await.context("Show FIDL call")?;
            match status {
                OpenDdkGuestStatus::Running if !launched && !stopped => {
                    manager.force_shutdown(vmid).await.context("ForceShutdown")?;
                    stopped = true;
                }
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
    /// This returns for a guest with no vTEE, which the test guest is. The vmm
    /// announces a guest to the TEE only when one is configured, and the secure
    /// `VM_DESTROYED` call that does not return under QEMU is only made for a VM
    /// the TEE was told about; for any other the TEE answers immediately and the
    /// vmm finishes its destructor. Stopping the SOS guest would still strand a
    /// cpu, which is one reason nothing here starts it.
    pub async fn stop(self) -> Result<(), Error> {
        match &self.backend {
            Backend::OpenDdk { manager, vmid, .. } => {
                manager.force_shutdown(*vmid).await.context("ForceShutdown FIDL call")?;
            }
        }
        Ok(())
    }
}
