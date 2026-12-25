"""Verified NativeLink hub install, disk preflight, watch window, and automatic rollback."""

import argparse
import collections
import copy
import difflib
import fcntl
import json
import os
from pathlib import Path
import platform
import re
import shlex
import shutil
import signal
import socket
import stat
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

from bundle import digest, verify
import data_fs
from config import (
    ephemeral_workers_enabled,
    hub_config,
    hub_store_layout,
    inventory,
    parse_hub_env,
    render_hub_env,
    spot_spillover,
    spot_spillover_refusal,
    validate_retirement_path,
)
from health import Scheduler
from install import RESTORED_EXIT_CODE, RestoredAfterFailure, atomic, run, save

_HERE = Path(__file__).resolve().parent
for _candidate in (_HERE, _HERE.parent):
    if (_candidate / "worker_identity.py").is_file():
        _candidate_str = str(_candidate)
        if _candidate_str not in sys.path:
            sys.path.insert(0, _candidate_str)
from worker_identity import (  # noqa: E402
    KIND_EPHEMERAL,
    KIND_STATIC,
    classify_worker,
)

# The hub deploy committed and is healthy, but post-commit Grafana alert sync
# failed. Distinct from RESTORED_EXIT_CODE: nothing is rolled back, and the
# controller clears hub-pending.json while still failing the step loudly.
ALERTS_SYNC_EXIT_CODE = 77


class AlertsSyncFailed(RuntimeError):
    """Hub deploy committed and is healthy, but Grafana alert sync failed."""


HUB_MANAGED_FILES = ("nativelink", "hub.json5", "hub.env", "worker-slots-exporter.py")
# Introduced after existing hubs; required in new bundles, optional in old snapshots.
HUB_EXPORTER_LIBS = ("worker_identity.py",)
HUB_HEALTH_SCRIPTS = ("hub-health.sh", "hub-textfile-metrics.sh")
HUB_OPTIONAL_SNAPSHOT_FILES = HUB_EXPORTER_LIBS + HUB_HEALTH_SCRIPTS
HUB_INSTALL_FILES = HUB_MANAGED_FILES + HUB_OPTIONAL_SNAPSHOT_FILES
HUB_CORE_FILES = ("nativelink", "hub.json5", "hub.env")
HUB_EXECUTABLE_FILES = frozenset(("nativelink", "worker-slots-exporter.py") + HUB_HEALTH_SCRIPTS)
_UNIT_OWNED_NL_ENV_VARS = frozenset(("NL_LOG",))
# Keys intentionally superseded by rendered hub.env that may be dropped on upgrade.
_RETIRED_HUB_ENV_KEYS = frozenset((
    "NL_HUB_CAS_MAX_BYTES",
    "NL_HEALTH_STATIC_WORKERS",
    "NL_HEALTH_EPHEMERAL_WORKERS",
    "NL_HEALTH_EPHEMERAL_SPECS",
    "NL_HEALTH_EPHEMERAL_WORKERS_ENABLED",
))

# How long to wait for a started hub to answer /status with HTTP 200 (deploy and the
# automatic/explicit rollback restart alike). The hub spends its start-up between
# `set_open_file_limit` and `Ready` and that time grows with the store. Measured
# start->Ready from the hub journal on headcrash: 4 s on 2026-12-11, 7 s on
# 2026-12-14, 40 s on 2026-12-16, then 66 s (38198-928c5d1c60) and 62 s (the
# restored 37762) on 2026-12-18. A fixed 60 s ceiling sat below that peak, failed a
# healthy rollout, and the rollback hit the same wait. 900 s is ~13.6x the peak and
# leaves room for further growth; the wait still ends immediately if the process
# exits or is replaced, so only a hub that stays alive but never listens waits it out.
HUB_STATUS_TIMEOUT_SECONDS = 900.0
# How often the wait reports that the hub is still starting.
HUB_STARTUP_PROGRESS_SECONDS = 30.0
# A hub that is stopped while still starting does not exit on SIGTERM (observed:
# 90 s, until systemd's SIGKILL), while a ready hub stops in about 2 s. Wait this
# long after SIGTERM, then SIGKILL the unit instead of waiting out the unit's
# TimeoutStopSec.
HUB_STOP_GRACE_SECONDS = 20.0
HUB_KILL_WAIT_SECONDS = 30.0

INTERRUPTION_NOTICE = (
    "NOTICE: Restarting the NativeLink hub interrupts in-flight remote actions "
    "(workers abort active actions and reconnect within ~30s)."
)

# ByteStream failure signatures observed during the 2026-12-11 zstd hub rollout.
# Ordered from most specific to general so each failing event is counted once in
# its most informative bucket. Normal cold-cache NotFound responses are excluded.
BYTESTREAM_ERROR_RULES = (
    (
        "error_receiving_first_message",
        re.compile(r"Error receiving first message in stream|Could not unwrap first stream message"),
    ),
    (
        "compressed_upload_idle_timeout",
        re.compile(r"Compressed upload idle timeout"),
    ),
    (
        "expected_write_request_struct",
        re.compile(r"Expected WriteRequest struct"),
    ),
    (
        "zstd_decode_failed_staging",
        re.compile(
            r"Zstd decode failed in zstd store staging"
            r"|Zstd decode failed in zstd store"
            r"|Zstd decode failed for zero digest"
            r"|Decoded compressed upload size [0-9]+ bytes exceeds digest size"
        ),
    ),
    (
        "bytestream_deadline_expired",
        re.compile(r"Deadline expired before operation could complete|DeadlineExceeded|DEADLINE_EXCEEDED"),
    ),
)

_BYTESTREAM_CONTEXT = re.compile(
    r"nativelink_service::bytestream_server|ByteStreamServer|bytestream_write|bytestream_read",
    re.IGNORECASE,
)


def classify_bytestream_error(line):
    """Return the failure category if a hub JSON/text log line is a ByteStream failure, else None."""
    if not line:
        return None
    is_bytestream = bool(_BYTESTREAM_CONTEXT.search(line))
    text = line
    try:
        parsed = json.loads(line)
    except (ValueError, TypeError):
        parsed = None
    if isinstance(parsed, dict):
        target = str(parsed.get("target") or "")
        if target == "nativelink_service::bytestream_server":
            is_bytestream = True
        fields = parsed.get("fields")
        if isinstance(fields, dict):
            text = " ".join(str(v) for v in fields.values())
    for name, pattern in BYTESTREAM_ERROR_RULES:
        if name == "bytestream_deadline_expired" and not is_bytestream:
            continue
        if pattern.search(text) or pattern.search(line):
            return name
    return None


def scan_bytestream_errors(lines):
    """Count ByteStream failures across log lines and retain representative samples."""
    counts = collections.Counter()
    samples = []
    for line in lines:
        category = classify_bytestream_error(line)
        if category:
            counts[category] += 1
            if len(samples) < 5:
                samples.append((category, line.strip()[:300]))
    return counts, samples


def format_bytestream_error_report(counts, samples):
    total = sum(counts.values())
    breakdown = ", ".join(f"{name}={count}" for name, count in sorted(counts.items()))
    lines = [f"ByteStream verification failed with {total} error(s): {breakdown}"]
    for category, sample in samples:
        lines.append(f"  [{category}] {sample}")
    return "\n".join(lines)


def dir_disk_bytes(path):
    """Return allocated disk bytes (st_blocks * 512) under path on one filesystem, deduping hardlinks."""
    root = Path(path)
    if not root.exists():
        return 0
    if root.is_symlink():
        raise RuntimeError(f"Refusing symlink in hub disk calculation: {root}")
    root_stat = root.lstat()
    dev = root_stat.st_dev
    seen_inodes = set()
    total = 0

    def add_stat(st):
        nonlocal total
        if st.st_dev != dev:
            return
        if st.st_nlink > 1:
            key = (st.st_dev, st.st_ino)
            if key in seen_inodes:
                return
            seen_inodes.add(key)
        total += st.st_blocks * 512

    add_stat(root_stat)
    if not stat.S_ISDIR(root_stat.st_mode):
        return total

    stack = [root]
    while stack:
        current = stack.pop()
        try:
            with os.scandir(current) as entries:
                for entry in entries:
                    try:
                        st = entry.stat(follow_symlinks=False)
                    except FileNotFoundError:
                        continue
                    if stat.S_ISLNK(st.st_mode) or st.st_dev != dev:
                        continue
                    add_stat(st)
                    if stat.S_ISDIR(st.st_mode):
                        stack.append(Path(entry.path))
        except FileNotFoundError:
            continue
    return total


