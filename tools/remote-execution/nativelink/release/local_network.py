"""Check the signed worker's LAN access in an isolated user LaunchAgent."""

import os
from pathlib import Path
import plistlib
import re
import shutil
import signal
import socket
import subprocess
import tempfile
import time
import uuid


class ConnectionFailed(RuntimeError):
    """A completed probe did not establish a TCP connection."""


def launchctl(*args):
    return subprocess.run(["/bin/launchctl", *args], text=True, capture_output=True)


def require(result):
    if result.returncode:
        raise RuntimeError(f"{' '.join(result.args)}: {result.stderr.strip()}")
    return result.stdout


def cleanup(target, directory):
    """Wait for this exact job to unload before removing its private files."""
    result = launchctl("bootout", target)
    for _ in range(40):
        status = launchctl("print", target)
        if status.returncode == 113:  # launchd's specific service-not-found result
            shutil.rmtree(directory)
            return
        require(status)
        if result.returncode not in (0, 3, 36, 113):
            require(result)
        time.sleep(0.25)
    raise RuntimeError(f"Temporary probe {target} did not unload; files retained at {directory}")


def probe(binary, home, endpoint):
    if os.getuid() == 0 or os.geteuid() == 0:
        raise RuntimeError("Run the Local Network probe as the worker login user, never root")
    domain = f"gui/{os.getuid()}"
    require(launchctl("print", domain))
    directory = Path(tempfile.mkdtemp(prefix="local-network-", dir=home / "nativelink"))
    label = "com.brianduff.nativelink.network-check." + uuid.uuid4().hex
    target = f"{domain}/{label}"
    output = directory / "stdout"
    errors = directory / "stderr"
    plist = directory / "probe.plist"
    job = {
        "Label": label,
        "ProgramArguments": [str(binary), "--tcp-probe", endpoint],
        "RunAtLoad": True,
        "ProcessType": "Interactive",
        "WorkingDirectory": str(home / "nativelink"),
        "EnvironmentVariables": {"HOME": str(home)},
        "StandardOutPath": str(output),
        "StandardErrorPath": str(errors),
    }
    try:
        plist.write_bytes(plistlib.dumps(job))
        require(launchctl("bootstrap", domain, str(plist)))
        for _ in range(80):
            status = require(launchctl("print", target))
            exited = re.search(r"^\s*last exit code = (\d+)\s*$", status, re.MULTILINE)
            if exited:
                stdout = output.read_text() if output.exists() else ""
                stderr = errors.read_text() if errors.exists() else ""
                if int(exited[1]) != 0 or stdout.strip() != f"NATIVELINK_TCP_OK {endpoint}":
                    raise ConnectionFailed(f"Signed worker could not connect to {endpoint}: "
                                           f"exit={exited[1]} {stderr.strip()} {stdout.strip()}")
                return
            time.sleep(0.25)
        stderr = errors.read_text() if errors.exists() else ""
        raise ConnectionFailed(f"Signed worker TCP check timed out for {endpoint}: {stderr.strip()}")
    finally:
        previous = signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGINT, signal.SIGTERM, signal.SIGHUP})
        try:
            cleanup(target, directory)
        finally:
            signal.pthread_sigmask(signal.SIG_SETMASK, previous)


def check(binary, host, grant=False):
    # Resolve on the target Mac, then pass one numeric LAN endpoint so the
    # signed process makes exactly one bounded TCP attempt, with no retries.
    address = socket.getaddrinfo(host["hub_host"], 50051, socket.AF_INET, socket.SOCK_STREAM)[0][4][0]
    endpoint = f"{address}:50051"
    home = Path(host["home"])
    if grant:
        print(f"Click Allow on {host['name']}'s screen when macOS asks whether nativelink "
              "may access the Local Network. Keep this terminal open.", flush=True)
        try:
            probe(binary, home, endpoint)
        except ConnectionFailed as error:
            print(f"Initial connection attempt: {error}", flush=True)
            input("After clicking Allow (or enabling nativelink in System Settings > Privacy & "
                  "Security > Local Network), press Enter to verify: ")
        else:
            print(f"Initial connection worked on {host['name']}; verifying a fresh LaunchAgent.", flush=True)
    probe(binary, home, endpoint)
    print(f"Signed nativelink on {host['name']} connected to {host['hub_host']}:50051 "
          f"({endpoint}) in gui/{os.getuid()}.", flush=True)
