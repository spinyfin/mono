#!/usr/bin/env python3
"""Fail before checkout/command and disconnect an agent on an unhealthy Mac."""

import ctypes
import json
import os
from pathlib import Path
import plistlib
import socket
import subprocess
import sys
import urllib.request

from volume_probe import Probe, sweep


def request_check(config):
    request = urllib.request.Request(
        f"http://127.0.0.1:{config['port']}/check", data=b"", method="POST")
    with urllib.request.urlopen(request, timeout=7) as response:
        return json.load(response)


def fresh_stall(result):
    """True only when a fresh sweep observed a timeout; stale rows do not count."""
    return bool(result.get("fresh") and result.get("stalled", not result.get("ok")))


def external_volumes():
    """List mounted external /Volumes/* roots via diskutil without touching /Volumes."""
    if sys.platform != "darwin":
        return []
    result = subprocess.run(
        ["/usr/sbin/diskutil", "list", "-plist", "external"],
        capture_output=True,
        check=False,
    )
    if result.returncode != 0:
        detail = (result.stderr or result.stdout).decode("utf-8", errors="replace").strip()
        raise RuntimeError(f"diskutil list -plist external failed: {detail}")
    payload = plistlib.loads(result.stdout)
    mounts = set()
    for disk in payload.get("AllDisksAndPartitions", []):
        if not isinstance(disk, dict):
            continue
        for entry in (disk, *disk.get("Partitions", []), *disk.get("APFSVolumes", [])):
            if not isinstance(entry, dict):
                continue
            mount = entry.get("MountPoint")
            if isinstance(mount, str) and mount.startswith("/Volumes/") and len(Path(mount).parts) == 3:
                mounts.add(mount.rstrip("/"))
    return sorted(mounts)


def tcc_preflight(service):
    """Query macOS TCC without prompting (0=allowed, 1=denied, 2=not_determined)."""
    tcc = ctypes.CDLL("/System/Library/PrivateFrameworks/TCC.framework/TCC")
    cf = ctypes.CDLL("/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation")
    cf.CFStringCreateWithCString.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_uint32]
    cf.CFStringCreateWithCString.restype = ctypes.c_void_p
    cf.CFRelease.argtypes = [ctypes.c_void_p]
    tcc.TCCAccessPreflight.argtypes = [ctypes.c_void_p, ctypes.c_void_p]
    tcc.TCCAccessPreflight.restype = ctypes.c_int
    ref = cf.CFStringCreateWithCString(None, service.encode("utf-8"), 0x08000100)
    if not ref:
        raise RuntimeError(f"CFStringCreateWithCString failed for {service}")
    try:
        return int(tcc.TCCAccessPreflight(ref, None))
    finally:
        cf.CFRelease(ref)


def check_agent_tcc(config):
    """Ensure buildkite-agent has TCC authorization before a job touches external volumes."""
    try:
        configured_external = config.get("external_volumes")
        mounts = sorted(set(configured_external or []) | set(external_volumes()))
    except Exception as error:
        print(
            f"VOLUME TCC CHECK UNAVAILABLE: host={socket.gethostname()} {error}; "
            "failing this job before touching external volumes",
            file=sys.stderr,
            flush=True,
        )
        return False
    if not mounts:
        return True
    try:
        all_files = tcc_preflight("kTCCServiceSystemPolicyAllFiles")
        removable = tcc_preflight("kTCCServiceSystemPolicyRemovableVolumes")
    except Exception as error:
        print(
            f"VOLUME TCC PREFLIGHT FAILED: host={socket.gethostname()} {error}; "
            f"external_volumes={mounts}",
            file=sys.stderr,
            flush=True,
        )
        return False
    if all_files == 0 or removable == 0:
        return True
    print(
        f"BUILDKITE AGENT MISSING MACOS DISK TCC GRANT: host={socket.gethostname()} "
        f"FullDiskAccess={all_files} RemovableVolumes={removable} external_volumes={mounts}. "
        "Refusing to run job so buildkite-agent does not raise an interactive Removable "
        "Volumes prompt (for example after a Homebrew buildkite-agent upgrade). Grant Full "
        "Disk Access to the active buildkite-agent binary in System Settings > Privacy & "
        "Security > Full Disk Access; see tools/remote-execution/nativelink/macos-worker-signing.md.",
        file=sys.stderr,
        flush=True,
    )
    return False