def check_disk_budget(data_dir, hub_cfg, layout, pending_retirements, worker_host=None,
                      statvfs_fn=os.statvfs, du_fn=dir_disk_bytes, st_dev_fn=None):
    """Compute and enforce the hub filesystem disk budget before stopping anything."""
    data_root = Path(data_dir)
    if data_root.is_symlink() or not data_root.is_dir():
        raise RuntimeError(f"Hub data directory must be a non-symlink directory: {data_root}")
    dev_of = st_dev_fn or (lambda p: p.stat().st_dev)

    retiring_names = set()
    for entry in pending_retirements:
        for rel in entry["paths"]:
            retiring_names.add(validate_retirement_path(rel))

    freed_by_path = {}
    for rel in sorted(retiring_names):
        target = data_root / rel
        if target.is_symlink():
            raise RuntimeError(f"Refusing symlink in declared retirement path: {target}")
        freed_by_path[rel] = du_fn(target) if target.exists() else 0
    freed_bytes = sum(freed_by_path.values())

    def measure_group(rel_names):
        return sum(
            du_fn(data_root / rel)
            for rel in sorted(rel_names)
            if rel not in retiring_names and (data_root / rel).exists()
        )

    existing_small = measure_group(layout["small_dirs"])
    existing_large = measure_group(layout["large_dirs"])
    existing_ac = measure_group(layout["ac_dirs"])

    same_fs_worker = False
    existing_worker = 0
    worker_reserve = 0
    worker_budget = 0
    if worker_host and worker_host.get("data"):
        worker_path = Path(worker_host["data"])
        probe = worker_path
        while not probe.exists() and probe != probe.parent:
            probe = probe.parent
        if probe.exists() and dev_of(probe) == dev_of(data_root):
            same_fs_worker = True
            existing_worker = du_fn(worker_path) if worker_path.exists() else 0
            worker_cap = int(worker_host["store_cap"])
            worker_reserve = max(0, worker_cap - existing_worker)
            worker_budget = max(worker_cap, existing_worker)

    vfs = statvfs_fn(data_root)
    fs_total = vfs.f_blocks * vfs.f_frsize
    fs_used = (vfs.f_blocks - vfs.f_bfree) * vfs.f_frsize
    if fs_total <= 0:
        raise RuntimeError(f"Invalid filesystem size reported for {data_root}: {fs_total}")

    other_usage = max(
        0,
        fs_used - freed_bytes - existing_small - existing_large - existing_ac - existing_worker,
    )
    small_budget = max(int(hub_cfg["cas_small_max_bytes"]), existing_small)
    large_budget = max(int(hub_cfg["cas_large_max_bytes"]), existing_large)
    ac_budget = max(int(hub_cfg["ac_max_bytes"]), existing_ac)
    staging_reserve = int(hub_cfg["staging_reserve_bytes"])
    projected = small_budget + large_budget + ac_budget + staging_reserve + worker_budget + other_usage
    limit = (fs_total * int(hub_cfg["disk_max_percent"])) // 100
    result = {
        "data_dir": str(data_root),
        "fs_total": fs_total,
        "fs_used": fs_used,
        "freed_bytes": freed_bytes,
        "freed_by_path": freed_by_path,
        "existing_small": existing_small,
        "existing_large": existing_large,
        "existing_ac": existing_ac,
        "same_fs_worker": same_fs_worker,
        "existing_worker": existing_worker,
        "worker_reserve": worker_reserve,
        "worker_budget": worker_budget,
        "other_usage": other_usage,
        "small_budget": small_budget,
        "large_budget": large_budget,
        "ac_budget": ac_budget,
        "staging_reserve": staging_reserve,
        "projected": projected,
        "limit": limit,
        "disk_max_percent": int(hub_cfg["disk_max_percent"]),
        "projected_percent": (100.0 * projected) / fs_total,
        "ok": projected <= limit,
    }
    return result


def format_disk_budget(report):
    def fmt(n):
        return f"{n:,} B ({n / 1e9:.2f} GB)"

    lines = [
        f"--- preflight hub disk budget ({report['data_dir']})",
        f"  filesystem total:   {fmt(report['fs_total'])}",
        f"  {report['disk_max_percent']}% ceiling:        {fmt(report['limit'])}",
        f"  current fs used:    {fmt(report['fs_used'])}",
        f"  freed by retire:    {fmt(report['freed_bytes'])}",
        f"  existing small CAS: {fmt(report['existing_small'])} (budget {fmt(report['small_budget'])})",
        f"  existing large CAS: {fmt(report['existing_large'])} (budget {fmt(report['large_budget'])})",
        f"  existing AC:        {fmt(report['existing_ac'])} (budget {fmt(report['ac_budget'])})",
        f"  staging reserve:    {fmt(report['staging_reserve'])}",
        f"  existing worker:    {fmt(report['existing_worker'])} (budget {fmt(report['worker_budget'])}, shared_fs={report['same_fs_worker']})",
        f"  other fs usage:     {fmt(report['other_usage'])}",
        f"  projected total:    {fmt(report['projected'])} ({report['projected_percent']:.2f}%)",
    ]
    return "\n".join(lines)


def _normalize_journal_message(value):
    if isinstance(value, str):
        return value
    if isinstance(value, list):
        try:
            return bytes(value).decode("utf-8", "replace")
        except (TypeError, ValueError):
            return ""
    return ""


def _http_get_status(url, timeout=10):
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        with opener.open(url, timeout=timeout) as response:
            code = getattr(response, "status", 200) or 200
            return code, response.read().decode("utf-8", "replace")
    except urllib.error.HTTPError as error:
        try:
            body = error.read().decode("utf-8", "replace")
        except Exception:
            body = ""
        return int(error.code), body
    except (OSError, urllib.error.URLError) as error:
        return 0, str(error)


def binary_version(path):
    """Run `<binary> --version` and return its stripped stdout."""
    binary = Path(path)
    if not binary.is_file() or binary.is_symlink():
        raise RuntimeError(f"Hub binary is missing or not a regular file: {binary}")
    return run(str(binary), "--version")


def _parse_build_number(version):
    match = re.fullmatch(r"([0-9]+)-([a-f0-9]{40})", str(version))
    if not match:
        raise ValueError(f"Invalid release version: {version!r}")
    return int(match.group(1)), match.group(2)


