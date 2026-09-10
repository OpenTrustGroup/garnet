// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use {
    crate::{
        object_store::{
            crypt::InsecureCrypt,
            filesystem::{FxFilesystem, OpenFxFilesystem},
            fsck::fsck,
            volume::{create_root_volume, root_volume},
        },
        server::volume::FxVolumeAndRoot,
    },
    anyhow::Error,
    fidl::endpoints::{create_proxy, ServerEnd},
    fidl_fuchsia_io::{
        DirectoryMarker, DirectoryObject, DirectoryProxy, DirectoryEvent, FileMarker, FileObject,
        FileProxy, FileEvent, NodeInfo, DIRENT_TYPE_DIRECTORY, DIRENT_TYPE_FILE,
        MODE_TYPE_DIRECTORY, OPEN_FLAG_DESCRIBE, OPEN_FLAG_DIRECTORY, OPEN_RIGHT_READABLE,
        OPEN_RIGHT_WRITABLE,
    },
    fuchsia_zircon::Status,
    futures::prelude::*,
    std::{cmp::Ordering, sync::Arc},
    storage_device::{fake_device::FakeDevice, DeviceHolder},
    vfs::{
        directory::entry::DirectoryEntry, execution_scope::ExecutionScope, path::Path,
        registry::token_registry,
    },
};

struct State {
    filesystem: OpenFxFilesystem,
    volume: FxVolumeAndRoot,
    root: DirectoryProxy,
}

impl From<State> for (OpenFxFilesystem, FxVolumeAndRoot) {
    fn from(state: State) -> (OpenFxFilesystem, FxVolumeAndRoot) {
        (state.filesystem, state.volume)
    }
}

pub struct TestFixture {
    scope: ExecutionScope,
    state: Option<State>,
}

impl TestFixture {
    pub async fn new() -> Self {
        Self::open(DeviceHolder::new(FakeDevice::new(16384, 512)), true).await
    }

    pub async fn open(device: DeviceHolder, format: bool) -> Self {
        let (filesystem, volume) = if format {
            let filesystem =
                FxFilesystem::new_empty(device, Arc::new(InsecureCrypt::new())).await.unwrap();
            let root_volume = create_root_volume(&filesystem).await.unwrap();
            let vol =
                FxVolumeAndRoot::new(root_volume.new_volume("vol").await.unwrap()).await.unwrap();
            (filesystem, vol)
        } else {
            let filesystem =
                FxFilesystem::open(device, Arc::new(InsecureCrypt::new())).await.unwrap();
            let root_volume =
                root_volume(&filesystem).await.unwrap().expect("root-volume not found");
            let vol = FxVolumeAndRoot::new(root_volume.volume("vol").await.unwrap()).await.unwrap();
            (filesystem, vol)
        };
        let scope = ExecutionScope::build().token_registry(token_registry::Simple::new()).new();
        let (root, server_end) = create_proxy::<DirectoryMarker>().expect("create_proxy failed");
        volume.root().clone().open(
            scope.clone(),
            OPEN_FLAG_DIRECTORY | OPEN_RIGHT_READABLE | OPEN_RIGHT_WRITABLE,
            MODE_TYPE_DIRECTORY,
            Path::dot(),
            ServerEnd::new(server_end.into_channel()),
        );
        Self { scope, state: Some(State { filesystem, volume, root }) }
    }

