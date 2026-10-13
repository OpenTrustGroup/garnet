// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A minimal device model for the SOS side of the user-VM path, with no
//! device in it: it drives one user VM (UOS) through `/dev/acrn_hsm` the way
//! nbl_vmm does, and serves the MMIO page that VM's stub touches.
//!
//! The steps, in the order the hypervisor needs them:
//!
//! 1. `CREATE_VM` hands the HSM a pinned page for the ioreq slots, which the
//!    HSM passes on to nebula with `HC_SET_IOREQ_BUFFER`.
//! 2. `/dev/guest_memory_pool` gives the UOS its memory. The pool is carved
//!    out of the SOS's own memory, which nebula maps one to one, so the base
//!    it reports is both the UOS's guest-physical and its host-physical
//!    address.
//! 3. A bare-metal stub is written at the start of that memory.
//! 4. `SET_VM_CONFIG` passes the `nbl_vmm.VmConfig` the UOS vmm (`uos`,
//!    `main_uos.cc`) boots from: one vCPU, the memory, the entry point.
//! 5. `ADD_MMIO_MAPPING` asks nebula to trap one page for this device model.
//! 6. `CREATE_IOREQ_CLIENT`, then `START_VM`, which launches `uos`.
//!
//! The stub writes `STUB_WRITE` to offset 0 of the page, reads offset 4, and
//! writes what it read plus one to offset 8. The probe answers the read with
//! `READ_VALUE`, so the last write proves that a read result reached the vCPU
//! and came back.
//!
//! The probe does not destroy the VM. Nebula tells the TEE about every UOS it
//! starts, and under QEMU the TEE's VM-destroyed call does not return, so a
//! destroy would hang the SOS vCPU that makes it. The probe holds the VM
//! instead, and the host test tears it down by stopping the SOS guest.

use std::fs::{File, OpenOptions};
use std::os::unix::io::AsRawFd;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use std::{env, process, ptr, thread};

const HSM_PATH: &str = "/dev/acrn_hsm";
const POOL_PATH: &str = "/dev/guest_memory_pool";

// The user vmid of the UOS. Nebula knows three guests: the SOS (-1), ALPS (0)
// and TBox (1). Under venus-ci the tbox test guest runs in the SOS slot and
// plays the SOS, and nothing runs in the ALPS slot while the crosvm tests run,
// so the UOS takes it, as a product's Android UOS does.
const UOS_VMID: u16 = 0;

// The UOS memory. The pool hands memory out in 32 MiB units.
const UOS_MEM_SIZE: u64 = 32 << 20;

// The page the stub's MMIO accesses go to. It lies below the pool's memory
// and away from the regions the UOS vmm itself traps (the PCI ECAM at
// 0xd0000000 and BARs at 0xf0000000, the GIC near 0x08000000).
const MMIO_BASE: u64 = 0x0c00_0000;
const MMIO_SIZE: u64 = 0x1000;

const STUB_WRITE: u32 = 0x1234;
const READ_VALUE: u32 = 0xc0ff_ee00;

// _IOC encoding, as in include/uapi/asm-generic/ioctl.h.
const fn ioc(dir: u64, ty: u64, nr: u64, size: u64) -> u64 {
    (dir << 30) | (size << 16) | (ty << 8) | nr
}
const IOC_WRITE: u64 = 1;
const IOC_READ: u64 = 2;
const ACRN_TYPE: u64 = 0xa2;
const POOL_TYPE: u64 = b'g' as u64;

#[repr(C)]
struct AcrnVmCreation {
    vmid: u16,
    reserved0: u16,
    vcpu_num: u16,
    reserved1: u16,
    uuid: [u8; 16],
    vm_flag: u64,
    ioreq_buf: u64,
    cpu_affinity: u64,
}

#[repr(C)]
struct AcrnIoreqNotify {
    vmid: u16,
    reserved: u16,
    vcpu: u32,
}

#[repr(C)]
struct AcrnSetVmConfig {
    data: *const u8,
    size: u64,
}

#[repr(C, align(8))]
struct AcrnMmioMapping {
    base: u64,
    size: u64,
    trap_type: u8,
}

#[repr(C)]
struct PoolAllocRequest {
    vmid: u16,
    size: usize,
}

#[repr(C)]
struct PoolQueryResponse {
    base: u64,
    size: usize,
}

