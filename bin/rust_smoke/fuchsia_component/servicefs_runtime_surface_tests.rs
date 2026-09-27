// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.

use fuchsia_component::server::{ServiceFs, ServiceObj};
use fuchsia_zircon as zx;
use futures::task::noop_waker_ref;
use futures::Stream;
use std::convert::TryInto;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::thread;
use std::time::Duration;

const ZXRIO_HDR_SZ: usize = 56;
const ZXRIO_STATUS: u32 = 0x00000000;
const ZXRIO_CLOSE: u32 = 0x00000001;
const ZXRIO_STAT: u32 = 0x00000008;
const ZXRIO_IOCTL: u32 = 0x0000000a;
const IOCTL_VFS_UNMOUNT_FS: u32 = 0x201;
const VNATTR_SIZE: i32 = 64;

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn read_i32(bytes: &[u8], offset: usize) -> i32 {
    i32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn write_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn write_i32(bytes: &mut [u8], offset: usize, value: i32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn write_i64(bytes: &mut [u8], offset: usize, value: i64) {
    bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn send_zxrio(
    channel: &zx::Channel,
    txid: u32,
    op: u32,
    arg: i32,
    arg2: i64,
) -> bool {
    let mut message = vec![0u8; ZXRIO_HDR_SZ];
    write_u32(&mut message, 0, txid);
    write_u32(&mut message, 12, op);
    write_i32(&mut message, 20, arg);
    write_i64(&mut message, 24, arg2);
    channel.write_etc(&message, &mut []).is_ok()
}

fn read_zxrio(channel: &zx::Channel) -> Option<Vec<u8>> {
    use fuchsia_zircon::AsHandleRef;

    loop {
        let mut bytes = Vec::new();
        let mut handles = Vec::new();
        match channel.read_etc_split(&mut bytes, &mut handles) {
            Ok(()) => {
                for handle_info in handles {
                    drop(handle_info.handle);
                }
                return Some(bytes);
            }
            Err(zx::Status::SHOULD_WAIT) => {
                channel
                    .as_handle_ref()
                    .wait(
                        zx::Signals::CHANNEL_READABLE | zx::Signals::CHANNEL_PEER_CLOSED,
                        zx::Time::INFINITE,
                    )
                    .ok()?;
            }
            Err(_) => return None,
        }
    }
}

#[test]
fn servicefs_preserves_legacy_mount_channel_lifecycle() {
    let mut fs = ServiceFs::<ServiceObj<()>>::new();
    let (client, server) = zx::Channel::create().unwrap();
    fs.serve_connection(server).unwrap();
    let completer = fs.unmount_completer();

    let waker = noop_waker_ref();
    let mut context = Context::from_waker(waker);
    assert!(matches!(Pin::new(&mut fs).poll_next(&mut context), Poll::Pending));

    assert!(send_zxrio(&client, 1, ZXRIO_STAT, 256, 0));
    let response = read_zxrio(&client).unwrap();
    assert!(response.len() >= ZXRIO_HDR_SZ);
    // A reply carries ZXRIO_STATUS in its op field rather than the op it is
    // answering: zxrio_write_response overwrites msg->op before transmitting,
    // and zxrio_txn rejects anything else with ZX_ERR_IO. The status itself is
    // in arg.
    assert_eq!(read_u32(&response, 12), ZXRIO_STATUS);
    assert_eq!(read_i32(&response, 20), VNATTR_SIZE);

    assert!(send_zxrio(&client, 2, ZXRIO_IOCTL, 0, IOCTL_VFS_UNMOUNT_FS as i64));

    let mut completed = false;
    for _ in 0..100 {
        if matches!(Pin::new(&mut fs).poll_next(&mut context), Poll::Ready(None)) {
            completed = true;
            break;
        }
        thread::sleep(Duration::from_millis(1));
    }
    assert!(completed);
    completer.complete(zx::Status::OK);

    let response = read_zxrio(&client).unwrap();
    assert!(response.len() >= ZXRIO_HDR_SZ);
    assert_eq!(read_u32(&response, 12), ZXRIO_STATUS);
    assert_eq!(read_i32(&response, 20), zx::Status::OK.into_raw());

    assert!(send_zxrio(&client, 3, ZXRIO_CLOSE, 0, 0));
}