    /// Closes the test fixture, shutting down the filesystem. Returns the device, which can be
    /// reused for another TestFixture.
    ///
    /// Ensures that:
    ///   * The filesystem shuts down cleanly.
    ///   * fsck passes.
    ///   * There are no dangling references to the device or the volume.
    pub async fn close(mut self) -> DeviceHolder {
        let state = std::mem::take(&mut self.state).unwrap();
        // Close the root node and ensure that there's no remaining references to |vol|, which would
        // indicate a reference cycle or other leak.
        Status::ok(state.root.close().await.expect("FIDL call failed")).expect("close root failed");
        let (filesystem, volume) = state.into();

        // Wait for all tasks to finish running.  If we don't do this, it's possible that we haven't
        // yet noticed that a connection has closed, and so tasks can still be running and they can
        // hold references to the volume which we want to unwrap.
        self.scope.wait().await;

        volume.volume().terminate().await;

        Arc::try_unwrap(volume.into_volume())
            .map_err(|_| "References to volume still exist")
            .unwrap();

        // We have to reopen the filesystem briefly to fsck it. (We could fsck before closing, but
        // there might be pending operations that go through after fsck but before we close the
        // filesystem, and we want to be sure that we catch all possible issues with fsck.)
        filesystem.close().await.expect("close filesystem failed");
        let device = filesystem.take_device().await;
        device.ensure_unique();
        device.reopen();
        let filesystem =
            FxFilesystem::open(device, Arc::new(InsecureCrypt::new())).await.expect("open failed");
        fsck(&filesystem).await.expect("fsck failed");

        filesystem.close().await.expect("close filesystem failed");
        let device = filesystem.take_device().await;
        device.ensure_unique();
        device.reopen();

        self.scope.shutdown();
        device
    }

    pub fn root(&self) -> &DirectoryProxy {
        &self.state.as_ref().unwrap().root
    }

    pub fn fs(&self) -> &FxFilesystem {
        &self.state.as_ref().unwrap().filesystem
    }
}

impl Drop for TestFixture {
    fn drop(&mut self) {
        assert!(self.state.is_none(), "Did you forget to call TestFixture::close?");
    }
}

pub async fn close_file_checked(file: FileProxy) {
    Status::ok(file.sync().await.expect("FIDL call failed")).expect("sync failed");
    Status::ok(file.close().await.expect("FIDL call failed")).expect("close failed");
}

pub async fn close_dir_checked(dir: DirectoryProxy) {
    Status::ok(dir.close().await.expect("FIDL call failed")).expect("close failed");
}

// Utility function to open a new node connection under |dir|.
pub async fn open_file(
    dir: &DirectoryProxy,
    flags: u32,
    mode: u32,
    path: &str,
) -> Result<FileProxy, Error> {
    let (proxy, server_end) = create_proxy::<FileMarker>().expect("create_proxy failed");
    dir.open(flags | OPEN_FLAG_DESCRIBE, mode, path, ServerEnd::new(server_end.into_channel()))?;
    verify_file_describe_event(&proxy).await?;
    Ok(proxy)
}

// Like |open_file|, but asserts if the open call fails.
pub async fn open_file_checked(
    dir: &DirectoryProxy,
    flags: u32,
    mode: u32,
    path: &str,
) -> FileProxy {
    open_file(dir, flags, mode, path).await.expect("open_file failed")
}

// Utility function to open a new node connection under |dir|.
pub async fn open_dir(
    dir: &DirectoryProxy,
    flags: u32,
    mode: u32,
    path: &str,
) -> Result<DirectoryProxy, Error> {
    let (proxy, server_end) = create_proxy::<DirectoryMarker>().expect("create_proxy failed");
    dir.open(flags | OPEN_FLAG_DESCRIBE, mode, path, ServerEnd::new(server_end.into_channel()))?;
    verify_directory_describe_event(&proxy).await?;
    Ok(proxy)
}

// Like |open_dir|, but asserts if the open call fails.
pub async fn open_dir_checked(
    dir: &DirectoryProxy,
    flags: u32,
    mode: u32,
    path: &str,
) -> DirectoryProxy {
    open_dir(dir, flags, mode, path).await.expect("open_dir failed")
}

