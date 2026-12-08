"""Owner-run A/B diagnostic; never called by the release preflight."""

import argparse
import os
from pathlib import Path
import platform
import re
import signal
import socket
import subprocess

from local_network import check


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("variant", choices=("bare", "metadata"))
    parser.add_argument("--team", required=True)
    parser.add_argument("--hub", default="rbe.local")
    args = parser.parse_args()
    if platform.system() != "Darwin" or os.geteuid() == 0:
        raise RuntimeError("Run on the Mac as the worker login user, never root")
    if not re.fullmatch(r"[A-Z0-9]{10}", args.team):
        raise ValueError("Expected Apple team ID is required")
    def interrupted(signum, _frame):
        raise RuntimeError(f"Identity comparison interrupted by signal {signum}")
    for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, interrupted)
    root = Path(__file__).resolve().parent
    binary = root / args.variant / "nativelink"
    subprocess.run(["bash", str(root / "sign-boss-app.sh"), "verify-tool", str(binary),
                    "com.brianduff.nativelink"], check=True,
                   env={**os.environ, "BOSS_DEVELOPER_TEAM_ID": args.team})
    print(f"Identity comparison: {args.variant}. This result does not approve a worker rollout.", flush=True)
    check(binary, {"home": str(Path.home()), "name": socket.gethostname().split(".")[0],
                   "hub_host": args.hub}, grant=True)


if __name__ == "__main__":
    main()