const ACRN_IOCTL_CREATE_VM: u64 =
    ioc(IOC_READ | IOC_WRITE, ACRN_TYPE, 0x10, std::mem::size_of::<AcrnVmCreation>() as u64);
const ACRN_IOCTL_START_VM: u64 = ioc(0, ACRN_TYPE, 0x12, 0);
const ACRN_IOCTL_NOTIFY_REQUEST_FINISH: u64 =
    ioc(IOC_WRITE, ACRN_TYPE, 0x31, std::mem::size_of::<AcrnIoreqNotify>() as u64);
const ACRN_IOCTL_CREATE_IOREQ_CLIENT: u64 = ioc(0, ACRN_TYPE, 0x32, 0);
const ACRN_IOCTL_ATTACH_IOREQ_CLIENT: u64 = ioc(0, ACRN_TYPE, 0x33, 0);
const ACRN_IOCTL_SET_VM_CONFIG: u64 =
    ioc(IOC_WRITE, ACRN_TYPE, 0x80, std::mem::size_of::<AcrnSetVmConfig>() as u64);
const ACRN_IOCTL_ADD_MMIO_MAPPING: u64 =
    ioc(IOC_WRITE, ACRN_TYPE, 0x82, std::mem::size_of::<AcrnMmioMapping>() as u64);
const POOL_IOC_ALLOC: u64 = ioc(IOC_WRITE, POOL_TYPE, 0x80, 8);
const POOL_IOC_QUERY: u64 = ioc(IOC_WRITE, POOL_TYPE, 0x81, 8);

const PAGE_SIZE: usize = 4096;

// The ioreq page holds ACRN_IO_REQUEST_MAX 256-byte slots: the vCPUs' from
// the bottom and the two sideband channels' from the top.
const IO_REQUEST_MAX: usize = 16;
const SIDEBAND_SLOTS: [usize; 2] = [IO_REQUEST_MAX - 1, IO_REQUEST_MAX - 2];
const SLOT_SIZE: usize = 256;
// Byte offsets within a slot (struct acrn_io_request).
const SLOT_TYPE: usize = 0;
const SLOT_STATUS: usize = 8;
const SLOT_MMIO_DIRECTION: usize = 64;
const SLOT_MMIO_ADDRESS: usize = 72;
const SLOT_MMIO_SIZE: usize = 80;
const SLOT_MMIO_VALUE: usize = 88;
const SLOT_PROCESSED: usize = 136;

const IOREQ_TYPE_MMIO: u32 = 1;
const IOREQ_DIR_READ: u32 = 0;
const IOREQ_STATE_COMPLETE: u32 = 1;
const IOREQ_STATE_PROCESSING: u32 = 2;
// MMIO_SYNC in machina::TrapType: the vCPU waits for the device model.
const TRAP_MMIO_SYNC: u8 = 0;

fn fail(msg: String) -> ! {
    println!("HSM_PROBE FAIL: {}", msg);
    process::exit(1);
}

fn ioctl<T>(fd: &File, request: u64, arg: *mut T, what: &str) -> i32 {
    // SAFETY: each caller passes a request whose size matches `T`, or none.
    let ret = unsafe { libc::ioctl(fd.as_raw_fd(), request as _, arg) };
    if ret < 0 {
        fail(format!("{}: {}", what, std::io::Error::last_os_error()));
    }
    ret
}

// The protobuf wire format, for the few VmConfig fields the probe sets.
struct Proto(Vec<u8>);

// Protobuf wire types: a key is the field number shifted past them.
const WIRE_TYPE_BITS: u64 = 3;
const WIRE_TYPE_VARINT: u64 = 0;
const WIRE_TYPE_LENGTH_DELIMITED: u64 = 2;

impl Proto {
    fn varint(&mut self, mut value: u64) {
        while value >= 0x80 {
            self.0.push((value as u8) | 0x80);
            value >>= 7;
        }
        self.0.push(value as u8);
    }
    fn key(&mut self, field: u64, wire_type: u64) {
        self.varint((field << WIRE_TYPE_BITS) | wire_type);
    }
    fn uint(&mut self, field: u64, value: u64) {
        self.key(field, WIRE_TYPE_VARINT);
        self.varint(value);
    }
    fn bytes(&mut self, field: u64, bytes: &[u8]) {
        self.key(field, WIRE_TYPE_LENGTH_DELIMITED);
        self.varint(bytes.len() as u64);
        self.0.extend_from_slice(bytes);
    }
}

