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
//! With `--rounds N` the stub then reads offset 12 N times in a counted loop
//! and writes offset 16 when done. The probe timestamps each of those reads as
//! it picks it up, so the gaps between them are whole round trips -- vCPU
//! trap, nebula, the HSM, this probe, and back -- with no device model behind
//! them: the floor any device model's MMIO cost is measured against (OT-283).
//!
//! The probe holds the VM until it is interrupted (or, with `--exit`, until it
//! is done); closing `/dev/acrn_hsm` as it exits destroys the VM.

use std::fs::{File, OpenOptions};
use std::os::unix::io::AsRawFd;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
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

// The stub's round trip: it writes STUB_WRITE to WRITE_OFF, reads READ_OFF,
// which the probe answers with READ_VALUE, and writes what it read plus one
// to ECHO_OFF.
const WRITE_OFF: u64 = 0;
const READ_OFF: u64 = 4;
const ECHO_OFF: u64 = 8;
const STUB_WRITE: u32 = 0x1234;
const READ_VALUE: u32 = 0xc0ff_ee00;

// The offsets of the timed loop: read ROUND_OFF `rounds` times, then write
// DONE_OFF.
const ROUND_OFF: u64 = 12;
const DONE_OFF: u64 = 16;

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
// The status of a slot the probe served, and of one outside its page.
const ZX_OK: i32 = 0;
const ZX_ERR_NOT_FOUND: i32 = -25;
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

// A64 encodings of the instructions the stub uses (Arm ARM, C6.2).
// Registers are numbers, LDR/STR offsets bytes, branch offsets
// instructions.
const INSTRUCTION_SIZE: usize = 4;
// The access size of a 32-bit LDR or STR, which scales its offset field.
const WORD_SIZE: u64 = 4;
// The largest immediate a MOVZ takes: 16 bits.
const MOVZ_IMM_MAX: u32 = 0xffff;
const COND_NE: u32 = 1;
const WFI: u32 = 0xd503_207f;

const fn movz_w(rd: u32, imm16: u32) -> u32 {
    0x5280_0000 | (imm16 << 5) | rd
}
const fn movz_x(rd: u32, imm16: u32) -> u32 {
    0xd280_0000 | (imm16 << 5) | rd
}
const fn movz_x_lsl16(rd: u32, imm16: u32) -> u32 {
    0xd2a0_0000 | (imm16 << 5) | rd
}
// The 12-bit offset field of a 32-bit LDR or STR counts words.
const fn word_offset(offset: u64) -> u32 {
    (offset / WORD_SIZE) as u32
}
const fn ldr_w(rt: u32, rn: u32, offset: u64) -> u32 {
    0xb940_0000 | (word_offset(offset) << 10) | (rn << 5) | rt
}
const fn str_w(rt: u32, rn: u32, offset: u64) -> u32 {
    0xb900_0000 | (word_offset(offset) << 10) | (rn << 5) | rt
}
const fn add_w_imm(rd: u32, rn: u32, imm12: u32) -> u32 {
    0x1100_0000 | (imm12 << 10) | (rn << 5) | rd
}
const fn subs_x_imm(rd: u32, rn: u32, imm12: u32) -> u32 {
    0xf100_0000 | (imm12 << 10) | (rn << 5) | rd
}
const fn b_ne(instructions: i32) -> u32 {
    0x5400_0000 | (((instructions as u32) & 0x7_ffff) << 5) | COND_NE
}
const fn b(instructions: i32) -> u32 {
    0x1400_0000 | ((instructions as u32) & 0x3ff_ffff)
}

// The stub, encoded here so the probe needs no assembler. MMIO_BASE must fit
// one MOVZ with LSL #16.
fn stub(rounds: u32) -> Vec<u32> {
    // x1 holds MMIO_BASE; w2 STUB_WRITE; w3 the value read, then plus one;
    // x4 the timed reads left; w5 the last timed read.
    const BASE: u32 = 1;
    const WRITTEN: u32 = 2;
    const ECHOED: u32 = 3;
    const ROUNDS_LEFT: u32 = 4;
    const ROUND_READ: u32 = 5;
    assert!(MMIO_BASE & !((MOVZ_IMM_MAX as u64) << 16) == 0);
    assert!(rounds <= MOVZ_IMM_MAX);
    let mmio_base_high = ((MMIO_BASE >> 16) & MOVZ_IMM_MAX as u64) as u32;
    let mut code = vec![
        movz_x_lsl16(BASE, mmio_base_high), // movz x1, #MMIO_BASE >> 16, lsl #16
        movz_w(WRITTEN, STUB_WRITE),        // movz w2, #STUB_WRITE
        str_w(WRITTEN, BASE, WRITE_OFF),    // str  w2, [x1, #WRITE_OFF]
        ldr_w(ECHOED, BASE, READ_OFF),      // ldr  w3, [x1, #READ_OFF]
        add_w_imm(ECHOED, ECHOED, 1),       // add  w3, w3, #1
        str_w(ECHOED, BASE, ECHO_OFF),      // str  w3, [x1, #ECHO_OFF]
    ];
    if rounds > 0 {
        code.extend_from_slice(&[
            movz_x(ROUNDS_LEFT, rounds),             // movz x4, #rounds
            ldr_w(ROUND_READ, BASE, ROUND_OFF),      // 2: ldr w5, [x1, #ROUND_OFF]
            subs_x_imm(ROUNDS_LEFT, ROUNDS_LEFT, 1), //    subs x4, x4, #1
            b_ne(-2),                                //    b.ne 2b
            str_w(ROUND_READ, BASE, DONE_OFF),       // str w5, [x1, #DONE_OFF]
        ]);
    }
    code.extend_from_slice(&[
        WFI,   // 1: wfi
        b(-1), //    b 1b
    ]);
    code
}

