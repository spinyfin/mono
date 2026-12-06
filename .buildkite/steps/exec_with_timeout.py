#!/usr/bin/env python3
"""Run a command with a wall-clock timeout, SIGTERM then SIGKILL, process group.

Used by changelog-release.sh so macOS (no GNU timeout) and Linux share one
implementation. On timeout the process group is SIGTERM'd so git can drop
lockfiles, then SIGKILL'd after a short grace period.
"""

from __future__ import annotations

import os
import signal
import subprocess
import sys

TERM_GRACE_SECS = 5


def main(argv: list[str]) -> int:
    if len(argv) < 3:
        print("usage: exec_with_timeout.py TIMEOUT_SECS CMD...", file=sys.stderr)
        return 2
    timeout = int(argv[1])
    cmd = argv[2:]
    cmd_text = " ".join(cmd)
    try:
        proc = subprocess.Popen(cmd, start_new_session=True)
    except OSError as exc:
        print(f"failed to start {cmd_text}: {exc}", file=sys.stderr)
        return 127
    try:
        return int(proc.wait(timeout=timeout))
    except subprocess.TimeoutExpired:
        print(f"command timed out after {timeout}s: {cmd_text}", file=sys.stderr)
        terminate_group(proc)
        return 124


def terminate_group(proc: subprocess.Popen) -> None:
    try:
        os.killpg(proc.pid, signal.SIGTERM)
    except ProcessLookupError:
        pass
    try:
        proc.wait(timeout=TERM_GRACE_SECS)
        return
    except subprocess.TimeoutExpired:
        pass
    except ProcessLookupError:
        return
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    try:
        proc.wait(timeout=1)
    except (subprocess.TimeoutExpired, ProcessLookupError):
        pass


if __name__ == "__main__":
    sys.exit(main(sys.argv))
