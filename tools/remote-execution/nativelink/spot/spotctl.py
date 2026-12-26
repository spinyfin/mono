#!/usr/bin/env python3
"""Manual command layer for Azure Spot NativeLink test workers.

Commands:
  spotctl start <host>    Start VM, run fast L8 checks, and fast-clear using a matching qualification record.
  spotctl clear <host>    Fast-clear a running VM against its matching qualification record (no Bazel run).
  spotctl qualify <host>  Run full qualification (pinned probe + pre/post compile refusal) and record a pass.
  spotctl pause <host>    Drain running actions, stop worker, confirm removal, and deallocate the VM.
  spotctl status [--json] Show live Azure power state, hub worker state, qualification record, and off marker.

Fast start/clear never runs Bazel or waits on compile refusal. If no passing
qualification record matches the current worker, hub, and VM identities,
start/clear refuses to release the worker, leaves it quarantined, pauses it,
and exits with EXIT_NEEDS_QUALIFICATION (12).
"""

from __future__ import annotations

import argparse
from contextlib import contextmanager
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import tempfile
import time
from typing import Any, Iterator

EXIT_OK = 0
EXIT_ERROR = 1
EXIT_OFF_SET = 10
EXIT_NO_CAPACITY = 11
EXIT_NEEDS_QUALIFICATION = 12

QUALIFICATION_SCHEMA = "nativelink-spot-qualification/v1"
HOST_RE = re.compile(r"[a-z]+")
SPOT_DIR = Path(__file__).resolve().parent
SPOT_ADMIN_PATH = SPOT_DIR / "spot-admin.py"

CAPACITY_ERROR_RE = re.compile(
    r"(AllocationFailed|OverconstrainedAllocationRequest|SkuNotAvailable|"
    r"ZonalAllocationFailed|SpotMaxPrice|no capacity|insufficient capacity|"
    r"out of capacity|unable to allocate)",
    re.IGNORECASE,
)

REQUIRED_IDENTITY_KEYS = (
    "host",
    "worker_version",
    "worker_binary_sha256",
    "worker_config_sha256",
    "hub_version",
    "hub_config_sha256",
    "producer_sha256",
    "property_types",
    "spot_hosts",
    "quarantine_on_connect",
    "worker_api_uri",
    "machine_id",
    "root_fs_uuid",
    "vm_id",
    "os_disk_id",
    "image_id",
)

# Executed on the Spot VM over SSH (unprivileged bduff) to check ephemeral
# readiness and collect persistent identities. Deliberately excludes the
# ephemeral NVMe UUID because Azure recreates that disk on every reallocation.
_REMOTE_CHECK_AND_IDENTITY_PY = r"""
import hashlib, json, os, subprocess, urllib.request
from pathlib import Path

def run(*cmd):
    p = subprocess.run(cmd, capture_output=True, text=True, check=False)
    if p.returncode != 0:
        raise RuntimeError(f"{' '.join(cmd)} failed (exit {p.returncode}): {p.stderr.strip()}")
    return p.stdout.strip()

home = Path.home()
host = run("hostnamectl", "--static")
expected_host = os.environ["NL_CHECK_HOST"]
if host != expected_host:
    raise RuntimeError(f"static hostname {host!r} != expected {expected_host!r}")

run("findmnt", "-no", "SOURCE,FSTYPE,LABEL", "/mnt/ephemeral")
ready = Path("/mnt/ephemeral/nativelink-linux-worker/.ready")
if not ready.is_file() or ready.is_symlink():
    raise RuntimeError(f"missing ephemeral readiness marker: {ready}")

for unit in ("nativelink-ephemeral", "tailscaled", "ufw", "prometheus-node-exporter"):
    state = run("systemctl", "is-active", unit)
    if state != "active":
        raise RuntimeError(f"system unit {unit} is {state!r}, expected 'active'")

linger = run("loginctl", "show-user", os.environ.get("USER", "bduff"), "-p", "Linger", "--value")
if linger != "yes":
    raise RuntimeError(f"Linger={linger!r}, expected 'yes'")

failed = run("systemctl", "--failed", "--no-legend")
if failed:
    raise RuntimeError(f"failed system units present: {failed}")

for unit in ("nativelink-sandbox-status", "nativelink-sandbox-sync.timer"):
    state = run("systemctl", "--user", "is-active", unit)
    if state != "active":
        raise RuntimeError(f"user unit {unit} is {state!r}, expected 'active'")

worker_active = subprocess.run(
    ["systemctl", "--user", "is-active", "nativelink-worker"],
    capture_output=True, text=True, check=False,
).stdout.strip() == "active"

def sha256_file(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()

release_state = json.loads((home / "nativelink/release-state.json").read_text())
worker_version = release_state["nativelink_version"]
worker_bin_sha = sha256_file(home / "nativelink/nativelink")
worker_cfg_sha = sha256_file(home / "nativelink/worker.json5")
machine_id = Path("/etc/machine-id").read_text().strip()
root_fs_uuid = run("findmnt", "-no", "UUID", "/")

opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
req = urllib.request.Request(
    "http://169.254.169.254/metadata/instance/compute?api-version=2021-02-01",
    headers={"Metadata": "true"},
)
with opener.open(req, timeout=5) as resp:
    compute = json.load(resp)

vm_id = str(compute.get("vmId") or "").strip()
sp = compute.get("storageProfile") or {}
os_disk = sp.get("osDisk") or {}
os_disk_id = str((os_disk.get("managedDisk") or {}).get("id") or os_disk.get("name") or "").strip()
img = sp.get("imageReference") or {}
if img.get("id"):
    image_id = str(img["id"]).strip()
else:
    parts = [str(img.get(k) or "").strip() for k in ("publisher", "offer", "sku", "exactVersion")]
    if not parts[3]:
        parts[3] = str(img.get("version") or "").strip()
    image_id = ":".join(parts) if any(parts) else ""

print(json.dumps({
    "host": host,
    "worker_active": worker_active,
    "worker_version": worker_version,
    "worker_binary_sha256": worker_bin_sha,
    "worker_config_sha256": worker_cfg_sha,
    "machine_id": machine_id,
    "root_fs_uuid": root_fs_uuid,
    "vm_id": vm_id,
    "os_disk_id": os_disk_id,
    "image_id": image_id,
}))
"""


