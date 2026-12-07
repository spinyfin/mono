#!/usr/bin/env python3
"""ROOT ONLY: restart fseventsd on a Mac when its physical footprint exceeds a threshold.

fseventsd on the macOS CI and remote-build hosts has leaked memory up to 20-21 GB
(well past the 16 GB RAM of those hosts, spilling into internal-disk swap while
RSS stays much smaller). This watchdog runs periodically as the root launchd
daemon com.brianduff.fseventsd-watchdog, measures fseventsd's XNU physical
footprint (via libproc's proc_pid_rusage when running as root, falling back to
setuid `top`'s MEM column for unprivileged --dry-run), and restarts fseventsd
only when its physical footprint exceeds a configured threshold (default
512 MiB).

To avoid hiding a fast runaway behind a restart loop or chattering around the
threshold, restarts use both a cooldown window (default 30 minutes) and a lower
clear threshold (default 384 MiB, 75% of the trigger threshold). A repeated
breach inside the cooldown window suppresses the restart, logs an ALERT line and
sets rate_limited=1 until either the footprint drops to or below the clear
threshold or a post-cooldown restart succeeds, surfacing
`mac-fseventsd-watchdog-rate-limited` in Grafana. If SIGTERM (`killall
fseventsd`) does not terminate a wedged fseventsd within sigterm_grace_seconds
(default 15 s), the watchdog escalates once to SIGKILL so launchd can respawn a
clean daemon.

State is written atomically as world-readable JSON (mode 0644) under a
root-owned directory so the unprivileged exporter can read the restart counter,
last-restart timestamp and rate-limit state without root.

  --dry-run   evaluate and print what would happen without restarting or writing state
  --verbose   log healthy checks as well as restarts, alerts and errors
"""

import argparse
import ctypes
import datetime
import errno
import json
import math
import os
import signal
import subprocess
import sys
import tempfile
import time

DEFAULT_STATE_FILE = "/private/var/db/fseventsd-watchdog/state.json"
DEFAULT_THRESHOLD_BYTES = 512 << 20
DEFAULT_CLEAR_RATIO = 0.75

DEFAULTS = {
    "threshold_bytes": DEFAULT_THRESHOLD_BYTES,
    "clear_threshold_bytes": int(DEFAULT_THRESHOLD_BYTES * DEFAULT_CLEAR_RATIO),
    "min_restart_interval_seconds": 1800,
    "sigterm_grace_seconds": 15.0,
    "verify_timeout_seconds": 60.0,
    "verify_poll_seconds": 0.25,
    "state_file": DEFAULT_STATE_FILE,
}

TOP_STATS = "pid,mem,cmprs"
_UNITS = {"B": 1, "K": 1 << 10, "M": 1 << 20, "G": 1 << 30, "T": 1 << 40, "P": 1 << 50}
_RUSAGE_INFO_V2 = 2


class _RUsageInfoV2(ctypes.Structure):
    """XNU struct rusage_info_v2 (<sys/resource.h>, stable since OS X 10.9)."""

    _fields_ = [
        ("ri_uuid", ctypes.c_uint8 * 16),
        ("ri_user_time", ctypes.c_uint64),
        ("ri_system_time", ctypes.c_uint64),
        ("ri_pkg_idle_wkups", ctypes.c_uint64),
        ("ri_interrupt_wkups", ctypes.c_uint64),
        ("ri_pageins", ctypes.c_uint64),
        ("ri_wired_size", ctypes.c_uint64),
        ("ri_resident_size", ctypes.c_uint64),
        ("ri_phys_footprint", ctypes.c_uint64),
        ("ri_proc_start_abstime", ctypes.c_uint64),
        ("ri_proc_exit_abstime", ctypes.c_uint64),
        ("ri_child_user_time", ctypes.c_uint64),
        ("ri_child_system_time", ctypes.c_uint64),
        ("ri_child_pkg_idle_wkups", ctypes.c_uint64),
        ("ri_child_interrupt_wkups", ctypes.c_uint64),
        ("ri_child_pageins", ctypes.c_uint64),
        ("ri_child_elapsed_abstime", ctypes.c_uint64),
        ("ri_diskio_bytesread", ctypes.c_uint64),
        ("ri_diskio_byteswritten", ctypes.c_uint64),
    ]


_LIBSYSTEM = None


