#!/usr/bin/env python3
"""ROOT ONLY: restart fseventsd on a Mac when its physical footprint exceeds a threshold.

fseventsd on the macOS CI and remote-build hosts has leaked memory up to and past
the host's RAM while the underlying cause remains under investigation. This
watchdog runs periodically as the root launchd daemon
com.brianduff.fseventsd-watchdog, measures fseventsd's physical footprint the
same way fseventsd_exporter.py does (`top`'s MEM column), and restarts it
(`killall fseventsd`; launchd relaunches it) only when the footprint exceeds a
configured threshold (default 512 MiB).

To avoid hiding a fast runaway behind a restart loop, restarts are rate-limited
to at most one per configured window (default 30 minutes). A repeated breach
within that window does not restart fseventsd; instead it logs an alert and sets
the rate-limited state so fseventsd_exporter.py exposes it to Prometheus and
Grafana fires `mac-fseventsd-watchdog-rate-limited`.

State is written atomically as world-readable JSON (mode 0644) under a
root-owned directory so the unprivileged exporter can read the restart counter,
last-restart timestamp and rate-limit state without root.

  --dry-run   evaluate and print what would happen without restarting or writing state
  --verbose   log healthy checks as well as restarts, alerts and errors
"""

import argparse
import datetime
import json
import os
import subprocess
import sys
import tempfile
import time

DEFAULT_STATE_FILE = "/private/var/db/fseventsd-watchdog/state.json"

DEFAULTS = {
    "threshold_bytes": 512 << 20,
    "min_restart_interval_seconds": 1800,
    "verify_timeout_seconds": 60.0,
    "verify_poll_seconds": 0.25,
    "state_file": DEFAULT_STATE_FILE,
}

TOP_STATS = "pid,mem,cmprs"
_UNITS = {"B": 1, "K": 1 << 10, "M": 1 << 20, "G": 1 << 30, "T": 1 << 40, "P": 1 << 50}


def parse_size(text):
    """Bytes from top's human size: '4032K', '27M', '19G', '0B'; None if not one."""
    text = text.strip().rstrip("+-")
    if not text or text[-1] not in _UNITS:
        return None
    try:
        return int(float(text[:-1]) * _UNITS[text[-1]])
    except ValueError:
        return None


def parse_top(output):
    """The footprint figures from `top -l 1 -pid <pid> -stats TOP_STATS`, as a dict."""
    lines = [line.split() for line in output.splitlines()]
    for header, row in zip(lines, lines[1:]):
        if header[:1] != ["PID"] or len(row) != len(header):
            continue
        values = dict(zip(header, row))
        figures = {
            "phys_footprint_bytes": parse_size(values.get("MEM", "")),
            "compressed_bytes": parse_size(values.get("CMPRS", "")),
        }
        return {key: value for key, value in figures.items() if value is not None}
    return {}


def run_tool(argv):
    """A system tool's output, or '' if it failed; never raises, never hangs."""
    try:
        done = subprocess.run(argv, capture_output=True, text=True, timeout=30,
                              env={"LC_ALL": "C", "PATH": "/usr/bin:/bin"})
    except (OSError, subprocess.SubprocessError):
        return ""
    return done.stdout if done.returncode == 0 else ""


def sample_process(run=run_tool):
    """fseventsd's pid and footprint as a dict, or None when it is not running."""
    pids = run(["/usr/bin/pgrep", "-x", "fseventsd"]).split()
    if not pids or not pids[0].isdigit():
        return None
    figures = {"pid": int(pids[0])}
    figures.update(parse_top(run(["/usr/bin/top", "-l", "1", "-pid", pids[0],
                                  "-stats", TOP_STATS])))
    return figures


def kill_fseventsd():
    """Send SIGTERM to fseventsd via killall; launchd relaunches it."""
    try:
        done = subprocess.run(["/usr/bin/killall", "fseventsd"], capture_output=True, text=True,
                              timeout=30, env={"LC_ALL": "C", "PATH": "/usr/bin:/bin"})
    except (OSError, subprocess.SubprocessError) as error:
        return 1, str(error)
    return done.returncode, (done.stderr or done.stdout).strip()


def format_mib(num_bytes):
    """Human-readable MiB string for logs, or 'unknown' when absent."""
    if num_bytes is None:
        return "unknown"
    return f"{num_bytes / (1 << 20):.1f} MiB ({num_bytes} B)"


