"""One Mac's capture-service install, rollback, permission preflight, TLS rotation and smoke."""

from __future__ import annotations

import argparse
import copy
import fcntl
import json
import os
from pathlib import Path
import platform
import plistlib
import pwd
import re
import shutil
import signal
import socket
import ssl
import subprocess
import sys
import tempfile
import time

import service_install
from service_install import (
    atomic,
    digest,
    save,
    start_macos_service,
    stop_macos_service,
    strict_unpack,
    verify_files,
)

RESTORED_EXIT_CODE = 75
PREFLIGHT_EXIT_CODE = 77
RESTORE_FAILED_EXIT_CODE = 78
FIRST_INSTALL_FAILED_EXIT_CODE = 79

SERVICE_LABEL = "com.brianduff.capture-service"
WATCHDOG_LABEL = "com.brianduff.capture-watchdog"
HELPER_IDENTIFIER = "com.brianduff.capture-helper"
SERVICE_IDENTIFIER = "com.brianduff.capture-service"
RUNNER_IDENTIFIER = "com.brianduff.capture-runner"
INSTALL_DIRNAME = "capture-service"
BIN_DIRNAME = "bin"
POOL_DIRNAME = "cube"
HOME_DIRNAME = "home"
DRAIN_FENCE_FILE = "draining"
PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"
BINARIES = ("capture-service", "capture-runner", "capture-helper", "cube")
IDENTIFIERS = {
    "capture-service": SERVICE_IDENTIFIER,
    "capture-runner": RUNNER_IDENTIFIER,
    "capture-helper": HELPER_IDENTIFIER,
}

_TOP_LEVEL_KEYS = {
    "port",
    "canary",
    "dns_suffix",
    "allowed_repositories",
    "capacity",
    "render",
    "tls",
    "tools",
    "canary_capture",
}
_CAPACITY_KEYS = {"slots_per_host", "retention_seconds"}
_RENDER_KEYS = {"require_aqua_session", "require_unlocked", "require_display"}
_TLS_KEYS = {"client_identity", "leaf_days"}
_TOOLS_KEYS = {"bazel", "jj"}
_CANARY_CAPTURE_KEYS = {"repo", "revision", "plan_path", "deadline_seconds", "build_deadline_seconds"}
_PEM_CERT_RE = re.compile(
    rb"-----BEGIN CERTIFICATE-----.*?-----END CERTIFICATE-----",
    re.DOTALL,
)


class RestoredAfterFailure(RuntimeError):
    """Deploy failed, and the previous installation was restored and verified."""


class RestoreFailed(RuntimeError):
    """Deploy failed and restoring the previous installation did not verify."""


class FirstInstallFailed(RuntimeError):
    """First install failed; partial install was removed with nothing to restore."""


class PreflightFailed(RuntimeError):
    """GUI session, privacy grant, or pool requirement is missing; nothing was installed."""


def load_json(path):
    value = json.loads(Path(path).read_text(encoding="utf-8"))
    if not isinstance(value, dict):
        raise ValueError(f"{path} must be a JSON object")
    return value


def _check_keys(name, value, allowed):
    if not isinstance(value, dict):
        raise ValueError(f"capture config {name} must be a JSON object")
    unknown = sorted(set(value) - allowed)
    if unknown:
        raise ValueError(f"Unknown keys in capture config {name}: {', '.join(unknown)}")


def validate_capture_config(config):
    """Validate capture-config.json strictly so unsupported values fail rollout."""
    _check_keys("root", config, _TOP_LEVEL_KEYS)
    port = config.get("port")
    if not isinstance(port, int) or isinstance(port, bool) or not (1 <= port <= 65535):
        raise ValueError(f"Invalid capture config port: {port!r}")
    for key in ("canary", "dns_suffix"):
        value = config.get(key)
        if not isinstance(value, str) or not value.strip():
            raise ValueError(f"capture config {key} must be a non-empty string")
    repos = config.get("allowed_repositories")
    if (
        not isinstance(repos, list)
        or not repos
        or not all(isinstance(r, str) and r.strip() for r in repos)
    ):
        raise ValueError("capture config allowed_repositories must be a non-empty list of strings")

    capacity = config.get("capacity")
    _check_keys("capacity", capacity, _CAPACITY_KEYS)
    slots = capacity.get("slots_per_host")
    if not isinstance(slots, int) or isinstance(slots, bool) or slots != 1:
        raise ValueError(f"capture config capacity.slots_per_host must be 1 (got {slots!r})")
    retention = capacity.get("retention_seconds")
    if not isinstance(retention, int) or isinstance(retention, bool) or retention <= 0:
        raise ValueError(
            f"capture config capacity.retention_seconds must be a positive integer (got {retention!r})"
        )

    render = config.get("render")
    _check_keys("render", render, _RENDER_KEYS)
    for key in _RENDER_KEYS:
        if key in render and not isinstance(render[key], bool):
            raise ValueError(f"capture config render.{key} must be a boolean")

    tls = config.get("tls")
    _check_keys("tls", tls, _TLS_KEYS)
    identity = tls.get("client_identity")
    if not isinstance(identity, str) or not identity.strip():
        raise ValueError("capture config tls.client_identity must be a non-empty string")
    leaf_days = tls.get("leaf_days", 90)
    if not isinstance(leaf_days, int) or isinstance(leaf_days, bool) or leaf_days <= 0:
        raise ValueError(f"capture config tls.leaf_days must be a positive integer (got {leaf_days!r})")

    if "tools" in config:
        tools = config["tools"]
        _check_keys("tools", tools, _TOOLS_KEYS)
        for key, value in tools.items():
            if not isinstance(value, str) or not value.strip() or not Path(value).is_absolute():
                raise ValueError(f"capture config tools.{key} must be an absolute path")

    if "canary_capture" in config:
        canary = config["canary_capture"]
        _check_keys("canary_capture", canary, _CANARY_CAPTURE_KEYS)
        for key in ("repo", "revision", "plan_path"):
            val = canary.get(key)
            if not isinstance(val, str) or not val.strip():
                raise ValueError(f"capture config canary_capture.{key} must be a non-empty string")
        rev = canary["revision"]
        if not re.fullmatch(r"[0-9a-fA-F]{40}", rev):
            raise ValueError("capture config canary_capture.revision must be a 40-char commit SHA")
        if "deadline_seconds" in canary:
            d = canary["deadline_seconds"]
            if not isinstance(d, int) or isinstance(d, bool) or not (1 <= d <= 7200):
                raise ValueError("capture config canary_capture.deadline_seconds must be 1..7200")
        if "build_deadline_seconds" in canary:
            d = canary["build_deadline_seconds"]
            if not isinstance(d, int) or isinstance(d, bool) or not (1 <= d <= 7200):
                raise ValueError("capture config canary_capture.build_deadline_seconds must be 1..7200")
    return config