// The stub's accesses the probe has served, as (offset, value).
#[derive(Default)]
struct Seen {
    writes: Vec<(u64, u64)>,
    reads: Vec<(u64, u64)>,
    // When the probe picked up each read of ROUND_OFF.
    round_times: Vec<Instant>,
}

// What the serving thread has seen, shared with main, which waits on
// `changed` for each access served.
struct Shared {
    seen: Mutex<Seen>,
    changed: Condvar,
}

impl Shared {
    // Waits until `done` holds for what the probe has seen, or fails with
    // `timed_out`'s message once `timeout` has passed.
    fn wait_until<'a>(
        &'a self,
        mut seen: MutexGuard<'a, Seen>,
        timeout: Duration,
        done: impl Fn(&Seen) -> bool,
        timed_out: impl FnOnce(&Seen) -> String,
    ) -> MutexGuard<'a, Seen> {
        let deadline = Instant::now() + timeout;
        while !done(&*seen) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                fail(timed_out(&*seen));
            }
            seen = self.changed.wait_timeout(seen, left).unwrap().0;
        }
        seen
    }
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
fn serve(hsm: Arc<File>, ioreqs: Arc<Ioreqs>, shared: Arc<Shared>) {
    loop {
        ioctl::<u8>(&hsm, ACRN_IOCTL_ATTACH_IOREQ_CLIENT, ptr::null_mut(), "ATTACH_IOREQ_CLIENT");
        for slot in std::iter::once(0usize).chain(SIDEBAND_SLOTS) {
            if ioreqs.processed(slot).load(Ordering::Acquire) == IOREQ_STATE_PROCESSING {
                serve_slot(&hsm, &ioreqs, &shared, slot);
            }
        }
    }
}

// Serves the access in `slot`, then completes the slot and tells the HSM.
fn serve_slot(hsm: &File, ioreqs: &Ioreqs, shared: &Shared, slot: usize) {
    let status = serve_access(ioreqs, &shared.seen, slot);
    ioreqs.write(slot, SLOT_STATUS, status as u32);
    ioreqs.processed(slot).store(IOREQ_STATE_COMPLETE, Ordering::Release);
    let mut notify = AcrnIoreqNotify { vmid: UOS_VMID, reserved: 0, vcpu: slot as u32 };
    ioctl(hsm, ACRN_IOCTL_NOTIFY_REQUEST_FINISH, &mut notify, "NOTIFY_REQUEST_FINISH");
    shared.changed.notify_all();
}

// Answers a read in `slot` and records the access; returns the slot's status.
fn serve_access(ioreqs: &Ioreqs, seen: &Mutex<Seen>, slot: usize) -> i32 {
    let ioreq_type: u32 = ioreqs.read(slot, SLOT_TYPE);
    let direction: u32 = ioreqs.read(slot, SLOT_MMIO_DIRECTION);
    let address: u64 = ioreqs.read(slot, SLOT_MMIO_ADDRESS);
    let size: u64 = ioreqs.read(slot, SLOT_MMIO_SIZE);
    if ioreq_type != IOREQ_TYPE_MMIO || address < MMIO_BASE || address >= MMIO_BASE + MMIO_SIZE {
        println!("hsm_probe: unexpected ioreq type {} addr {:#x}", ioreq_type, address);
        return ZX_ERR_NOT_FOUND;
    }
    let offset = address - MMIO_BASE;
    if direction == IOREQ_DIR_READ && offset == ROUND_OFF {
        // Timed: no print, which would dwarf the round trip.
        let now = Instant::now();
        ioreqs.write(slot, SLOT_MMIO_VALUE, 0u64);
        seen.lock().unwrap().round_times.push(now);
    } else if direction == IOREQ_DIR_READ {
        let value = if offset == READ_OFF { READ_VALUE as u64 } else { 0 };
        ioreqs.write(slot, SLOT_MMIO_VALUE, value);
        println!("hsm_probe: read  {:#x} ({} bytes) -> {:#x}", offset, size, value);
        seen.lock().unwrap().reads.push((offset, value));
    } else {
        let value: u64 = ioreqs.read(slot, SLOT_MMIO_VALUE);
        println!("hsm_probe: write {:#x} ({} bytes) <- {:#x}", offset, size, value);
        seen.lock().unwrap().writes.push((offset, value));
    }
    ZX_OK
}