class SpotError(RuntimeError):
    """Operational error with a distinct spotctl exit status."""

    def __init__(self, message: str, exit_code: int = EXIT_ERROR) -> None:
        super().__init__(message)
        self.exit_code = exit_code


class StageTimer:
    """Measure and emit elapsed wall time for each stage."""

    def __init__(self, stream: Any = None) -> None:
        self._start = time.monotonic()
        self._stream = stream if stream is not None else sys.stdout
        self.durations: dict[str, float] = {}

    @contextmanager
    def stage(self, name: str) -> Iterator[None]:
        t0 = time.monotonic()
        try:
            yield
        finally:
            elapsed = time.monotonic() - t0
            self.durations[name] = elapsed
            print(f"STAGE {name} {elapsed:.2f}s", file=self._stream, flush=True)

    def print_total(self) -> None:
        total = time.monotonic() - self._start
        self.durations["total"] = total
        print(f"TOTAL {total:.2f}s", file=self._stream, flush=True)


def _expand(value: str) -> Path:
    return Path(os.path.expanduser(value))


def load_config(path: Path) -> dict[str, Any]:
    data = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(data, dict):
        raise SpotError(f"config root must be an object: {path}")
    hosts = data.get("hosts")
    if not isinstance(hosts, list) or not hosts:
        raise SpotError(f"config must list at least one host: {path}")
    for entry in hosts:
        name = entry.get("name") if isinstance(entry, dict) else None
        if not isinstance(name, str) or not HOST_RE.fullmatch(name):
            raise SpotError(f"invalid host entry in config: {entry!r}")
        if not isinstance(entry.get("resource_group"), str) or not entry["resource_group"]:
            raise SpotError(f"host {name!r} missing resource_group")
    return data


def get_host_config(cfg: dict[str, Any], host: str) -> dict[str, Any]:
    for entry in cfg["hosts"]:
        if entry["name"] == host:
            return entry
    known = ", ".join(h["name"] for h in cfg["hosts"])
    raise SpotError(f"unknown Spot host {host!r}; configured hosts: {known}")


def off_marker_path(cfg: dict[str, Any]) -> Path:
    return _expand(cfg["off_marker"])


def is_off_set(cfg: dict[str, Any]) -> bool:
    return off_marker_path(cfg).exists()


def qualification_path(cfg: dict[str, Any], host: str) -> Path:
    return _expand(cfg["state_dir"]) / "qualifications" / f"{host}.json"