// The field numbers and values of nbl_vmm's VmemSpec and VmConfig the
// probe sets (garnet/bin/guest/proto/vm_config.proto).
const VMEM_GPA_BASE: u64 = 1;
const VMEM_HPA_BASE: u64 = 2;
const VMEM_SIZE: u64 = 3;
const VMEM_POLICY: u64 = 4;
const VMEM_IS_PHYSMEM: u64 = 5;
const VMEM_NAME: u64 = 6;
const CONFIG_VMID: u64 = 1;
const CONFIG_NUM_CPUS: u64 = 2;
const CONFIG_ENTRY: u64 = 4;
const CONFIG_MEM: u64 = 7;
const CONFIG_SCHEMA_VERSION: u64 = 31;
const MEMORY_POLICY_CACHED: u64 = 1;
const PROTO_TRUE: u64 = 1;
const SCHEMA_VERSION: u64 = 1;

fn vm_config(base: u64, size: u64) -> Vec<u8> {
    // The UOS RAM, identity-mapped and cached, its physmem.
    let mut vmem = Proto(Vec::new());
    vmem.uint(VMEM_GPA_BASE, base);
    vmem.uint(VMEM_HPA_BASE, base);
    vmem.uint(VMEM_SIZE, size);
    vmem.uint(VMEM_POLICY, MEMORY_POLICY_CACHED);
    vmem.uint(VMEM_IS_PHYSMEM, PROTO_TRUE);
    vmem.bytes(VMEM_NAME, b"uos_ram");

    let mut config = Proto(Vec::new());
    config.uint(CONFIG_VMID, UOS_VMID as u64);
    config.uint(CONFIG_NUM_CPUS, 1);
    config.uint(CONFIG_ENTRY, base);
    config.bytes(CONFIG_MEM, &vmem.0);
    config.uint(CONFIG_SCHEMA_VERSION, SCHEMA_VERSION);
    config.0
}

// The stub, encoded here so the probe needs no assembler. MMIO_BASE must fit
// one MOVZ with LSL #16.
fn stub() -> Vec<u32> {
    assert!(MMIO_BASE & !0xffff_0000 == 0);
    let hi = ((MMIO_BASE >> 16) & 0xffff) as u32;
    vec![
        0xd2a0_0000 | (hi << 5) | 1,             // movz x1, #hi, lsl #16
        0x5280_0000 | (STUB_WRITE << 5) | 2,     // movz w2, #STUB_WRITE
        0xb900_0000 | (0 << 10) | (1 << 5) | 2,  // str  w2, [x1]
        0xb940_0000 | (1 << 10) | (1 << 5) | 3,  // ldr  w3, [x1, #4]
        0x1100_0000 | (1 << 10) | (3 << 5) | 3,  // add  w3, w3, #1
        0xb900_0000 | (2 << 10) | (1 << 5) | 3,  // str  w3, [x1, #8]
        0xd503_207f,                             // 1: wfi
        0x17ff_ffff,                             //    b 1b
    ]
}

#[derive(Default)]
struct Seen {
    writes: Vec<(u64, u64)>,
    reads: Vec<(u64, u64)>,
}

struct Ioreqs {
    page: *mut u8,
}
// SAFETY: the page is shared with the hypervisor by design and every access
// goes through volatile or atomic operations.
unsafe impl Send for Ioreqs {}
// SAFETY: as for Send.
unsafe impl Sync for Ioreqs {}

impl Ioreqs {
    fn new() -> Ioreqs {
        // A private anonymous page, faulted in and locked, for the HSM to pin.
        // SAFETY: a fresh mapping owned by this process.
        let page = unsafe {
            let mapping = libc::mmap(
                ptr::null_mut(),
                PAGE_SIZE,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            );
            if mapping == libc::MAP_FAILED {
                fail(format!("mmap ioreq page: {}", std::io::Error::last_os_error()));
            }
            ptr::write_bytes(mapping as *mut u8, 0, PAGE_SIZE);
            libc::mlock(mapping, PAGE_SIZE);
            mapping as *mut u8
        };
        Ioreqs { page }
    }
    fn field<T>(&self, slot: usize, offset: usize) -> *mut T {
        // SAFETY: slot < IO_REQUEST_MAX and offset within a 256-byte slot.
        unsafe { self.page.add(slot * SLOT_SIZE + offset) as *mut T }
    }
    fn read<T: Copy>(&self, slot: usize, offset: usize) -> T {
        // SAFETY: `field` points into the page this owns; volatile, as the
        // hypervisor writes the slot.
        unsafe { ptr::read_volatile(self.field::<T>(slot, offset)) }
    }
    fn write<T>(&self, slot: usize, offset: usize, value: T) {
        // SAFETY: as for `read`.
        unsafe { ptr::write_volatile(self.field::<T>(slot, offset), value) }
    }
    fn processed(&self, slot: usize) -> &AtomicU32 {
        // SAFETY: the slot's 4-byte state word, aligned and inside the page,
        // which lives as long as `self`.
        unsafe { &*(self.field::<u32>(slot, SLOT_PROCESSED) as *const AtomicU32) }
    }
}

