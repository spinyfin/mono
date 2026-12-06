#!/usr/bin/env python3
"""Render a worker plist with reviewed store caps and existing concurrency.

Reads an existing host plist and writes XML to stdout. Does not install files,
restart services, or remove data. See ../README.md for the deployment budget.
"""

import argparse
import copy
import plistlib
import sys


GB = 1_000_000_000
# Indexed content cap; APFS variants share blocks, not a second full store.
# Keep zakalwe's smaller cap; never turn an existing lower cap into a raise.
STORE_GB = dict(anaplian=40, skaffen=40, arbitrary=40, determinist=40,
                rascal=40, zakalwe=25)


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
    # Migrate a candidate using the former split without raising its cap.
    previous_content = env.pop("NL_WORKER_CONTENT_MAX_BYTES", None)
    if previous_content is not None:
        budget = min(budget, int(previous_content))
    if budget <= 0 or int(env["NL_WORKER_SLOTS"]) <= 0:
        raise ValueError("store cap and worker slots must be positive")
    env["NL_WORKER_STORE_MAX_BYTES"] = str(budget)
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