def verify_release(root):
    root = Path(root)
    manifest = load_json(root / "manifest.json")
    if manifest.get("product") != "capture-service":
        raise ValueError("Release is not a capture-service bundle")
    if manifest.get("platform") != "darwin-arm64":
        raise ValueError("Wrong release platform")
    return verify_files(root, manifest)


def unpack(archive, checksum, destination):
    return strict_unpack(archive, checksum, destination, verify_release)


def merge_ca_bundles(*pem_blobs):
    """Combine one or more PEM CA bundles, deduplicating certificates in order."""
    seen = set()
    blocks = []
    for blob in pem_blobs:
        if not blob:
            continue
        data = blob.encode("utf-8") if isinstance(blob, str) else bytes(blob)
        for match in _PEM_CERT_RE.findall(data):
            normalized = match.strip()
            if normalized not in seen:
                seen.add(normalized)
                blocks.append(normalized)
    if not blocks:
        raise ValueError("CA bundle contains no PEM certificates")
    return b"\n".join(blocks) + b"\n"


def render_plist(template, home, port, hostname):
    text = Path(template).read_text(encoding="utf-8")
    text = (text.replace("__USER_HOME__", str(home))
            .replace("__PORT__", str(port))
            .replace("__HOSTNAME__", hostname))
    plistlib.loads(text.encode())
    return text.encode()


def parse_launchctl_gui(text):
    session = None
    for line in text.splitlines():
        stripped = line.strip()
        if stripped.startswith("session = "):
            session = stripped.split("=", 1)[1].strip()
    return {"session_type": session, "aqua_session_active": session == "Aqua"}


def parse_ioreg_screen_locked(stdout):
    """Read CGSSessionScreenIsLocked from `ioreg -n Root -d1 -a` XML plist."""
    if not stdout or not stdout.strip():
        return None
    try:
        payload = plistlib.loads(stdout.encode("utf-8"))
    except Exception:
        return None
    users = payload.get("IOConsoleUsers")
    if not isinstance(users, list) or not users:
        return None
    for entry in users:
        if not isinstance(entry, dict):
            continue
        if entry.get("kCGSSessionOnConsoleKey") or entry.get("CGSSessionOnConsoleKey"):
            return bool(entry.get("CGSSessionScreenIsLocked", False))
    first = users[0]
    if isinstance(first, dict):
        return bool(first.get("CGSSessionScreenIsLocked", False))
    return None


def _has_active_display(stdout):
    """Return True if system_profiler SPDisplaysDataType -json reports a display."""
    if not stdout or not stdout.strip():
        return False
    try:
        payload = json.loads(stdout)
    except json.JSONDecodeError:
        return False
    items = payload.get("SPDisplaysDataType")
    if not isinstance(items, list):
        return False
    for gpu in items:
        if not isinstance(gpu, dict):
            continue
        displays = gpu.get("spdisplays_ndrvs")
        if isinstance(displays, list) and displays:
            return True
    return False


def _cert_der_sha256(cert_pem):
    """Compute SHA-256 hex digest of the DER-encoded first leaf certificate."""
    import hashlib

    match = _PEM_CERT_RE.search(cert_pem)
    if not match:
        raise ValueError("No PEM certificate found")
    der = ssl.PEM_cert_to_DER_cert(match.group(0).decode("ascii"))
    return hashlib.sha256(der).hexdigest()


