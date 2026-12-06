#!/usr/bin/env python3
"""ROOT ONLY: install or update the fseventsd watchdog on this Mac.

Copies fseventsd_watchdog.py to /usr/local/libexec/fseventsd-monitor/ (root:wheel,
0755), writes its root-owned config next to it and the launchd daemon
/Library/LaunchDaemons/com.brianduff.fseventsd-watchdog.plist, creates the
root-owned state directory /private/var/db/fseventsd-watchdog/, and
(re)starts the daemon.

Mirrors install-fseventsd-monitor.py, except that restarting fseventsd requires
root so the script, config and plist live under root-owned system paths where
no unprivileged user can modify what root runs.
"""

import argparse
import json
import os
import plistlib
import subprocess
import sys
import tempfile
import time
from pathlib import Path

LABEL = "com.brianduff.fseventsd-watchdog"
DEFAULT_THRESHOLD_MB = 512
DEFAULT_MIN_RESTART_INTERVAL_MINUTES = 30
DEFAULT_CHECK_INTERVAL_SECONDS = 180
DEFAULT_VERIFY_TIMEOUT_SECONDS = 60.0
STATE_WAIT_POLL_SECONDS = 0.1
# Extra time on top of verify_timeout for launchctl bootstrap/kickstart.
STATE_WAIT_CUSHION_SECONDS = 10.0


def plan(threshold_mb=DEFAULT_THRESHOLD_MB,
         min_restart_interval_minutes=DEFAULT_MIN_RESTART_INTERVAL_MINUTES,
         check_interval_seconds=DEFAULT_CHECK_INTERVAL_SECONDS,
         overrides=None, root=Path("/")):
    """Where everything goes, the config and the launchd daemon; touches nothing."""
    if threshold_mb <= 0:
        raise ValueError("threshold_mb must be positive")
    if min_restart_interval_minutes <= 0:
        raise ValueError("min_restart_interval_minutes must be positive")
    if check_interval_seconds < 60:
        raise ValueError("check_interval_seconds must be at least 60")

    libexec_dir = root / "usr/local/libexec/fseventsd-monitor"
    script_path = libexec_dir / "fseventsd_watchdog.py"
    config_path = libexec_dir / "fseventsd-watchdog.json"
    state_dir = root / "private/var/db/fseventsd-watchdog"
    state_file = state_dir / "state.json"
    log_path = root / "private/var/log/fseventsd-watchdog.log"
    plist_path = root / "Library/LaunchDaemons" / f"{LABEL}.plist"

    config = {
        "threshold_bytes": int(threshold_mb * (1 << 20)),
        "min_restart_interval_seconds": int(min_restart_interval_minutes * 60),
        "verify_timeout_seconds": DEFAULT_VERIFY_TIMEOUT_SECONDS,
        "state_file": str(state_file),
    }
    config.update(overrides or {})

    job = {
        "Label": LABEL,
        "ProgramArguments": ["/usr/bin/python3", str(script_path), str(config_path)],
        "WorkingDirectory": "/",
        "RunAtLoad": True,
        "StartInterval": int(check_interval_seconds),
        "ProcessType": "Background",
        "StandardOutPath": str(log_path),
        "StandardErrorPath": str(log_path),
    }
    return {
        "libexec_dir": libexec_dir,
        "script_path": script_path,
        "config_path": config_path,
        "state_dir": state_dir,
        "state_file": state_file,
        "log_path": log_path,
        "plist_path": plist_path,
        "config": config,
        "job": job,
        "state_wait_attempts": state_wait_attempts(config),
    }


def state_wait_attempts(config):
    """How many 0.1 s polls to wait for the first state write after kickstart.

    The first run may restart fseventsd and only then write a final outcome, so
    the bound is the configured verify window plus a kickstart cushion.
    """
    verify = float(config.get("verify_timeout_seconds", DEFAULT_VERIFY_TIMEOUT_SECONDS))
    deadline = max(STATE_WAIT_POLL_SECONDS, verify + STATE_WAIT_CUSHION_SECONDS)
    return max(1, int(deadline / STATE_WAIT_POLL_SECONDS))


