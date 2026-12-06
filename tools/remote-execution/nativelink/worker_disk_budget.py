#!/usr/bin/env python3
"""Render a worker plist with space for CAS executable variants and active work.

Reads an existing host plist and writes XML to stdout. Does not install files,
restart services, or remove data. See ../README.md for the deployment budget.
"""

import argparse
import copy
import plistlib
import sys


GB = 1_000_000_000
# Store envelope includes content, its executable copies, and transient writes.
# Keep zakalwe's smaller envelope; never turn an existing lower cap into a raise.
STORE_GB = dict(anaplian=40, skaffen=40, arbitrary=40, determinist=40,
                rascal=40, zakalwe=25)
TRANSIENT_GB = 4


def configure(plist):
    result = copy.deepcopy(plist)
    if result.get("Label") != "com.brianduff.nativelink":
        raise ValueError("expected the NativeLink worker LaunchAgent")
    env = result["EnvironmentVariables"]
    host = env["NL_WORKER_NAME"]
    if host not in STORE_GB:
        raise ValueError(f"no reviewed disk budget for {host}")
    current = int(env["NL_WORKER_STORE_MAX_BYTES"])
    budget = min(current, STORE_GB[host] * GB)
    if budget <= TRANSIENT_GB * GB:
        raise ValueError("store budget must exceed the 4 GB transient reserve")
    # max_bytes accounts for content alone. NativeLink 1.8.6 keeps a separate
    # .exec variant of each executable blob and removes it on content eviction.
    # APFS may share its blocks; the split is a conservative planning allowance.
    content = (budget - TRANSIENT_GB * GB) // 2
    if "NL_WORKER_CONTENT_MAX_BYTES" in env:
        content = min(content, int(env["NL_WORKER_CONTENT_MAX_BYTES"]))
    slots = int(env["NL_WORKER_SLOTS"])
    if content <= 0 or slots <= 0:
        raise ValueError("content cap and worker slots must be positive")
    env["NL_WORKER_STORE_MAX_BYTES"] = str(budget)
    env["NL_WORKER_CONTENT_MAX_BYTES"] = str(content)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--plist", required=True, help="existing host worker plist")
    args = parser.parse_args()
    with open(args.plist, "rb") as source:
        configured = configure(plistlib.load(source))
    sys.stdout.buffer.write(plistlib.dumps(configured))


if __name__ == "__main__":
    main()