class Installation:
    def __init__(self, release, host, team, capture_config, pending_release=None):
        validate_capture_config(capture_config)
        self.release = Path(release)
        self.pending_release = Path(pending_release) if pending_release else self.release
        self.host = host
        self.team = team
        self.capture_config = capture_config
        self.root = Path(host["home"]) / INSTALL_DIRNAME
        self.bin_dir = self.root / BIN_DIRNAME
        self.pool_dir = self.root / POOL_DIRNAME
        self.home_dir = self.root / HOME_DIRNAME
        self.drain_fence = self.root / DRAIN_FENCE_FILE
        self.state_path = self.root / "release-state.json"
        self.state = load_json(self.state_path) if self.state_path.exists() else {}
        self.agents = Path(host["home"]) / "Library/LaunchAgents"
        self.service_plist = self.agents / f"{SERVICE_LABEL}.plist"
        self.watchdog_plist = self.agents / f"{WATCHDOG_LABEL}.plist"
        self.port = int(capture_config["port"])
        self.hostname = f"{host['name']}.{capture_config['dns_suffix']}"

    def signature(self, binary, identifier):
        subprocess.run(
            ["bash", str(self.release / "signer/sign-boss-app.sh"),
             "verify-tool", str(binary), identifier],
            check=True, stdout=sys.stderr,
            env={**os.environ, "BOSS_DEVELOPER_TEAM_ID": self.team},
        )

    def _verify_binaries(self, directory):
        for name, identifier in IDENTIFIERS.items():
            path = directory / name
            if not path.is_file() or path.is_symlink():
                raise RuntimeError(f"Missing signed binary: {name}")
            self.signature(path, identifier)

    def gui_preflight(self, run_cmd=subprocess.run):
        """Inspect the console GUI session. Never prompts and never grants TCC."""
        render = self.capture_config.get("render") or {}
        require_aqua = render.get("require_aqua_session", True)
        require_unlocked = render.get("require_unlocked", True)
        require_display = render.get("require_display", True)

        missing = []
        user = pwd.getpwuid(os.getuid()).pw_name
        console = run_cmd(["stat", "-f", "%Su", "/dev/console"], capture_output=True, text=True)
        console_user = (console.stdout or "").strip() if console.returncode == 0 else ""
        if console_user != user:
            missing.append(
                f"console user is {console_user or 'unknown'}, expected {user}"
            )
        domain = service_install.macos_domain()
        parsed = {"session_type": None, "aqua_session_active": False}
        if require_aqua:
            printed = run_cmd(["launchctl", "print", domain], capture_output=True, text=True)
            parsed = parse_launchctl_gui(printed.stdout or "")
            if printed.returncode != 0 or not parsed["aqua_session_active"]:
                missing.append(f"Aqua GUI session is not active for {domain}")
        if require_unlocked:
            ioreg = run_cmd(["ioreg", "-n", "Root", "-d1", "-a"], capture_output=True, text=True)
            if ioreg.returncode == 0:
                locked = parse_ioreg_screen_locked(ioreg.stdout or "")
                if locked is True:
                    missing.append("screen is locked")
        if require_display:
            displays = run_cmd(
                ["system_profiler", "SPDisplaysDataType", "-json"],
                capture_output=True, text=True,
            )
            if displays.returncode != 0 or not _has_active_display(displays.stdout or ""):
                missing.append("no active display reported by system_profiler")
        return {
            "console_user": console_user,
            "matches_current_user": console_user == user,
            "aqua_session_active": parsed["aqua_session_active"],
            "missing": missing,
        }

    def helper_preflight(self, helper, run_cmd=subprocess.run, use_gui_domain=True):
        """Run the signed helper's preflight in the gui/<uid> launchd domain."""
        cmd = [str(helper), "preflight"]
        if use_gui_domain:
            cmd = ["launchctl", "asuser", str(os.getuid()), *cmd]
        result = run_cmd(cmd, capture_output=True, text=True)
        payload = {}
        try:
            payload = json.loads(result.stdout or "{}")
        except json.JSONDecodeError:
            payload = {"status": "error", "message": (result.stdout or result.stderr or "").strip()}
        status = payload.get("status")
        code = payload.get("code")
        missing = []
        if status != "ok":
            if code == "screen_recording_denied":
                missing.append(
                    f"Screen Recording is not granted to {HELPER_IDENTIFIER}"
                )
            elif code == "gui_session_unavailable":
                missing.append(payload.get("message") or "GUI session unavailable for capture-helper")
            else:
                missing.append(
                    payload.get("message")
                    or (result.stderr or result.stdout or f"capture-helper preflight failed (exit {result.returncode})")
                )
        return {"status": status, "code": code, "missing": missing, "raw": payload}

    def pool_preflight(self, cube_binary, run_cmd=subprocess.run):
        """Verify dedicated Cube pool, registered repositories, and service home."""
        missing = []
        worker_pool = Path(self.host["home"]) / ".local" / "share" / "cube"
        existing_env = os.environ.get("CUBE_DATA_DIR")
        if existing_env:
            try:
                if Path(existing_env).resolve() == self.pool_dir.resolve():
                    missing.append(
                        f"inherited CUBE_DATA_DIR points at service pool {self.pool_dir}"
                    )
            except OSError:
                pass
        if self.pool_dir.is_symlink() or (self.pool_dir.exists() and not self.pool_dir.is_dir()):
            missing.append(
                f"Cube pool path {self.pool_dir} must be a directory (not a file or symlink)"
            )
        if self.home_dir.is_symlink() or (self.home_dir.exists() and not self.home_dir.is_dir()):
            missing.append(
                f"Service home path {self.home_dir} must be a directory (not a file or symlink)"
            )
        if self.pool_dir.is_dir() and not self.pool_dir.is_symlink():
            env = {**os.environ, "CUBE_DATA_DIR": str(self.pool_dir)}
            for repo in self.capture_config["allowed_repositories"]:
                res = run_cmd(
                    [str(cube_binary), "workspace", "list", "--repo", repo, "--json"],
                    capture_output=True, text=True, env=env,
                )
                if res.returncode != 0:
                    detail = (res.stderr or res.stdout or "").strip()
                    missing.append(
                        f"repository {repo} is not registered in dedicated Cube pool {self.pool_dir}"
                        + (f": {detail}" if detail else "")
                    )
            # Never touch worker pool.
            if self.pool_dir.resolve() == worker_pool.resolve():
                missing.append(f"service Cube pool must not equal worker pool {worker_pool}")
        return missing

    def tool_preflight(self, prerequisites, run_cmd=subprocess.run):
        missing = []
        tools = self.capture_config.get("tools") or {}
        bazel = Path(tools.get("bazel") or "/opt/homebrew/bin/bazel")
        jj = Path(tools.get("jj") or "/opt/homebrew/bin/jj")
        expected_bazel = (prerequisites or {}).get("bazel")
        expected_jj = (prerequisites or {}).get("jj")
        if not bazel.is_file():
            missing.append(f"bazel is not installed at {bazel}")
        elif expected_bazel:
            reported = run_cmd([str(bazel), "--version"], capture_output=True, text=True)
            text = (reported.stdout or "") + (reported.stderr or "")
            if expected_bazel not in text:
                missing.append(
                    f"bazel at {bazel} does not report pinned version {expected_bazel}"
                )
        if not jj.is_file():
            missing.append(f"jj is not installed at {jj}")
        elif expected_jj:
            reported = run_cmd([str(jj), "--version"], capture_output=True, text=True)
            text = (reported.stdout or "") + (reported.stderr or "")
            if expected_jj not in text:
                missing.append(f"jj at {jj} does not report pinned version {expected_jj}")
        return missing

    def preflight(self, run_cmd=subprocess.run):
        if self.root.exists() and (self.root.is_symlink() or self.root.resolve() != self.root):
            raise RuntimeError("Capture install directory must not traverse symlinks")
        manifest = verify_release(self.release)
        self._verify_binaries(self.release)
        missing = []
        gui = self.gui_preflight(run_cmd=run_cmd)
        missing.extend(gui["missing"])
        helper = self.release / "capture-helper"
        helper_report = self.helper_preflight(helper, run_cmd=run_cmd)
        missing.extend(helper_report["missing"])
        missing.extend(self.pool_preflight(self.release / "cube", run_cmd=run_cmd))
        missing.extend(self.tool_preflight(manifest.get("prerequisites") or {}, run_cmd=run_cmd))
        report = {
            "host": self.host["name"],
            "gui": gui,
            "helper": helper_report,
            "missing": missing,
        }
        if missing:
            raise PreflightFailed(
                f"Capture preflight failed on {self.host['name']}: " + "; ".join(missing)
            )
        return manifest, report

    def _service_active(self, label):
        target = service_install.macos_target(label)
        return subprocess.run(["launchctl", "print", target], capture_output=True).returncode == 0

    def _active_jobs(self):
        """Inspect real runner ownership journals under <service_root>/jobs."""
        jobs_dir = self.root / "jobs"
        if not jobs_dir.is_dir():
            return [], []
        active = []
        quarantined = []
        for entry in sorted(jobs_dir.iterdir()):
            if not entry.is_dir():
                continue
            journal_path = entry / "ownership.json"
            if not journal_path.is_file():
                active.append((entry.name, "missing_journal"))
                continue
            try:
                record = load_json(journal_path)
            except (OSError, ValueError):
                active.append((entry.name, "unreadable_journal"))
                continue
            phase = record.get("phase")
            if phase == "quarantined":
                quarantined.append(entry.name)
            elif phase != "complete":
                active.append((entry.name, phase or "unknown"))
        return active, quarantined

    def _admission_busy(self):
        lock_path = self.root / "admission.lock"
        if not lock_path.exists():
            return False
        with lock_path.open("a") as lock:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                return True
            fcntl.flock(lock, fcntl.LOCK_UN)
        return False

    def write_drain_fence(self):
        self.root.mkdir(parents=True, exist_ok=True)
        atomic(self.drain_fence, b"draining\n", 0o644)

    def clear_drain_fence(self):
        self.drain_fence.unlink(missing_ok=True)

    def drain(self, timeout_seconds=120, sleep=time.sleep):
        """Fence admission, then wait until real job journals finish (including cleanup)."""
        self.write_drain_fence()
        deadline = time.monotonic() + timeout_seconds
        while True:
            active, quarantined = self._active_jobs()
            if quarantined:
                raise RuntimeError(
                    f"Cannot drain {self.host['name']}: quarantined job(s) {', '.join(quarantined)}"
                )
            if not active and not self._admission_busy():
                return
            if time.monotonic() >= deadline:
                detail = ", ".join(f"{job}({phase})" for job, phase in active) or "admission.lock"
                raise RuntimeError(
                    f"Timed out draining capture jobs on {self.host['name']}: {detail}"
                )
            sleep(0.5)

    def stop(self):
        stop_macos_service(service_install.macos_target(SERVICE_LABEL))
        stop_macos_service(service_install.macos_target(WATCHDOG_LABEL))

    def start(self):
        for path in (self.service_plist, self.watchdog_plist):
            plist = plistlib.loads(path.read_bytes())
            for key in ("StandardOutPath", "StandardErrorPath"):
                log_path = plist.get(key)
                if isinstance(log_path, str) and log_path.startswith("/"):
                    Path(log_path).parent.mkdir(parents=True, exist_ok=True)
        start_macos_service(service_install.macos_target(WATCHDOG_LABEL), self.watchdog_plist)
        start_macos_service(service_install.macos_target(SERVICE_LABEL), self.service_plist)

    def verify_running(self):
        if not self._service_active(WATCHDOG_LABEL):
            raise RuntimeError(f"{WATCHDOG_LABEL} is not active after start on {self.host['name']}")
        if not self._service_active(SERVICE_LABEL):
            raise RuntimeError(f"{SERVICE_LABEL} is not active after start on {self.host['name']}")

    def write_plists(self):
        self.agents.mkdir(parents=True, exist_ok=True)
        service = render_plist(
            self.release / "com.brianduff.capture-service.plist",
            self.host["home"], self.port, self.hostname,
        )
        watchdog = render_plist(
            self.release / "com.brianduff.capture-watchdog.plist",
            self.host["home"], self.port, self.hostname,
        )
        atomic(self.service_plist, service)
        atomic(self.watchdog_plist, watchdog)

    def write_service_config(self):
        tools = self.capture_config.get("tools") or {}
        capacity = self.capture_config["capacity"]
        config = {
            "hostname": self.hostname,
            "cert": str(self.root / "tls" / "server.pem"),
            "key": str(self.root / "tls" / "server-key.pem"),
            "client_ca": str(self.root / "tls" / "client-ca.pem"),
            "allowed_identities": [self.capture_config["tls"]["client_identity"]],
            "runner": {
                "service_root": str(self.root),
                "runner": str(self.bin_dir / "capture-runner"),
                "cube": str(self.bin_dir / "cube"),
                "bazel": tools.get("bazel", "/opt/homebrew/bin/bazel"),
                "jj": tools.get("jj", "/opt/homebrew/bin/jj"),
                "metrics_dir": str(self.root / "metrics"),
                "allowed_repositories": list(self.capture_config["allowed_repositories"]),
                "slots_per_host": int(capacity["slots_per_host"]),
                "retention_seconds": int(capacity["retention_seconds"]),
                "capture_helper": str(self.bin_dir / "capture-helper"),
                "capture_team_id": self.team,
            },
        }
        atomic(self.root / "config.json", (json.dumps(config, indent=2) + "\n").encode())

    def write_installation(self):
        self.root.mkdir(parents=True, exist_ok=True)
        self.bin_dir.mkdir(parents=True, exist_ok=True)
        if self.pool_dir.exists() and (not self.pool_dir.is_dir() or self.pool_dir.is_symlink()):
            raise RuntimeError(f"Cube pool path {self.pool_dir} must be a directory")
        self.pool_dir.mkdir(exist_ok=True)
        if self.home_dir.exists() and (not self.home_dir.is_dir() or self.home_dir.is_symlink()):
            raise RuntimeError(f"Service home path {self.home_dir} must be a directory")
        self.home_dir.mkdir(exist_ok=True)
        (self.root / "metrics").mkdir(exist_ok=True)
        (self.root / "tls").mkdir(exist_ok=True)
        for name in BINARIES:
            source = self.release / name
            dest = self.bin_dir / name
            atomic(dest, source.read_bytes(), 0o755)
            if digest(dest) != digest(source):
                raise RuntimeError(f"Installed checksum mismatch: {name}")
        self.write_plists()
        self.write_service_config()
        self._verify_binaries(self.bin_dir)

    def _remove_partial_first_install(self):
        for name in BINARIES:
            (self.bin_dir / name).unlink(missing_ok=True)
        (self.root / "config.json").unlink(missing_ok=True)
        self.service_plist.unlink(missing_ok=True)
        self.watchdog_plist.unlink(missing_ok=True)

    def snapshot(self):
        service_bin = self.bin_dir / "capture-service"
        if not service_bin.is_file():
            return None
        directory = self.root / "release-snapshots" / str(time.time_ns())
        (directory / BIN_DIRNAME).mkdir(parents=True)
        files = {}
        for name in BINARIES:
            path = self.bin_dir / name
            if path.is_file():
                rel = f"{BIN_DIRNAME}/{name}"
                shutil.copy2(path, directory / rel)
                files[rel] = digest(path)
        config_path = self.root / "config.json"
        if config_path.is_file():
            shutil.copy2(config_path, directory / "config.json")
            files["config.json"] = digest(config_path)
        for name, path in (("service", self.service_plist), ("watchdog", self.watchdog_plist)):
            if path.is_file():
                shutil.copy2(path, directory / f"{name}.plist")
                files[f"{name}.plist"] = digest(path)
        tls = self.root / "tls"
        if tls.is_dir():
            shutil.copytree(tls, directory / "tls", dirs_exist_ok=True)
        return {
            "directory": str(directory),
            "version": self.state.get("version"),
            "release": self.state.get("release"),
            "files": files,
        }

    def restore_snapshot(self, record):
        directory = Path(record["directory"])
        if directory.parent != self.root / "release-snapshots" or directory.is_symlink():
            raise RuntimeError("Invalid rollback snapshot directory")
        for name, checksum in record["files"].items():
            path = directory / name
            if digest(path) != checksum:
                raise RuntimeError(f"Rollback snapshot checksum mismatch: {name}")
            if name.endswith(".plist"):
                dest = self.service_plist if name.startswith("service") else self.watchdog_plist
                atomic(dest, path.read_bytes())
            elif name.startswith(f"{BIN_DIRNAME}/"):
                atomic(self.root / name, path.read_bytes(), 0o755)
            else:
                mode = 0o755 if name in BINARIES else 0o644
                dest = (self.bin_dir / name) if name in BINARIES else (self.root / name)
                atomic(dest, path.read_bytes(), mode)
        tls_src = directory / "tls"
        if tls_src.is_dir():
            tls_dst = self.root / "tls"
            if tls_dst.exists():
                shutil.rmtree(tls_dst)
            shutil.copytree(tls_src, tls_dst)

    def _tls_matches(self, material):
        tls = self.root / "tls"
        expected_ca = material.get("ca_bundle") or material["ca"]
        for filename, data in (
            ("server.pem", material["cert"]),
            ("server-key.pem", material["key"]),
            ("client-ca.pem", expected_ca),
        ):
            path = tls / filename
            if not path.is_file() or path.read_bytes() != data:
                return False
        return True

    def install_tls(self, material, previous_ca=None):
        """Atomically install leaf + CA bundle (old+new CA overlap when rotating)."""
        tls = self.root / "tls"
        tls.mkdir(parents=True, exist_ok=True)
        ca_data = material.get("ca_bundle")
        if ca_data is None:
            if previous_ca:
                ca_data = merge_ca_bundles(previous_ca, material["ca"])
            else:
                ca_data = material["ca"]
        atomic(tls / "server.pem", material["cert"], 0o644)
        atomic(tls / "server-key.pem", material["key"], 0o600)
        atomic(tls / "client-ca.pem", ca_data, 0o644)
        if os.stat(tls / "server-key.pem").st_mode & 0o077:
            raise RuntimeError("TLS private key must be owner-only")

    def reload_trust(self):
        if not self._service_active(SERVICE_LABEL):
            return
        printed = subprocess.run(
            ["launchctl", "print", service_install.macos_target(SERVICE_LABEL)],
            capture_output=True, text=True,
        )
        pid = None
        for line in (printed.stdout or "").splitlines():
            stripped = line.strip()
            if stripped.startswith("pid = "):
                value = stripped.split("=", 1)[1].strip()
                if value.isdigit():
                    pid = int(value)
        if pid:
            os.kill(pid, signal.SIGHUP)

    def verify_served_cert(self, expected_cert_pem, host="127.0.0.1", port=None, timeout=10):
        """Verify the running service serves the expected leaf certificate."""
        port = self.port if port is None else port
        expected_fp = _cert_der_sha256(expected_cert_pem)
        deadline = time.monotonic() + timeout
        last_error = None
        while time.monotonic() < deadline:
            try:
                ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
                ctx.check_hostname = False
                ctx.verify_mode = ssl.CERT_NONE
                with socket.create_connection((host, port), timeout=2) as sock:
                    with ctx.wrap_socket(sock, server_hostname=self.hostname) as ssock:
                        der = ssock.getpeercert(binary_form=True)
                import hashlib

                actual_fp = hashlib.sha256(der).hexdigest()
                if actual_fp == expected_fp:
                    return True
                last_error = f"served cert sha256 {actual_fp} != expected {expected_fp}"
            except OSError as error:
                last_error = str(error)
            time.sleep(0.2)
        raise RuntimeError(f"Served certificate verification failed on {self.host['name']}: {last_error}")

    def rotate_tls(self, material, verify_served=True):
        """Rotate TLS material in place with SIGHUP reload and rollback on failure."""
        tls = self.root / "tls"
        backup = {}
        for name in ("server.pem", "server-key.pem", "client-ca.pem"):
            path = tls / name
            if path.is_file():
                backup[name] = path.read_bytes()
        previous_ca = backup.get("client-ca.pem")
        try:
            self.install_tls(material, previous_ca=material.get("previous_ca") or None)
            self.reload_trust()
            if verify_served:
                self.verify_served_cert(material["cert"])
        except Exception:
            for name, data in backup.items():
                mode = 0o600 if name.endswith("-key.pem") else 0o644
                atomic(tls / name, data, mode)
            if previous_ca is not None:
                try:
                    self.reload_trust()
                except Exception:
                    pass
            raise

    def cleanup(self):
        keep = (self.state.get("previous") or {}).get("directory")
        snapshots = self.root / "release-snapshots"
        if not snapshots.is_dir():
            return
        for directory in sorted(snapshots.iterdir()):
            if str(directory) == keep:
                continue
            if directory.parent != snapshots or directory.is_symlink():
                raise RuntimeError("Invalid rollback snapshot directory")
            shutil.rmtree(directory)

    def _restore_and_verify(self, previous, old_state):
        try:
            self.stop()
        except Exception:
            pass
        try:
            self.restore_snapshot(previous)
            self.start()
            self.verify_running()
        except Exception as restore_error:
            # Keep drain fence and pending state in place so the host stays unavailable and fenced.
            self.state["pending"] = previous
            self.state["restore_error"] = str(restore_error)
            save(self.state_path, self.state)
            raise RestoreFailed(
                f"Failed to restore previous capture service on {self.host['name']}: {restore_error}"
            ) from restore_error
        self.clear_drain_fence()
        self.state = copy.deepcopy(old_state)
        self.state["previous"] = previous
        self.state.pop("pending", None)
        self.state.pop("pending_release", None)
        self.state.pop("first_install", None)
        self.state.pop("restore_error", None)
        save(self.state_path, self.state)

    def deploy(self, tls_material=None, run_cmd=subprocess.run):
        manifest, _ = self.preflight(run_cmd=run_cmd)
        if self.state.get("pending") or self.state.get("first_install"):
            raise RuntimeError("Interrupted transaction; run rollback before deploying")
        service_bin = self.bin_dir / "capture-service"
        if (
            self.state.get("version") == manifest["version"]
            and service_bin.is_file()
            and digest(service_bin) == digest(self.release / "capture-service")
        ):
            if tls_material and not self._tls_matches(tls_material):
                self.rotate_tls(tls_material)
            if not self._service_active(SERVICE_LABEL):
                self.start()
                self.verify_running()
            self.clear_drain_fence()
            return manifest
        previous = self.snapshot()
        old_state = copy.deepcopy(self.state)
        first_install = previous is None
        self.state["pending"] = previous
        self.state["pending_release"] = str(self.release)
        self.state["first_install"] = first_install
        self.root.mkdir(parents=True, exist_ok=True)
        save(self.state_path, self.state)
        try:
            self.drain()
            self.stop()
            self.write_installation()
            if tls_material:
                self.install_tls(tls_material)
            self.start()
            self.verify_running()
        except BaseException as error:
            if previous:
                self._restore_and_verify(previous, old_state)
                if isinstance(error, Exception):
                    raise RestoredAfterFailure(str(error)) from error
                raise
            # First install: stop and clean up partial install; never claim restore (exit 75).
            try:
                self.stop()
            except Exception:
                pass
            self._remove_partial_first_install()
            self.state = copy.deepcopy(old_state)
            save(self.state_path, self.state)
            if isinstance(error, Exception):
                raise FirstInstallFailed(
                    f"First install failed on {self.host['name']}; nothing to restore; partial install removed: {error}"
                ) from error
            raise
        self.clear_drain_fence()
        self.state = {
            "version": manifest["version"],
            "release": str(self.release),
            "previous": previous,
            "previous_release": old_state.get("release"),
        }
        save(self.state_path, self.state)
        try:
            self.cleanup()
        except Exception as error:
            print(
                f"WARNING: post-deploy cleanup failed on {self.host['name']} "
                f"(deployment succeeded): {error}",
                file=sys.stderr, flush=True,
            )
        return manifest

    def rollback(self):
        if self.state.get("first_install") and not self.state.get("pending"):
            try:
                self.stop()
            except Exception:
                pass
            self._remove_partial_first_install()
            self.state.pop("first_install", None)
            self.state.pop("pending_release", None)
            save(self.state_path, self.state)
            raise FirstInstallFailed(
                f"First install interrupted on {self.host['name']}; nothing to restore; partial install removed"
            )
        record = self.state.get("pending") or self.state.get("previous")
        if not record:
            raise RuntimeError("No previous installation recorded")
        old_state = {
            "version": record.get("version"),
            "release": record.get("release") or self.state.get("previous_release"),
        }
        self._restore_and_verify(record, old_state)

    def recover_pending(self):
        if self.state.get("pending") or self.state.get("first_install"):
            self.rollback()
            return
        if (
            self.pending_release
            and self.state.get("release") == str(self.pending_release)
            and self.state.get("previous")
        ):
            self.rollback()
            return
        if not self._service_active(SERVICE_LABEL):
            self.start()
            self.verify_running()
        self.clear_drain_fence()

    def smoke_capture(self, run_cmd=subprocess.run):
        """Verify helper in GUI domain, agents active, and run a real canary capture."""
        self.verify_running()
        helper = self.bin_dir / "capture-helper"
        report = self.helper_preflight(helper, run_cmd=run_cmd)
        if report["missing"]:
            raise RuntimeError(
                f"Smoke capture-helper preflight failed on {self.host['name']}: "
                + "; ".join(report["missing"])
            )
        canary = self.capture_config.get("canary_capture")
        if not canary:
            raise RuntimeError(
                f"Smoke capture on {self.host['name']} requires canary_capture configuration "
                "(repo, revision, plan_path)"
            )
        tools = self.capture_config.get("tools") or {}
        job_id = f"smoke-{time.time_ns()}"
        plan_path = Path(canary["plan_path"])
        if not plan_path.is_absolute():
            plan_path = self.release / plan_path
        cmd = [
            str(self.bin_dir / "capture-runner"),
            "run-once",
            "--service-root", str(self.root),
            "--job", job_id,
            "--repo", canary["repo"],
            "--revision", canary["revision"],
            "--plan", str(plan_path),
            "--deadline-seconds", str(int(canary.get("deadline_seconds", 600))),
            "--cube", str(self.bin_dir / "cube"),
            "--bazel", tools.get("bazel", "/opt/homebrew/bin/bazel"),
            "--jj", tools.get("jj", "/opt/homebrew/bin/jj"),
            "--capture-helper", str(helper),
            "--capture-team-id", self.team,
        ]
        if canary.get("build_deadline_seconds"):
            cmd += ["--build-deadline-seconds", str(int(canary["build_deadline_seconds"]))]
        result = run_cmd(cmd, capture_output=True, text=True)
        if result.returncode != 0:
            detail = (result.stderr or result.stdout or "").strip()
            raise RuntimeError(
                f"Smoke canary capture failed on {self.host['name']} (exit {result.returncode}): {detail}"
            )
        job_dir = self.root / "jobs" / job_id
        journal_path = job_dir / "ownership.json"
        if not journal_path.is_file():
            raise RuntimeError(f"Smoke canary capture left no journal at {journal_path}")
        journal = load_json(journal_path)
        if journal.get("phase") != "complete":
            raise RuntimeError(
                f"Smoke canary capture cleanup not verified on {self.host['name']} "
                f"(phase={journal.get('phase')!r})"
            )
        output_dir = job_dir / "output"
        pngs = sorted(output_dir.rglob("*.png")) if output_dir.is_dir() else []
        valid_pngs = []
        for png in pngs:
            try:
                with png.open("rb") as stream:
                    if stream.read(len(PNG_SIGNATURE)) == PNG_SIGNATURE:
                        valid_pngs.append(str(png))
            except OSError:
                continue
        if not valid_pngs:
            raise RuntimeError(
                f"Smoke canary capture produced no valid PNG artifact under {output_dir}"
            )
        return {
            "helper": report,
            "job": job_id,
            "artifacts": valid_pngs,
            "phase": "complete",
        }

    # Backwards-compatible alias used by older callers/tests.
    def smoke_helper(self, run_cmd=subprocess.run):
        return self.smoke_capture(run_cmd=run_cmd)