async fn verify_file_describe_event(file: &FileProxy) -> Result<(), Error> {
    let mut events = file.take_event_stream();
    match events.next().await.ok_or_else(|| anyhow::anyhow!("file OnOpen stream closed"))?? {
        FileEvent::OnOpen_ { s, info } => {
            Status::ok(s)?;
            match info.map(|info| *info) {
                Some(NodeInfo::File(FileObject { .. })) | Some(NodeInfo::Vmofile(_)) => Ok(()),
                Some(info) => anyhow::bail!("expected file node, got {:?}", info),
                None => anyhow::bail!("missing file OnOpen node info"),
            }
        }
        FileEvent::OnConnectionInfo { .. } => Ok(()),
    }
}

async fn verify_directory_describe_event(dir: &DirectoryProxy) -> Result<(), Error> {
    let mut events = dir.take_event_stream();
    match events.next().await.ok_or_else(|| anyhow::anyhow!("directory OnOpen stream closed"))?? {
        DirectoryEvent::OnOpen_ { s, info } => {
            Status::ok(s)?;
            match info.map(|info| *info) {
                Some(NodeInfo::Directory(DirectoryObject)) => Ok(()),
                Some(info) => anyhow::bail!("expected directory node, got {:?}", info),
                None => anyhow::bail!("missing directory OnOpen node info"),
            }
        }
        DirectoryEvent::OnConnectionInfo { .. } => Ok(()),
    }
}

pub async fn read_file_bytes(file: &FileProxy) -> Result<Vec<u8>, Error> {
    let mut bytes = Vec::new();
    loop {
        let (status, chunk) = file.read(fidl_fuchsia_io::MAX_BUF).await?;
        Status::ok(status)?;
        if chunk.is_empty() {
            return Ok(bytes);
        }
        bytes.extend_from_slice(&chunk);
    }
}

pub async fn write_file_bytes(file: &FileProxy, bytes: &[u8]) -> Result<(), Error> {
    let mut offset = 0;
    while offset < bytes.len() {
        let end = std::cmp::min(offset + fidl_fuchsia_io::MAX_BUF as usize, bytes.len());
        let (status, written) = file.write(&bytes[offset..end]).await?;
        Status::ok(status)?;
        if written == 0 {
            anyhow::bail!("write returned zero bytes");
        }
        offset += written as usize;
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DirentKind {
    Directory,
    File,
}

impl Ord for DirentKind {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_u8().cmp(&other.as_u8())
    }
}

impl PartialOrd for DirentKind {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl DirentKind {
    fn from_raw(value: u8) -> Option<Self> {
        match value {
            DIRENT_TYPE_DIRECTORY => Some(Self::Directory),
            DIRENT_TYPE_FILE => Some(Self::File),
            _ => None,
        }
    }

    fn as_u8(&self) -> u8 {
        match self {
            Self::Directory => DIRENT_TYPE_DIRECTORY,
            Self::File => DIRENT_TYPE_FILE,
        }
    }
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct DirEntry {
    pub name: String,
    pub kind: DirentKind,
}

pub fn parse_dir_entries(buf: &[u8]) -> impl Iterator<Item = Result<DirEntry, Error>> + '_ {
    let mut offset = 0usize;
    std::iter::from_fn(move || {
        if offset == buf.len() {
            return None;
        }
        if buf.len() - offset < 10 {
            offset = buf.len();
            return Some(Err(anyhow::anyhow!("truncated dirent header")));
        }
        let name_len = buf[offset + 8] as usize;
        let kind = buf[offset + 9];
        offset += 10;
        if buf.len() - offset < name_len {
            offset = buf.len();
            return Some(Err(anyhow::anyhow!("truncated dirent name")));
        }
        let name_bytes = &buf[offset..offset + name_len];
        offset += name_len;
        let kind = match DirentKind::from_raw(kind) {
            Some(kind) => kind,
            None => return Some(Err(anyhow::anyhow!("unsupported dirent kind {}", kind))),
        };
        let name = match std::str::from_utf8(name_bytes) {
            Ok(name) => name.to_owned(),
            Err(error) => return Some(Err(error.into())),
        };
        Some(Ok(DirEntry { name, kind }))
    })
}
