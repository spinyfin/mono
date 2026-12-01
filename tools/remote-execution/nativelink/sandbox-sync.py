#!/usr/bin/env python3
"""Validate and atomically install only the public repository's main sandbox."""

import fcntl
import hashlib
import logging
import os
from pathlib import Path
import subprocess
import tempfile
import urllib.request

MAIN_URL = "https://raw.githubusercontent.com/spinyfin/mono/refs/heads/main/tools/test-sandbox/linux_remote_action_sandbox.sh"
MAX_BYTES = 128 * 1024


def download():
    with urllib.request.urlopen(MAIN_URL, timeout=30) as response:
        if response.url != MAIN_URL:
            raise ValueError("refusing a redirected sandbox source")
        content = response.read(MAX_BYTES + 1)
    if not content.startswith(b"#!/bin/bash\n") or len(content) > MAX_BYTES:
        raise ValueError("main did not return a bounded bash script")
    return content


def validate(candidate):
    subprocess.run(["/bin/bash", "-n", str(candidate)], check=True, timeout=10)
    if not os.access("/usr/bin/bwrap", os.X_OK):
        raise RuntimeError("/usr/bin/bwrap is missing or not executable")
    # Exercise both build and test /tmp modes through the candidate itself.
    # The sibling sentinel must be read-only; the action directory must work.
    with tempfile.TemporaryDirectory(dir=candidate.parent) as temporary:
        root = Path(temporary)
        action = root / "action"
        work = action / "work"
        work.mkdir(parents=True)
        sentinel = root / "readonly"
        sentinel.write_text("keep\n")
        probe = r'''set -eu
test "$(/usr/bin/readlink /proc/self/ns/net)" != "$1"
test "$(/usr/bin/readlink /proc/self/ns/pid)" != "$2"
# The action bind creates its own parent directories under /home. Its
# sibling sentinel must still be hidden, even though /home is not empty.
case "$3" in /home/*) test ! -e "$3" ;; esac
test ! -S /run/dbus/system_bus_socket
if (echo changed > "$3") 2>/dev/null; then exit 1; fi
echo ok > /tmp/probe-output
test "$(umask)" = 0022
echo ok > probe-output
'''
        for test_mode in (False, True):
            output = work / "probe-output"
            output.unlink(missing_ok=True)
            env = {"NL_ACTION_DIRECTORY": str(action)}
            if test_mode:
                env["TEST_TMPDIR"] = "/tmp/probe-test"
            subprocess.run(
                ["/bin/bash", str(candidate), "/bin/bash", "-c", probe,
                 "sandbox-self-test", os.readlink("/proc/self/ns/net"),
                 os.readlink("/proc/self/ns/pid"), str(sentinel)],
                cwd=work, env=env, check=True, timeout=30,
            )
            if output.read_text() != "ok\n":
                raise RuntimeError("sandbox self-test did not complete the action")
        if sentinel.read_text() != "keep\n":
            raise RuntimeError("sandbox self-test changed the read-only sentinel")


def sync(directory):
    directory.mkdir(parents=True, exist_ok=True)
    with (directory / ".sandbox-sync.lock").open("w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        content = download()
        installed = directory / "action-sandbox.sh"
        digest = hashlib.sha256(content).hexdigest()
        # All staging files live on the destination filesystem. Neither a
        # partial download nor a failed validation can replace the entrypoint.
        with tempfile.TemporaryDirectory(prefix=".sandbox-sync-", dir=directory) as temporary:
            candidate = Path(temporary) / "candidate"
            candidate.write_bytes(content)
            candidate.chmod(0o755)
            validate(candidate)
            if installed.exists() and installed.read_bytes() == content and os.access(installed, os.X_OK):
                logging.info("main already installed and validated sha256=%s", digest)
                return
            if installed.exists():
                previous = Path(temporary) / "previous"
                previous.write_bytes(installed.read_bytes())
                previous.chmod(0o755)
                os.replace(previous, directory / "action-sandbox.sh.previous")
            os.replace(candidate, installed)
        logging.info("installed main sha256=%s; previous copy retained", digest)


if __name__ == "__main__":
    logging.basicConfig(level=logging.INFO, format="sandbox-sync: %(levelname)s %(message)s")
    try:
        sync(Path.home() / "nativelink")
    except Exception:
        logging.exception("FAILED; installed sandbox left in place; investigate before retrying CI")
        raise SystemExit(1)