// Serves the slots the HSM marks PROCESSING, for as long as the VM lives.
fn serve(hsm: Arc<File>, ioreqs: Arc<Ioreqs>, seen: Arc<(Mutex<Seen>, Condvar)>) {
    loop {
        ioctl::<u8>(&hsm, ACRN_IOCTL_ATTACH_IOREQ_CLIENT, ptr::null_mut(), "ATTACH_IOREQ_CLIENT");
        for slot in std::iter::once(0usize).chain(SIDEBAND_SLOTS) {
            if ioreqs.processed(slot).load(Ordering::Acquire) != IOREQ_STATE_PROCESSING {
                continue;
            }
            let ty: u32 = ioreqs.read(slot, SLOT_TYPE);
            let dir: u32 = ioreqs.read(slot, SLOT_MMIO_DIRECTION);
            let addr: u64 = ioreqs.read(slot, SLOT_MMIO_ADDRESS);
            let size: u64 = ioreqs.read(slot, SLOT_MMIO_SIZE);
            let mut status: u32 = 0;
            if ty != IOREQ_TYPE_MMIO || addr < MMIO_BASE || addr >= MMIO_BASE + MMIO_SIZE {
                println!("hsm_probe: unexpected ioreq type {} addr {:#x}", ty, addr);
                status = (-25i32) as u32; // ZX_ERR_NOT_FOUND
            } else if dir == IOREQ_DIR_READ {
                let off = addr - MMIO_BASE;
                let value = if off == 4 { READ_VALUE as u64 } else { 0 };
                ioreqs.write(slot, SLOT_MMIO_VALUE, value);
                println!("hsm_probe: read  {:#x} ({} bytes) -> {:#x}", off, size, value);
                seen.0.lock().unwrap().reads.push((off, value));
            } else {
                let off = addr - MMIO_BASE;
                let value: u64 = ioreqs.read(slot, SLOT_MMIO_VALUE);
                println!("hsm_probe: write {:#x} ({} bytes) <- {:#x}", off, size, value);
                seen.0.lock().unwrap().writes.push((off, value));
            }
            ioreqs.write(slot, SLOT_STATUS, status);
            ioreqs.processed(slot).store(IOREQ_STATE_COMPLETE, Ordering::Release);
            let mut notify = AcrnIoreqNotify { vmid: UOS_VMID, reserved: 0, vcpu: slot as u32 };
            ioctl(&hsm, ACRN_IOCTL_NOTIFY_REQUEST_FINISH, &mut notify, "NOTIFY_REQUEST_FINISH");
            seen.1.notify_all();
        }
    }
}

