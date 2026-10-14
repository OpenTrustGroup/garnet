#!/usr/bin/env python3
# SPDX-License-Identifier: BSD-3-Clause

# Copyright 2026 Open Trust Group. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Writes the initramfs crosvm's user VM boots into.

The user VM needs a shell and nothing else. This packs:
  /init                    a static PID 1 (//garnet/bin/guest/tests/uos_init)
  /bin/busybox             the REE's busybox, which bazel-ree builds
  /lib/...                 its dynamic loader and the libraries it needs,
                           from the glibc sysroot the REE is built against
                           (its lib and lib64 directories, --libdir),
                           stripped
  /lib64                   a link to /lib, where glibc's loader looks
  /bin/<applet>            links for the shell's common applets
  /dev/console, /dev/kmsg, /dev/null, nodes, as the kernel has no devtmpfs
  /dev/hvc0
  /proc, /sys              mount points

The result is a gzipped newc cpio, which the kernel unpacks
(CONFIG_RD_GZIP). It has to stay small: the user VM has about 35 MiB free,
and an unstripped glibc alone is 19 MiB, more than its rootfs could take.
"""

import argparse
import collections
import gzip
import os
import stat
import struct
import subprocess
import sys
import tempfile

APPLETS = ["sh", "mount", "echo", "cat", "ls", "uname", "grep", "tty", "sync"]

# ELF64, little-endian (System V gABI): the header fields read here, and the
# program header types and dynamic tags this looks for.
ELF_MAGIC = b"\x7fELF"
EI_CLASS = 4
ELFCLASS64 = 2
E_PHOFF_OFFSET = 0x20
E_PHENTSIZE_OFFSET = 0x36  # e_phentsize, then e_phnum
# p_type, p_flags, p_offset, p_vaddr, p_paddr, p_filesz
PROGRAM_HEADER_FORMAT = "<IIQQQQ"
PT_LOAD = 1
PT_DYNAMIC = 2
PT_INTERP = 3
DYNAMIC_ENTRY_FORMAT = "<qQ"  # d_tag, d_val
DYNAMIC_ENTRY_SIZE = 16
DT_NULL = 0
DT_NEEDED = 1
DT_STRTAB = 5

# The newc cpio format (the kernel's Documentation/driver-api/early-userspace/
# buffer-format.rst): a header, the name and the content, each padded to 4
# bytes; the archive padded to 512.
NEWC_MAGIC = b"070701"
NEWC_ALIGNMENT = 4
CPIO_BLOCK_SIZE = 512
TRAILER_NAME = "TRAILER!!!"

# Device numbers of the nodes /dev holds.
TTY_MAJOR = 4
TTYS0_MINOR = 64
MEM_MAJOR = 1
NULL_MINOR = 3
KMSG_MINOR = 11
HVC_MAJOR = 229
HVC0_MINOR = 0

# A file in the archive; rdev_major and rdev_minor are a device node's.
Entry = collections.namedtuple(
    "Entry", ["mode", "rdev_major", "rdev_minor", "content"]
)


def directory():
    """A directory entry."""
    return Entry(stat.S_IFDIR | 0o755, 0, 0, b"")


def symlink(target):
    """A symlink entry pointing at `target`."""
    return Entry(stat.S_IFLNK | 0o777, 0, 0, target.encode())


def executable(content):
    """A regular, executable file entry holding `content`."""
    return Entry(stat.S_IFREG | 0o755, 0, 0, content)


def char_device(permissions, major, minor):
    """A character device node entry for device `major`:`minor`."""
    return Entry(stat.S_IFCHR | permissions, major, minor, b"")


def newc_header(ino, entry, name_size):
    """The header of `entry`, in the order of the format's fields."""
    fields = {
        "c_ino": ino,
        "c_mode": entry.mode,
        "c_uid": 0,
        "c_gid": 0,
        "c_nlink": 1,
        "c_mtime": 0,
        "c_filesize": len(entry.content),
        "c_devmajor": 0,
        "c_devminor": 0,
        "c_rdevmajor": entry.rdev_major,
        "c_rdevminor": entry.rdev_minor,
        "c_namesize": name_size,
        "c_check": 0,
    }
    return NEWC_MAGIC + b"".join(b"%08X" % value for value in fields.values())


def pad(out, alignment):
    """Pads the bytearray `out` with NULs to a multiple of `alignment`."""
    out.extend(b"\0" * (-len(out) % alignment))


def write_newc(entries):
    """A newc cpio of `entries`, a dict of Entry by path, sorted by path."""
    out = bytearray()
    trailer = (TRAILER_NAME, Entry(0, 0, 0, b""))
    archive = sorted(entries.items()) + [trailer]
    for ino, (name, entry) in enumerate(archive, start=1):
        name_bytes = name.encode() + b"\0"
        out += newc_header(ino, entry, len(name_bytes))
        out += name_bytes
        pad(out, NEWC_ALIGNMENT)
        out += entry.content
        pad(out, NEWC_ALIGNMENT)
    pad(out, CPIO_BLOCK_SIZE)
    return bytes(out)


def program_headers(content):
    """(p_type, p_offset, p_vaddr, p_filesz) of each program header."""
    (phoff,) = struct.unpack_from("<Q", content, E_PHOFF_OFFSET)
    phentsize, phnum = struct.unpack_from("<HH", content, E_PHENTSIZE_OFFSET)
    headers = []
    for index in range(phnum):
        p_type, _, p_offset, p_vaddr, _, p_filesz = struct.unpack_from(
            PROGRAM_HEADER_FORMAT, content, phoff + index * phentsize
        )
        headers.append((p_type, p_offset, p_vaddr, p_filesz))
    return headers


def dynamic_tags(content, offset, size):
    """(d_tag, d_val) of each dynamic entry before DT_NULL."""
    tags = []
    for entry in range(offset, offset + size, DYNAMIC_ENTRY_SIZE):
        tag, value = struct.unpack_from(DYNAMIC_ENTRY_FORMAT, content, entry)
        if tag == DT_NULL:
            break
        tags.append((tag, value))
    return tags


def file_offset(loads, address):
    """The file offset of `address` in the PT_LOAD segment holding it."""
    for vaddr, offset, filesz in loads:
        if vaddr <= address < vaddr + filesz:
            return address - vaddr + offset
    return address


def c_string(content, start):
    """The NUL-terminated string at offset `start` of `content`."""
    end = content.index(b"\0", start)
    return content[start:end].decode()


def elf_needs(content):
    """Returns (interpreter, [DT_NEEDED]) of a little-endian ELF64."""
    if content[:4] != ELF_MAGIC or content[EI_CLASS] != ELFCLASS64:
        raise ValueError("not an ELF64 file")
    interp, dynamic, loads = None, None, []
    for p_type, p_offset, p_vaddr, p_filesz in program_headers(content):
        if p_type == PT_INTERP:
            interp = content[p_offset : p_offset + p_filesz].rstrip(b"\0")
            interp = interp.decode()
        elif p_type == PT_DYNAMIC:
            dynamic = (p_offset, p_filesz)
        elif p_type == PT_LOAD:
            loads.append((p_vaddr, p_offset, p_filesz))
    if dynamic is None:
        return interp, []
    tags = dynamic_tags(content, *dynamic)
    strtab_address = next(value for tag, value in tags if tag == DT_STRTAB)
    strtab = file_offset(loads, strtab_address)
    needed = [
        c_string(content, strtab + value)
        for tag, value in tags
        if tag == DT_NEEDED
    ]
    return interp, needed


class Initramfs:
    """The entries of the initramfs being built.

    Attributes:
        entries: Entry by path in the archive.
        libdirs: the sysroot directories libraries are taken from, in
            search order.
        objcopy: the llvm-objcopy that strips them.
        inputs: the set every file read is added to, for the depfile.
    """

    def __init__(self, libdirs, objcopy, inputs):
        self.entries = {}
        self.libdirs = libdirs
        self.objcopy = objcopy
        self.inputs = inputs

    def read(self, path):
        """Returns the content of `path`, recording it as an input."""
        self.inputs.add(path)
        with open(path, "rb") as f:
            return f.read()

    def add_directories(self):
        """Adds the top-level directories and the lib64 link."""
        for name in ["bin", "lib", "dev", "proc", "sys"]:
            self.entries[name] = directory()
        # A glibc built with its libraries in lib64 (the Arm GNU Toolchain's)
        # looks for them there.
        self.entries["lib64"] = symlink("lib")

    def find_lib(self, name):
        """The path of library `name` in the first libdir holding it."""
        for libdir in self.libdirs:
            path = os.path.join(libdir, name)
            if os.path.lexists(path):
                return path
        raise ValueError(
            "%s is in none of %s" % (name, ", ".join(self.libdirs))
        )

    def add_lib(self, name):
        """Copies library `name` and those it needs from the sysroot to lib/.

        Symlinks stay symlinks; files are stripped.
        """
        dest = "lib/" + name
        if dest in self.entries:
            return
        path = self.find_lib(name)
        if os.path.islink(path):
            target = os.readlink(path)
            self.entries[dest] = symlink(target)
            self.add_lib(os.path.basename(target))
            return
        content = self.read(path)
        for needed in elf_needs(content)[1]:
            self.add_lib(needed)
        self.entries[dest] = executable(self.stripped(path, name))

    def stripped(self, path, name):
        """The content of the library at `path` with its symbols stripped."""
        # llvm-objcopy writes its output by renaming over it, so read the
        # result back by name.
        with tempfile.TemporaryDirectory() as tmp:
            stripped = os.path.join(tmp, name)
            subprocess.check_call([self.objcopy, "--strip-all", path, stripped])
            with open(stripped, "rb") as f:
                return f.read()

    def add_busybox(self, busybox):
        """Adds busybox, the libraries it needs and its applets' links."""
        content = self.read(busybox)
        self.entries["bin/busybox"] = executable(content)
        interp, needed = elf_needs(content)
        if not interp or not interp.startswith("/lib/"):
            raise ValueError("busybox wants interpreter %r" % interp)
        for name in [os.path.basename(interp)] + needed:
            self.add_lib(name)
        for applet in APPLETS:
            self.entries["bin/" + applet] = symlink("busybox")

    def add_device_nodes(self):
        """Adds the /dev nodes, as the kernel has no devtmpfs."""
        # The REE kernel appends its built-in command line, console=ttynull
        # included, after the one crosvm passes, and the last console=
        # becomes /dev/console. The kernel opens init's stdio through this
        # node by path, so making it ttyS0 puts init and the shell on
        # crosvm's UART.
        self.entries["dev/console"] = char_device(0o600, TTY_MAJOR, TTYS0_MINOR)
        self.entries["dev/kmsg"] = char_device(0o644, MEM_MAJOR, KMSG_MINOR)
        # Anything that discards output opens this: init's helpers do, and so
        # does Rust's Stdio::null().
        self.entries["dev/null"] = char_device(0o666, MEM_MAJOR, NULL_MINOR)
        # The first virtio console, where init puts the shell when crosvm
        # gives the user VM one.
        self.entries["dev/hvc0"] = char_device(0o600, HVC_MAJOR, HVC0_MINOR)


def build(init, busybox, libdirs, objcopy, inputs):
    """Returns the gzipped initramfs, adding the files it read to `inputs`."""
    initramfs = Initramfs(libdirs, objcopy, inputs)
    initramfs.add_directories()
    initramfs.add_busybox(busybox)
    initramfs.add_device_nodes()
    initramfs.entries["init"] = executable(initramfs.read(init))
    return gzip.compress(write_newc(initramfs.entries), mtime=0)


def main():
    """Writes the initramfs and its depfile; returns the exit status."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--init", required=True)
    parser.add_argument("--busybox", required=True)
    parser.add_argument(
        "--libdir",
        required=True,
        action="append",
        help="a directory of the sysroot's libraries, "
        "searched in the order given",
    )
    parser.add_argument("--objcopy", required=True)
    parser.add_argument("--output", required=True)
    parser.add_argument("--depfile", required=True)
    args = parser.parse_args()

    # bazel-ree's //:generate-cpio-rootfs builds busybox; fx full-build runs
    # it before the GN build on venus-ci. Fail rather than ship a user VM
    # that cannot boot.
    if not os.path.isfile(args.busybox):
        print(
            "error: %s is missing; run fx bazel-ree" % args.busybox,
            file=sys.stderr,
        )
        return 1

    inputs = set()
    image = build(args.init, args.busybox, args.libdir, args.objcopy, inputs)
    with open(args.output, "wb") as f:
        f.write(image)
    with open(args.depfile, "w") as f:
        f.write("%s: %s\n" % (args.output, " ".join(sorted(inputs))))
    return 0


if __name__ == "__main__":
    sys.exit(main())