def read_proc_rusage(pid):
    """Exact physical footprint and RSS from XNU proc_pid_rusage, or {} if unavailable/EPERM."""
    global _LIBSYSTEM
    if sys.platform != "darwin":
        return {}
    try:
        if _LIBSYSTEM is None:
            lib = ctypes.CDLL("/usr/lib/libSystem.B.dylib", use_errno=True)
            lib.proc_pid_rusage.argtypes = [ctypes.c_int, ctypes.c_int, ctypes.c_void_p]
            lib.proc_pid_rusage.restype = ctypes.c_int
            _LIBSYSTEM = lib
        info = _RUsageInfoV2()
        if _LIBSYSTEM.proc_pid_rusage(int(pid), _RUSAGE_INFO_V2, ctypes.byref(info)) != 0:
            return {}
        return {
            "phys_footprint_bytes": int(info.ri_phys_footprint),
            "resident_bytes": int(info.ri_resident_size),
        }
    except (OSError, AttributeError, ValueError):
        return {}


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


def sample_process(run=run_tool, rusage=None):
    """fseventsd's pid and footprint as a dict, or None when it is not running."""
    pids = run(["/usr/bin/pgrep", "-x", "fseventsd"]).split()
    if not pids or not pids[0].isdigit():
        return None
    pid = int(pids[0])
    figures = {"pid": pid}
    reader = rusage if rusage is not None else (read_proc_rusage if run is run_tool else None)
    if reader is not None:
        figures.update(reader(pid) or {})
    if "phys_footprint_bytes" not in figures:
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


def force_kill_fseventsd(old_pid):
    """Escalate only the old PID, leaving a newly respawned daemon alone."""
    try:
        os.kill(old_pid, signal.SIGKILL)
    except OSError as error:
        if error.errno == errno.ESRCH:
            return 0, ""
        return 1, str(error)
    return 0, ""


DEFAULT_STATE_MAX_AGE = 900
DEFAULT_PENDING_WAIT = 75


def state_health_error(state, now, max_age=DEFAULT_STATE_MAX_AGE, allow_pending=False):
    """One health rule for exporter, installer and CI; one missed sample is tolerated.

    Pending restarts are not completed healthy checks. Callers verifying a host
    can wait for completion; the exporter reports down until it completes.
    """
    try:
        timestamp = float(state["timestamp"])
        action = state.get("last_action")
        if not math.isfinite(timestamp) or timestamp <= 0:
            return "invalid watchdog timestamp"
        if not 0 <= now - timestamp <= max_age:
            return "watchdog state is stale or has a future timestamp"
        if action == "restart_pending" and allow_pending:
            return None
        if action == "restart_failed":
            return "watchdog last restart attempt failed (restart_failed)"
        if action == "unavailable":
            failures = int(state.get("consecutive_measurement_failures", 2))
            if failures != 1:
                return "watchdog cannot measure fseventsd (unavailable)"
        elif action not in ("ok", "rate_limited", "restarted"):
            return f"watchdog has not completed a check (last_action={action!r})"
    except (KeyError, TypeError, ValueError, OverflowError):
        return "invalid watchdog state"
    return None


def check_state_file(path, max_age=DEFAULT_STATE_MAX_AGE, wait_seconds=DEFAULT_PENDING_WAIT,
                     clock=time.time, mono=time.monotonic, sleep=time.sleep):
    """Read and validate state, waiting only for a fresh pending restart."""
    deadline = mono() + wait_seconds
    while True:
        try:
            with open(path) as source:
                state = json.load(source)
            error = state_health_error(state, clock(), max_age)
        except (OSError, ValueError) as exc:
            raise RuntimeError(f"unreadable watchdog state file {path}: {exc}") from exc
        if error is None:
            return state
        if (not isinstance(state, dict) or state.get("last_action") != "restart_pending"
                or state_health_error(state, clock(), max_age, allow_pending=True) is not None
                or mono() >= deadline):
            raise RuntimeError(error)
        sleep(min(0.25, max(0, deadline - mono())))


def format_mib(num_bytes):
    """Human-readable MiB string for logs, or 'unknown' when absent."""
    if num_bytes is None:
        return "unknown"
    return f"{num_bytes / (1 << 20):.1f} MiB ({num_bytes} B)"


def format_memory_detail(sample):
    """Human-readable footprint (plus RSS when known) for restart logs."""
    if not sample:
        return "unknown"
    text = format_mib(sample.get("phys_footprint_bytes"))
    if sample.get("resident_bytes") is not None:
        text += f" [rss {sample['resident_bytes'] / (1 << 20):.1f} MiB]"
    return text


def format_utc(timestamp):
    """ISO-8601 UTC timestamp for log lines."""
    return datetime.datetime.fromtimestamp(timestamp, tz=datetime.timezone.utc).strftime(
        "%Y-%m-%dT%H:%M:%SZ")