class SystemdHubRuntime:
    """Production runtime for headcrash's system hub unit and user exporter unit."""

    def __init__(
        self,
        hub_cfg,
        grafana_health_url="http://127.0.0.1:3000/api/health",
        stop_grace_seconds=HUB_STOP_GRACE_SECONDS,
        kill_wait_seconds=HUB_KILL_WAIT_SECONDS,
        sleep_fn=time.sleep,
        monotonic_fn=time.monotonic,
    ):
        self.stop_grace_seconds = float(stop_grace_seconds)
        self.kill_wait_seconds = float(kill_wait_seconds)
        self._sleep = sleep_fn
        self._monotonic = monotonic_fn
        self.service = hub_cfg["service"]
        self.exporter_service = hub_cfg["exporter_service"]
        watch = (hub_cfg.get("health_env") or {}).get("NL_HEALTH_KERNEL_JOURNAL_WATCH", "1")
        self.kernel_journal_watch = str(watch) != "0"
        self.alerts_dest = hub_cfg.get("alerts_dest")
        self.grafana_health_url = grafana_health_url

    def preflight(self):
        run("sudo", "-n", "systemctl", "show", self.service, "-p", "ActiveState,MainPID")
        run("systemctl", "--user", "show", self.exporter_service, "-p", "LoadState")
        if self.alerts_dest:
            run("sudo", "-n", "systemctl", "show", "grafana-server.service", "-p", "LoadState")
            run("sudo", "-n", "install", "--version")
        check = subprocess.run(
            ["journalctl", "--unit", self.service, "--output", "json", "--all", "--no-pager", "--lines=1"],
            capture_output=True, text=True, timeout=10,
        )
        if check.returncode != 0 or check.stderr.strip():
            detail = (check.stderr or check.stdout).strip()
            raise RuntimeError(f"Cannot read hub journal ({self.service}): {detail}")
        if self.kernel_journal_watch:
            self._check_kernel_journal()

    def _check_kernel_journal(self):
        """Fail unless this user can read the kernel journal the exporter follows."""
        check = subprocess.run(
            ["journalctl", "--dmesg", "--output", "json", "--all", "--no-pager", "--lines=1"],
            capture_output=True, text=True, timeout=10,
        )
        if check.returncode != 0 or check.stderr.strip() or not check.stdout.strip():
            detail = (check.stderr or check.stdout).strip() or "no entries"
            raise RuntimeError(
                f"Cannot read kernel journal: {detail}; add the hub user to the "
                "systemd-journal group, or set NL_HEALTH_KERNEL_JOURNAL_WATCH=0 under "
                "health_env in hub.json"
            )

    def data_fs(self, path):
        return data_fs.read(path, sudo=True)

    def is_active(self):
        return subprocess.run(
            ["systemctl", "is-active", "--quiet", self.service],
            capture_output=True,
        ).returncode == 0

    def main_pid(self):
        raw = run("systemctl", "show", self.service, "-p", "MainPID", "--value")
        return int(raw) if raw.isdigit() else 0

    def running_binary_digest(self):
        pid = self.main_pid()
        if pid <= 0:
            return None
        exe = Path(f"/proc/{pid}/exe")
        try:
            return digest(exe)
        except OSError:
            return None

    def running_env(self):
        pid = self.main_pid()
        if pid <= 0:
            return None
        try:
            raw = Path(f"/proc/{pid}/environ").read_bytes()
        except OSError:
            return None
        env = {}
        for item in raw.split(b"\0"):
            if b"=" in item:
                k, v = item.split(b"=", 1)
                env[k.decode("utf-8", "replace")] = v.decode("utf-8", "replace")
        return env

    def active_state(self):
        proc = subprocess.run(
            ["systemctl", "show", self.service, "-p", "ActiveState", "--value"],
            capture_output=True, text=True,
        )
        return proc.stdout.strip()

    def _wait_stopped(self, seconds):
        deadline = self._monotonic() + seconds
        while True:
            if self.active_state() in ("inactive", "failed"):
                return True
            if self._monotonic() >= deadline:
                return False
            self._sleep(0.5)

    def stop(self):
        # --no-block returns once the stop job is queued, so how long the hub gets
        # to exit is decided here rather than by the unit's TimeoutStopSec.
        run("sudo", "-n", "systemctl", "stop", "--no-block", self.service)
        if self._wait_stopped(self.stop_grace_seconds):
            return
        # The hub can finish exiting between the last poll and this check, or
        # between this check and `systemctl kill`. Treat an already-stopped unit
        # as success either way; a permission or other kill failure stays fatal.
        state = self.active_state()
        if state in ("inactive", "failed"):
            return
        print(
            f"{self.service} is still {state or 'running'} "
            f"{self.stop_grace_seconds:.0f}s after SIGTERM (a hub that is still starting "
            "does not exit on it); sending SIGKILL",
            file=sys.stderr,
            flush=True,
        )
        try:
            run(
                "sudo", "-n", "systemctl", "kill", "--signal=SIGKILL",
                "--kill-whom=all", self.service,
            )
        except RuntimeError:
            if self.active_state() in ("inactive", "failed"):
                return
            raise
        if not self._wait_stopped(self.kill_wait_seconds):
            raise RuntimeError(f"{self.service} is still active after stop and SIGKILL")

    def start(self):
        run("sudo", "-n", "systemctl", "start", self.service)
        if not self.is_active():
            raise RuntimeError(f"{self.service} failed to become active after start")
        pid = self.main_pid()
        if pid <= 0:
            raise RuntimeError(f"{self.service} has no MainPID after start")
        return pid

    def restart_exporter(self):
        run("systemctl", "--user", "restart", self.exporter_service)
        if not self.exporter_active():
            raise RuntimeError(f"{self.exporter_service} is not active after restart")

    def exporter_active(self):
        return subprocess.run(
            ["systemctl", "--user", "is-active", "--quiet", self.exporter_service],
            capture_output=True,
        ).returncode == 0

    def journal_cursor(self):
        proc = subprocess.run(
            ["journalctl", "--unit", self.service, "--output", "json", "--all", "--no-pager", "--lines=1"],
            capture_output=True, text=True, timeout=10,
        )
        if proc.returncode != 0 or not proc.stdout.strip():
            return None
        try:
            entry = json.loads(proc.stdout.strip().splitlines()[-1])
            return entry.get("__CURSOR")
        except (ValueError, IndexError):
            return None

    def read_journal_since(self, cursor, since_epoch=None):
        cmd = ["journalctl", "--unit", self.service, "--output", "json", "--all", "--no-pager"]
        if cursor:
            cmd += ["--after-cursor", cursor]
        elif since_epoch is not None:
            cmd += ["--since", f"@{int(since_epoch)}"]
        else:
            cmd += ["--since", "-30s"]
        proc = subprocess.run(cmd, capture_output=True, text=True, timeout=30)
        if proc.returncode != 0:
            detail = (proc.stderr or proc.stdout).strip()
            raise RuntimeError(f"Failed reading hub journal ({self.service}): {detail}")
        lines = []
        next_cursor = cursor
        for raw in proc.stdout.splitlines():
            raw = raw.strip()
            if not raw:
                continue
            try:
                entry = json.loads(raw)
            except ValueError:
                continue
            entry_cursor = entry.get("__CURSOR")
            if entry_cursor:
                if entry_cursor == cursor:
                    continue
                next_cursor = entry_cursor
            msg = _normalize_journal_message(entry.get("MESSAGE", ""))
            if msg:
                lines.append(msg)
        return next_cursor, lines

    def read_alerts(self, dest_path):
        proc = subprocess.run(
            ["sudo", "-n", "cat", str(dest_path)],
            capture_output=True, text=True,
        )
        if proc.returncode == 0:
            return proc.stdout
        detail = (proc.stderr or proc.stdout).strip()
        if "No such file or directory" in detail and "sudo:" not in detail.lower():
            return None
        raise RuntimeError(
            f"Failed to read Grafana alerts at {dest_path} (exit {proc.returncode}): {detail}"
        )

    def sync_alerts(self, candidate_path, dest_path):
        desired = Path(candidate_path).read_text()
        if "apiVersion: 1" not in desired:
            raise RuntimeError(f"Refusing invalid Grafana alerting file: {candidate_path}")
        current = self.read_alerts(dest_path)
        if current == desired:
            return False
        run("sudo", "-n", "install", "-o", "root", "-g", "grafana", "-m", "0640",
            str(candidate_path), str(dest_path))
        try:
            run("sudo", "-n", "systemctl", "restart", "grafana-server.service")
            deadline = time.monotonic() + 30
            while True:
                code, _ = _http_get_status(self.grafana_health_url, timeout=5)
                if code == 200:
                    return True
                if time.monotonic() >= deadline:
                    raise RuntimeError(
                        f"grafana-server.service did not return HTTP 200 on {self.grafana_health_url} "
                        f"(last HTTP {code})"
                    )
                time.sleep(1)
        except BaseException:
            if current is not None:
                with tempfile.NamedTemporaryFile("w", delete=False) as backup:
                    backup.write(current)
                    backup_name = backup.name
                try:
                    run("sudo", "-n", "install", "-o", "root", "-g", "grafana", "-m", "0640",
                        backup_name, str(dest_path))
                    run("sudo", "-n", "systemctl", "restart", "grafana-server.service")
                finally:
                    Path(backup_name).unlink(missing_ok=True)
            raise


