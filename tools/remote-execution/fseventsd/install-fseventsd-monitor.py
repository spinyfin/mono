#!/usr/bin/env python3
"""Install or update the fseventsd exporter on this Mac, as the logged-in user.

Copies fseventsd_exporter.py to ~/.local/lib/fseventsd-monitor/, writes its
config next to it and the launchd agent com.brianduff.fseventsd-monitor, then
(re)starts that agent and checks that it answers. Needs no root, restarts
nothing else, and is safe to run again: the same files give the same result.

The root-only collector (fseventsd_clients.py) is not installed by this
script; ../README.md lists the sudo commands for it.
"""

import argparse
import json
import os
import plistlib
import shutil
import subprocess
import time
import urllib.request
from pathlib import Path

LABEL = "com.brianduff.fseventsd-monitor"
PORT = 9112


def plan(home, listen_address, port=PORT, overrides=None):
    """Where everything goes, the config and the launchd job; touches nothing."""
    destination = home / ".local/lib/fseventsd-monitor"
    log_dir = home / "Library/Logs/fseventsd-monitor"
    config_path = destination / "fseventsd-monitor.json"
    config = dict(port=port, listen_address=listen_address)
    config.update(overrides or {})
    job = dict(
        Label=LABEL,
        ProgramArguments=["/usr/bin/python3", str(destination / "fseventsd_exporter.py"),
                          str(config_path)],
        WorkingDirectory="/",
        RunAtLoad=True,
        KeepAlive=True,
        ThrottleInterval=10,
        StandardOutPath=str(log_dir / "exporter.log"),
        StandardErrorPath=str(log_dir / "exporter.log"),
    )
    return dict(destination=destination, log_dir=log_dir, config_path=config_path,
                config=config, job=job,
                plist_path=home / "Library/LaunchAgents" / f"{LABEL}.plist")


def install(args):
    overrides = json.loads(args.config) if args.config else {}
    steps = plan(Path.home(), args.listen_address, args.port, overrides)
    source = Path(__file__).resolve().parent
    steps["destination"].mkdir(parents=True, exist_ok=True)
    steps["log_dir"].mkdir(parents=True, exist_ok=True)
    shutil.copyfile(source / "fseventsd_exporter.py",
                    steps["destination"] / "fseventsd_exporter.py")
    steps["config_path"].write_text(json.dumps(steps["config"], indent=2) + "\n")
    with steps["plist_path"].open("wb") as output:
        plistlib.dump(steps["job"], output)
    domain = f"gui/{os.getuid()}"
    subprocess.run(["/bin/launchctl", "bootout", f"{domain}/{LABEL}"], check=False,
                   capture_output=True)
    # bootout returns before launchd has finished removing a running job.
    for attempt in range(100):
        result = subprocess.run(["/bin/launchctl", "bootstrap", domain, str(steps["plist_path"])],
                                capture_output=True, text=True)
        if result.returncode == 0:
            break
        if attempt == 99:
            raise RuntimeError(result.stderr)
        time.sleep(0.1)
    # A RunAtLoad job may remain a pending speculative launch on an idle Mac.
    subprocess.run(["/bin/launchctl", "kickstart", f"{domain}/{LABEL}"], check=True)
    # launchctl returns before the listener is ready, and the first sample
    # of fseventsd is taken just after start.
    for attempt in range(200):
        try:
            with urllib.request.urlopen(f"http://127.0.0.1:{args.port}/metrics",
                                        timeout=5) as response:
                metrics = response.read().decode()
            if "fseventsd_pid " in metrics:
                break
        except OSError:
            pass
        if attempt == 199:
            raise RuntimeError(f"the exporter did not report fseventsd on port {args.port}; "
                               f"see {steps['log_dir']}/exporter.log")
        time.sleep(0.1)
    print(steps["config_path"].read_text(), end="")
    print("\n".join(line for line in metrics.splitlines()
                    if line.startswith(("fseventsd_up", "fseventsd_pid", "fseventsd_phys"))))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--listen-address", required=True,
                        help="this host's Tailscale IPv4, where Prometheus scrapes it")
    parser.add_argument("--port", type=int, default=PORT)
    parser.add_argument("--config", help="JSON object of exporter settings to override")
    install(parser.parse_args())
