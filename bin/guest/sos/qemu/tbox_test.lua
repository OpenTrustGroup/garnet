-- SPDX-License-Identifier: BSD-3-Clause

print("we are in tbox test config lua")

-- The tbox guest as the host tests use it. The production tbox.lua beside this
-- one configures the guest a product ships; this one configures the guest the
-- guest tests launch, exercise and destroy, so it carries the devices those
-- tests need and leaves out everything that ties a guest to the TEE.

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
-- the first and only block device this configuration asks for.
sos_config:setBlockDevice("/pkg/data/test_utils.romfs")

-- vgic percpu_interrupt
sos_config:setVgicPercpuIrq(15)

-- vgic interrupts
local interrupts = {
    "36-69",
    "71-149",
    "152-177",
    "179",
    "181-190",
    "201-220",
    "225-244",
    "246-251",
    "253",
    "255",
    "257-379",
    "381-512"
}
for _, spec in ipairs(interrupts) do
    for irq in spec:gmatch("%d+") do
        local start_irq = tonumber(irq)
        local hyphen_index = spec:find("-", nil, true)

        if hyphen_index then
            local end_irq = tonumber(spec:sub(hyphen_index + 1))
            for i = start_irq, end_irq do
                sos_config:setVgicIrq(i)
            end
            break
        else
            sos_config:setVgicIrq(start_irq)
        end
    end
end

-- ipc-mbox
sos_config:setIpcMbox(150, 151)

-- vhm-irq
sos_config:setVhmIrq(254)

-- guest-reserved-memory
-- Sized for this guest rather than for a product: tbox runs in the 512 MiB
-- "grt,tbox-reserved" region, so neither sos.lua's 256 MiB nor the vmm's
-- 1536 MiB default leaves the guest enough memory to boot.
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

print("tbox test config ending... lua")