def resolve_clear_threshold(config):
    """Resolve clear_threshold_bytes (defaulting to 75% of threshold_bytes)."""
    threshold = int(config["threshold_bytes"])
    if config.get("clear_threshold_bytes") is not None:
        return int(config["clear_threshold_bytes"])
    return max(1, int(threshold * DEFAULT_CLEAR_RATIO))


def empty_state(config):
    """Initial persistent state before any check has run."""
    return {
        "timestamp": 0.0,
        "threshold_bytes": int(config["threshold_bytes"]),
        "clear_threshold_bytes": resolve_clear_threshold(config),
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
        "consecutive_measurement_failures": 0,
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
                    "pending_restart_old_pid", "consecutive_measurement_failures"):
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
    base["clear_threshold_bytes"] = resolve_clear_threshold(config)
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
                     sleep=time.sleep, sigterm_grace_seconds=None, force_kill=None, log=None,
                     stamp=""):
    """Poll until fseventsd is running with a new PID, escalating to SIGKILL if wedged."""
    started = mono()
    deadline = started + timeout_seconds
    escalated = False
    recovered = None
    while True:
        current = sample()
        if current is not None and current.get("pid") != old_pid:
            recovered = current
            if "phys_footprint_bytes" in current:
                return True, current
        now_mono = mono()
        if (not escalated and force_kill is not None and sigterm_grace_seconds is not None
                and current is not None and current.get("pid") == old_pid
                and now_mono - started >= sigterm_grace_seconds):
            escalated = True
            rc, err = force_kill(old_pid)
            if log is not None:
                prefix = f"{stamp} " if stamp else ""
                if rc == 0:
                    log(f"{prefix}WARNING: fseventsd pid {old_pid} still alive after "
                        f"{sigterm_grace_seconds:.1f}s of SIGTERM; escalated to SIGKILL")
                else:
                    log(f"{prefix}WARNING: SIGKILL escalation for fseventsd pid {old_pid} "
                        f"exited {rc}: {err or 'no output'}")
        if now_mono >= deadline:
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