// Prints the timed loop's round trips: the gaps between successive reads.
fn report_rounds(round_times: &[Instant], rounds: u32) {
    if round_times.len() != rounds as usize {
        fail(format!("{} timed reads, expected {}", round_times.len(), rounds));
    }
    let mut gaps: Vec<u64> =
        round_times.windows(2).map(|w| w[1].duration_since(w[0]).as_nanos() as u64).collect();
    let total: u64 = gaps.iter().sum();
    gaps.sort_unstable();
    let percentile = |p: usize| gaps[(gaps.len() - 1) * p / 100];
    println!(
        "HSM_PROBE_ROUNDS n={} gaps={} total_us={} mean_ns={} p50_ns={} p99_ns={} min_ns={} max_ns={}",
        rounds,
        gaps.len(),
        total / 1000,
        total / gaps.len() as u64,
        percentile(50),
        percentile(99),
        gaps[0],
        gaps[gaps.len() - 1]
    );
}

// How long the stub gets for its round trip, and for its timed loop.
const ROUND_TRIP_TIMEOUT: Duration = Duration::from_secs(120);
const TIMED_LOOP_TIMEOUT: Duration = Duration::from_secs(900);

struct Options {
    // --exit: exit once done rather than hold the VM.
    exit_when_done: bool,
    // --rounds N: the timed loop's reads; 0 for no timed loop.
    rounds: u32,
}

fn parse_args() -> Options {
    let args: Vec<String> = env::args().collect();
    let exit_when_done = args.iter().any(|a| a == "--exit");
    let rounds: u32 = match args.iter().position(|a| a == "--rounds") {
        Some(i) => args
            .get(i + 1)
            .and_then(|n| n.parse().ok())
            .filter(|n| (2..=MOVZ_IMM_MAX).contains(n))
            .unwrap_or_else(|| fail("--rounds takes a count from 2 to 65535".to_string())),
        None => 0,
    };
    Options { exit_when_done, rounds }
}

fn open(path: &str) -> File {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap_or_else(|e| fail(format!("open {}: {}", path, e)))
}

// Step 1: the VM, with `ioreqs` as its ioreq page.
fn create_vm(hsm: &File, ioreqs: &Ioreqs) {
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
    ioctl(hsm, ACRN_IOCTL_CREATE_VM, &mut create, "CREATE_VM");
    println!("hsm_probe: created vm {}", create.vmid);
}

// Step 2: the VM's memory, as (base, size).
fn allocate_memory(pool: &File) -> (u64, u64) {
    let mut alloc = PoolAllocRequest { vmid: UOS_VMID, size: UOS_MEM_SIZE as usize };
    ioctl(pool, POOL_IOC_ALLOC, &mut alloc, "guest_memory_pool ALLOC");
    let mut query = PoolQueryResponse { base: 0, size: 0 };
    ioctl(pool, POOL_IOC_QUERY, &mut query, "guest_memory_pool QUERY");
    let (base, size) = (query.base, query.size as u64);
    println!("hsm_probe: uos memory {:#x}+{:#x}", base, size);
    if MMIO_BASE + MMIO_SIZE > base && MMIO_BASE < base + size {
        fail(format!("MMIO page {:#x} lies in the uos memory", MMIO_BASE));
    }
    (base, size)
}

// Step 3: the stub, at the start of that memory, cleaned to the point of
// coherency: the UOS starts with its MMU off and fetches uncached.
fn load_stub(pool: &File, rounds: u32) {
    const CACHE_LINE: usize = 64;
    // SAFETY: the pool maps exactly the region it reported.
    unsafe {
        let mem = libc::mmap(
            ptr::null_mut(),
            PAGE_SIZE,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            pool.as_raw_fd(),
            0,
        );
        if mem == libc::MAP_FAILED {
            fail(format!("mmap uos memory: {}", std::io::Error::last_os_error()));
        }
        let code = stub(rounds);
        ptr::copy_nonoverlapping(code.as_ptr(), mem as *mut u32, code.len());
        let mut line = mem as usize;
        while line < mem as usize + code.len() * INSTRUCTION_SIZE {
            std::arch::asm!("dc cvac, {}", in(reg) line);
            line += CACHE_LINE;
        }
        std::arch::asm!("dsb sy");
    }
}

