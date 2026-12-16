-- SPDX-License-Identifier: BSD-3-Clause

-- Copyright 2026 Open Trust Group. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.

print("we are in test guest config lua")

-- What every guest the guest tests launch has in common. The production
-- tbox.lua beside this one configures the guest a product ships; this one
-- configures the guests the tests launch, exercise and destroy, so it carries
-- the devices those tests need and leaves out everything that ties a guest to
-- the TEE. Each guest table entry runs a file of its own that runs this one
-- and then adds its role's part (guest_manager_ci.pb.txt): sos_test.lua the
-- VHM interrupt, tbox_test.lua and tbox2_test.lua the federated-learning
-- edge's and aggregator's identity disks.

--  cpus
--  One, matching the single cpu node in tbox_test_dts: a second vcpu never
--  finishes binding under QEMU and leaves the guest stalled in its SMP bringup.
sos_config:setCpus(1)

--  vgic
--  gicd_paddr
--  gicr_paddr
--[[
void setVgicPaddr(size_t gicd, size_t gicr)
--]]
sos_config:setVgicPaddr(0x8000000, 0x80a0000)

-- The guest talks over the vmm's virtio-console, which hands its other end out
-- as a socket; there is no UART in the guest device tree.
--
-- INITTAB picks the inittab that the rootfs init wrapper installs. The default
-- one starts the services a production REE runs, several of which wait forever
-- on a TEE that a guest cannot reach under QEMU; the guest test inittab leaves
-- those out and offers a shell on hvc0, announcing itself first so a host test
-- knows when the shell is there.
--
-- rootfstype=ramfs makes the root filesystem ramfs rather than tmpfs. A tmpfs
-- rootfs is limited to half the memory the kernel has when it mounts it, which
-- for this guest is half of the 512 MiB region less the 64 MiB the initrd still
-- occupies, or about 187 MiB. The REE initramfs unpacked to 186.5 MiB of files
-- and did not fit: the unpack of its last file failed with ENOSPC, and because
-- the unpacker leaves that file open for writing, every later attempt to
-- execute it failed with ETXTBSY ("Text file busy"). It is 167.8 MiB now that
-- the test utilities ride a disk, so it would fit, but that margin belongs to
-- an archive every venue adds to and this flag costs nothing: ramfs has no
-- such limit.
sos_config:setCmdline("console=hvc0 rootfstype=ramfs INITTAB=/etc/inittab.guest_test")

-- The out-of-process virtio-vsock device, whose HostVsockEndpoint can open a
-- connection to the guest as well as accept one. The host guest tests drive this
-- guest and need both directions; nothing in the QEMU image needs the
-- in-process device, whose own tests run without a guest.
sos_config:setVsockDevice("proxy")

-- The guest-side test utilities, on a read-only romfs disk the guest mounts at
-- /test_utils once it finds it. They are packed into the sos package rather
-- than into the REE rootfs, which every guest of every venue shares and which
-- has no room to spare; /pkg/data is this vmm's own package, so the path is the
-- one the sos package gives its resource. The guest sees the disk as /dev/vda,
-- the first block device this configuration asks for.
sos_config:setBlockDevice("/pkg/data/test_utils.romfs")

-- vgic percpu_interrupt
-- None, and for the same reason as the interrupt table below: the vmm passes a
-- percpu interrupt through to the guest as well, one guest at a time. A second
-- guest is worse off here than with an SPI, because GicRedistributor::BindVcpu
-- checks the bind rather than reporting it, so the collision aborts the vmm
-- from the vcpu thread once the guest is already running. Nothing this guest
-- runs raises a physical percpu interrupt.

-- vgic interrupts
-- None. A production configuration lists the SPIs the guest owns, and the vmm
-- binds each of them as a physical interrupt passed through to that guest. A
-- physical interrupt belongs to one guest at a time, so a second guest asking
-- for the same list is refused with ZX_ERR_ALREADY_BOUND and its vmm exits
-- before the guest starts. This guest owns no hardware -- its console, its
-- block devices and its vsock are all virtual, and the interrupts they raise
-- are injected by the vmm rather than passed through -- so it asks for none,
-- and two of these guests can run side by side.

-- ipc-mbox
sos_config:setIpcMbox(150, 151)

-- guest-reserved-memory
-- Sized for these guests rather than for a product: each runs in a 512 MiB
-- reserved region ("grt,tbox-reserved", "grt,tbox2-reserved"), so neither
-- sos.lua's 256 MiB nor the vmm's 1536 MiB default leaves the guest enough
-- memory to boot.
sos_config:setGuestReservedMemory(32)

-- vsock-irqs
VsockIrqs = {380, 382}
for i = 1, #VsockIrqs do
    sos_config:setVsockIrqs(VsockIrqs[i])
end

-- No vTEE notifier IRQ and no tipc queue notifier IRQ: this guest has no TEE to
-- reach. That is also what lets a test destroy it. The vmm creates a TEE VM
-- only for a guest that has a vTEE, and the secure VM_DESTROYED call that does
-- not return under QEMU is only made for a VM the TEE was told about.

print("test guest config ending... lua")