def run_once(config, sample=sample_process, kill=kill_fseventsd, force_kill=None, clock=time.time,
             mono=time.monotonic, sleep=time.sleep, dry_run=False, verbose=False, log=None,
             persist=write_state):
    """Run one watchdog check, update state, and return the decision and state."""
    merged = dict(DEFAULTS)
    if config:
        merged.update(config)
        if "threshold_bytes" in config and "clear_threshold_bytes" not in config:
            merged["clear_threshold_bytes"] = int(int(config["threshold_bytes"]) * DEFAULT_CLEAR_RATIO)
    threshold = int(merged["threshold_bytes"])
    clear_threshold = resolve_clear_threshold(merged)
    min_interval = int(merged["min_restart_interval_seconds"])
    sigterm_grace = float(merged["sigterm_grace_seconds"])
    state_file = merged["state_file"]
    if threshold <= 0:
        raise ValueError("threshold_bytes must be positive")
    if clear_threshold <= 0 or clear_threshold > threshold:
        raise ValueError("clear_threshold_bytes must be in (0, threshold_bytes]")
    if min_interval <= 0:
        raise ValueError("min_restart_interval_seconds must be positive")

    effective_force_kill = (
        force_kill if force_kill is not None
        else (force_kill_fseventsd if kill is kill_fseventsd else None)
    )
    emit = log if log is not None else (lambda line: print(line, flush=True))
    now = float(clock())
    stamp = format_utc(now)
    state = load_state(state_file, merged, log=emit)
    before = sample()
    footprint = before.get("phys_footprint_bytes") if before else None
    after = None
    state["timestamp"] = now
    state["consecutive_measurement_failures"] = (
        state["consecutive_measurement_failures"] + 1 if footprint is None else 0)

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
                float(merged["verify_poll_seconds"]), mono=mono, sleep=sleep,
                sigterm_grace_seconds=sigterm_grace, force_kill=effective_force_kill,
                log=emit, stamp=stamp)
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
            f"top/rusage gave no physical footprint for fseventsd pid {before['pid']}")
        state["last_check_footprint_bytes"] = None
        state["last_action"] = "unavailable"
        emit(f"{stamp} WARNING: {reason}; taking no action")
        if not dry_run:
            persist(state, state_file)
        return {"action": action, "state": state, "before": before, "after": None}

    if action == "ok":
        # Hysteresis: once rate-limited, hold the rate-limited state until the
        # footprint drops to or below clear_threshold_bytes (rather than
        # chattering on minor fluctuations just below threshold_bytes).
        if state.get("rate_limited") and footprint > clear_threshold:
            state["rate_limited"] = 1
        else:
            state["rate_limited"] = 0
        state["last_check_footprint_bytes"] = footprint
        state["last_action"] = "ok"
        if verbose or dry_run:
            prefix = "DRY RUN: " if dry_run else ""
            emit(f"{stamp} {prefix}ok: fseventsd pid {before['pid']}, "
                 f"footprint {format_memory_detail(before)} <= threshold {format_mib(threshold)}")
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
             f"{format_memory_detail(before)} exceeds threshold {format_mib(threshold)}, "
             f"but restart is rate-limited ({elapsed:.0f}s since last restart, "
             f"min interval {min_interval}s); suppressing restart to avoid loop")
        if not dry_run:
            persist(state, state_file)
        return {"action": action, "state": state, "before": before, "after": None}

    # action == "restart"
    if dry_run:
        emit(f"{stamp} DRY RUN: would restart fseventsd pid {before['pid']}, "
             f"footprint {format_memory_detail(before)} > threshold {format_mib(threshold)}")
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
             f"at footprint {format_memory_detail(before)}")
        persist(state, state_file)
        return {"action": "restart_failed", "state": state, "before": before, "after": None}

    recovered, after = verify_restarted(
        before["pid"], sample, float(merged["verify_timeout_seconds"]),
        float(merged["verify_poll_seconds"]), mono=mono, sleep=sleep,
        sigterm_grace_seconds=sigterm_grace, force_kill=effective_force_kill,
        log=emit, stamp=stamp)
    if recovered:
        after_bytes = _record_restart_success(state, footprint, after)
        emit(f"{stamp} restarted fseventsd: pid {before['pid']} -> {after['pid']}, "
             f"footprint {format_memory_detail(before)} -> {format_mib(after_bytes)}, "
             f"threshold {format_mib(threshold)}")
        persist(state, state_file)
        return {"action": "restarted", "state": state, "before": before, "after": after}

    _record_restart_failure(state, footprint)
    emit(f"{stamp} ERROR: fseventsd pid {before['pid']} (footprint {format_memory_detail(before)}) "
         f"did not relaunch with a new pid within {merged['verify_timeout_seconds']}s")
    persist(state, state_file)
    return {"action": "restart_failed", "state": state, "before": before, "after": after}


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("config", nargs="?",
                        help="JSON config written by install-fseventsd-watchdog.py")
    parser.add_argument("--check-state", metavar="PATH", help="verify state without root")
    parser.add_argument("--max-age", type=float, default=DEFAULT_STATE_MAX_AGE)
    parser.add_argument("--wait-seconds", type=float, default=DEFAULT_PENDING_WAIT)
    parser.add_argument("--now", type=float, help="override verification clock")
    parser.add_argument("--dry-run", action="store_true",
                        help="check footprint and print decision without killing or writing state")
    parser.add_argument("--verbose", action="store_true",
                        help="log healthy checks as well as restarts, alerts and errors")
    parser.add_argument("--threshold-mb", type=float,
                        help="override footprint trigger threshold in MiB")
    parser.add_argument("--clear-threshold-mb", type=float,
                        help="override rate-limit clear hysteresis threshold in MiB")
    parser.add_argument("--min-restart-interval-minutes", type=float,
                        help="override minimum interval between restarts in minutes")
    args = parser.parse_args(argv)

    if args.check_state:
        try:
            state = check_state_file(args.check_state, args.max_age, args.wait_seconds,
                                     clock=time.time if args.now is None else lambda: args.now)
        except RuntimeError as error:
            parser.exit(1, f"{error}\n")
        print(f"last_action={state['last_action']}")
        return 0

    if not args.dry_run and os.geteuid() != 0:
        sys.exit("this must run as root to restart fseventsd and write state "
                 "(use --dry-run to inspect without root)")

    config = {}
    if args.config:
        with open(args.config) as source:
            config = json.load(source)
    if args.threshold_mb is not None:
        config["threshold_bytes"] = int(args.threshold_mb * (1 << 20))
        if args.clear_threshold_mb is None and "clear_threshold_bytes" not in config:
            config["clear_threshold_bytes"] = int(config["threshold_bytes"] * DEFAULT_CLEAR_RATIO)
    if args.clear_threshold_mb is not None:
        config["clear_threshold_bytes"] = int(args.clear_threshold_mb * (1 << 20))
    if args.min_restart_interval_minutes is not None:
        config["min_restart_interval_seconds"] = int(args.min_restart_interval_minutes * 60)

    result = run_once(config, dry_run=args.dry_run, verbose=args.verbose)
    return 1 if result["action"] == "restart_failed" else 0


if __name__ == "__main__":
    sys.exit(main())