def _atomic_write_json(path: Path, payload: dict[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(prefix=f".{path.name}.", dir=str(path.parent))
    tmp_path = Path(tmp_name)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            json.dump(payload, fh, indent=2, sort_keys=True)
            fh.write("\n")
            fh.flush()
            os.fsync(fh.fileno())
        os.chmod(tmp_path, 0o600)
        os.replace(tmp_path, path)
    except Exception:
        tmp_path.unlink(missing_ok=True)
        raise


def _remove_qualification_record(cfg: dict[str, Any], host: str) -> None:
    qualification_path(cfg, host).unlink(missing_ok=True)


def _private_azure_env(cfg: dict[str, Any]) -> dict[str, str]:
    az_dir = _expand(cfg["azure_config_dir"])
    if az_dir.exists():
        mode = stat.S_IMODE(az_dir.stat().st_mode)
        if mode & 0o077:
            raise SpotError(f"AZURE_CONFIG_DIR {az_dir} has insecure mode {oct(mode)}; require 0700")
    else:
        az_dir.mkdir(parents=True, mode=0o700, exist_ok=True)
        os.chmod(az_dir, 0o700)
    env = dict(os.environ)
    env["AZURE_CONFIG_DIR"] = str(az_dir)
    return env


def _ensure_azure_login(cfg: dict[str, Any], az_env: dict[str, str]) -> None:
    creds_raw = cfg.get("azure_credentials_file")
    if not creds_raw:
        return
    creds_path = _expand(creds_raw)
    if not creds_path.exists():
        return
    mode = stat.S_IMODE(creds_path.stat().st_mode)
    if mode & 0o077:
        raise SpotError(f"Azure credentials file {creds_path} has insecure mode {oct(mode)}; require 0600")
    probe = subprocess.run(
        ["az", "account", "show", "--only-show-errors", "-o", "none"],
        env=az_env, capture_output=True, text=True, check=False,
    )
    if probe.returncode == 0:
        return
    try:
        creds = json.loads(creds_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        raise SpotError(f"cannot read Azure credentials file {creds_path}: {exc}") from exc
    client_id = creds.get("clientId") or creds.get("appId")
    secret = creds.get("clientSecret") or creds.get("password")
    tenant = creds.get("tenantId") or creds.get("tenant")
    if not (client_id and secret and tenant):
        raise SpotError(f"Azure credentials file {creds_path} missing clientId/clientSecret/tenantId")
    fd, secret_tmp = tempfile.mkstemp(prefix=".sp-secret-", dir=az_env["AZURE_CONFIG_DIR"])
    secret_path = Path(secret_tmp)
    try:
        os.chmod(secret_path, 0o600)
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(str(secret))
        login = subprocess.run(
            [
                "az", "login", "--service-principal",
                "-u", str(client_id),
                "-p", f"@{secret_path}",
                "--tenant", str(tenant),
                "--allow-no-subscriptions",
                "--only-show-errors",
                "-o", "none",
            ],
            env=az_env, capture_output=True, text=True, check=False,
        )
    finally:
        secret_path.unlink(missing_ok=True)
    if login.returncode != 0:
        raise SpotError(f"az login failed (exit {login.returncode}); check {creds_path}")


def _run_az(cfg: dict[str, Any], args: list[str], *, check_login: bool = True) -> subprocess.CompletedProcess[str]:
    az_env = _private_azure_env(cfg)
    if check_login:
        _ensure_azure_login(cfg, az_env)
    return subprocess.run(
        ["az", *args], env=az_env, capture_output=True, text=True, check=False,
    )


def _vm_args(cfg: dict[str, Any], host_cfg: dict[str, Any]) -> list[str]:
    return [
        "--resource-group", host_cfg["resource_group"],
        "--name", host_cfg["name"],
        "--subscription", cfg["subscription"],
        "--only-show-errors",
    ]


def az_power_state(cfg: dict[str, Any], host_cfg: dict[str, Any]) -> str:
    proc = _run_az(cfg, [
        "vm", "get-instance-view",
        *_vm_args(cfg, host_cfg),
        "--query", "instanceView.statuses[?starts_with(code, 'PowerState/')].displayStatus | [0]",
        "-o", "tsv",
    ])
    if proc.returncode != 0:
        raise SpotError(f"az vm get-instance-view failed for {host_cfg['name']}: {proc.stderr.strip()}")
    return proc.stdout.strip()


def az_start_vm(cfg: dict[str, Any], host_cfg: dict[str, Any]) -> None:
    proc = _run_az(cfg, ["vm", "start", *_vm_args(cfg, host_cfg)])
    if proc.returncode != 0:
        combined = f"{proc.stdout}\n{proc.stderr}".strip()
        if CAPACITY_ERROR_RE.search(combined):
            raise SpotError(
                f"Azure Spot capacity refused start for {host_cfg['name']}: {combined}",
                exit_code=EXIT_NO_CAPACITY,
            )
        raise SpotError(f"az vm start failed for {host_cfg['name']}: {combined}")
    state = az_power_state(cfg, host_cfg)
    if state != "VM running":
        raise SpotError(f"expected {host_cfg['name']} to be 'VM running', got {state!r}")


def az_deallocate_vm(cfg: dict[str, Any], host_cfg: dict[str, Any]) -> None:
    proc = _run_az(cfg, ["vm", "deallocate", *_vm_args(cfg, host_cfg)])
    if proc.returncode != 0:
        raise SpotError(f"az vm deallocate failed for {host_cfg['name']}: {proc.stderr.strip()}")
    state = az_power_state(cfg, host_cfg)
    if state != "VM deallocated":
        raise SpotError(f"expected {host_cfg['name']} to be 'VM deallocated', got {state!r}")


def _ssh_target(cfg: dict[str, Any], host: str) -> str:
    return f"{cfg.get('ssh_user', 'bduff')}@{host}"


def _run_ssh(
    cfg: dict[str, Any],
    host: str,
    remote_cmd: str,
    *,
    input_text: str | None = None,
    timeout_s: float | None = None,
) -> subprocess.CompletedProcess[str]:
    cmd = [
        "ssh",
        "-o", "BatchMode=yes",
        "-o", "ConnectTimeout=10",
        "-o", "ServerAliveInterval=15",
        "-o", "ServerAliveCountMax=4",
        _ssh_target(cfg, host),
        remote_cmd,
    ]
    try:
        return subprocess.run(
            cmd, input=input_text, capture_output=True, text=True, timeout=timeout_s, check=False,
        )
    except subprocess.TimeoutExpired as exc:
        raise SpotError(f"ssh to {host} timed out after {timeout_s}s: {remote_cmd}") from exc


def wait_for_ssh(cfg: dict[str, Any], host: str) -> None:
    timeout_s = float(cfg.get("ssh_timeout_s", 200))
    interval_s = float(cfg.get("ssh_poll_interval_s", 10))
    deadline = time.monotonic() + timeout_s
    last_err = ""
    while True:
        try:
            proc = _run_ssh(cfg, host, "true", timeout_s=20)
            if proc.returncode == 0:
                return
            last_err = (proc.stderr or proc.stdout).strip()
        except SpotError as exc:
            last_err = str(exc)
        if time.monotonic() >= deadline:
            detail = f": {last_err}" if last_err else ""
            raise SpotError(f"{host} did not answer over Tailscale SSH within {timeout_s:.0f}s{detail}")
        time.sleep(interval_s)


def _run_admin(args: list[str], *, check: bool = True) -> subprocess.CompletedProcess[str]:
    proc = subprocess.run(
        [sys.executable, str(SPOT_ADMIN_PATH), *args],
        capture_output=True, text=True, check=False,
    )
    if check and proc.returncode != 0:
        detail = (proc.stderr or proc.stdout).strip()
        raise SpotError(f"spot-admin.py {' '.join(args)} failed (exit {proc.returncode}): {detail}")
    return proc


def list_workers() -> list[dict[str, Any]]:
    proc = _run_admin(["workers"])
    try:
        rows = json.loads(proc.stdout)
    except json.JSONDecodeError as exc:
        raise SpotError(f"spot-admin.py workers returned invalid JSON: {exc}") from exc
    if not isinstance(rows, list):
        raise SpotError(f"spot-admin.py workers returned {type(rows).__name__}, expected list")
    return rows


def find_host_workers(rows: list[dict[str, Any]], host: str) -> list[dict[str, Any]]:
    return [
        w for w in rows
        if isinstance(w, dict) and (w.get("platform_properties") or {}).get("worker-host") == host
    ]


def _validate_spot_worker_row(row: dict[str, Any], host: str) -> str:
    props = row.get("platform_properties") or {}
    if props.get("worker_tier") != "spot" or props.get("OSFamily") != "linux" or "local_only" in props:
        raise SpotError(f"{host} is not registered as a Linux Spot worker: {props}")
    wid = row.get("id")
    if not isinstance(wid, str) or not wid:
        raise SpotError(f"{host} worker entry missing id: {row!r}")
    return wid


def _current_worker_id(host: str) -> str | None:
    try:
        matches = find_host_workers(list_workers(), host)
    except SpotError:
        return None
    if len(matches) == 1:
        wid = matches[0].get("id")
        return wid if isinstance(wid, str) and wid else None
    return None


def _find_released_worker(host: str) -> str | None:
    try:
        matches = find_host_workers(list_workers(), host)
    except SpotError:
        return None
    if len(matches) == 1 and not matches[0].get("is_quarantined", False):
        wid = matches[0].get("id")
        return wid if isinstance(wid, str) and wid else "unknown"
    return None


def wait_for_quarantined_worker(
    cfg: dict[str, Any],
    host: str,
    *,
    ignore_worker_id: str | None = None,
) -> str:
    timeout_s = float(cfg.get("register_timeout_s", 90))
    interval_s = float(cfg.get("register_poll_interval_s", 2))
    deadline = time.monotonic() + timeout_s
    last_err = ""
    while True:
        try:
            matches = find_host_workers(list_workers(), host)
            if ignore_worker_id is not None:
                matches = [m for m in matches if m.get("id") != ignore_worker_id]
            if len(matches) == 1:
                wid = _validate_spot_worker_row(matches[0], host)
                if not matches[0].get("is_quarantined", False):
                    raise SpotError(f"{host} ({wid}) registered WITHOUT quarantine; refusing")
                return wid
            if len(matches) > 1:
                if ignore_worker_id is None:
                    raise SpotError(f"expected 1 worker for {host}, got {len(matches)}")
                last_err = f"expected 1 new worker for {host}, got {len(matches)}"
            else:
                last_err = f"{host} not registered yet"
        except SpotError as exc:
            if "WITHOUT quarantine" in str(exc) or "not registered as a Linux Spot worker" in str(exc) or "expected 1 worker" in str(exc):
                raise
            last_err = str(exc)
        if time.monotonic() >= deadline:
            raise SpotError(f"{host} did not register quarantined within {timeout_s:.0f}s: {last_err}")
        time.sleep(interval_s)


def check_remote_and_collect_identity(cfg: dict[str, Any], host: str) -> dict[str, Any]:
    proc = _run_ssh(
        cfg, host,
        f"export XDG_RUNTIME_DIR=/run/user/$(id -u) NL_CHECK_HOST={host}; python3 -",
        input_text=_REMOTE_CHECK_AND_IDENTITY_PY,
        timeout_s=60,
    )
    if proc.returncode != 0:
        detail = (proc.stderr or proc.stdout).strip()
        raise SpotError(f"remote L8/identity check failed on {host}: {detail}")
    try:
        info = json.loads(proc.stdout)
    except json.JSONDecodeError as exc:
        raise SpotError(f"invalid identity JSON from {host}: {exc}") from exc
    if not isinstance(info, dict):
        raise SpotError(f"identity payload from {host} is not an object")
    for key in ("worker_version", "worker_binary_sha256", "worker_config_sha256",
                "machine_id", "root_fs_uuid", "vm_id", "os_disk_id", "image_id"):
        val = info.get(key)
        if not isinstance(val, str) or not val:
            raise SpotError(f"missing non-empty VM/worker identity field {key!r} from {host}")
    return info


def generate_attestation(cfg: dict[str, Any], host: str) -> tuple[str, dict[str, Any]]:
    hub_dir = _expand(cfg["hub_dir"])
    repo_dir = _expand(cfg["repo_dir"])
    producer = repo_dir / "tools/remote-execution/nativelink/spot_routing_attestation.py"
    worker_cfg_proc = _run_ssh(cfg, host, "cat ~/nativelink/worker.json5", timeout_s=30)
    if worker_cfg_proc.returncode != 0:
        raise SpotError(f"failed to read worker.json5 from {host}: {worker_cfg_proc.stderr.strip()}")
    with tempfile.TemporaryDirectory(prefix=f"spotctl-{host}-") as tmpdir:
        worker_cfg_path = Path(tmpdir) / "worker.json5"
        worker_cfg_path.write_text(worker_cfg_proc.stdout, encoding="utf-8")
        proc = subprocess.run(
            [
                sys.executable, str(producer),
                "--host", host,
                "--worker-config", str(worker_cfg_path),
                "--hub-config", str(hub_dir / "hub.json5"),
                "--hub-env", str(hub_dir / "hub.env"),
                "--hub-binary", str(hub_dir / "nativelink"),
            ],
            capture_output=True, text=True, check=False,
        )
    if proc.returncode != 0:
        detail = (proc.stderr or proc.stdout).strip()
        raise SpotError(f"spot_routing_attestation.py failed for {host}: {detail}")
    try:
        parsed = json.loads(proc.stdout)
    except json.JSONDecodeError as exc:
        raise SpotError(f"spot_routing_attestation.py returned invalid JSON: {exc}") from exc
    return proc.stdout, parsed


def build_identities(host: str, vm_info: dict[str, Any], att: dict[str, Any]) -> dict[str, Any]:
    spot = att.get("spot_spillover") or {}
    return {
        "host": host,
        "worker_version": vm_info["worker_version"],
        "worker_binary_sha256": vm_info["worker_binary_sha256"],
        "worker_config_sha256": vm_info["worker_config_sha256"],
        "hub_version": att.get("hub_version"),
        "hub_config_sha256": att.get("hub_config_sha256"),
        "producer_sha256": att.get("producer_sha256"),
        "property_types": att.get("property_types"),
        "spot_hosts": spot.get("spot_hosts"),
        "quarantine_on_connect": spot.get("quarantine_on_connect"),
        "worker_api_uri": att.get("worker_api_uri"),
        "machine_id": vm_info["machine_id"],
        "root_fs_uuid": vm_info["root_fs_uuid"],
        "vm_id": vm_info["vm_id"],
        "os_disk_id": vm_info["os_disk_id"],
        "image_id": vm_info["image_id"],
    }


def check_qualification_record(cfg: dict[str, Any], host: str, current: dict[str, Any]) -> str | None:
    """Return None if a valid passing record matches current identities, else a human reason."""
    path = qualification_path(cfg, host)
    if not path.is_file():
        return f"missing qualification record ({path})"
    try:
        raw = path.read_text(encoding="utf-8")
        record = json.loads(raw)
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as exc:
        return f"unreadable or corrupt qualification record ({path}): {exc}"
    if not isinstance(record, dict):
        return f"corrupt qualification record ({path}): root is not an object"
    if record.get("schema") != QUALIFICATION_SCHEMA:
        return f"qualification record schema mismatch: {record.get('schema')!r}"
    if record.get("host") != host:
        return f"qualification record host mismatch: {record.get('host')!r} != {host!r}"
    if record.get("passed") is not True:
        return "qualification record is not marked passed"
    recorded = record.get("identities")
    if not isinstance(recorded, dict):
        return "qualification record missing identities object"
    mismatches: list[str] = []
    for key in REQUIRED_IDENTITY_KEYS:
        if key not in recorded:
            mismatches.append(f"{key} (missing)")
        elif recorded[key] != current.get(key):
            mismatches.append(f"{key} ({recorded[key]!r} != {current.get(key)!r})")
    if mismatches:
        return "qualification identity changed: " + ", ".join(mismatches)
    return None


def install_attestation_if_changed(cfg: dict[str, Any], host: str, att_text: str, worker_active: bool) -> bool:
    """Install attestation atomically if changed; restart worker if changed or inactive."""
    existing = _run_ssh(cfg, host, "cat ~/nativelink/test-only-routing.json 2>/dev/null || true", timeout_s=30)
    changed = (existing.returncode != 0) or (existing.stdout != att_text)
    if changed:
        install = _run_ssh(
            cfg, host,
            "umask 022 && cat > ~/nativelink/test-only-routing.json.tmp && "
            "mv ~/nativelink/test-only-routing.json.tmp ~/nativelink/test-only-routing.json",
            input_text=att_text,
            timeout_s=30,
        )
        if install.returncode != 0:
            raise SpotError(f"failed to install routing attestation on {host}: {install.stderr.strip()}")
    if changed or not worker_active:
        restart = _run_ssh(
            cfg, host,
            "export XDG_RUNTIME_DIR=/run/user/$(id -u); systemctl --user restart nativelink-worker.service",
            timeout_s=60,
        )
        if restart.returncode != 0:
            raise SpotError(f"failed to restart nativelink-worker.service on {host}: {restart.stderr.strip()}")
        return True
    return False


def _quarantine_best_effort(host: str) -> None:
    _run_admin(["quarantine", host], check=False)


def _pause_best_effort(cfg: dict[str, Any], host: str) -> None:
    try:
        cmd_pause(cfg, host, timer=None)
    except SpotError as exc:
        print(f"WARNING: pause after failure for {host} did not complete: {exc}", file=sys.stderr, flush=True)


def _run_probe(cfg: dict[str, Any], host: str, mode: str, marker: str) -> None:
    timeout_s = float(cfg.get("probe_timeout_s", 600))
    proc = _run_ssh(cfg, host, f"NL_CHECK_HOST={host} nativelink/spot-probe.sh {mode}", timeout_s=timeout_s)
    if proc.returncode != 0:
        detail = (proc.stdout + proc.stderr).strip()
        raise SpotError(f"spot-probe.sh {mode} failed on {host} (exit {proc.returncode}): {detail}")
    if not any(line.startswith(marker) for line in proc.stdout.splitlines()):
        raise SpotError(f"spot-probe.sh {mode} on {host} exited 0 without expected marker {marker!r}")


def _verify_still_quarantined(host: str, expected_wid: str) -> None:
    proc = _run_admin(["quarantined", host])
    actual_wid = proc.stdout.strip()
    if actual_wid != expected_wid:
        raise SpotError(f"{host} worker ID changed from {expected_wid!r} to {actual_wid!r}")


def cmd_pause(cfg: dict[str, Any], host: str, timer: StageTimer | None = None) -> int:
    host_cfg = get_host_config(cfg, host)
    own_timer = timer is None
    if timer is None:
        timer = StageTimer()
    drain_timeout_s = float(cfg.get("drain_timeout_s", 2700))
    drain_poll_s = float(cfg.get("drain_poll_interval_s", 2))
    leave_timeout_s = float(cfg.get("leave_timeout_s", 60))
    workers_read_timeout_s = float(cfg.get("workers_read_timeout_s", 10))

    registered = False
    read_deadline = time.monotonic() + workers_read_timeout_s
    while True:
        try:
            matches = find_host_workers(list_workers(), host)
            break
        except SpotError as exc:
            if time.monotonic() >= read_deadline:
                raise SpotError(f"cannot read /workers before pausing {host}: {exc}") from exc
            time.sleep(drain_poll_s)
    if len(matches) > 1:
        raise SpotError(f"expected at most 1 worker for {host}, got {len(matches)}")
    if len(matches) == 1:
        wid = _validate_spot_worker_row(matches[0], host)
        registered = True
        with timer.stage("drain"):
            _run_admin(["drain", host, wid])
            deadline = time.monotonic() + drain_timeout_s
            consecutive_zero = 0
            while True:
                cur = [w for w in list_workers() if w.get("id") == wid]
                if not cur:
                    print(f"Worker {wid} left /workers during drain", flush=True)
                    registered = False
                    break
                row = cur[0]
                if not row.get("is_draining"):
                    raise SpotError(f"worker {wid} is no longer draining")
                running = row.get("running_actions", 0)
                if running == 0:
                    consecutive_zero += 1
                    if consecutive_zero >= 2:
                        print(f"DRAINED_OK {wid}", flush=True)
                        break
                else:
                    consecutive_zero = 0
                if time.monotonic() >= deadline:
                    raise SpotError(f"timed out after {drain_timeout_s:.0f}s waiting for {wid} to drain (running_actions={running})")
                time.sleep(drain_poll_s)

    with timer.stage("stop_worker"):
        stop = _run_ssh(
            cfg, host,
            "export XDG_RUNTIME_DIR=/run/user/$(id -u); systemctl --user stop nativelink-worker.service",
            timeout_s=60,
        )
        if registered and stop.returncode != 0:
            raise SpotError(f"failed to stop nativelink-worker.service on {host}: {stop.stderr.strip()}")

    with timer.stage("confirm_removed"):
        deadline = time.monotonic() + leave_timeout_s
        last_err = ""
        while True:
            try:
                remaining = find_host_workers(list_workers(), host)
                if not remaining:
                    break
                last_err = f"{host} is still listed in /workers after stopping nativelink-worker.service"
            except SpotError as exc:
                last_err = f"cannot read /workers while confirming {host} stopped: {exc}"
            if time.monotonic() >= deadline:
                raise SpotError(last_err)
            time.sleep(drain_poll_s)

    with timer.stage("deallocate"):
        az_deallocate_vm(cfg, host_cfg)

    print(f"SPOT_PAUSED {host}", flush=True)
    if own_timer:
        timer.print_total()
    return EXIT_OK


def _abort_off(host: str, *, disable_spillover: bool = False, requarantine: bool = False) -> int:
    if disable_spillover:
        _run_admin(["disable", host], check=False)
    if requarantine:
        _quarantine_best_effort(host)
    print(f"SPOT_OFF_SET {host}: off marker is set; stopped without releasing or failing", flush=True)
    return EXIT_OFF_SET


def cmd_clear(cfg: dict[str, Any], host: str, timer: StageTimer | None = None) -> int:
    """Fast-clear using a matching qualification record. Never runs Bazel."""
    get_host_config(cfg, host)
    own_timer = timer is None
    if timer is None:
        timer = StageTimer()

    if is_off_set(cfg):
        return _abort_off(host)

    spillover_enabled = False
    release_attempted = False
    try:
        released_wid = _find_released_worker(host)
        if released_wid is not None:
            print(f"ALREADY_RELEASED {host} {released_wid}: worker is already registered and released; no changes made", flush=True)
            if own_timer:
                timer.print_total()
            return EXIT_OK

        with timer.stage("identity_check"):
            vm_info = check_remote_and_collect_identity(cfg, host)
        with timer.stage("attestation"):
            att_text, att = generate_attestation(cfg, host)
        current_identities = build_identities(host, vm_info, att)
        # Check that worker_config_sha256 in attestation matches what the VM has.
        if att.get("worker_config_sha256") != vm_info["worker_config_sha256"]:
            raise SpotError("worker.json5 changed between identity read and attestation")

        mismatch = check_qualification_record(cfg, host, current_identities)
        if mismatch is not None:
            print(f"NEEDS_QUALIFICATION {host}: {mismatch}; run 'spotctl qualify {host}'", file=sys.stderr, flush=True)
            _quarantine_best_effort(host)
            _pause_best_effort(cfg, host)
            if own_timer:
                timer.print_total()
            return EXIT_NEEDS_QUALIFICATION

        prev_wid = _current_worker_id(host)
        with timer.stage("install_attestation"):
            restarted = install_attestation_if_changed(cfg, host, att_text, bool(vm_info.get("worker_active")))

        with timer.stage("wait_registered"):
            wid = wait_for_quarantined_worker(
                cfg, host, ignore_worker_id=prev_wid if restarted else None,
            )
            registered_at = time.monotonic()

        if is_off_set(cfg):
            return _abort_off(host)

        with timer.stage("enable_spillover"):
            _run_admin(["enable", host])
            spillover_enabled = True

        if is_off_set(cfg):
            return _abort_off(host, disable_spillover=True)

        with timer.stage("release_quarantine"):
            _verify_still_quarantined(host, wid)
            release_attempted = True
            _run_admin(["release", host, wid])
            since_reg = time.monotonic() - registered_at
            print(f"RELEASED_AFTER_REGISTER {since_reg:.2f}s", flush=True)

        if is_off_set(cfg):
            return _abort_off(host, requarantine=True)

        print(f"SPOT_FAST_CLEARED {host} {wid}", flush=True)
        if own_timer:
            timer.print_total()
        return EXIT_OK
    except SpotError as exc:
        if (spillover_enabled or release_attempted) and is_off_set(cfg):
            return _abort_off(host, disable_spillover=spillover_enabled, requarantine=release_attempted)
        print(f"ERROR: clear failed for {host}: {exc}", file=sys.stderr, flush=True)
        _quarantine_best_effort(host)
        _pause_best_effort(cfg, host)
        if own_timer:
            timer.print_total()
        return exc.exit_code


def cmd_qualify(cfg: dict[str, Any], host: str, timer: StageTimer | None = None) -> int:
    """Full qualification: pinned probe + pre/post compile refusal. Writes passing record."""
    host_cfg = get_host_config(cfg, host)
    own_timer = timer is None
    if timer is None:
        timer = StageTimer()

    if is_off_set(cfg):
        return _abort_off(host)

    spillover_enabled = False
    release_attempted = False
    try:
        released_wid = _find_released_worker(host)
        if released_wid is not None:
            print(
                f"ERROR: {host} ({released_wid}) is already registered and released; "
                "pause or quarantine it before running qualify",
                file=sys.stderr,
                flush=True,
            )
            if own_timer:
                timer.print_total()
            return EXIT_ERROR

        with timer.stage("ensure_running"):
            state = az_power_state(cfg, host_cfg)
            if state != "VM running":
                az_start_vm(cfg, host_cfg)
        with timer.stage("ssh_wait"):
            wait_for_ssh(cfg, host)
        with timer.stage("identity_check"):
            vm_info = check_remote_and_collect_identity(cfg, host)
        with timer.stage("attestation"):
            att_text, att = generate_attestation(cfg, host)
        if att.get("worker_config_sha256") != vm_info["worker_config_sha256"]:
            raise SpotError("worker.json5 changed between identity read and attestation")
        identities = build_identities(host, vm_info, att)

        prev_wid = _current_worker_id(host)
        with timer.stage("install_attestation"):
            restarted = install_attestation_if_changed(cfg, host, att_text, bool(vm_info.get("worker_active")))
        with timer.stage("wait_registered"):
            wid = wait_for_quarantined_worker(
                cfg, host, ignore_worker_id=prev_wid if restarted else None,
            )

        if is_off_set(cfg):
            return _abort_off(host)

        with timer.stage("enable_spillover"):
            _run_admin(["enable", host])
            spillover_enabled = True

        with timer.stage("probe"):
            _run_probe(cfg, host, "probe", "SPOT_PROBE_OK ")
        with timer.stage("refuse_compile_pre"):
            _run_probe(cfg, host, "refuse-compile", "SPOT_COMPILE_REFUSED_OK ")
        _verify_still_quarantined(host, wid)

        if is_off_set(cfg):
            return _abort_off(host, disable_spillover=True)

        with timer.stage("release_quarantine"):
            release_attempted = True
            _run_admin(["release", host, wid])

        with timer.stage("refuse_compile_post"):
            _run_probe(cfg, host, "refuse-compile", "SPOT_COMPILE_REFUSED_OK ")

        if is_off_set(cfg):
            return _abort_off(host, requarantine=True)

        record = {
            "schema": QUALIFICATION_SCHEMA,
            "host": host,
            "passed": True,
            "qualified_at": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
            "worker_id": wid,
            "identities": identities,
        }
        _atomic_write_json(qualification_path(cfg, host), record)
        print(f"SPOT_QUALIFIED {host} {wid}", flush=True)
        if own_timer:
            timer.print_total()
        return EXIT_OK
    except SpotError as exc:
        if exc.exit_code == EXIT_NO_CAPACITY:
            print(f"ERROR: {exc}", file=sys.stderr, flush=True)
            if own_timer:
                timer.print_total()
            return EXIT_NO_CAPACITY
        _remove_qualification_record(cfg, host)
        if (spillover_enabled or release_attempted) and is_off_set(cfg):
            return _abort_off(host, disable_spillover=spillover_enabled, requarantine=release_attempted)
        print(f"ERROR: qualification failed for {host}: {exc}", file=sys.stderr, flush=True)
        _quarantine_best_effort(host)
        _pause_best_effort(cfg, host)
        if own_timer:
            timer.print_total()
        return exc.exit_code


def cmd_start(cfg: dict[str, Any], host: str) -> int:
    host_cfg = get_host_config(cfg, host)
    timer = StageTimer()
    if is_off_set(cfg):
        return _abort_off(host)
    released_wid = _find_released_worker(host)
    if released_wid is not None:
        print(f"ALREADY_RELEASED {host} {released_wid}: worker is already registered and released; no changes made", flush=True)
        timer.print_total()
        return EXIT_OK
    try:
        with timer.stage("vm_start"):
            az_start_vm(cfg, host_cfg)
        with timer.stage("ssh_wait"):
            wait_for_ssh(cfg, host)
    except SpotError as exc:
        print(f"ERROR: start failed for {host}: {exc}", file=sys.stderr, flush=True)
        if exc.exit_code != EXIT_NO_CAPACITY:
            _quarantine_best_effort(host)
            _pause_best_effort(cfg, host)
        timer.print_total()
        return exc.exit_code
    rc = cmd_clear(cfg, host, timer=timer)
    timer.print_total()
    return rc


def _read_qualification_summary(cfg: dict[str, Any], host: str) -> dict[str, Any]:
    path = qualification_path(cfg, host)
    if not path.is_file():
        return {"status": "missing"}
    try:
        record = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as exc:
        return {"status": "corrupt", "error": str(exc)}
    if not isinstance(record, dict) or record.get("schema") != QUALIFICATION_SCHEMA or record.get("passed") is not True:
        return {"status": "invalid"}
    return {
        "status": "qualified",
        "qualified_at": record.get("qualified_at"),
        "worker_id": record.get("worker_id"),
    }


def cmd_status(cfg: dict[str, Any], *, as_json: bool = False) -> int:
    off = is_off_set(cfg)
    workers_error: str | None = None
    try:
        workers = list_workers()
    except SpotError as exc:
        workers = []
        workers_error = str(exc)

    entries: list[dict[str, Any]] = []
    for host_cfg in cfg["hosts"]:
        host = host_cfg["name"]
        try:
            power = az_power_state(cfg, host_cfg)
        except SpotError as exc:
            power = f"error: {exc}"
        matches = find_host_workers(workers, host)
        if len(matches) == 1:
            w = matches[0]
            hub_state: dict[str, Any] = {
                "registered": True,
                "worker_id": w.get("id"),
                "is_quarantined": bool(w.get("is_quarantined", False)),
                "is_draining": bool(w.get("is_draining", False)),
                "running_actions": w.get("running_actions", 0),
            }
        elif len(matches) > 1:
            hub_state = {"registered": True, "error": f"duplicate workers ({len(matches)})"}
        else:
            hub_state = {"registered": False}
        entries.append({
            "host": host,
            "enabled": bool(host_cfg.get("enabled", False)),
            "azure_power_state": power,
            "hub": hub_state,
            "qualification": _read_qualification_summary(cfg, host),
        })

    payload: dict[str, Any] = {"off": off, "hosts": entries}
    if workers_error:
        payload["hub_error"] = workers_error

    if as_json:
        print(json.dumps(payload, indent=2))
    else:
        print(f"off: {'on' if off else 'off'}")
        if workers_error:
            print(f"hub_error: {workers_error}")
        for entry in entries:
            h = entry["hub"]
            q = entry["qualification"]
            if h.get("registered"):
                hub_str = (
                    f"id={h.get('worker_id')} quarantined={h.get('is_quarantined')} "
                    f"draining={h.get('is_draining')} running={h.get('running_actions')}"
                )
            else:
                hub_str = "unregistered"
            qual_str = q["status"] + (f" ({q['qualified_at']})" if q.get("qualified_at") else "")
            print(
                f"{entry['host']}: enabled={entry['enabled']} "
                f"power={entry['azure_power_state']!r} hub=[{hub_str}] qual={qual_str}"
            )
    return EXIT_OK


def _parse_args(argv: list[str] | None) -> argparse.Namespace:
    ap = argparse.ArgumentParser(description="Control Azure Spot NativeLink test workers.")
    ap.add_argument("--config", type=Path, default=SPOT_DIR / "config.json", help="Path to spot config.json.")
    sub = ap.add_subparsers(dest="command", required=True)
    for name in ("start", "clear", "qualify", "pause"):
        p = sub.add_parser(name)
        p.add_argument("host")
    st = sub.add_parser("status")
    st.add_argument("--json", action="store_true")
    return ap.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = _parse_args(argv)
    try:
        cfg = load_config(args.config)
        if args.command == "start":
            return cmd_start(cfg, args.host)
        if args.command == "clear":
            return cmd_clear(cfg, args.host)
        if args.command == "qualify":
            return cmd_qualify(cfg, args.host)
        if args.command == "pause":
            return cmd_pause(cfg, args.host)
        if args.command == "status":
            return cmd_status(cfg, as_json=args.json)
        raise SpotError(f"unknown command: {args.command}")
    except SpotError as exc:
        print(f"spotctl: ERROR: {exc}", file=sys.stderr, flush=True)
        return exc.exit_code


if __name__ == "__main__":
    raise SystemExit(main())
