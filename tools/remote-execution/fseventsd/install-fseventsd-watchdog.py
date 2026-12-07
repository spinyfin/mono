#!/usr/bin/env python3
"""ROOT ONLY: install or update the fseventsd watchdog LaunchDaemon on this Mac.

Copies fseventsd_watchdog.py to /usr/local/libexec/fseventsd-monitor/ (root:wheel,
0755), writes its root-owned config next to it and the launchd daemon
/Library/LaunchDaemons/com.brianduff.fseventsd-watchdog.plist, creates the
root-owned state directory /private/var/db/fseventsd-watchdog/, and
(re)starts the daemon, waiting until its kickstarted check finishes (past any
restart_pending window) and failing loudly if the daemon does not run or records
a restart failure.

Normally invoked via `sudo /usr/bin/python3 install-fseventsd-monitor.py`, which
installs both this root LaunchDaemon and the unprivileged exporter LaunchAgent
in one host setup command.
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

from fseventsd_watchdog import state_health_error

LABEL = "com.brianduff.fseventsd-watchdog"
DEFAULT_THRESHOLD_MB = 512
DEFAULT_CLEAR_RATIO = 0.75
DEFAULT_MIN_RESTART_INTERVAL_MINUTES = 30
DEFAULT_CHECK_INTERVAL_SECONDS = 180
DEFAULT_SIGTERM_GRACE_SECONDS = 15.0
DEFAULT_VERIFY_TIMEOUT_SECONDS = 60.0
STATE_WAIT_POLL_SECONDS = 0.1
# Extra time on top of verify_timeout for launchctl bootstrap/kickstart.
STATE_WAIT_CUSHION_SECONDS = 10.0


def plan(threshold_mb=DEFAULT_THRESHOLD_MB,
         clear_threshold_mb=None,
         min_restart_interval_minutes=DEFAULT_MIN_RESTART_INTERVAL_MINUTES,
         check_interval_seconds=DEFAULT_CHECK_INTERVAL_SECONDS,
         overrides=None, root=Path("/")):
    """Where everything goes, the config and the launchd daemon; touches nothing."""
    if threshold_mb <= 0:
        raise ValueError("threshold_mb must be positive")
    resolved_clear_mb = (
        threshold_mb * DEFAULT_CLEAR_RATIO if clear_threshold_mb is None else clear_threshold_mb
    )
    if resolved_clear_mb <= 0 or resolved_clear_mb > threshold_mb:
        raise ValueError("clear_threshold_mb must be in (0, threshold_mb]")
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

    threshold_bytes = int(threshold_mb * (1 << 20))
    clear_bytes = int(resolved_clear_mb * (1 << 20))
    config = {
        "threshold_bytes": threshold_bytes,
        "clear_threshold_bytes": clear_bytes,
        "min_restart_interval_seconds": int(min_restart_interval_minutes * 60),
        "sigterm_grace_seconds": DEFAULT_SIGTERM_GRACE_SECONDS,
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
    """How many 0.1 s polls to wait for a completed state write after kickstart.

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


def wait_for_completed_state(state_file, previous_ts, wait_attempts, log_path,
                             poll_seconds=STATE_WAIT_POLL_SECONDS, sleep=time.sleep):
    """Wait until state_file has a fresh completed check outcome; raise on failure."""
    last_state = None
    for attempt in range(wait_attempts):
        if state_file.exists():
            try:
                state = json.loads(state_file.read_text())
                last_state = state
                ts = float(state.get("timestamp", 0.0))
                action = state.get("last_action")
                if ts > previous_ts and action not in (None, "init", "restart_pending"):
                    # Freshness here means newer than the pre-kickstart state;
                    # normal host checks separately enforce wall-clock age.
                    error = state_health_error(state, now=ts)
                    if error:
                        raise RuntimeError(f"{error}; state={state}; see {log_path}")
                    return state
            except RuntimeError:
                raise
            except (OSError, ValueError, TypeError):
                pass
        if attempt == wait_attempts - 1:
            raise RuntimeError(
                f"the watchdog did not finish a check in {state_file} "
                f"(last_state={last_state}); see {log_path}"
            )
        sleep(poll_seconds)
    raise RuntimeError(f"the watchdog did not update {state_file}; see {log_path}")


def install_steps(steps, source_dir=None):
    """Install root-owned watchdog files, bootstrap + kickstart LaunchDaemon, and verify."""
    if os.geteuid() != 0:
        sys.exit("this must run as root (via sudo): the watchdog installs a system LaunchDaemon")

    source = Path(source_dir) if source_dir is not None else Path(__file__).resolve().parent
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
    wait_for_completed_state(state_file, previous_ts, steps["state_wait_attempts"],
                             steps["log_path"])
    return state_file


def install(args):
    overrides = json.loads(args.config) if args.config else {}
    steps = plan(
        threshold_mb=args.threshold_mb,
        clear_threshold_mb=args.clear_threshold_mb,
        min_restart_interval_minutes=args.min_restart_interval_minutes,
        check_interval_seconds=args.check_interval_seconds,
        overrides=overrides,
    )
    if args.print_plan:
        print(json.dumps(steps["config"], indent=2, sort_keys=True))
        print(plistlib.dumps(steps["job"]).decode(), end="")
        return

    state_file = install_steps(steps)
    print(steps["config_path"].read_text(), end="")
    print(state_file.read_text(), end="")


def build_parser():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--threshold-mb", type=float, default=DEFAULT_THRESHOLD_MB,
                        help=f"physical footprint threshold in MiB (default {DEFAULT_THRESHOLD_MB})")
    parser.add_argument("--clear-threshold-mb", type=float, default=None,
                        help="hysteresis clear threshold in MiB "
                             f"(default 75%% of --threshold-mb, {int(DEFAULT_THRESHOLD_MB * DEFAULT_CLEAR_RATIO)})")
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
    return parser


if __name__ == "__main__":
    install(build_parser().parse_args())