fn main() {
    let exit_when_done = env::args().any(|a| a == "--exit");

    let open = |path: &str| {
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap_or_else(|e| fail(format!("open {}: {}", path, e)))
    };
    let hsm = Arc::new(open(HSM_PATH));
    let pool = open(POOL_PATH);

    // 1. The VM and its ioreq page.
    let ioreqs = Arc::new(Ioreqs::new());
    let mut create = AcrnVmCreation {
        vmid: UOS_VMID,
        reserved0: 0,
        vcpu_num: 1,
        reserved1: 0,
        uuid: [0; 16],
        vm_flag: 0,
        ioreq_buf: ioreqs.page as u64,
        cpu_affinity: 0,
    };
    ioctl(&hsm, ACRN_IOCTL_CREATE_VM, &mut create, "CREATE_VM");
    println!("hsm_probe: created vm {}", create.vmid);

    // 2. Its memory.
    let mut alloc = PoolAllocRequest { vmid: UOS_VMID, size: UOS_MEM_SIZE as usize };
    ioctl(&pool, POOL_IOC_ALLOC, &mut alloc, "guest_memory_pool ALLOC");
    let mut query = PoolQueryResponse { base: 0, size: 0 };
    ioctl(&pool, POOL_IOC_QUERY, &mut query, "guest_memory_pool QUERY");
    let (base, size) = (query.base, query.size as u64);
    println!("hsm_probe: uos memory {:#x}+{:#x}", base, size);
    if MMIO_BASE + MMIO_SIZE > base && MMIO_BASE < base + size {
        fail(format!("MMIO page {:#x} lies in the uos memory", MMIO_BASE));
    }

    // 3. The stub, at the start of that memory, cleaned to the point of
    // coherency: the UOS starts with its MMU off and fetches uncached.
    // SAFETY: the pool maps exactly the region it reported.
    unsafe {
        let mem = libc::mmap(
            ptr::null_mut(),
            4096,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            pool.as_raw_fd(),
            0,
        );
        if mem == libc::MAP_FAILED {
            fail(format!("mmap uos memory: {}", std::io::Error::last_os_error()));
        }
        let code = stub();
        ptr::copy_nonoverlapping(code.as_ptr(), mem as *mut u32, code.len());
        let mut line = mem as usize;
        while line < mem as usize + code.len() * 4 {
            std::arch::asm!("dc cvac, {}", in(reg) line);
            line += 64;
        }
        std::arch::asm!("dsb sy");
    }

    // 4. The configuration the uos vmm boots from.
    let cfg = vm_config(base, size);
    let mut set = AcrnSetVmConfig { data: cfg.as_ptr(), size: cfg.len() as u64 };
    ioctl(&hsm, ACRN_IOCTL_SET_VM_CONFIG, &mut set, "SET_VM_CONFIG");

    // 5. The page this device model serves.
    let mut mapping = AcrnMmioMapping { base: MMIO_BASE, size: MMIO_SIZE, trap_type: TRAP_MMIO_SYNC };
    ioctl(&hsm, ACRN_IOCTL_ADD_MMIO_MAPPING, &mut mapping, "ADD_MMIO_MAPPING");

    // 6. The ioreq client, served before the VM starts so that no access
    // waits on the start call.
    ioctl::<u8>(&hsm, ACRN_IOCTL_CREATE_IOREQ_CLIENT, ptr::null_mut(), "CREATE_IOREQ_CLIENT");
    let seen = Arc::new((Mutex::new(Seen::default()), Condvar::new()));
    {
        let (hsm, ioreqs, seen) = (hsm.clone(), ioreqs.clone(), seen.clone());
        thread::spawn(move || serve(hsm, ioreqs, seen));
    }

    // START_VM returns once the uos vmm has started vCPU 0 and registered with
    // nebula, and nebula gives that five seconds. Under TCG it can take
    // longer, in which case the call fails but the vmm keeps going, so a
    // failure here is reported and not fatal: the accesses decide.
    // SAFETY: START_VM takes no argument.
    let ret = unsafe { libc::ioctl(hsm.as_raw_fd(), ACRN_IOCTL_START_VM as _, 0) };
    if ret < 0 {
        println!("hsm_probe: START_VM: {} (waiting anyway)", std::io::Error::last_os_error());
    } else {
        println!("hsm_probe: started vm {}", UOS_VMID);
    }

    let deadline = Instant::now() + Duration::from_secs(120);
    let mut s = seen.0.lock().unwrap();
    while !s.writes.iter().any(|w| w.0 == 8) {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            fail(format!("no write to offset 8 within 120 s; reads {:?} writes {:?}", s.reads, s.writes));
        }
        s = seen.1.wait_timeout(s, left).unwrap().0;
    }
    let expected = [(0u64, STUB_WRITE as u64), (8, READ_VALUE as u64 + 1)];
    if s.writes != expected || s.reads != [(4, READ_VALUE as u64)] {
        fail(format!("reads {:?} writes {:?}, expected writes {:?}", s.reads, s.writes, expected));
    }
    drop(s);
    println!("HSM_PROBE PASS");

    if exit_when_done {
        return;
    }
    println!("hsm_probe: holding vm {}; stop the SOS guest to tear it down", UOS_VMID);
    loop {
        thread::park();
    }
}
