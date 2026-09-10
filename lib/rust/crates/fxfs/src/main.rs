use anyhow::{anyhow, bail, Error};
use argh::FromArgs;
use fidl_fuchsia_fxfs::CryptProxy;
use fuchsia_runtime::{HandleInfo, HandleType};
use fuchsia_zircon::{self as zx, Peered};
use std::process::ExitCode;
use std::sync::Arc;

extern crate anyhow;
extern crate argh;
extern crate fidl_fuchsia_fxfs;
extern crate fuchsia_async;
extern crate fuchsia_runtime;
extern crate fuchsia_syslog;
extern crate fuchsia_zircon;
extern crate futures;
extern crate fxfs;
extern crate storage_device;

const TRANSFER_HEAP_SIZE: usize = 16 * 1024 * 1024;

#[derive(Default)]
struct Options {
    readonly: bool,
    verbose: bool,
    metrics: bool,
}

// Adds 2018 mount options to the upstream argh command shape.
#[derive(FromArgs, PartialEq, Debug)]
/// Fxfs.
struct TopLevel {
    #[argh(switch, description = "mount the filesystem read-only")]
    readonly: bool,
    #[argh(switch, long = "verbose", short = 'v', description = "enable verbose logging")]
    verbose: bool,
    #[argh(switch, description = "enable metrics reporting")]
    metrics: bool,
    #[argh(subcommand)]
    nested: SubCommand,
}

#[derive(FromArgs, PartialEq, Debug)]
#[argh(subcommand)]
enum SubCommand {
    Format(FormatSubCommand),
    Mount(MountSubCommand),
    Fsck(FsckSubCommand),
}

#[derive(FromArgs, PartialEq, Debug)]
/// Format the filesystem.
#[argh(subcommand, name = "mkfs")]
struct FormatSubCommand {}

#[derive(FromArgs, PartialEq, Debug)]
/// Mount the filesystem.
#[argh(subcommand, name = "mount")]
struct MountSubCommand {}

#[derive(FromArgs, PartialEq, Debug)]
/// Check the filesystem.
#[argh(subcommand, name = "fsck")]
struct FsckSubCommand {}

fn options_from_args(args: &TopLevel) -> Options {
    Options { readonly: args.readonly, verbose: args.verbose, metrics: args.metrics }
}

fn parse_args() -> Result<TopLevel, Error> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let arg_refs = args.iter().map(|arg| arg.as_str()).collect::<Vec<_>>();
    TopLevel::from_args(&["fxfs"], &arg_refs).map_err(|error| anyhow!("{}", error.output))
}

// Splits the upstream async entry point for the 2018 runtime.
fn open_block_device(read_only: bool) -> Result<storage_device::block_device::BlockDevice, Error> {
    use fuchsia_zircon as zx;
    use storage_device::block_fd::{BlockDeviceFile, FS_FD_BLOCKDEVICE};

    let file = BlockDeviceFile::from_raw_fd(FS_FD_BLOCKDEVICE);
    let remote = file.remote_block_client()?;
    let vmo = zx::Vmo::create(TRANSFER_HEAP_SIZE as u64)
        .map_err(|status| anyhow!("transfer VMO create failed: {}", status))?;
    let vmoid = file.attach_vmo(&vmo)?;
    storage_device::block_device::BlockDevice::new_remote_with_vmoid_and_block_file(
        Box::new(remote),
        read_only,
        vmoid,
        vmo,
        TRANSFER_HEAP_SIZE,
        file,
    )
}

fn crypt_from_startup_handle() -> Result<Arc<dyn fxfs::object_store::crypt::Crypt>, Error> {
    use fuchsia_async as fasync;
    use fxfs::object_store::crypt::InsecureCrypt;
    use fxfs::remote_crypt::RemoteCrypt;

    match fuchsia_runtime::take_startup_handle(HandleInfo::new(HandleType::User0, 2)) {
        Some(handle) => Ok(Arc::new(RemoteCrypt::new(CryptProxy::new(
            fasync::Channel::from_channel(zx::Channel::from(handle))
                .map_err(|status| anyhow!("crypt channel create failed: {}", status))?,
        )))),
        None => Ok(Arc::new(InsecureCrypt::new())),
    }
}

async fn run_mkfs() -> Result<(), Error> {
    use storage_device::DeviceHolder;

    let device = DeviceHolder::new(open_block_device(false)?);
    fxfs::mkfs::mkfs(device, crypt_from_startup_handle()?).await
}

async fn run_fsck() -> Result<(), Error> {
    use storage_device::DeviceHolder;

    let device = DeviceHolder::new(open_block_device(true)?);
    let fs = fxfs::mount::mount_read_only(device, crypt_from_startup_handle()?).await?;
    fxfs::object_store::fsck::fsck(&fs).await?;
    let _device = fs.take_device().await;
    Ok(())
}

async fn run_mount(options: Options) -> Result<(), Error> {
    use fxfs::server::FxfsServer;
    use storage_device::DeviceHolder;

    let device = DeviceHolder::new(open_block_device(options.readonly)?);
    let fs = fxfs::mount::mount(device, crypt_from_startup_handle()?).await?;
    let handle = fuchsia_runtime::take_startup_handle(HandleType::DirectoryRequest)
        .or_else(|| fuchsia_runtime::take_startup_handle(HandleInfo::new(HandleType::User0, 0)));
    let handle = match handle {
        Some(handle) => handle,
        None => {
            fs.close().await?;
            bail!("missing mount channel");
        }
    };
    if handle.is_invalid() {
        fs.close().await?;
        bail!("missing mount channel");
    }

    let channel = zx::Channel::from(handle);
    let server = FxfsServer::new(fs, "default").await?;
    let _ = channel.signal_peer(zx::Signals::NONE, zx::Signals::USER_0);
    server.run(channel).await
}

fn main() -> ExitCode {
    let _ = fuchsia_syslog::init();
    let args = match parse_args() {
        Ok(args) => args,
        Err(error) => {
            eprintln!("fxfs: {}", error);
            return ExitCode::from(1);
        }
    };
    let options = options_from_args(&args);

    // Match upstream, which runs this entry point on a multi-threaded executor
    // (#[fasync::run(10)]). Reading a pager-backed VMO faults pages that fxfs's own
    // pager services with a supply task spawned back onto this executor; a single
    // thread would block on the read fault and never run the supply task, deadlocking
    // the pager. The thread count must exceed the CONCURRENT_SYSCALLS bound on
    // concurrent paged-VMO syscalls (see vmo_data_buffer.rs). SendExecutor is the
    // 2018 fuchsia_async equivalent of the upstream run(N) executor, and creating it
    // establishes the thread-local executor the real Channel/fifo primitives need.
    let mut executor = match fuchsia_async::SendExecutor::new(10) {
        Ok(executor) => executor,
        Err(status) => {
            eprintln!("fxfs: failed to create async executor: {}", status);
            return ExitCode::from(1);
        }
    };

    let result = match args.nested {
        SubCommand::Format(_) => executor.run(run_mkfs()),
        SubCommand::Fsck(_) => executor.run(run_fsck()),
        SubCommand::Mount(_) => executor.run(run_mount(options)),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("fxfs: {}", error);
            ExitCode::from(1)
        }
    }
}