def _install_root_file(path, content_bytes, mode):
    handle, temporary = tempfile.mkstemp(dir=path.parent)
    try:
        with os.fdopen(handle, "wb") as output:
            output.write(content_bytes)
        os.chown(temporary, 0, 0)
        os.chmod(temporary, mode)
        os.replace(temporary, path)
    except Exception:
        try:
            os.unlink(temporary)
        except OSError:
            pass
        raise


def install(args):
    overrides = json.loads(args.config) if args.config else {}
    steps = plan(
        threshold_mb=args.threshold_mb,
        min_restart_interval_minutes=args.min_restart_interval_minutes,
        check_interval_seconds=args.check_interval_seconds,
        overrides=overrides,
    )
    if args.print_plan:
        print(json.dumps(steps["config"], indent=2, sort_keys=True))
        print(plistlib.dumps(steps["job"]).decode(), end="")
        return

    if os.geteuid() != 0:
        sys.exit("this must run as root (via sudo): the watchdog installs a system LaunchDaemon")

    source = Path(__file__).resolve().parent
    for directory in (steps["libexec_dir"], steps["state_dir"]):
        directory.mkdir(parents=True, exist_ok=True)
        os.chown(directory, 0, 0)
        os.chmod(directory, 0o755)

    _install_root_file(steps["script_path"], (source / "fseventsd_watchdog.py").read_bytes(), 0o755)
    _install_root_file(
        steps["config_path"],
        (json.dumps(steps["config"], indent=2, sort_keys=True) + "\n").encode(),
        0o644,
    )
    _install_root_file(steps["plist_path"], plistlib.dumps(steps["job"]), 0o644)

    state_file = Path(steps["config"]["state_file"])
    previous_ts = 0.0
    if state_file.exists():
        try:
            previous_ts = float(json.loads(state_file.read_text()).get("timestamp", 0.0))
        except (OSError, ValueError, TypeError):
            previous_ts = 0.0

    subprocess.run(["/bin/launchctl", "bootout", f"system/{LABEL}"], check=False,
                   capture_output=True)
    # bootout returns before launchd has finished removing a running job.
    for attempt in range(100):
        result = subprocess.run(["/bin/launchctl", "bootstrap", "system", str(steps["plist_path"])],
                                capture_output=True, text=True)
        if result.returncode == 0:
            break
        if attempt == 99:
            raise RuntimeError(result.stderr)
        time.sleep(0.1)

    subprocess.run(["/bin/launchctl", "kickstart", f"system/{LABEL}"], check=True)

    wait_attempts = steps["state_wait_attempts"]
    for attempt in range(wait_attempts):
        if state_file.exists():
            try:
                state = json.loads(state_file.read_text())
                if float(state.get("timestamp", 0.0)) > previous_ts:
                    break
            except (OSError, ValueError, TypeError):
                pass
        if attempt == wait_attempts - 1:
            raise RuntimeError(f"the watchdog did not update {state_file}; see {steps['log_path']}")
        time.sleep(STATE_WAIT_POLL_SECONDS)

    print(steps["config_path"].read_text(), end="")
    print(state_file.read_text(), end="")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--threshold-mb", type=float, default=DEFAULT_THRESHOLD_MB,
                        help=f"physical footprint threshold in MiB (default {DEFAULT_THRESHOLD_MB})")
    parser.add_argument("--min-restart-interval-minutes", type=float,
                        default=DEFAULT_MIN_RESTART_INTERVAL_MINUTES,
                        help="minimum minutes between restarts before rate-limiting "
                             f"(default {DEFAULT_MIN_RESTART_INTERVAL_MINUTES})")
    parser.add_argument("--check-interval-seconds", type=int,
                        default=DEFAULT_CHECK_INTERVAL_SECONDS,
                        help="launchd StartInterval in seconds "
                             f"(default {DEFAULT_CHECK_INTERVAL_SECONDS})")
    parser.add_argument("--config", help="JSON object of watchdog settings to override")
    parser.add_argument("--print-plan", action="store_true",
                        help="print the planned config and launchd plist without installing")
    install(parser.parse_args())
