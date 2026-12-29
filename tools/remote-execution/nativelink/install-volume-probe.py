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


def configured_paths(worker_plist, bazelrcs, startup_bazelrcs=()):
    with open(worker_plist, "rb") as source:
        worker = plistlib.load(source)["EnvironmentVariables"]["NL_WORKER_DATA"]
    paths = {worker}
    for bazelrc in bazelrcs:
        for line in Path(bazelrc).read_text().splitlines():
            words = shlex.split(line, comments=True)
            if not words or words[0] not in ("build:ci-darwin", "common:ci-darwin"):
                continue
            for word in words[1:]:
                if word.startswith(("--repository_cache=", "--disk_cache=")):
                    paths.add(word.split("=", 1)[1])
    if len(paths) < 2:
        raise ValueError("No Darwin cache directories found in supplied .ci.bazelrc files")
    for startup_rc in startup_bazelrcs:
        for line in Path(startup_rc).read_text().splitlines():
            words = shlex.split(line, comments=True)
            if not words or words[0] != "startup":
                continue
            for word in words[1:]:
                if word.startswith("--output_user_root="):
                    raw_root = word.split("=", 1)[1]
                    if not raw_root.startswith("/"):
                        raise ValueError(f"Expected absolute configured path: {raw_root}")
                    root_path = Path(raw_root)
                    resolved = (
                        str(root_path.resolve())
                        if (root_path.exists() or root_path.is_symlink())
                        else raw_root
                    )
                    if Path(resolved).parts[:2] == ("/", "Volumes"):
                        paths.add(resolved)
    for path in list(paths):
        if not path.startswith("/"):
            raise ValueError(f"Expected absolute configured path: {path}")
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
    startup_rcs = list(getattr(args, "startup_bazelrc", None) or [])
    seen_startup = {Path(p).resolve() for p in startup_rcs}
    for bazelrc in args.bazelrc:
        sibling = Path(bazelrc).parent / ".ci.darwin.startup.bazelrc"
        if sibling.is_file() and sibling.resolve() not in seen_startup:
            startup_rcs.append(str(sibling))
            seen_startup.add(sibling.resolve())
    paths = configured_paths(args.worker_plist, args.bazelrc, startup_bazelrcs=startup_rcs)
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
    config_path.write_text(json.dumps(dict(paths=paths, log_dir=str(log_dir),
        port=9111, listen_address=args.listen_address, agent_labels=labels,
        agent_binary=args.agent_binary), indent=2) + "\n")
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
    parser.add_argument("--startup-bazelrc", action="append", default=[])
    parser.add_argument("--listen-address", required=True, help="Host's Tailscale IPv4")
    parser.add_argument("--hooks-dir", default="/opt/homebrew/etc/buildkite-agent/hooks")
    parser.add_argument("--agent-binary", default="/opt/homebrew/bin/buildkite-agent")
    install(parser.parse_args())
