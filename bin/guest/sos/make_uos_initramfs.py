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
import gzip
import os
import stat
import struct
import subprocess
import sys
import tempfile

APPLETS = ['sh', 'mount', 'echo', 'cat', 'ls', 'uname', 'grep', 'tty']


def write_newc(entries):
    out = bytearray()
    ino = 1
    for name, (mode, rmaj, rmin, content) in sorted(entries.items()) + [
            ('TRAILER!!!', (0, 0, 0, b''))]:
        bname = name.encode() + b'\0'
        fields = [ino, mode, 0, 0, 1, 0, len(content), 0, 0, rmaj, rmin,
                  len(bname), 0]
        out += b'070701' + b''.join(b'%08X' % v for v in fields)
        out += bname
        out += b'\0' * (-len(out) % 4)
        out += content
        out += b'\0' * (-len(out) % 4)
        ino += 1
    out += b'\0' * (-len(out) % 512)
    return bytes(out)


def elf_needs(content):
    """Returns (interpreter, [DT_NEEDED]) of a little-endian ELF64."""
    if content[:4] != b'\x7fELF' or content[4] != 2:
        raise ValueError('not an ELF64 file')
    phoff, = struct.unpack_from('<Q', content, 0x20)
    phentsize, phnum = struct.unpack_from('<HH', content, 0x36)
    interp, dynamic, loads = None, None, []
    for i in range(phnum):
        p_type, _, p_offset, p_vaddr, _, p_filesz = struct.unpack_from(
            '<IIQQQQ', content, phoff + i * phentsize)
        if p_type == 3:
            interp = content[p_offset:p_offset + p_filesz].rstrip(b'\0')
            interp = interp.decode()
        elif p_type == 2:
            dynamic = (p_offset, p_filesz)
        elif p_type == 1:
            loads.append((p_vaddr, p_offset, p_filesz))
    if dynamic is None:
        return interp, []
    tags = []
    for off in range(dynamic[0], dynamic[0] + dynamic[1], 16):
        tag, val = struct.unpack_from('<qQ', content, off)
        if tag == 0:
            break
        tags.append((tag, val))
    strtab = next(v for t, v in tags if t == 5)
    for vaddr, offset, filesz in loads:
        if vaddr <= strtab < vaddr + filesz:
            strtab = strtab - vaddr + offset
            break
    needed = []
    for tag, val in tags:
        if tag == 1:
            end = content.index(b'\0', strtab + val)
            needed.append(content[strtab + val:end].decode())
    return interp, needed


def build(init, busybox, libdirs, objcopy, inputs):
    out = {}
    for d in ['bin', 'lib', 'dev', 'proc', 'sys']:
        out[d] = (stat.S_IFDIR | 0o755, 0, 0, b'')
    # A glibc built with its libraries in lib64 (the Arm GNU Toolchain's)
    # looks for them there.
    out['lib64'] = (stat.S_IFLNK | 0o777, 0, 0, b'lib')

    def read(path):
        inputs.add(path)
        with open(path, 'rb') as f:
            return f.read()

    def find_lib(name):
        for libdir in libdirs:
            path = os.path.join(libdir, name)
            if os.path.lexists(path):
                return path
        raise ValueError('%s is in none of %s' % (name, ', '.join(libdirs)))

    def add_lib(name):
        """Copies `name` from the sysroot to lib/, keeping symlinks as
        such."""
        dest = 'lib/' + name
        if dest in out:
            return
        path = find_lib(name)
        if os.path.islink(path):
            target = os.readlink(path)
            out[dest] = (stat.S_IFLNK | 0o777, 0, 0, target.encode())
            add_lib(os.path.basename(target))
            return
        content = read(path)
        for needed in elf_needs(content)[1]:
            add_lib(needed)
        # llvm-objcopy writes its output by renaming over it, so read the
        # result back by name.
        with tempfile.TemporaryDirectory() as tmp:
            stripped = os.path.join(tmp, name)
            subprocess.check_call([objcopy, '--strip-all', path, stripped])
            with open(stripped, 'rb') as f:
                content = f.read()
        out[dest] = (stat.S_IFREG | 0o755, 0, 0, content)

    content = read(busybox)
    out['bin/busybox'] = (stat.S_IFREG | 0o755, 0, 0, content)
    interp, needed = elf_needs(content)
    if not interp or not interp.startswith('/lib/'):
        raise ValueError('busybox wants interpreter %r' % interp)
    for name in [os.path.basename(interp)] + needed:
        add_lib(name)

    for applet in APPLETS:
        out['bin/' + applet] = (stat.S_IFLNK | 0o777, 0, 0, b'busybox')
    # The REE kernel appends its built-in command line, console=ttynull
    # included, after the one crosvm passes, and the last console= becomes
    # /dev/console. The kernel opens init's stdio through this node by path,
    # so making it ttyS0 (4:64) puts init and the shell on crosvm's UART.
    out['dev/console'] = (stat.S_IFCHR | 0o600, 4, 64, b'')
    out['dev/kmsg'] = (stat.S_IFCHR | 0o644, 1, 11, b'')
    # Anything that discards output opens this: init's helpers do, and so
    # does Rust's Stdio::null().
    out['dev/null'] = (stat.S_IFCHR | 0o666, 1, 3, b'')
    # The first virtio console (229:0), where init puts the shell when
    # crosvm gives the user VM one.
    out['dev/hvc0'] = (stat.S_IFCHR | 0o600, 229, 0, b'')
    out['init'] = (stat.S_IFREG | 0o755, 0, 0, read(init))
    return gzip.compress(write_newc(out), mtime=0)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--init', required=True)
    parser.add_argument('--busybox', required=True)
    parser.add_argument('--libdir', required=True, action='append',
                        help='a directory of the sysroot\'s libraries, '
                        'searched in the order given')
    parser.add_argument('--objcopy', required=True)
    parser.add_argument('--output', required=True)
    parser.add_argument('--depfile', required=True)
    args = parser.parse_args()

    # bazel-ree's //:generate-cpio-rootfs builds busybox; fx full-build runs
    # it before the GN build on venus-ci. Fail rather than ship a user VM
    # that cannot boot.
    if not os.path.isfile(args.busybox):
        print('error: %s is missing; run fx bazel-ree' % args.busybox,
              file=sys.stderr)
        return 1

    inputs = set()
    image = build(args.init, args.busybox, args.libdir, args.objcopy, inputs)
    with open(args.output, 'wb') as f:
        f.write(image)
    with open(args.depfile, 'w') as f:
        f.write('%s: %s\n' % (args.output, ' '.join(sorted(inputs))))
    return 0


if __name__ == '__main__':
    sys.exit(main())