def check(config, *, enforce_tcc=None):
    """Return 0 to run the job; 1 to fail it, disabling agents only for a sustained stall."""
    if enforce_tcc is None:
        enforce_tcc = "external_volumes" in config
    if enforce_tcc and not check_agent_tcc(config):
        return 1
    try:
        result = request_check(config)
    except (OSError, ValueError) as error:
        # An exporter that is down or restarting is not evidence of a stall:
        # fail this job, but leave the agents enabled.
        print(f"VOLUME PROBE UNAVAILABLE: host={socket.gethostname()} {error}; failing "
              f"this job without disabling agents; configured paths={config['paths']}",
              file=sys.stderr, flush=True)
        return 1
    if not result.get("fresh") or (result.get("unavailable") and not result.get("stalled")):
        # The exporter could not check the volumes (no fresh sweep, no
        # configured paths, or a probe that failed to launch). Cached timeout
        # rows are not a stall. Fail the job and keep the agents.
        print(f"VOLUME PROBE UNAVAILABLE: host={socket.gethostname()} the exporter did "
              f"not check the volumes: {json.dumps(result)}; failing this job without "
              "disabling agents", file=sys.stderr, flush=True)
        return 1
    if not fresh_stall(result):
        if not result.get("ok"):
            print(f"VOLUME WARNING: host={socket.gethostname()} a path answered with an "
                  f"error but did not stall: {json.dumps(result)}", file=sys.stderr, flush=True)
        return 0
    reason = json.dumps(result)
    # One slow sweep fails this job; agents are disabled only when a second
    # fresh sweep also stalls. If the second request fails, is stale, or is
    # unavailable, the stall is unconfirmed and the agents stay enabled.
    try:
        confirmation = request_check(config)
        confirm_error = None
    except (OSError, ValueError) as error:
        confirmation = None
        confirm_error = error
    if confirm_error is not None:
        print(f"VOLUME STALL UNCONFIRMED: host={socket.gethostname()} {reason}; second "
              f"check failed: {confirm_error}. Failing this job; agents stay enabled.",
              file=sys.stderr, flush=True)
        return 1
    if confirmation.get("unavailable") or not confirmation.get("fresh"):
        print(f"VOLUME STALL UNCONFIRMED: host={socket.gethostname()} {reason}; second "
              f"check was not a fresh sweep: {json.dumps(confirmation)}. Failing this "
              "job; agents stay enabled.", file=sys.stderr, flush=True)
        return 1
    if not confirmation.get("stalled"):
        print(f"VOLUME SLOW: host={socket.gethostname()} {reason}; recovered on a second "
              "sweep. Failing this job; agents stay enabled.", file=sys.stderr, flush=True)
        return 1
    print(f"VOLUME STALL: host={socket.gethostname()} {reason}", file=sys.stderr, flush=True)
    print("Failing this job and disconnecting this agent. After resolving the privacy "
          "prompt, re-enable launchd labels listed in volume-health.json; see the "
          "remote-execution runbook.", file=sys.stderr, flush=True)
    # Disable launchd respawn before the graceful Agent API disconnect. This
    # leaves the failing job free to finish, and never kills another job.
    commands = [Probe(label, command=["/bin/launchctl", "disable",
                 f"gui/{os.getuid()}/{label}"]) for label in config["agent_labels"]]
    sweep(commands)
    stop = Probe("Buildkite disconnect", timeout=10,
                 command=[config["agent_binary"], "stop"])
    sweep([stop])
    if not all(command.up for command in commands) or not stop.up:
        print("Agent disconnect/disable failed; manually pause this host's agents "
              "in Buildkite. The hook will continue rejecting jobs.", file=sys.stderr)
    return 1


if __name__ == "__main__":
    with open(sys.argv[1]) as config_file:
        sys.exit(check(json.load(config_file), enforce_tcc=True))