class IsolatedHubRuntime:
    """Side-by-side canary/test runtime that launches nativelink directly without systemd or sudo."""

    def __init__(self, install_dir, log_file=None, alerts_file=None):
        self.install_dir = Path(install_dir)
        self.pid_file = self.install_dir / "isolated-hub.pid"
        self.log_file = Path(log_file) if log_file else (self.install_dir / "isolated-hub.log")
        self.alerts_file = Path(alerts_file) if alerts_file else None
        self._proc = None
        self._exporter_restarts = 0

    def preflight(self):
        self.install_dir.mkdir(parents=True, exist_ok=True)

    def data_fs(self, path):
        return data_fs.read(path, sudo=False)

    def _pid_alive(self, pid):
        if pid <= 0:
            return False
        try:
            os.kill(pid, 0)
            return True
        except OSError:
            return False

    def main_pid(self):
        if self._proc is not None and self._proc.poll() is None:
            return self._proc.pid
        if self.pid_file.exists():
            raw = self.pid_file.read_text().strip()
            if raw.isdigit():
                pid = int(raw)
                if self._pid_alive(pid):
                    return pid
        return 0

    def is_active(self):
        return self.main_pid() > 0

    def running_binary_digest(self):
        pid = self.main_pid()
        if pid <= 0:
            return None
        exe = Path(f"/proc/{pid}/exe")
        if exe.exists():
            try:
                return digest(exe)
            except OSError:
                pass
        installed = self.install_dir / "nativelink"
        return digest(installed) if installed.is_file() else None

    def running_env(self):
        pid = self.main_pid()
        if pid <= 0:
            return None
        environ = Path(f"/proc/{pid}/environ")
        if environ.exists():
            try:
                raw = environ.read_bytes()
                env = {}
                for item in raw.split(b"\0"):
                    if b"=" in item:
                        k, v = item.split(b"=", 1)
                        env[k.decode("utf-8", "replace")] = v.decode("utf-8", "replace")
                return env
            except OSError:
                pass
        return None

    def stop(self):
        pid = self.main_pid()
        if pid > 0:
            try:
                os.kill(pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            deadline = time.monotonic() + 10
            while time.monotonic() < deadline and self._pid_alive(pid):
                if self._proc is not None and self._proc.poll() is not None:
                    break
                time.sleep(0.1)
            if self._pid_alive(pid):
                try:
                    os.kill(pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                if self._proc is not None:
                    self._proc.wait(timeout=5)
        self._proc = None
        self.pid_file.unlink(missing_ok=True)

    def start(self):
        env = dict(os.environ)
        env.update(parse_hub_env((self.install_dir / "hub.env").read_text()))
        env["NL_LOG"] = "json"
        self.log_file.parent.mkdir(parents=True, exist_ok=True)
        stream = self.log_file.open("ab")
        try:
            self._proc = subprocess.Popen(
                [str(self.install_dir / "nativelink"), str(self.install_dir / "hub.json5")],
                cwd=str(self.install_dir),
                env=env,
                stdout=stream,
                stderr=subprocess.STDOUT,
                start_new_session=True,
            )
        finally:
            stream.close()
        self.pid_file.write_text(f"{self._proc.pid}\n")
        return self._proc.pid

    def restart_exporter(self):
        self._exporter_restarts += 1

    def exporter_active(self):
        return True

    def journal_cursor(self):
        return self.log_file.stat().st_size if self.log_file.exists() else 0

    def read_journal_since(self, cursor, since_epoch=None):
        offset = int(cursor or 0)
        if not self.log_file.exists():
            return offset, []
        with self.log_file.open("rb") as stream:
            stream.seek(offset)
            data = stream.read()
            new_offset = stream.tell()
        text = data.decode("utf-8", "replace")
        return new_offset, [line for line in text.splitlines() if line.strip()]

    def read_alerts(self, dest_path):
        target = self.alerts_file or (Path(dest_path) if dest_path else None)
        if target is None or not target.exists():
            return None
        return target.read_text()

    def sync_alerts(self, candidate_path, dest_path):
        if self.alerts_file is None:
            return False
        desired = Path(candidate_path).read_text()
        if self.alerts_file.exists() and self.alerts_file.read_text() == desired:
            return False
        atomic(self.alerts_file, desired.encode())
        return True


def sync_alerts_monotonically(root, runtime, candidate_path, dest_path, version):
    """Serialize Grafana alert sync on .hub-alerts.lock and refuse older-build downgrades."""
    build_number, _commit = _parse_build_number(version)
    root = Path(root)
    root.mkdir(parents=True, exist_ok=True)
    state_path = root / "release-alerts-state.json"
    with (root / ".hub-alerts.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        existing = json.loads(state_path.read_text()) if state_path.exists() else {}
        existing_build = int(existing.get("build_number") or 0)
        if existing_build > build_number:
            print(
                f"Skipping Grafana hub alert sync for build {build_number}: "
                f"newer build {existing_build} already synced",
                flush=True,
            )
            return False
        updated = runtime.sync_alerts(candidate_path, dest_path)
        save(state_path, {"version": version, "build_number": build_number})
        return updated


class HubInstallation:
    """Transactional hub release installer reusing worker snapshot/pending patterns."""

    def __init__(
        self,
        release,
        hub_cfg,
        fleet,
        runtime,
        scheduler=None,
        pending_release=None,
        tx_id=None,
        pending_tx_id=None,
        watch_seconds=None,
        allow_zero_workers=False,
        run_probe=True,
        poll_interval_seconds=5.0,
        status_timeout_seconds=HUB_STATUS_TIMEOUT_SECONDS,
        recover_status_timeout_seconds=None,
        workers_timeout_seconds=120.0,
        status_get_fn=_http_get_status,
        statvfs_fn=os.statvfs,
        du_fn=dir_disk_bytes,
        st_dev_fn=None,
        version_fn=binary_version,
        sleep_fn=time.sleep,
        monotonic_fn=time.monotonic,
    ):
        self.release = Path(release)
        self.pending_release = Path(pending_release) if pending_release else self.release
        self.tx_id = tx_id
        self.pending_tx_id = pending_tx_id
        self.hub = hub_cfg
        self.fleet = fleet
        self.runtime = runtime
        self.root = Path(hub_cfg["install_dir"])
        self.data_dir = Path(hub_cfg["data_dir"])
        self.admin_url = f"http://{hub_cfg['admin_listen']}"
        self.client_port = int(hub_cfg["client_listen"].rsplit(":", 1)[1])
        self.client_endpoint = f"http://127.0.0.1:{self.client_port}"
        self.scheduler = scheduler or Scheduler(self.admin_url)
        self.state_path = self.root / "hub-release-state.json"
        self.state = json.loads(self.state_path.read_text()) if self.state_path.exists() else {}
        self.watch_seconds = (
            int(hub_cfg["watch_window_seconds"]) if watch_seconds is None else int(watch_seconds)
        )
        self.allow_zero_workers = allow_zero_workers
        self.run_probe_enabled = run_probe
        self.poll_interval_seconds = float(poll_interval_seconds)
        self.status_timeout_seconds = float(status_timeout_seconds)
        # The rollback restarts the previous hub, which has the same start-up time.
        self.recover_status_timeout_seconds = (
            self.status_timeout_seconds
            if recover_status_timeout_seconds is None
            else float(recover_status_timeout_seconds)
        )
        self.workers_timeout_seconds = float(workers_timeout_seconds)
        self._status_get = status_get_fn
        self._statvfs = statvfs_fn
        self._du = du_fn
        self._st_dev = st_dev_fn
        self._version = version_fn
        self._sleep = sleep_fn
        self._monotonic = monotonic_fn

    def _candidate_dir(self):
        return self.release / "hub"

    def _headcrash_worker(self):
        return next(
            (h for h in (self.fleet or {}).get("hosts", []) if h["name"] == self.hub["host"]),
            None,
        )

    def pending_retirements(self):
        applied = set(self.state.get("applied_retirements", []))
        return [
            entry for entry in self.hub.get("data_retirements", [])
            if entry["id"] not in applied
        ]

    def _print_file_diff(self, label, installed_text, candidate_text, installed_desc):
        if installed_text == candidate_text:
            print(f"preflight hub config unchanged: {label}", flush=True)
            return
        old_lines = installed_text.splitlines(keepends=True) if installed_text is not None else []
        new_lines = candidate_text.splitlines(keepends=True)
        fromfile = installed_desc if installed_text is not None else f"{installed_desc} (missing)"
        diff = list(difflib.unified_diff(
            old_lines, new_lines, fromfile=fromfile, tofile=f"candidate:{label}",
        ))
        print(f"--- preflight hub diff ({label})", flush=True)
        print("".join(diff), end="" if diff and diff[-1].endswith("\n") else "\n", flush=True)

    def _verify_candidate_bundle(self):
        manifest = verify(self.release)
        if manifest["platform"] != "linux-x86_64":
            raise RuntimeError(f"Hub requires linux-x86_64 bundle, got {manifest['platform']}")
        cand_dir = self._candidate_dir()
        for name in HUB_INSTALL_FILES:
            path = cand_dir / name
            if not path.is_file() or path.is_symlink():
                raise RuntimeError(f"Missing hub release artifact: hub/{name}")
        hub_json5_text = (cand_dir / "hub.json5").read_text()
        hub_config(self.hub, hub_json5_text=hub_json5_text, fleet=self.fleet)
        expected_env = render_hub_env(
            self.hub, hub_json5_text=hub_json5_text, fleet=self.fleet
        )
        actual_env = (cand_dir / "hub.env").read_bytes()
        if actual_env != expected_env:
            raise RuntimeError("Bundle hub/hub.env does not match hub.json rendering")
        return manifest, hub_json5_text

    def preflight(self):
        print(INTERRUPTION_NOTICE, flush=True)
        if self.root.exists() and self.root.resolve() != self.root:
            raise RuntimeError("Hub install directory must not traverse symlinks")
        if self.state.get("pending"):
            raise RuntimeError("Interrupted hub transaction; run rollback-hub before deploying")
        manifest, hub_json5_text = self._verify_candidate_bundle()
        self.runtime.preflight()

        cand_dir = self._candidate_dir()
        cand_bin = cand_dir / "nativelink"
        cand_ver = self._version(cand_bin)
        cand_sha = digest(cand_bin)
        inst_bin = self.root / "nativelink"
        if inst_bin.is_file() and not inst_bin.is_symlink():
            inst_ver = self._version(inst_bin)
            inst_sha = digest(inst_bin)
        else:
            inst_ver = "(missing)"
            inst_sha = "(missing)"

        if inst_ver == cand_ver and inst_sha == cand_sha:
            print(f"preflight hub binary unchanged: {cand_ver} (sha256={cand_sha})", flush=True)
        else:
            print("--- preflight hub binary version diff", flush=True)
            print(f"-installed: {inst_ver} (sha256={inst_sha})", flush=True)
            print(f"+candidate: {cand_ver} (sha256={cand_sha})", flush=True)

        for name in HUB_INSTALL_FILES:
            if name == "nativelink":
                continue
            installed = self.root / name
            old_text = installed.read_text() if installed.is_file() else None
            self._print_file_diff(name, old_text, (cand_dir / name).read_text(), f"installed:{installed}")

        inst_env_path = self.root / "hub.env"
        if inst_env_path.is_file() and not inst_env_path.is_symlink():
            installed_env = parse_hub_env(inst_env_path.read_text())
            rendered_env = parse_hub_env((cand_dir / "hub.env").read_text())
            dropped_keys = sorted(
                set(installed_env) - set(rendered_env) - _RETIRED_HUB_ENV_KEYS
            )
            if dropped_keys:
                raise RuntimeError(
                    "Installed hub.env has key(s) not present in rendered hub.env "
                    f"({', '.join(dropped_keys)}); declare NL_HEALTH_* overrides under "
                    "hub.json health_env or remove obsolete keys from hub.env before deploying"
                )

        alerts_cand = cand_dir / "nativelink-hub-alerts.yaml"
        alerts_dest = self.hub.get("alerts_dest")
        if alerts_cand.is_file() and alerts_dest:
            old_alerts = self.runtime.read_alerts(alerts_dest)
            self._print_file_diff(
                "nativelink-hub-alerts.yaml", old_alerts, alerts_cand.read_text(), f"installed:{alerts_dest}"
            )

        retirements = self.pending_retirements()
        if retirements:
            print(f"--- preflight declared hub data retirements under {self.data_dir}", flush=True)
            for entry in retirements:
                for rel in entry["paths"]:
                    validate_retirement_path(rel)
                    target = self.data_dir / rel
                    if target.is_symlink():
                        raise RuntimeError(f"Refusing symlink in declared retirement path: {target}")
                    if target.exists():
                        size = self._du(target)
                        print(f"  [{entry['id']}] DELETE {target} ({size:,} B)", flush=True)
                    else:
                        print(f"  [{entry['id']}] ABSENT (no-op) {target}", flush=True)
        else:
            print("preflight hub data retirements: none pending", flush=True)

        self._check_data_fs()

        layout = hub_store_layout(hub_json5_text)
        budget = check_disk_budget(
            self.data_dir,
            self.hub,
            layout,
            retirements,
            worker_host=self._headcrash_worker(),
            statvfs_fn=self._statvfs,
            du_fn=self._du,
            st_dev_fn=self._st_dev,
        )
        print(format_disk_budget(budget), flush=True)
        if not budget["ok"]:
            raise RuntimeError(
                f"Hub disk budget exceeded: projected {budget['projected']:,} B "
                f"({budget['projected_percent']:.2f}%) > {budget['disk_max_percent']}% ceiling "
                f"{budget['limit']:,} B on {budget['data_dir']}"
            )
        self._check_spot_spillover_workers(hub_json5_text)
        expected_hosts = self._capture_expected_hosts()
        return manifest, cand_ver, retirements, expected_hosts

    def _check_data_fs(self):
        if not self.hub.get("require_ext4_large_dir", False):
            print("preflight hub data filesystem check: off (hub.json require_ext4_large_dir)", flush=True)
            return
        info = self.runtime.data_fs(self.data_dir)
        print(data_fs.format_report(info), flush=True)
        data_fs.check_large_dir(info)

    def snapshot(self):
        directory = self.root / "release-snapshots" / str(time.time_ns())
        directory.mkdir(parents=True)
        files = {}
        for name in HUB_MANAGED_FILES:
            src = self.root / name
            if not src.is_file() or src.is_symlink():
                raise RuntimeError(f"Cannot snapshot missing or symlinked hub file: {src}")
            dst = directory / name
            shutil.copy2(src, dst)
            files[name] = digest(dst)
        for name in HUB_OPTIONAL_SNAPSHOT_FILES:
            src = self.root / name
            if src.is_file() and not src.is_symlink():
                dst = directory / name
                shutil.copy2(src, dst)
                files[name] = digest(dst)
        return {
            "directory": str(directory),
            "version": self.state.get("version", "imported"),
            "files": files,
        }

    def check_snapshot(self, record):
        directory = Path(record["directory"])
        if (
            directory.parent != self.root / "release-snapshots"
            or directory.is_symlink()
            or directory.resolve() != directory
            or not directory.is_dir()
        ):
            raise RuntimeError("Invalid hub rollback snapshot directory")
        expected_core = set(HUB_MANAGED_FILES)
        allowed = expected_core | set(HUB_OPTIONAL_SNAPSHOT_FILES)
        recorded = set(record["files"])
        on_disk = {p.name for p in directory.iterdir()}
        if not expected_core <= recorded or recorded != on_disk or not recorded <= allowed:
            raise RuntimeError("Incomplete or unexpected hub rollback snapshot files")
        for name, checksum in record["files"].items():
            path = directory / name
            if path.is_symlink() or digest(path) != checksum:
                raise RuntimeError(f"Hub rollback snapshot checksum mismatch: {name}")
        return directory

    def write_installation(self, directory):
        for name in HUB_INSTALL_FILES:
            src = Path(directory) / name
            if not src.is_file() or src.is_symlink():
                if name in HUB_OPTIONAL_SNAPSHOT_FILES:
                    continue
                raise RuntimeError(f"Missing hub file to install: {name}")
            mode = 0o755 if name in HUB_EXECUTABLE_FILES else 0o644
            dst = self.root / name
            atomic(dst, src.read_bytes(), mode)
            if digest(dst) != digest(src):
                raise RuntimeError(f"Installed hub file checksum mismatch: {name}")

    def apply_retirements(self, retirements):
        resolved_root = self.data_dir.resolve()
        removed = []
        for entry in retirements:
            for rel in entry["paths"]:
                validate_retirement_path(rel)
                target = self.data_dir / rel
                if target.is_symlink():
                    raise RuntimeError(f"Refusing to delete symlink under NL_HUB_DATA: {target}")
                if not target.exists():
                    print(f"retirement [{entry['id']}]: already absent (no-op): {target}", flush=True)
                    continue
                if target.resolve().parent != resolved_root:
                    raise RuntimeError(f"Refusing retirement path escaping NL_HUB_DATA: {target}")
                print(f"retirement [{entry['id']}]: deleting {target}", flush=True)
                if target.is_dir():
                    shutil.rmtree(target)
                else:
                    target.unlink()
                removed.append(str(target))
        return removed

    def _approved_ephemeral_specs(self):
        if not ephemeral_workers_enabled(hub=self.hub):
            return {}
        return {h["name"]: h for h in (self.fleet or {}).get("ephemeral_hosts", [])}

    def _static_specs(self):
        return {h["name"]: h for h in (self.fleet or {}).get("hosts", [])}

    def _classify_connected_workers(self, workers):
        """Partition scheduler workers; optional-worker anomalies are logged and excluded."""
        enabled = ephemeral_workers_enabled(hub=self.hub)
        static_specs = self._static_specs()
        ephemeral_specs = self._approved_ephemeral_specs()
        seen_static = set()
        seen_ephemeral = set()
        static_workers = []
        for worker in workers:
            result = classify_worker(
                worker,
                static_specs,
                ephemeral_specs,
                seen_static,
                seen_ephemeral,
                enabled=enabled,
            )
            if result.kind == KIND_EPHEMERAL:
                continue
            if result.kind == KIND_STATIC:
                static_workers.append(worker)
                continue
            print(
                f"WARNING: ignoring optional/invalid worker during hub worker wait: {result.reason}",
                flush=True,
            )
        return static_workers

    def _connected_host_names(self):
        workers = self.scheduler.workers()
        names = set()
        for worker in self._classify_connected_workers(workers):
            host = (worker.get("platform_properties") or {}).get("worker-host")
            if host:
                names.add(host)
        return names

    def _check_spot_spillover_workers(self, hub_json5_text):
        """Refuse, with the old hub still up, a config that would turn workers away.

        A hub with a spot_spillover block rejects a worker that does not
        declare its tier, so the workers must run the new labels first. Worker
        rollout is automatic and hub rollout separate, so neither implies the
        other.
        """
        spec = spot_spillover(hub_json5_text)
        if spec is None:
            return
        try:
            workers = self.scheduler.workers()
        except (RuntimeError, OSError):
            if self.allow_zero_workers:
                return
            raise
        connected = set()
        refused = []
        for worker in workers:
            properties = worker.get("platform_properties") or {}
            connected.add(properties.get("worker-host"))
            reason = spot_spillover_refusal(spec, properties)
            if reason:
                name = properties.get("worker-host") or worker.get("id")
                refused.append(f"{name}: {reason}")
        # A hub that already has the block refused any old worker when it
        # connected. Before that, an offline host may still run old labels.
        installed = self.root / "hub.json5"
        if not self.allow_zero_workers and (
            not installed.is_file() or spot_spillover(installed.read_text()) is None
        ):
            fleet_hosts = {h["name"] for h in (self.fleet or {}).get("hosts", [])}
            refused.extend(
                f"{name}: not connected, so its labels cannot be checked"
                for name in sorted(fleet_hosts - connected)
            )
        if refused:
            raise RuntimeError(
                "Candidate hub.json5 configures spot_spillover, which would refuse these "
                f"workers ({'; '.join(refused)}). Roll out the workers from this release "
                "first, then deploy the hub; the running hub was not touched"
            )

    def _capture_expected_hosts(self):
        if self.allow_zero_workers:
            try:
                return self._connected_host_names()
            except (RuntimeError, OSError):
                return set()
        pre_hosts = self._connected_host_names()
        fleet_hosts = {h["name"] for h in (self.fleet or {}).get("hosts", [])}
        expected_count = int(self.hub["expected_workers"])
        if not pre_hosts:
            raise RuntimeError("No workers connected to the hub before rollout; refusing to proceed")
        missing = sorted(fleet_hosts - pre_hosts)
        if len(pre_hosts) < expected_count or missing:
            print(
                f"WARNING: {len(pre_hosts)} of {expected_count} expected workers connected before "
                f"hub rollout (missing: {', '.join(missing) or 'none'}); verification will require "
                f"all {len(pre_hosts)} connected worker(s) to re-register.",
                flush=True,
            )
        return pre_hosts

    def _verify_hub_up_and_workers(self, expected_hosts, expected_pid, status_timeout_seconds=None):
        status_url = f"{self.admin_url}/status"
        if status_timeout_seconds is None:
            status_timeout_seconds = self.status_timeout_seconds
        started = self._monotonic()
        deadline = started + status_timeout_seconds
        next_progress = started + HUB_STARTUP_PROGRESS_SECONDS
        last_code = 0
        last_body = ""
        while True:
            if not self.runtime.is_active() or self.runtime.main_pid() != expected_pid:
                raise RuntimeError(
                    f"Hub process {expected_pid} exited or restarted during startup "
                    f"(active={self.runtime.is_active()}, pid={self.runtime.main_pid()})"
                )
            code, body = self._status_get(status_url, timeout=10)
            last_code, last_body = code, body
            now = self._monotonic()
            if code == 200:
                print(
                    f"Hub /status returned 200 after {now - started:.0f}s of waiting "
                    f"(ceiling {status_timeout_seconds:.0f}s)",
                    flush=True,
                )
                break
            if now >= deadline:
                raise RuntimeError(
                    f"Hub /status did not return HTTP 200 within {status_timeout_seconds}s "
                    f"(last HTTP {last_code}: {last_body[:200]})"
                )
            if now >= next_progress:
                print(
                    f"Hub pid={expected_pid} still starting after {now - started:.0f}s "
                    f"(last HTTP {last_code}); waiting up to {status_timeout_seconds:.0f}s",
                    flush=True,
                )
                next_progress = now + HUB_STARTUP_PROGRESS_SECONDS
            self._sleep(min(2.0, self.poll_interval_seconds))

        if not expected_hosts and self.allow_zero_workers:
            return []

        workers_deadline = self._monotonic() + self.workers_timeout_seconds
        last_connected = set()
        while True:
            if not self.runtime.is_active() or self.runtime.main_pid() != expected_pid:
                raise RuntimeError(
                    f"Hub process {expected_pid} exited or restarted while waiting for workers"
                )
            try:
                workers = self.scheduler.workers()
            except (RuntimeError, OSError):
                workers = []
            active_workers = [
                w for w in workers
                if not w.get("is_paused") and not w.get("is_draining")
            ]
            static_active = [
                w for w in self._classify_connected_workers(active_workers)
            ]
            connected = {
                (w.get("platform_properties") or {}).get("worker-host")
                for w in static_active
            }
            connected.discard(None)
            last_connected = connected
            if (expected_hosts and expected_hosts <= connected) or (not expected_hosts and connected):
                print(
                    f"Verified hub /status 200 and {len(connected)} re-registered worker(s)",
                    flush=True,
                )
                return static_active
            if self._monotonic() >= workers_deadline:
                missing = sorted(expected_hosts - last_connected)
                raise RuntimeError(
                    f"Workers failed to re-register within {self.workers_timeout_seconds}s; "
                    f"missing={missing}, connected={sorted(last_connected)}"
                )
            self._sleep(min(2.0, self.poll_interval_seconds))

    def _run_health_probes(self, active_workers):
        if not self.run_probe_enabled or not active_workers:
            return
        probe = self.release / "release-probe"
        if not probe.is_file() or probe.is_symlink():
            raise RuntimeError(f"Missing release-probe binary in bundle: {probe}")
        selected = {}
        for worker in active_workers:
            props = worker.get("platform_properties") or {}
            host = props.get("worker-host")
            os_name = props.get("OSFamily")
            if os_name not in ("linux", "macos") or not host:
                continue
            if os_name not in selected or host == self.hub["host"]:
                selected[os_name] = (host, os_name, worker["id"])
        for os_name in sorted(selected):
            host, os_family, worker_id = selected[os_name]
            print(f"Running release-probe on {host} ({os_family}, worker={worker_id})", flush=True)
            subprocess.run(
                [str(probe), self.client_endpoint, host, os_family, worker_id],
                check=True,
            )

    def _watch_traffic(self, expected_hosts, expected_pid, cursor, since_epoch=None):
        status_url = f"{self.admin_url}/status"
        deadline = self._monotonic() + self.watch_seconds
        print(
            f"Watching hub pid={expected_pid} for {self.watch_seconds}s under live traffic "
            "for ByteStream errors...",
            flush=True,
        )
        total_counts = collections.Counter()
        all_samples = []
        consecutive_status_failures = 0
        while True:
            if not self.runtime.is_active() or self.runtime.main_pid() != expected_pid:
                raise RuntimeError(
                    f"Hub process {expected_pid} exited or restarted during watch window "
                    f"(active={self.runtime.is_active()}, pid={self.runtime.main_pid()})"
                )
            code, body = self._status_get(status_url, timeout=10)
            if code == 200:
                consecutive_status_failures = 0
            else:
                consecutive_status_failures += 1
                if consecutive_status_failures >= 2 or self.watch_seconds == 0:
                    raise RuntimeError(
                        f"Hub /status failed during watch window (HTTP {code}: {body[:200]})"
                    )
            cursor, lines = self.runtime.read_journal_since(cursor, since_epoch=since_epoch)
            counts, samples = scan_bytestream_errors(lines)
            if counts:
                total_counts.update(counts)
                for item in samples:
                    if len(all_samples) < 5:
                        all_samples.append(item)
                report = format_bytestream_error_report(total_counts, all_samples)
                print(report, file=sys.stderr, flush=True)
                raise RuntimeError(report)
            remaining = deadline - self._monotonic()
            if remaining <= 0:
                break
            self._sleep(min(self.poll_interval_seconds, remaining))

        if expected_hosts:
            connected = self._connected_host_names()
            missing = sorted(expected_hosts - connected)
            if missing:
                raise RuntimeError(
                    f"Workers dropped during watch window; missing={missing}, "
                    f"connected={sorted(connected)}"
                )
        if not self.runtime.exporter_active():
            raise RuntimeError(f"Exporter {self.hub['exporter_service']} is not active after watch window")
        print(
            f"Watch window passed ({self.watch_seconds}s): 0 ByteStream errors, hub healthy.",
            flush=True,
        )

    def _core_already_running_candidate(self, cand_dir, retirements):
        if not self.runtime.is_active():
            return False
        for entry in retirements:
            for rel in entry["paths"]:
                if (self.data_dir / rel).exists():
                    return False
        for name in HUB_CORE_FILES:
            installed = self.root / name
            if not installed.is_file() or installed.is_symlink():
                return False
            if digest(installed) != digest(cand_dir / name):
                return False
        running_sha = self.runtime.running_binary_digest()
        if running_sha is None or running_sha != digest(cand_dir / "nativelink"):
            return False
        running_env = self.runtime.running_env()
        if running_env is None:
            return False
        expected_env = parse_hub_env((cand_dir / "hub.env").read_text())
        live_nl_env = {
            k: v for k, v in running_env.items()
            if k.startswith("NL_") and k not in _UNIT_OWNED_NL_ENV_VARS
        }
        if live_nl_env != expected_env:
            return False
        return True

    def _record_owned(self, state, snapshot=None, release=None):
        snapshots = list(state.get("owned_snapshots", []))
        if snapshot and all(s["directory"] != snapshot["directory"] for s in snapshots):
            snapshots.append(snapshot)
        state["owned_snapshots"] = snapshots
        releases = list(state.get("owned_releases", []))
        if release and str(release) not in releases:
            releases.append(str(release))
        state["owned_releases"] = sorted(releases)

    def _sync_alerts_if_present(self, version):
        alerts_cand = self._candidate_dir() / "nativelink-hub-alerts.yaml"
        alerts_dest = self.hub.get("alerts_dest")
        if alerts_cand.is_file() and alerts_dest:
            updated = sync_alerts_monotonically(
                self.root, self.runtime, alerts_cand, alerts_dest, version
            )
            if updated:
                print(f"Updated Grafana hub alert rules at {alerts_dest}", flush=True)
            else:
                print(f"Grafana hub alert rules unchanged at {alerts_dest}", flush=True)

    def recover(self, snapshot_record, expected_hosts=None):
        directory = self.check_snapshot(snapshot_record)
        self.runtime.stop()
        self.write_installation(directory)
        pid = self.runtime.start()
        self.runtime.restart_exporter()
        hosts_to_check = set(expected_hosts) if expected_hosts is not None else set()
        self._verify_hub_up_and_workers(
            hosts_to_check, pid, status_timeout_seconds=self.recover_status_timeout_seconds
        )

    def _hub_core_matches_snapshot(self, record):
        """True when the running hub's core files, binary, and env match `record`."""
        directory = self.check_snapshot(record)
        for name in HUB_CORE_FILES:
            installed = self.root / name
            if (
                not installed.is_file()
                or installed.is_symlink()
                or digest(installed) != record["files"][name]
            ):
                return False
        if not self.runtime.is_active():
            return False
        if self.runtime.running_binary_digest() != record["files"]["nativelink"]:
            return False
        running_env = self.runtime.running_env()
        if running_env is None:
            return False
        live_nl_env = {
            k: v for k, v in running_env.items()
            if k.startswith("NL_") and k not in _UNIT_OWNED_NL_ENV_VARS
        }
        if live_nl_env != parse_hub_env((directory / "hub.env").read_text()):
            return False
        return True

    def _hub_core_healthy_on_snapshot(self, record):
        if not self._hub_core_matches_snapshot(record):
            return False
        try:
            # One /status probe, no start-up wait: a hub that is not answering is not
            # adopted, and the caller restarts it (rollback) or refuses (settle).
            self._verify_hub_up_and_workers(
                set(), self.runtime.main_pid(), status_timeout_seconds=0.0
            )
        except RuntimeError as error:
            print(f"Running hub is not healthy yet: {error}", file=sys.stderr, flush=True)
            return False
        return True

    def _hub_already_on_snapshot(self, record):
        """True when the healthy running hub is exactly the installation in `record`.

        Used to settle a leftover pending fence without another restart: an earlier
        rollback already put the snapshot files back and the hub is serving them.
        """
        self.check_snapshot(record)
        for name in record["files"]:
            installed = self.root / name
            if (
                not installed.is_file()
                or installed.is_symlink()
                or digest(installed) != record["files"][name]
            ):
                return False
        return self._hub_core_healthy_on_snapshot(record)

    def _restore_auxiliary_from_snapshot(self, record):
        """Restore auxiliary files present in `record` without restarting the hub."""
        directory = self.check_snapshot(record)
        auxiliary_files = ("worker-slots-exporter.py",) + HUB_OPTIONAL_SNAPSHOT_FILES
        exporter_files = {"worker-slots-exporter.py", *HUB_EXPORTER_LIBS}
        exporter_changed = False
        for name in auxiliary_files:
            if name not in record["files"]:
                continue
            src = directory / name
            dst = self.root / name
            if (
                not dst.is_file()
                or dst.is_symlink()
                or digest(dst) != digest(src)
            ):
                if name in exporter_files:
                    exporter_changed = True
                mode = 0o755 if name in HUB_EXECUTABLE_FILES else 0o644
                atomic(dst, src.read_bytes(), mode)
                if digest(dst) != digest(src):
                    raise RuntimeError(f"Restored hub file checksum mismatch: {name}")
        if exporter_changed or not self.runtime.exporter_active():
            self.runtime.restart_exporter()
        self._verify_hub_up_and_workers(
            set(), self.runtime.main_pid(), status_timeout_seconds=0.0
        )

    def deploy(self):
        manifest, cand_ver, retirements, expected_hosts = self.preflight()
        cand_dir = self._candidate_dir()

        if self._core_already_running_candidate(cand_dir, retirements):
            auxiliary_files = ("worker-slots-exporter.py",) + HUB_OPTIONAL_SNAPSHOT_FILES
            changed = {
                name for name in auxiliary_files
                if not (self.root / name).is_file()
                or (self.root / name).is_symlink()
                or digest(self.root / name) != digest(cand_dir / name)
            }
            exporter_changed = bool(changed & {"worker-slots-exporter.py", *HUB_EXPORTER_LIBS})
            old_state = copy.deepcopy(self.state)
            aux_snapshot = self.snapshot() if changed else None
            if aux_snapshot:
                self.state["pending"] = aux_snapshot
                self.state["pending_release"] = str(self.release)
                save(self.state_path, self.state)
            try:
                for name in auxiliary_files:
                    src = cand_dir / name
                    dst = self.root / name
                    mode = 0o755 if name in HUB_EXECUTABLE_FILES else 0o644
                    atomic(dst, src.read_bytes(), mode)
                    if digest(dst) != digest(src):
                        raise RuntimeError(f"Installed hub file checksum mismatch: {name}")
                if exporter_changed or not self.runtime.exporter_active():
                    self.runtime.restart_exporter()
                pid = self.runtime.main_pid()
                self._verify_hub_up_and_workers(expected_hosts, pid)
            except BaseException as error:
                if aux_snapshot:
                    directory = self.check_snapshot(aux_snapshot)
                    for name in auxiliary_files:
                        if name in aux_snapshot["files"]:
                            src = directory / name
                            atomic(self.root / name, src.read_bytes(), stat.S_IMODE(src.stat().st_mode))
                        else:
                            (self.root / name).unlink(missing_ok=True)
                    if exporter_changed or not self.runtime.exporter_active():
                        self.runtime.restart_exporter()
                    pid = self.runtime.main_pid()
                    self._verify_hub_up_and_workers(
                        expected_hosts,
                        pid,
                        status_timeout_seconds=self.recover_status_timeout_seconds,
                    )
                    self.state = old_state
                    self._record_owned(self.state, snapshot=aux_snapshot, release=self.release)
                    save(self.state_path, self.state)
                    if isinstance(error, Exception):
                        raise RestoredAfterFailure(str(error)) from error
                raise
            build_number, commit = _parse_build_number(manifest["version"])
            applied = sorted(
                set(self.state.get("applied_retirements", [])) | {r["id"] for r in retirements}
            )
            self.state = {
                "version": manifest["version"],
                "build_number": build_number,
                "commit": commit,
                "binary_version": cand_ver,
                "binary_sha256": digest(self.root / "nativelink"),
                "deployed_at": int(time.time()),
                "release": str(self.release),
                "previous_release": old_state.get("previous_release"),
                "previous": old_state.get("previous"),
                "previous_aux_release": (
                    old_state.get("release") if aux_snapshot else old_state.get("previous_aux_release")
                ),
                "previous_aux": aux_snapshot or old_state.get("previous_aux"),
                "tx_id": old_state.get("tx_id"),
                "applied_retirements": applied,
                "owned_snapshots": list(old_state.get("owned_snapshots", [])),
                "owned_releases": list(old_state.get("owned_releases", [])),
            }
            self._record_owned(self.state, snapshot=aux_snapshot, release=self.release)
            save(self.state_path, self.state)
            try:
                self.cleanup()
            except Exception as error:
                print(
                    f"WARNING: post-deploy hub cleanup failed (deployment succeeded): {error}",
                    file=sys.stderr,
                    flush=True,
                )
            print(
                "Hub already running exact candidate binary, hub.json5, and hub.env with no "
                "data directories to retire; skipped hub restart.",
                flush=True,
            )
            try:
                self._sync_alerts_if_present(manifest["version"])
            except Exception as error:
                raise AlertsSyncFailed(str(error)) from error
            return

        previous = self.snapshot()
        old_state = copy.deepcopy(self.state)
        self.state["pending"] = previous
        self.state["pending_release"] = str(self.release)
        save(self.state_path, self.state)

        try:
            self.runtime.stop()
            self.apply_retirements(retirements)
            self.write_installation(cand_dir)
            cursor = self.runtime.journal_cursor()
            started_epoch = int(time.time())
            pid = self.runtime.start()
            self.runtime.restart_exporter()
            active_workers = self._verify_hub_up_and_workers(expected_hosts, pid)
            self._run_health_probes(active_workers)
            self._watch_traffic(expected_hosts, pid, cursor, since_epoch=started_epoch)
        except BaseException as error:
            print(
                f"Hub verification failed ({error}); rolling back automatically to snapshot "
                f"{previous['directory']}...",
                file=sys.stderr,
                flush=True,
            )
            self.recover(previous, expected_hosts=expected_hosts)
            self.state = copy.deepcopy(old_state)
            self._record_owned(self.state, snapshot=previous, release=self.release)
            save(self.state_path, self.state)
            if isinstance(error, Exception):
                raise RestoredAfterFailure(str(error)) from error
            raise

        build_number, commit = _parse_build_number(manifest["version"])
        applied = sorted(
            set(old_state.get("applied_retirements", [])) | {r["id"] for r in retirements}
        )
        self.state = {
            "version": manifest["version"],
            "build_number": build_number,
            "commit": commit,
            "binary_version": cand_ver,
            "binary_sha256": digest(self.root / "nativelink"),
            "deployed_at": int(time.time()),
            "release": str(self.release),
            "previous_release": old_state.get("release"),
            "previous": previous,
            "tx_id": self.tx_id,
            "applied_retirements": applied,
            "owned_snapshots": list(old_state.get("owned_snapshots", [])),
            "owned_releases": list(old_state.get("owned_releases", [])),
        }
        self._record_owned(self.state, snapshot=previous, release=self.release)
        save(self.state_path, self.state)

        try:
            self.cleanup()
        except Exception as error:
            print(
                f"WARNING: post-deploy hub cleanup failed (deployment succeeded): {error}",
                file=sys.stderr,
                flush=True,
            )

        try:
            self._sync_alerts_if_present(manifest["version"])
        except Exception as error:
            raise AlertsSyncFailed(str(error)) from error

    def rollback(self):
        verify(self.release)
        was_pending = bool(self.state.get("pending"))
        aux_only = not was_pending and bool(self.state.get("previous_aux"))
        if was_pending:
            record = self.state.get("pending")
        elif aux_only:
            record = self.state.get("previous_aux")
        else:
            record = self.state.get("previous")
        if not record:
            raise RuntimeError("No previous hub installation recorded")
        self.check_snapshot(record)
        if was_pending and self._hub_already_on_snapshot(record):
            print(
                "Hub is already running the recorded pre-deploy installation and is healthy; "
                "clearing the pending transaction without restarting it.",
                flush=True,
            )
            if not self.runtime.exporter_active():
                self.runtime.restart_exporter()
        elif aux_only and self._hub_core_healthy_on_snapshot(record):
            print(
                "Hub core binary and config already match the recorded pre-aux installation; "
                "restoring auxiliary files without restarting the hub.",
                flush=True,
            )
            self._restore_auxiliary_from_snapshot(record)
        else:
            if aux_only and self.state.get("previous"):
                print(
                    "Hub is not healthy on the current core release; rolling back to the "
                    "recorded previous core installation with a restart.",
                    flush=True,
                )
                record = self.state["previous"]
                aux_only = False
                self.check_snapshot(record)
            expected_hosts = set()
            if not self.allow_zero_workers:
                try:
                    expected_hosts = self._connected_host_names()
                except (RuntimeError, OSError):
                    expected_hosts = set()
            self.recover(record, expected_hosts=expected_hosts)
        self._finish_rollback_state(record, was_pending, aux_only=aux_only)

    def settle_pending(self):
        """Clear a leftover pending fence without restarting the hub, or refuse.

        A deploy whose automatic rollback could not be confirmed leaves the fence
        behind even though the rollback may have restored a healthy hub. When the
        running hub is exactly the recorded pre-deploy installation, the fence is
        stale and an approved deploy can proceed in the same window. Anything else
        needs rollback-hub (which restarts the hub).
        """
        verify(self.release)
        record = self.state.get("pending")
        if not record:
            raise RuntimeError("No pending hub transaction recorded; nothing to settle")
        self.check_snapshot(record)
        if not self._hub_already_on_snapshot(record):
            raise RuntimeError(
                "Interrupted hub transaction: the running hub is not a healthy copy of the "
                "recorded pre-deploy installation, so it cannot be settled without a restart; "
                "run rollback-hub before deploying"
            )
        self._finish_rollback_state(record, was_pending=True)
        print(
            "Settled the interrupted hub transaction without restarting the hub "
            f"(running installation matches snapshot {record['directory']}).",
            flush=True,
        )

    def _finish_rollback_state(self, record, was_pending, aux_only=False):
        if aux_only:
            prev_release = self.state.pop("previous_aux_release", None)
            self.state.pop("previous_aux", None)
            self.state["version"] = record["version"]
            self.state["binary_sha256"] = digest(self.root / "nativelink")
            self.state["binary_version"] = self._version(self.root / "nativelink")
            self.state["release"] = prev_release
            if self.state["release"]:
                try:
                    build_number, commit = _parse_build_number(record["version"])
                    self.state["build_number"] = build_number
                    self.state["commit"] = commit
                except ValueError:
                    self.state["build_number"] = 0
                    self.state["commit"] = ""
            else:
                self.state["build_number"] = 0
                self.state["commit"] = ""
            save(self.state_path, self.state)
            return
        self.state.pop("pending", None)
        pending_release = self.state.pop("pending_release", None)
        self.state.pop("tx_id", None)
        if not was_pending:
            self.state.pop("previous_aux", None)
            self.state.pop("previous_aux_release", None)
        self.state["version"] = record["version"]
        self.state["binary_sha256"] = digest(self.root / "nativelink")
        self.state["binary_version"] = self._version(self.root / "nativelink")
        if was_pending:
            self._record_owned(
                self.state,
                snapshot=record,
                release=pending_release or self.pending_release,
            )
        else:
            self.state["release"] = self.state.get("previous_release")
            if self.state["release"]:
                try:
                    build_number, commit = _parse_build_number(record["version"])
                    self.state["build_number"] = build_number
                    self.state["commit"] = commit
                except ValueError:
                    self.state["build_number"] = 0
                    self.state["commit"] = ""
            else:
                self.state["build_number"] = 0
                self.state["commit"] = ""
        save(self.state_path, self.state)

    def recover_pending(self):
        manifest = verify(self.release)
        if self.state.get("pending"):
            self.rollback()
            return
        if self.pending_tx_id:
            committed_candidate = (
                self.state.get("tx_id") == self.pending_tx_id
                and self.state.get("release") == str(self.pending_release)
            )
        else:
            committed_candidate = (
                self.state.get("release") == str(self.pending_release)
                or (
                    self.pending_release == self.release
                    and self.state.get("version") == manifest["version"]
                )
            )
        if committed_candidate and self.state.get("previous"):
            self.rollback()
        else:
            if not self.runtime.is_active():
                pid = self.runtime.start()
            else:
                pid = self.runtime.main_pid()
            if not self.runtime.exporter_active():
                self.runtime.restart_exporter()
            self._verify_hub_up_and_workers(set(), pid)

    def cleanup(self):
        keep_snaps = {
            s["directory"]
            for s in (self.state.get("previous"), self.state.get("previous_aux"))
            if s
        }
        for record in list(self.state.get("owned_snapshots", [])):
            if record["directory"] in keep_snaps:
                continue
            directory = Path(record["directory"])
            if directory.parent != self.root / "release-snapshots" or directory.is_symlink():
                raise RuntimeError("Invalid hub rollback snapshot directory")
            if directory.exists():
                directory = self.check_snapshot(record)
                shutil.rmtree(directory)
            self.state["owned_snapshots"] = [
                s for s in self.state.get("owned_snapshots", [])
                if s["directory"] != record["directory"]
            ]
            save(self.state_path, self.state)
        keep_releases = {
            self.state.get("release"),
            self.state.get("previous_release"),
            self.state.get("previous_aux_release"),
        }
        for name in sorted(set(self.state.get("owned_releases", []))):
            if name in keep_releases:
                continue
            path = Path(name)
            if (
                path.parent != self.root / "releases"
                or path.is_symlink()
                or (path.exists() and path.resolve() != path)
            ):
                raise RuntimeError("Unsafe retired hub release path")
            if path.exists():
                verify(path)
                shutil.rmtree(path)
            self.state["owned_releases"] = sorted(
                r for r in set(self.state.get("owned_releases", [])) if r != name
            )
            save(self.state_path, self.state)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "command",
        choices=("preflight", "deploy", "rollback", "recover_pending", "settle_pending", "sync-alerts"),
    )
    parser.add_argument("release", type=Path)
    parser.add_argument("--pending-release", type=Path, default=None)
    parser.add_argument("--tx-id", default=None)
    parser.add_argument("--pending-tx-id", default=None)
    parser.add_argument("--watch-seconds", type=int, default=None)
    args = parser.parse_args(argv)

    release = args.release.resolve()
    fleet = inventory(release / "hosts.json")
    hub_cfg = hub_config(
        release / "hub.json",
        hub_json5_text=(release / "hub/hub.json5").read_text(),
        fleet=fleet,
    )
    if (
        socket.gethostname().split(".")[0] != hub_cfg["host"]
        or platform.system() != "Linux"
        or Path.home() != Path(hub_cfg["home"])
        or os.getuid() == 0
    ):
        raise RuntimeError("Wrong hub host, OS, login user, or home directory")
    os.environ.setdefault("XDG_RUNTIME_DIR", f"/run/user/{os.getuid()}")
    root = Path(hub_cfg["install_dir"])
    root.mkdir(parents=True, exist_ok=True)

    def interrupted(signum, _frame):
        for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
            signal.signal(sig, signal.SIG_IGN)
        raise RuntimeError(f"Interrupted by signal {signum}; cleaning up interrupted hub command")

    for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
        signal.signal(sig, interrupted)

    if args.command == "sync-alerts":
        manifest = verify(release)
        sync_alerts_monotonically(
            root,
            SystemdHubRuntime(hub_cfg),
            release / "hub/nativelink-hub-alerts.yaml",
            hub_cfg["alerts_dest"],
            manifest["version"],
        )
        return

    with (root / ".hub-release.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        pending_release = args.pending_release.resolve() if args.pending_release else None
        hub_inst = HubInstallation(
            release,
            hub_cfg,
            fleet,
            SystemdHubRuntime(hub_cfg),
            pending_release=pending_release,
            tx_id=args.tx_id,
            pending_tx_id=args.pending_tx_id,
            watch_seconds=args.watch_seconds,
        )
        try:
            getattr(hub_inst, args.command)()
        except RestoredAfterFailure as error:
            print(
                f"{args.command} failed and restored previous hub on {hub_cfg['host']}: {error}",
                file=sys.stderr,
                flush=True,
            )
            sys.exit(RESTORED_EXIT_CODE)
        except AlertsSyncFailed as error:
            print(
                f"hub {args.command} committed on {hub_cfg['host']}, but Grafana alert sync failed: {error}",
                file=sys.stderr,
                flush=True,
            )
            sys.exit(ALERTS_SYNC_EXIT_CODE)
        print(f"hub {args.command} succeeded: {hub_cfg['host']}", flush=True)


if __name__ == "__main__":
    main()