// Step 4: the configuration the uos vmm boots from.
fn set_vm_config(hsm: &File, base: u64, size: u64) {
    let cfg = vm_config(base, size);
    let mut set = AcrnSetVmConfig { data: cfg.as_ptr(), size: cfg.len() as u64 };
    ioctl(hsm, ACRN_IOCTL_SET_VM_CONFIG, &mut set, "SET_VM_CONFIG");
}

// Step 5: the page this device model serves.
fn add_mmio_trap(hsm: &File) {
    let mut mapping =
        AcrnMmioMapping { base: MMIO_BASE, size: MMIO_SIZE, trap_type: TRAP_MMIO_SYNC };
    ioctl(hsm, ACRN_IOCTL_ADD_MMIO_MAPPING, &mut mapping, "ADD_MMIO_MAPPING");
}

// Step 6, first half: the ioreq client, served before the VM starts so that
// no access waits on the start call.
fn start_ioreq_client(hsm: &Arc<File>, ioreqs: &Arc<Ioreqs>, rounds: u32) -> Arc<Shared> {
    ioctl::<u8>(hsm, ACRN_IOCTL_CREATE_IOREQ_CLIENT, ptr::null_mut(), "CREATE_IOREQ_CLIENT");
    let shared = Arc::new(Shared {
        seen: Mutex::new(Seen {
            round_times: Vec::with_capacity(rounds as usize),
            ..Seen::default()
        }),
        changed: Condvar::new(),
    });
    let (hsm, ioreqs, server_shared) = (hsm.clone(), ioreqs.clone(), shared.clone());
    thread::spawn(move || serve(hsm, ioreqs, server_shared));
    shared
}

// Step 6, second half. START_VM returns once the uos vmm has started vCPU 0
// and registered with nebula, and nebula gives that five seconds. Under TCG
// it can take longer, in which case the call fails but the vmm keeps going,
// so a failure here is reported and not fatal: the accesses decide.
fn start_vm(hsm: &File) {
    // SAFETY: START_VM takes no argument.
    let ret = unsafe { libc::ioctl(hsm.as_raw_fd(), ACRN_IOCTL_START_VM as _, 0) };
    if ret < 0 {
        println!("hsm_probe: START_VM: {} (waiting anyway)", std::io::Error::last_os_error());
    } else {
        println!("hsm_probe: started vm {}", UOS_VMID);
    }
}

// Waits for the stub's round trip and checks it, then, with `rounds`, waits
// for its timed loop and reports it.
fn check_stub(shared: &Shared, rounds: u32) {
    let seen = shared.wait_until(
        shared.seen.lock().unwrap(),
        ROUND_TRIP_TIMEOUT,
        |s| s.writes.iter().any(|w| w.0 == ECHO_OFF),
        |s| {
            format!(
                "no write to offset {} within {} s; reads {:?} writes {:?}",
                ECHO_OFF,
                ROUND_TRIP_TIMEOUT.as_secs(),
                s.reads,
                s.writes
            )
        },
    );
    check_round_trip(&seen);
    if rounds == 0 {
        return;
    }
    let seen = shared.wait_until(
        seen,
        TIMED_LOOP_TIMEOUT,
        |s| s.writes.iter().any(|w| w.0 == DONE_OFF),
        |s| {
            format!(
                "{} of {} timed reads within {} s",
                s.round_times.len(),
                rounds,
                TIMED_LOOP_TIMEOUT.as_secs()
            )
        },
    );
    report_rounds(&seen.round_times, rounds);
}

fn check_round_trip(seen: &Seen) {
    let expected = [(WRITE_OFF, STUB_WRITE as u64), (ECHO_OFF, READ_VALUE as u64 + 1)];
    let round_trip_writes: Vec<(u64, u64)> =
        seen.writes.iter().copied().filter(|w| w.0 != DONE_OFF).collect();
    if round_trip_writes != expected || seen.reads != [(READ_OFF, READ_VALUE as u64)] {
        fail(format!(
            "reads {:?} writes {:?}, expected writes {:?}",
            seen.reads, seen.writes, expected
        ));
    }
}

fn main() {
    let options = parse_args();
    let hsm = Arc::new(open(HSM_PATH));
    let pool = open(POOL_PATH);

    let ioreqs = Arc::new(Ioreqs::new());
    create_vm(&hsm, &ioreqs);
    let (base, size) = allocate_memory(&pool);
    load_stub(&pool, options.rounds);
    set_vm_config(&hsm, base, size);
    add_mmio_trap(&hsm);
    let shared = start_ioreq_client(&hsm, &ioreqs, options.rounds);
    start_vm(&hsm);

    check_stub(&shared, options.rounds);
    println!("HSM_PROBE PASS");

    if options.exit_when_done {
        return;
    }
    println!("hsm_probe: holding vm {}; interrupt to destroy it", UOS_VMID);
    loop {
        thread::park();
    }
}