def format_utc(timestamp):
    """ISO-8601 UTC timestamp for log lines."""
    return datetime.datetime.fromtimestamp(timestamp, tz=datetime.timezone.utc).strftime(
        "%Y-%m-%dT%H:%M:%SZ")


def empty_state(config):
    """Initial persistent state before any check has run."""
    return {
        "timestamp": 0.0,
        "threshold_bytes": int(config["threshold_bytes"]),
        "min_restart_interval_seconds": int(config["min_restart_interval_seconds"]),
        "restarts_total": 0,
        "last_restart_timestamp_seconds": 0.0,
        "last_restart_before_bytes": 0,
        "last_restart_after_bytes": 0,
        "rate_limited_total": 0,
        "rate_limited": 0,
        "last_rate_limited_timestamp_seconds": 0.0,
        "restart_failures_total": 0,
        "pending_restart_old_pid": 0,
        "last_check_footprint_bytes": None,
        "last_action": "init",
    }


def load_state(path, config, log=None):
    """Load persisted state, falling back to empty_state if absent or corrupt."""
    base = empty_state(config)
    try:
        with open(path) as source:
            raw = json.load(source)
        if not isinstance(raw, dict):
            raise ValueError("state root is not an object")
        for key in ("restarts_total", "last_restart_before_bytes", "last_restart_after_bytes",
                    "rate_limited_total", "rate_limited", "restart_failures_total",
                    "pending_restart_old_pid"):
            if key in raw and raw[key] is not None:
                base[key] = int(raw[key])
        for key in ("timestamp", "last_restart_timestamp_seconds",
                    "last_rate_limited_timestamp_seconds"):
            if key in raw and raw[key] is not None:
                base[key] = float(raw[key])
        if raw.get("last_check_footprint_bytes") is not None:
            base["last_check_footprint_bytes"] = int(raw["last_check_footprint_bytes"])
        if isinstance(raw.get("last_action"), str):
            base["last_action"] = raw["last_action"]
    except FileNotFoundError:
        pass
    except (OSError, ValueError, TypeError) as error:
        if log is not None:
            log(f"WARNING: ignoring unreadable watchdog state at {path}: {error}")
    base["threshold_bytes"] = int(config["threshold_bytes"])
    base["min_restart_interval_seconds"] = int(config["min_restart_interval_seconds"])
    return base


def write_state(state, path):
    """Write state atomically as mode 0644 so the unprivileged exporter can read it."""
    directory = os.path.dirname(path) or "."
    os.makedirs(directory, mode=0o755, exist_ok=True)
    handle, temporary = tempfile.mkstemp(dir=directory)
    try:
        with os.fdopen(handle, "w") as output:
            json.dump(state, output, indent=2, sort_keys=True)
            output.write("\n")
        os.chmod(temporary, 0o644)
        os.replace(temporary, path)
    except Exception:
        try:
            os.unlink(temporary)
        except OSError:
            pass
        raise


def decide(footprint_bytes, threshold_bytes, last_restart_ts, min_restart_interval_seconds, now):
    """Decide what the watchdog should do: 'unavailable', 'ok', 'rate_limited', or 'restart'."""
    if footprint_bytes is None:
        return "unavailable"
    if footprint_bytes <= threshold_bytes:
        return "ok"
    elapsed = now - last_restart_ts
    if last_restart_ts > 0 and 0 <= elapsed < min_restart_interval_seconds:
        return "rate_limited"
    return "restart"


def verify_restarted(old_pid, sample, timeout_seconds, poll_seconds, mono=time.monotonic,
                     sleep=time.sleep):
    """Poll until fseventsd is running with a new PID (and ideally a footprint sample)."""
    deadline = mono() + timeout_seconds
    recovered = None
    while True:
        current = sample()
        if current is not None and current.get("pid") != old_pid:
            recovered = current
            if "phys_footprint_bytes" in current:
                return True, current
        if mono() >= deadline:
            return recovered is not None, recovered
        sleep(poll_seconds)


def _record_restart_success(state, footprint, after):
    """Credit a verified restart; the attempt timestamp is already persisted."""
    after_bytes = after.get("phys_footprint_bytes") if after else None
    state["restarts_total"] += 1
    state["last_restart_before_bytes"] = footprint
    state["last_restart_after_bytes"] = after_bytes if after_bytes is not None else 0
    state["rate_limited"] = 0
    state["pending_restart_old_pid"] = 0
    state["last_check_footprint_bytes"] = after_bytes if after_bytes is not None else footprint
    state["last_action"] = "restarted"
    return after_bytes


