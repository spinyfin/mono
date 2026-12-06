#!/usr/bin/env python3
"""Read APFS private allocation without counting shared clone blocks twice.

Run on a drained Mac for a stable inventory. Private bytes exclude shared
extents, so they are not the physical total of a clone family. Use df for
volume free space; allocated bytes are du-like and may count clones again.
"""

import argparse
import ctypes
import json
import os
import struct
import stat

LIBC = ctypes.CDLL(None, use_errno=True)


def private_size(path):
    # sys/attr.h: ATTR_CMNEXT_PRIVATESIZE in forkattr, extended common options.
    attrs = struct.pack("=HHIIIII", 5, 0, 0, 0, 0, 0, 0x8)
    result = ctypes.create_string_buffer(12)
    if LIBC.getattrlist(os.fsencode(path), attrs, result, len(result), 0x20):
        error = ctypes.get_errno()
        raise OSError(error, os.strerror(error), path)
    length, size = struct.unpack("=IQ", result.raw)
    if length != 12:
        raise ValueError(f"unexpected private-size response for {path}: {length}")
    return size


def measure(root):
    seen = set()
    totals = dict(path=root, files=0, allocated_bytes=0, private_bytes=0,
                  vanished=0)

    def fail(error):
        raise error

    for directory, _, files in os.walk(root, onerror=fail):
        for name in files:
            path = os.path.join(directory, name)
            try:
                info = os.stat(path, follow_symlinks=False)
                if not stat.S_ISREG(info.st_mode):
                    continue
                inode = (info.st_dev, info.st_ino)
                if inode in seen:
                    continue
                size = private_size(path)
                seen.add(inode)
                totals["files"] += 1
                totals["allocated_bytes"] += info.st_blocks * 512
                totals["private_bytes"] += size
            except FileNotFoundError:
                totals["vanished"] += 1
    return totals


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("paths", nargs="+")
    args = parser.parse_args()
    for path in args.paths:
        path = os.path.abspath(os.path.expanduser(path))
        if not os.path.isdir(path):
            parser.error(f"not a directory: {path}")
        print(json.dumps(measure(path)), flush=True)


if __name__ == "__main__":
    main()
