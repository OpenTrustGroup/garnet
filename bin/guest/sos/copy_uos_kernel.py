#!/usr/bin/env python3
# SPDX-License-Identifier: BSD-3-Clause

# Copyright 2026 Open Trust Group. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Copies the REE kernel Image for crosvm's user VM onto the test disk.

The Image is built by bazel-ree. `fx full-build` builds it before the GN
build on venus-ci, so it is there when this runs. If it is not, this fails
rather than putting an empty kernel on the disk, which would only surface
later as a user VM that never boots.
"""

import argparse
import os
import shutil
import sys


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--image', required=True)
    parser.add_argument('--output', required=True)
    parser.add_argument('--depfile', required=True)
    args = parser.parse_args()

    if not os.path.isfile(args.image) or os.path.getsize(args.image) == 0:
        print('error: the REE kernel %s is missing or empty. Build it first '
              'with `fx bazel-ree` (fx full-build does this on venus-ci).'
              % args.image, file=sys.stderr)
        return 1
    shutil.copyfile(args.image, args.output)

    with open(args.depfile, 'w') as f:
        f.write('%s: %s\n' % (args.output, args.image))
    return 0


if __name__ == '__main__':
    sys.exit(main())