def _record_restart_failure(state, footprint, last_check_footprint=None):
    """Record a failed restart; the attempt timestamp is already persisted."""
    state["restart_failures_total"] += 1
    state["last_restart_before_bytes"] = footprint
    state["last_restart_after_bytes"] = 0
    state["rate_limited"] = 0
    state["pending_restart_old_pid"] = 0
    state["last_check_footprint_bytes"] = last_check_footprint
    state["last_action"] = "restart_failed"


def run_once(config, sample=sample_process, kill=kill_fseventsd, clock=time.time,
             mono=time.monotonic, sleep=time.sleep, dry_run=False, verbose=False, log=None,
             persist=write_state):
    """Run one watchdog check, update state, and return the decision and state."""
    merged = dict(DEFAULTS, **(config or {}))
    threshold = int(merged["threshold_bytes"])
    min_interval = int(merged["min_restart_interval_seconds"])
    state_file = merged["state_file"]
    if threshold <= 0:
        raise ValueError("threshold_bytes must be positive")
    if min_interval <= 0:
        raise ValueError("min_restart_interval_seconds must be positive")

    emit = log if log is not None else (lambda line: print(line, flush=True))
    now = float(clock())
    stamp = format_utc(now)
    state = load_state(state_file, merged, log=emit)
    before = sample()
    footprint = before.get("phys_footprint_bytes") if before else None
    after = None
    state["timestamp"] = now

    # A prior run persisted the cooldown timestamp and then died before the
    # outcome write. Finish that attempt without issuing another killall.
    if not dry_run and state.get("last_action") == "restart_pending":
        old_pid = int(state.get("pending_restart_old_pid") or 0)
        pending_footprint = state.get("last_restart_before_bytes") or footprint
        if before is not None and old_pid and before.get("pid") != old_pid:
            recovered, after = True, before
        elif old_pid:
            recovered, after = verify_restarted(
                old_pid, sample, float(merged["verify_timeout_seconds"]),
                float(merged["verify_poll_seconds"]), mono=mono, sleep=sleep)
        else:
            recovered, after = False, None
        if recovered:
            after_bytes = _record_restart_success(state, pending_footprint, after)
            emit(f"{stamp} restarted fseventsd: pid {old_pid} -> {after['pid']}, "
                 f"footprint {format_mib(pending_footprint)} -> {format_mib(after_bytes)}, "
                 f"threshold {format_mib(threshold)} (credited pending attempt)")
            persist(state, state_file)
            return {"action": "restarted", "state": state, "before": before, "after": after}
        _record_restart_failure(state, pending_footprint)
        emit(f"{stamp} ERROR: fseventsd pid {old_pid or 'unknown'} "
             f"(footprint {format_mib(pending_footprint)}) did not relaunch with a new pid "
             f"within {merged['verify_timeout_seconds']}s (pending attempt)")
        persist(state, state_file)
        return {"action": "restart_failed", "state": state, "before": before, "after": after}

    action = decide(footprint, threshold, state["last_restart_timestamp_seconds"], min_interval, now)

    if action == "unavailable":
        reason = "fseventsd is not running" if before is None else (
            f"top gave no physical footprint for fseventsd pid {before['pid']}")
        state["last_check_footprint_bytes"] = None
        state["last_action"] = "unavailable"
        emit(f"{stamp} WARNING: {reason}; taking no action")
        if not dry_run:
            persist(state, state_file)
        return {"action": action, "state": state, "before": before, "after": None}

    if action == "ok":
        state["rate_limited"] = 0
        state["last_check_footprint_bytes"] = footprint
        state["last_action"] = "ok"
        if verbose or dry_run:
            prefix = "DRY RUN: " if dry_run else ""
            emit(f"{stamp} {prefix}ok: fseventsd pid {before['pid']}, "
                 f"footprint {format_mib(footprint)} <= threshold {format_mib(threshold)}")
        if not dry_run:
            persist(state, state_file)
        return {"action": action, "state": state, "before": before, "after": None}

    if action == "rate_limited":
        elapsed = now - state["last_restart_timestamp_seconds"]
        state["rate_limited"] = 1
        state["rate_limited_total"] += 1
        state["last_rate_limited_timestamp_seconds"] = now
        state["last_check_footprint_bytes"] = footprint
        state["last_action"] = "rate_limited"
        prefix = "DRY RUN: " if dry_run else ""
        emit(f"{stamp} {prefix}ALERT: fseventsd pid {before['pid']} footprint "
             f"{format_mib(footprint)} exceeds threshold {format_mib(threshold)}, "
             f"but restart is rate-limited ({elapsed:.0f}s since last restart, "
             f"min interval {min_interval}s); suppressing restart to avoid loop")
        if not dry_run:
            persist(state, state_file)
        return {"action": action, "state": state, "before": before, "after": None}

    # action == "restart"
    if dry_run:
        emit(f"{stamp} DRY RUN: would restart fseventsd pid {before['pid']}, "
             f"footprint {format_mib(footprint)} > threshold {format_mib(threshold)}")
        return {"action": action, "state": state, "before": before, "after": None}

    # Persist the cooldown timestamp before killall so a crash or a failed
    # later write cannot issue another restart inside the rate-limit window.
    state["last_restart_timestamp_seconds"] = now
    state["last_restart_before_bytes"] = footprint
    state["pending_restart_old_pid"] = before["pid"]
    state["last_check_footprint_bytes"] = footprint
    state["last_action"] = "restart_pending"
    state["rate_limited"] = 0
    try:
        persist(state, state_file)
    except Exception as error:
        emit(f"{stamp} ERROR: could not persist restart-attempt timestamp before killall: "
             f"{error}; aborting without restarting fseventsd")
        raise

    returncode, error_text = kill()
    if returncode != 0:
        _record_restart_failure(state, footprint, last_check_footprint=footprint)
        emit(f"{stamp} ERROR: killall fseventsd failed (exit {returncode}: "
             f"{error_text or 'no output'}) for pid {before['pid']} "
             f"at footprint {format_mib(footprint)}")
        persist(state, state_file)
        return {"action": "restart_failed", "state": state, "before": before, "after": None}

    recovered, after = verify_restarted(
        before["pid"], sample, float(merged["verify_timeout_seconds"]),
        float(merged["verify_poll_seconds"]), mono=mono, sleep=sleep)
    if recovered:
        after_bytes = _record_restart_success(state, footprint, after)
        emit(f"{stamp} restarted fseventsd: pid {before['pid']} -> {after['pid']}, "
             f"footprint {format_mib(footprint)} -> {format_mib(after_bytes)}, "
             f"threshold {format_mib(threshold)}")
        persist(state, state_file)
        return {"action": "restarted", "state": state, "before": before, "after": after}

    _record_restart_failure(state, footprint)
    emit(f"{stamp} ERROR: fseventsd pid {before['pid']} (footprint {format_mib(footprint)}) "
         f"did not relaunch with a new pid within {merged['verify_timeout_seconds']}s")
    persist(state, state_file)
    return {"action": "restart_failed", "state": state, "before": before, "after": after}


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("config", nargs="?",
                        help="JSON config written by install-fseventsd-watchdog.py")
    parser.add_argument("--dry-run", action="store_true",
                        help="check footprint and print decision without killing or writing state")
    parser.add_argument("--verbose", action="store_true",
                        help="log healthy checks as well as restarts, alerts and errors")
    parser.add_argument("--threshold-mb", type=float,
                        help="override footprint threshold in MiB")
    parser.add_argument("--min-restart-interval-minutes", type=float,
                        help="override minimum interval between restarts in minutes")
    args = parser.parse_args(argv)

    if not args.dry_run and os.geteuid() != 0:
        sys.exit("this must run as root to restart fseventsd and write state "
                 "(use --dry-run to inspect without root)")

    config = {}
    if args.config:
        with open(args.config) as source:
            config = json.load(source)
    if args.threshold_mb is not None:
        config["threshold_bytes"] = int(args.threshold_mb * (1 << 20))
    if args.min_restart_interval_minutes is not None:
        config["min_restart_interval_seconds"] = int(args.min_restart_interval_minutes * 60)

    result = run_once(config, dry_run=args.dry_run, verbose=args.verbose)
    return 1 if result["action"] == "restart_failed" else 0


if __name__ == "__main__":
    sys.exit(main())