def main():
    if len(sys.argv) > 1 and sys.argv[1] == "unpack":
        if len(sys.argv) != 5:
            raise SystemExit("usage: install.py unpack <archive> <sha256> <destination>")
        unpack(sys.argv[2], sys.argv[3], sys.argv[4])
        print(f"unpacked {sys.argv[4]}", flush=True)
        return
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "command",
        choices=("preflight", "deploy", "rollback", "recover_pending", "drain", "smoke", "rotate-tls"),
    )
    parser.add_argument("release", type=Path)
    parser.add_argument("host")
    parser.add_argument("team")
    parser.add_argument("--pending-release", type=Path, default=None)
    parser.add_argument("--tls-dir", type=Path, default=None)
    args = parser.parse_args()
    capture_config = load_json(args.release / "capture-config.json")
    host = load_json(args.release / "hosts" / args.host / "host.json")
    if host["name"] != args.host:
        raise RuntimeError("Bundled host record does not match requested host")
    expected = "Darwin"
    if (socket.gethostname().split(".")[0] != host["name"] or platform.system() != expected
            or Path.home() != Path(host["home"]) or os.getuid() == 0):
        raise RuntimeError("Wrong host, OS, login user or home directory")
    root = Path(host["home"]) / INSTALL_DIRNAME
    root.mkdir(parents=True, exist_ok=True)
    with (root / ".release.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)

        def interrupted(signum, _frame):
            for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
                signal.signal(sig, signal.SIG_IGN)
            raise RuntimeError(f"Interrupted by signal {signum}; cleaning up interrupted command")

        for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
            signal.signal(sig, interrupted)
        pending_release = args.pending_release.resolve() if args.pending_release else None
        install = Installation(
            args.release.resolve(), host, args.team, capture_config,
            pending_release=pending_release,
        )
        tls_material = None
        if args.tls_dir:
            tls_dir = args.tls_dir
            tls_material = {
                "cert": (tls_dir / "server.pem").read_bytes(),
                "key": (tls_dir / "server-key.pem").read_bytes(),
                "ca": (tls_dir / "client-ca.pem").read_bytes(),
            }
            prev_ca = tls_dir / "previous-ca.pem"
            if prev_ca.is_file():
                tls_material["previous_ca"] = prev_ca.read_bytes()
        try:
            if args.command == "preflight":
                _, report = install.preflight()
                print(json.dumps(report, indent=2), flush=True)
            elif args.command == "deploy":
                install.deploy(tls_material=tls_material)
            elif args.command == "smoke":
                report = install.smoke_capture()
                print(json.dumps(report, indent=2), flush=True)
            elif args.command == "rotate-tls":
                if not tls_material:
                    raise RuntimeError("rotate-tls requires --tls-dir")
                install.rotate_tls(tls_material)
            else:
                getattr(install, args.command)()
        except PreflightFailed as error:
            print(str(error), file=sys.stderr, flush=True)
            sys.exit(PREFLIGHT_EXIT_CODE)
        except RestoredAfterFailure as error:
            print(
                f"{args.command} failed and restored previous capture service "
                f"on {host['name']}: {error}",
                file=sys.stderr, flush=True,
            )
            sys.exit(RESTORED_EXIT_CODE)
        except RestoreFailed as error:
            print(
                f"{args.command} failed and COULD NOT restore previous capture service "
                f"on {host['name']} (host remains fenced): {error}",
                file=sys.stderr, flush=True,
            )
            sys.exit(RESTORE_FAILED_EXIT_CODE)
        except FirstInstallFailed as error:
            print(
                f"{args.command} failed on first install on {host['name']} "
                f"(nothing to restore): {error}",
                file=sys.stderr, flush=True,
            )
            sys.exit(FIRST_INSTALL_FAILED_EXIT_CODE)
        print(f"{args.command} succeeded: {host['name']}", flush=True)


if __name__ == "__main__":
    main()
