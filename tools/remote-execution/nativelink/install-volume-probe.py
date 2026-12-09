#!/usr/bin/env python3
"""Install the probe and hooks; restart only the probe, never workers or agents."""

import argparse
import json
import os
import plistlib
import shlex
import shutil
import subprocess
import time
import urllib.request
from pathlib import Path


def external_volumes():
    """Return mounted /Volumes/* roots backed by external storage without touching /Volumes."""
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


def configured_paths(worker_plist, bazelrcs, *, extra_paths=(), external_mounts=()):
    with open(worker_plist, "rb") as source:
        worker = plistlib.load(source)["EnvironmentVariables"]["NL_WORKER_DATA"]
    paths = {worker}
    found_cache = False
    rc_files = []
    seen_rcs = set()
    for bazelrc in bazelrcs:
        rc_path = Path(bazelrc)
        for candidate in (
            (rc_path, rc_path.with_name(".ci.darwin.startup.bazelrc"))
            if rc_path.name == ".ci.bazelrc"
            else (rc_path,)
        ):
            if candidate in seen_rcs or (candidate != rc_path and not candidate.is_file()):
                continue
            seen_rcs.add(candidate)
            rc_files.append(candidate)
    for rc_path in rc_files:
        for line in rc_path.read_text().splitlines():
            words = shlex.split(line, comments=True)
            if not words:
                continue
            if words[0] in ("build:ci-darwin", "common:ci-darwin"):
                for word in words[1:]:
                    if word.startswith(("--repository_cache=", "--disk_cache=")):
                        paths.add(word.split("=", 1)[1])
                        found_cache = True
            elif words[0] in ("startup", "startup:ci-darwin"):
                for word in words[1:]:
                    if word.startswith(("--output_user_root=", "--output_base=")):
                        paths.add(word.split("=", 1)[1])
    if not found_cache:
        raise ValueError("No Darwin cache directories found in supplied .ci.bazelrc files")
    paths.update(extra_paths)
    paths.update(external_mounts)
    for path in list(paths):
        if not path.startswith("/"):
            raise ValueError(f"Expected absolute configured path: {path}")
        if os.path.islink(path):
            resolved = os.path.realpath(path)
            if resolved.startswith("/Volumes/"):
                paths.add(resolved)
    for path in list(paths):
        parts = Path(path).parts
        if len(parts) > 2 and parts[1] == "Volumes":
            paths.add(str(Path(*parts[:3])))
    return sorted(paths)


def install(args):
    home = Path.home()
    source = Path(__file__).parent
    destination = home / ".local/lib/nativelink-volume"
    log_dir = home / "Library/Logs/nativelink-volume"
    # All installed code, configuration and logs must be on the internal disk.
    if any(str(path.resolve()).startswith("/Volumes/")
           for path in (home, destination, log_dir)):
        raise ValueError("Probe code and logs must resolve to the internal disk")
    caches_dir = home / "Library/Caches"
    extra_paths = (str(caches_dir),) if caches_dir.is_symlink() else ()
    ext_mounts = external_volumes()
    paths = configured_paths(
        args.worker_plist,
        args.bazelrc,
        extra_paths=extra_paths,
        external_mounts=ext_mounts,
    )
    labels = []
    for plist in (home / "Library/LaunchAgents").glob("*buildkite*.plist"):
        with plist.open("rb") as source_file:
            labels.append(plistlib.load(source_file)["Label"])
    if not labels:
        raise ValueError("No Buildkite launch agents found")
    destination.mkdir(parents=True, exist_ok=True)
    log_dir.mkdir(parents=True, exist_ok=True)
    for name in ("volume_probe.py", "volume_exporter.py", "volume_agent_hook.py"):
        shutil.copyfile(source / name, destination / name)
    config_path = destination / "volume-health.json"
    config_path.write_text(json.dumps(dict(paths=paths, external_volumes=ext_mounts,
        log_dir=str(log_dir), port=9111, listen_address=args.listen_address,
        agent_labels=labels, agent_binary=args.agent_binary), indent=2) + "\n")
    # Leave a potentially stalled checkout before Python initializes itself.
    hook = ("#!/bin/sh\nexec /usr/bin/env -C / /usr/bin/python3 " +
            shlex.quote(str(destination / "volume_agent_hook.py")) + " " +
            shlex.quote(str(config_path)) + "\n")
    hook_paths = [Path(args.hooks_dir) / name for name in ("pre-checkout", "pre-command")]
    for path in hook_paths:
        if path.exists() and path.read_text() != hook:
            raise ValueError(f"Existing {path}: integrate its behavior before installing")
    label = "com.brianduff.nativelink-volume"
    plist_path = home / "Library/LaunchAgents" / f"{label}.plist"
    with plist_path.open("wb") as output:
        plistlib.dump(dict(Label=label, ProgramArguments=["/usr/bin/python3",
            str(destination / "volume_exporter.py"), str(config_path)],
            WorkingDirectory="/", RunAtLoad=True, KeepAlive=True, ThrottleInterval=10,
            StandardOutPath=str(log_dir / "probe.log"),
            StandardErrorPath=str(log_dir / "probe.log")), output)
    domain = f"gui/{os.getuid()}"
    subprocess.run(["/bin/launchctl", "bootout", f"{domain}/{label}"], check=False)
    # bootout returns before launchd has finished removing a running job.
    for attempt in range(100):
        result = subprocess.run(["/bin/launchctl", "bootstrap", domain, str(plist_path)],
                                capture_output=True, text=True)
        if result.returncode == 0:
            break
        if attempt == 99:
            raise RuntimeError(result.stderr)
        time.sleep(0.1)
    # A RunAtLoad job may remain a pending speculative launch on an idle Mac.
    subprocess.run(["/bin/launchctl", "kickstart", f"{domain}/{label}"], check=True)
    request = urllib.request.Request("http://127.0.0.1:9111/check", data=b"")
    # launchctl bootstrap returns before the HTTP listener is ready.
    for attempt in range(100):
        try:
            with urllib.request.urlopen(request, timeout=7) as response:
                health = json.load(response)
            break
        except OSError:
            if attempt == 99:
                raise
            time.sleep(0.1)
    if not health["ok"]:
        raise ValueError(f"Host is unhealthy; hooks not installed: {health}")
    for path in hook_paths:
        path.write_text(hook)
        path.chmod(0o755)
    print(config_path.read_text())


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--worker-plist", required=True)
    parser.add_argument("--bazelrc", action="append", required=True)
    parser.add_argument("--listen-address", required=True, help="Host's Tailscale IPv4")
    parser.add_argument("--hooks-dir", default="/opt/homebrew/etc/buildkite-agent/hooks")
    parser.add_argument("--agent-binary", default="/opt/homebrew/bin/buildkite-agent")
    install(parser.parse_args())
