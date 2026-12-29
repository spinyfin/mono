"""One host's verified install, rollback and bounded release retention."""

import argparse
import copy
import difflib
import fcntl
import json
import os
from pathlib import Path
import platform
import plistlib
import re
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import urllib.request
import xml.parsers.expat

import developer_tools
import log_service
from bundle import digest, verify
from config import capacity, check_rendered_macos_service, inventory
from health import CLIENT_ENDPOINT, Scheduler
from local_network import check as check_local_network
from macho_uuid import require_distinct, require_uuid
from macos_metadata import verify as verify_macos_metadata

RESTORED_EXIT_CODE = 75
# The worker is deployed and healthy, but is not shown to hold the Developer
# Tools grant. Distinct from RESTORED_EXIT_CODE: nothing is rolled back.
DEVELOPER_TOOLS_EXIT_CODE = 76
MACOS_LABEL = "com.brianduff.nativelink"
VOLUME_PROBE_LABEL = "com.brianduff.nativelink-volume"
LAUNCHD_POLL_SECONDS = 0.1
# launchd's default ExitTimeOut before escalating SIGTERM to SIGKILL is 20 s.
LAUNCHD_STOP_ATTEMPTS = 300
LAUNCHD_BOOTSTRAP_ATTEMPTS = 100


class RestoredAfterFailure(RuntimeError):
    """Deploy failed, but the previous installation was restored and verified."""


def run(*args):
    args = tuple(map(str, args))
    proc = subprocess.run(args, check=False, text=True, capture_output=True)
    if proc.returncode != 0:
        detail = (proc.stderr or proc.stdout).strip()
        suffix = f": {detail}" if detail else ""
        raise RuntimeError(f"{shlex.join(args)} failed (exit {proc.returncode}){suffix}")
    return proc.stdout.strip()


def atomic(path, data, mode=0o644):
    path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as temp:
        temp.write(data)
        temp.flush()
        os.fsync(temp.fileno())
        name = temp.name
    os.chmod(name, mode)
    os.replace(name, path)


def save(path, value):
    atomic(path, (json.dumps(value, indent=2) + "\n").encode())


def update_volume_probe_paths(existing_paths, old_data, new_data, volumes_root=Path("/Volumes")):
    """Replace old_data with new_data in volume-health.json paths and refresh /Volumes roots."""
    vol_parts = volumes_root.parts

    def is_bare_volume_root(path_str):
        parts = Path(path_str).parts
        return len(parts) == len(vol_parts) + 1 and parts[:len(vol_parts)] == vol_parts

    leaf_paths = {
        p for p in existing_paths
        if not is_bare_volume_root(p) and (not old_data or p != old_data)
    }
    if new_data:
        leaf_paths.add(new_data)
    result = set(leaf_paths)
    for p in leaf_paths:
        parts = Path(p).parts
        if len(parts) > len(vol_parts) + 1 and parts[:len(vol_parts)] == vol_parts:
            result.add(str(Path(*parts[:len(vol_parts) + 1])))
    return sorted(result)


class Installation:
    def __init__(self, release, host, team, scheduler, pending_release=None):
        self.release = release
        self.pending_release = pending_release or release
        self.host = host
        self.team = team
        self.scheduler = scheduler
        self.root = Path(host["home"]) / "nativelink"
        self.mac = host["platform"].startswith("darwin")
        self.config = "worker-macos.json5" if self.mac else "worker.json5"
        self.service = (Path(host["home"]) / "Library/LaunchAgents/com.brianduff.nativelink.plist"
                        if self.mac else Path(host["home"]) /
                        ".config/systemd/user/nativelink-worker.service.d/90-release.conf")
        self.state_path = self.root / "release-state.json"
        self.state = json.loads(self.state_path.read_text()) if self.state_path.exists() else {}
        self._bootstrap_baseline = False
        self.volumes_root = Path("/Volumes")
        self.internal_data_path = Path("/System/Volumes/Data")

    def installed_path(self, name):
        if name == "service":
            return self.service
        if self.mac and name == "log-service":
            return log_service.service_path(self.host["home"])
        return self.root / name

    def _has_signed_baseline(self):
        return bool(self.state.get("signed_baseline") or self.state.get("release"))

    def _can_bootstrap(self):
        return self.mac and not self._has_signed_baseline()

    def _verify_active_binary(self, binary):
        if not binary.is_file() or binary.is_symlink():
            raise RuntimeError(f"Active worker binary is missing or not a regular file: {binary}")
        try:
            self.signature(binary)
            return False
        except (subprocess.CalledProcessError, RuntimeError) as error:
            if not self._can_bootstrap():
                raise
            print(
                f"BOOTSTRAP: active Mac binary {binary} on {self.host['name']} failed signature "
                f"verification ({error}); recording unsigned baseline for one-time bootstrap deploy",
                file=sys.stderr, flush=True,
            )
            return True

    def _record_bootstrap_rollback(self, state, record, failed_release):
        state["bootstrap_rollback"] = {
            "restored_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            "failed_release": str(failed_release),
            "snapshot": record["directory"],
            "nativelink_sha256": record["files"]["nativelink"],
            "files": dict(record["files"]),
            "warning": "one-time bootstrap rollback to unsigned baseline",
        }

    def _verify_installed_matches_release(self, release_dir):
        if release_dir.is_symlink() or not release_dir.is_dir():
            raise RuntimeError(f"Invalid committed release directory: {release_dir}")
        manifest = verify(release_dir)
        if self.state.get("version") != manifest["version"]:
            raise RuntimeError(
                f"Installed version {self.state.get('version')!r} does not match "
                f"committed release {manifest['version']!r}"
            )
        binary = self.active_binary()
        if binary != self.root / "nativelink":
            raise RuntimeError(f"Active worker binary does not match installed path: {binary}")
        self.signature(binary)
        if digest(binary) != digest(release_dir / "nativelink"):
            raise RuntimeError("Installed binary checksum does not match committed release")
        files = release_dir / "hosts" / self.host["name"]
        for candidate in sorted(files.iterdir()):
            installed = self.installed_path(candidate.name)
            if not installed.is_file() or installed.is_symlink() or digest(installed) != digest(candidate):
                raise RuntimeError(
                    f"Installed file does not match committed release: {candidate.name}"
                )

    def _verify_bootstrap_rollback_files(self, binary):
        rollback_record = self.state.get("bootstrap_rollback")
        if not rollback_record:
            return
        expected_files = rollback_record.get("files")
        if not expected_files:
            snapshot_dir = rollback_record.get("snapshot")
            for snap in self.state.get("owned_snapshots", []):
                if snap.get("directory") == snapshot_dir and snap.get("files"):
                    expected_files = snap["files"]
                    break
        if expected_files:
            for name, checksum in expected_files.items():
                if name == "nativelink":
                    path = binary
                else:
                    path = self.installed_path(name)
                if not path.is_file() or path.is_symlink() or digest(path) != checksum:
                    raise RuntimeError(
                        f"Installed bootstrap baseline file does not match recorded rollback checksum: {name}"
                    )
        elif rollback_record.get("nativelink_sha256"):
            if digest(binary) != rollback_record["nativelink_sha256"]:
                raise RuntimeError(
                    "Installed bootstrap baseline binary does not match recorded rollback checksum"
                )

    def signature(self, binary):
        if self.mac:
            subprocess.run(["bash", str(self.release / "signer/sign-boss-app.sh"),
                            "verify-tool", str(binary), "com.brianduff.nativelink"],
                           check=True, env={**os.environ, "BOSS_DEVELOPER_TEAM_ID": self.team})

    def active_binary(self):
        if self.mac:
            arguments = plistlib.loads(self.service.read_bytes())["ProgramArguments"]
            binary = Path(arguments[0])
        else:
            value = run("systemctl", "--user", "show", "nativelink-worker.service", "-p", "ExecStart", "--value")
            match = re.search(r"path=([^ ;]+)", value)
            if not match:
                raise RuntimeError("Cannot identify active worker binary")
            binary = Path(match[1])
            argv = re.search(r"argv\[\]=([^;]+)", value)
            if not argv:
                raise RuntimeError("Cannot identify active worker configuration")
            arguments = shlex.split(argv[1].strip())
        if arguments != [str(binary), str(self.root / self.config)]:
            raise RuntimeError("Service runs an unexpected worker configuration")
        if binary.is_symlink() or binary.parent != self.root:
            raise RuntimeError(f"Active binary is outside the NativeLink install directory: {binary}")
        return binary

    def _last_deployed_capacity(self):
        recorded = self.state.get("release")
        if not recorded:
            return None
        files = Path(recorded) / "hosts" / self.host["name"]
        config_path = files / self.config
        if not config_path.is_file() or config_path.is_symlink():
            return None
        if self.mac:
            service_path = files / "service"
            if not service_path.is_file() or service_path.is_symlink():
                return None
            service = service_path.read_bytes()
        else:
            service = b""
        return capacity(self.host, config_path.read_bytes(), service)

    def _prior_capacity(self):
        if self.state.get("release"):
            return self._last_deployed_capacity()
        if "previous_slots" not in self.host and "previous_data" not in self.host:
            return None
        return (
            self.host.get("previous_slots", self.host["slots"]),
            self.host["store_cap"],
            self.host.get("previous_data", self.host["data"]),
        )

    def _is_mount(self, path):
        return os.path.ismount(path)

    def _stat_dev(self, path):
        return Path(path).stat().st_dev

    def _diskutil_info(self, path):
        output = run("diskutil", "info", "-plist", path)
        return plistlib.loads(output.encode())

    def _probe_directory_writable(self, directory):
        fd, name = tempfile.mkstemp(prefix=".nl-write-probe.", dir=directory)
        try:
            os.write(fd, b"ok\n")
            os.fsync(fd)
        finally:
            os.close(fd)
            try:
                os.unlink(name)
            except FileNotFoundError:
                pass

    def verify_data_storage(self, data_path, *, prepare=False):
        """Refuse missing, unmounted, internal-container, case-sensitive or unwritable external volumes."""
        target = Path(data_path)
        if not target.is_absolute() or ".." in target.parts:
            raise RuntimeError(f"Invalid worker data path: {target}")
        if target.is_symlink():
            raise RuntimeError(f"Worker data path must not be a symlink: {target}")
        if not self.mac:
            return
        vol_parts = self.volumes_root.parts
        if target.parts[:len(vol_parts)] != vol_parts:
            return
        if len(target.parts) < len(vol_parts) + 2:
            raise RuntimeError(
                f"External worker data path must be a subdirectory inside a mounted volume: {target}"
            )
        volume = Path(*target.parts[:len(vol_parts) + 1])
        if volume.is_symlink() or not volume.exists() or not volume.is_dir():
            raise RuntimeError(
                f"External worker volume is missing or not a directory (refusing internal fallback): {volume}"
            )
        cur = volume
        for part in target.parts[len(vol_parts) + 1:]:
            cur = cur / part
            if cur.is_symlink():
                raise RuntimeError(f"External worker data path must not traverse symlinks: {cur}")
            if not cur.exists():
                break
        internal_devs = {self._stat_dev(self.volumes_root)}
        if self.volumes_root == Path("/Volumes"):
            internal_devs.add(self._stat_dev(Path("/")))
            if self.internal_data_path.exists():
                internal_devs.add(self._stat_dev(self.internal_data_path))
        if not self._is_mount(volume) or self._stat_dev(volume) in internal_devs:
            raise RuntimeError(
                f"External worker volume is not mounted (refusing internal fallback): {volume}"
            )
        vol_info = self._diskutil_info(volume)
        int_ref = self.internal_data_path if self.internal_data_path.exists() else self.volumes_root
        int_info = self._diskutil_info(int_ref)
        if vol_info.get("MountPoint") != str(volume):
            raise RuntimeError(
                f"External worker volume mount point mismatch for {volume}: {vol_info.get('MountPoint')!r}"
            )
        fs_name = str(vol_info.get("FilesystemName", ""))
        fs_visible = str(vol_info.get("FilesystemUserVisibleName", ""))
        if (vol_info.get("FilesystemType") != "apfs"
                or fs_name != "APFS"
                or vol_info.get("CaseSensitive") is True
                or "case-sensitive" in fs_name.lower()
                or "case-sensitive" in fs_visible.lower()):
            raise RuntimeError(
                f"External worker volume must be case-insensitive APFS: {volume} "
                f"(type={vol_info.get('FilesystemType')!r}, name={fs_name!r})"
            )
        vol_container = vol_info.get("APFSContainerReference")
        int_container = int_info.get("APFSContainerReference")
        if not vol_container or not int_container or vol_container == int_container:
            raise RuntimeError(
                f"External worker volume {volume} shares internal APFS container "
                f"{int_container!r}; refusing internal container volume"
            )
        if vol_info.get("WritableVolume") is False:
            raise RuntimeError(f"External worker volume is read-only: {volume}")
        probe_dir = target
        while not probe_dir.exists():
            probe_dir = probe_dir.parent
        if not probe_dir.is_dir():
            raise RuntimeError(f"External worker data ancestor is not a directory: {probe_dir}")
        st_ro = getattr(os, "ST_RDONLY", 1)
        if os.statvfs(probe_dir).f_flag & st_ro:
            raise RuntimeError(f"External worker volume is mounted read-only: {probe_dir}")
        if not os.access(probe_dir, os.W_OK | os.X_OK):
            raise RuntimeError(f"External worker data path is not writable: {probe_dir}")
        if prepare:
            if not volume.is_dir() or not self._is_mount(volume):
                raise RuntimeError(f"External worker volume unmounted before directory setup: {volume}")
            target.mkdir(parents=True, exist_ok=True)
            self._probe_directory_writable(target)

    def print_config_diff(self):
        files = self.release / "hosts" / self.host["name"]
        for candidate in sorted(files.iterdir()):
            name = candidate.name
            installed = self.installed_path(name)
            old_lines = (installed.read_text().splitlines(keepends=True)
                         if installed.exists() else [])
            new_lines = candidate.read_text().splitlines(keepends=True)
            fromfile = (f"installed:{installed}" if installed.exists()
                        else f"installed:{installed} (missing)")
            diff = list(difflib.unified_diff(
                old_lines, new_lines, fromfile=fromfile, tofile=f"rendered:{name}",
            ))
            if diff:
                print(f"--- preflight config diff on {self.host['name']} ({name})", flush=True)
                print("".join(diff), end="" if diff[-1].endswith("\n") else "\n", flush=True)
            else:
                print(f"preflight config unchanged on {self.host['name']}: {name}", flush=True)

    def preflight(self):
        if self.root.resolve() != self.root:
            raise RuntimeError("NativeLink install directory must not traverse symlinks")
        manifest = verify(self.release)
        if manifest["platform"] != self.host["platform"]:
            raise RuntimeError("Wrong release platform")
        self.signature(self.release / "nativelink")
        actual = capacity(self.host, (self.root / self.config).read_bytes(),
                          self.service.read_bytes() if self.mac else b"")
        expected = (self.host["slots"], self.host["store_cap"], self.host["data"])
        actual_slots, actual_cap, actual_path = actual
        self._installed_slots = actual_slots
        if actual != expected:
            expected_slots, expected_cap, expected_path = expected
            last = self._prior_capacity()
            # A hosts.json slot/cap change is a planned config update when the
            # live worker still matches the last deployed declaration (or, when
            # no release is recorded yet, an explicit previous_slots/previous_data
            # baseline). A store-path migration additionally requires explicit
            # previous_data matching the live path; otherwise a path mismatch or
            # hand-edited live config is rejected as drift.
            path_ok = (
                actual_path == expected_path
                or self.host.get("previous_data") == actual_path
            )
            planned = (
                path_ok
                and last is not None
                and last == actual
                and actual != expected
            )
            if not planned:
                raise RuntimeError(
                    f"Capacity/path drift: installed={actual}, declared={expected}")
            kind = "capacity" if actual_path == expected_path else "data path"
            print(
                f"preflight planned {kind} update on {self.host['name']}: "
                f"installed={actual} -> declared={expected}",
                flush=True,
            )
        self.verify_data_storage(self.host["data"], prepare=False)
        binary = self.active_binary()
        if self.mac and binary != self.root / "nativelink":
            raise RuntimeError("Install the Mac baseline at its stable nativelink path first")
        self._bootstrap_baseline = self._verify_active_binary(binary)
        if self.mac:
            self.ensure_signed_uuid(self._known_unsigned_binaries())
        self.scheduler.worker(self.host, expected_slots=self._installed_slots)
        if not self.mac and not os.access(self.root / "action-sandbox.sh", os.X_OK):
            raise RuntimeError("Linux action sandbox is missing")
        self.print_config_diff()
        if self.mac:
            files = self.release / "hosts" / self.host["name"]
            try:
                check_rendered_macos_service(
                    (files / "service").read_bytes(), (files / self.config).read_text())
            except ValueError as error:
                raise RuntimeError(str(error)) from error
            verify_macos_metadata(self.release / "nativelink")
            check_local_network(self.release / "nativelink", self.host)
        return manifest

    def _known_unsigned_binaries(self):
        paths = []
        seen = set()

        def add(path):
            path = Path(path)
            if not path.is_file() or path.is_symlink():
                return
            resolved = path.resolve()
            if resolved in seen:
                return
            seen.add(resolved)
            paths.append(path)

        if self._bootstrap_baseline:
            add(self.active_binary())
        previous = self.state.get("previous") or {}
        if previous.get("bootstrap") and previous.get("directory"):
            add(Path(previous["directory"]) / "nativelink")
        rollback = self.state.get("bootstrap_rollback") or {}
        if rollback.get("snapshot"):
            add(Path(rollback["snapshot"]) / "nativelink")
        for record in self.state.get("owned_snapshots", []):
            if record.get("bootstrap") and record.get("directory"):
                add(Path(record["directory"]) / "nativelink")
        return paths

    def ensure_signed_uuid(self, unsigned_binaries):
        signed = self.release / "nativelink"
        if unsigned_binaries:
            require_distinct(signed, unsigned_binaries)
        else:
            require_uuid(signed)

    def _macos_domain(self):
        return f"gui/{os.getuid()}"

    def _macos_target(self):
        return f"{self._macos_domain()}/{MACOS_LABEL}"

    def _service_active(self):
        command = (["launchctl", "print", self._macos_target()] if self.mac else
                   ["systemctl", "--user", "is-active", "nativelink-worker.service"])
        return subprocess.run(command, capture_output=True).returncode == 0

    def _ensure_logger_started(self):
        if (self.mac and log_service.uses_logger(self.service.read_bytes())
                and not log_service.is_ready(self.root)):
            log_service.start(self)

    def _ensure_registered_service_started(self):
        if not self._service_active():
            # Recovery may precede the first managed Linux release, whose
            # existing unit can legitimately use a different binary filename.
            self.start(expected_binary=self.active_binary())
        else:
            self._ensure_logger_started()

    def grant_local_network(self):
        if not self.mac:
            raise RuntimeError("Local Network grants apply only to Mac workers")
        manifest = verify(self.release)
        if manifest["platform"] != self.host["platform"]:
            raise RuntimeError("Wrong release platform")
        self.signature(self.release / "nativelink")
        verify_macos_metadata(self.release / "nativelink")
        check_local_network(self.release / "nativelink", self.host, grant=True)

    def verify_developer_tools(self):
        """Fail unless the live worker's own children skip first-run assessment.

        Runs against the registered worker, so after a deploy it measures the
        new binary: this is what shows whether the grant survived the
        replacement. A Mac that cannot be measured fails like one that
        measures badly; only Linux hosts, which have no such grant, skip it.
        """
        if not self.mac:
            return
        try:
            worker = self.scheduler.worker(self.host)
            probe = self.release / "release-probe"
            developer_tools.check(self.host["name"], lambda: subprocess.run(
                [str(probe), "--fresh-executables", str(developer_tools.BATCH), CLIENT_ENDPOINT,
                 self.host["name"], "macos", worker["id"]],
                check=True, timeout=330), sample=developer_tools.sample_ps)
        except developer_tools.DeveloperToolsError:
            raise
        except Exception as error:
            raise developer_tools.MeasurementUnavailable(
                f"Developer Tools check could not run on {self.host['name']}: {error}") from error

    def stop(self):
        if self.mac:
            self._stop_macos_service(self._macos_target())
            if log_service.service_path(self.host["home"]).exists():
                # Drain the pipe only after launchd has stopped all worker writers.
                self._stop_macos_service(f"{self._macos_domain()}/{log_service.LABEL}")
        else:
            run("systemctl", "--user", "stop", "nativelink-worker.service")

    def _stop_macos_service(self, target):
        # A failed bootstrap may leave no loaded job. Check that specific
        # job, not process-name matches or an ignored bootout failure.
        if subprocess.run(["launchctl", "print", target], capture_output=True).returncode != 0:
            return
        bootout = subprocess.run(
            ["launchctl", "bootout", target], capture_output=True, text=True
        )
        if bootout.returncode != 0:
            if subprocess.run(["launchctl", "print", target], capture_output=True).returncode != 0:
                return
            # Exit 36 (EINPROGRESS) means launchd teardown is already underway.
            if bootout.returncode != 36:
                detail = (bootout.stderr or bootout.stdout).strip()
                suffix = f": {detail}" if detail else ""
                raise RuntimeError(
                    f"launchctl bootout {target} failed (exit {bootout.returncode}){suffix}"
                )
        # bootout returns before launchd finishes terminating the process
        # and removing the service record; bootstrapping too early fails
        # with exit status 5 (Input/output error).
        for attempt in range(LAUNCHD_STOP_ATTEMPTS):
            if subprocess.run(["launchctl", "print", target], capture_output=True).returncode != 0:
                return
            if attempt == LAUNCHD_STOP_ATTEMPTS - 1:
                raise RuntimeError(
                    f"Timed out waiting for launchd to unload {target} after bootout"
                )
            time.sleep(LAUNCHD_POLL_SECONDS)

    def _start_macos_service(self, target, plist_path):
        domain = self._macos_domain()
        subprocess.run(["launchctl", "enable", target], capture_output=True, text=True)
        last_result = None
        for attempt in range(LAUNCHD_BOOTSTRAP_ATTEMPTS):
            result = subprocess.run(
                ["launchctl", "bootstrap", domain, str(plist_path)],
                capture_output=True, text=True,
            )
            if result.returncode == 0:
                last_result = None
                break
            last_result = result
            if attempt == LAUNCHD_BOOTSTRAP_ATTEMPTS - 1:
                break
            if subprocess.run(["launchctl", "print", target], capture_output=True).returncode == 0:
                subprocess.run(["launchctl", "bootout", target], capture_output=True, text=True)
            time.sleep(LAUNCHD_POLL_SECONDS)
        if last_result is not None:
            detail = (last_result.stderr or last_result.stdout).strip()
            domain_check = subprocess.run(
                ["launchctl", "print", domain], capture_output=True, text=True
            )
            if domain_check.returncode != 0:
                domain_detail = (domain_check.stderr or domain_check.stdout).strip()
                raise RuntimeError(
                    f"launchctl bootstrap {domain} {plist_path} failed "
                    f"(exit {last_result.returncode}): {detail or 'no output'}; "
                    f"domain {domain} is unavailable "
                    f"(exit {domain_check.returncode}: {domain_detail or 'no active GUI login session'})"
                )
            suffix = f": {detail}" if detail else ""
            raise RuntimeError(
                f"launchctl bootstrap {domain} {plist_path} failed "
                f"(exit {last_result.returncode}){suffix}"
            )
        # A RunAtLoad job may remain a pending speculative launch on an idle Mac over SSH.
        run("launchctl", "kickstart", target)
        run("launchctl", "print", target)

    def start(self, expected_binary=None):
        if self.mac:
            plist = plistlib.loads(self.service.read_bytes())
            live_data = (plist.get("EnvironmentVariables") or {}).get(
                "NL_WORKER_DATA", self.host["data"]
            )
            self.verify_data_storage(live_data, prepare=True)
            log_service.start(self)
            for key in ("StandardOutPath", "StandardErrorPath"):
                log_path = plist.get(key)
                if isinstance(log_path, str) and log_path.startswith("/"):
                    Path(log_path).parent.mkdir(parents=True, exist_ok=True)
            self._start_macos_service(self._macos_target(), self.service)
        else:
            run("systemctl", "--user", "daemon-reload")
            run("systemctl", "--user", "start", "nativelink-worker.service")
        if self.active_binary() != (expected_binary or self.root / "nativelink"):
            raise RuntimeError("Service override prevented activating the installed worker")

    def _check_volume_probe(self, required_paths, port=9111):
        request = urllib.request.Request(f"http://127.0.0.1:{port}/check", data=b"")
        for attempt in range(LAUNCHD_BOOTSTRAP_ATTEMPTS):
            try:
                with urllib.request.urlopen(request, timeout=7) as response:
                    health = json.load(response)
                break
            except OSError as error:
                if attempt == LAUNCHD_BOOTSTRAP_ATTEMPTS - 1:
                    raise RuntimeError(
                        f"Volume probe on {self.host['name']} did not answer /check: {error}"
                    ) from error
                time.sleep(LAUNCHD_POLL_SECONDS)
        if health.get("ok"):
            return
        # Only the data path being activated decides the outcome. A stalled
        # drive being migrated away from, or a missing cache directory, must
        # not fail a rollout or block a restore.
        rows = health.get("paths") or []
        up = {row.get("path") for row in rows if row.get("up")}
        down = sorted(set(required_paths) - up)
        if not health.get("fresh") or down:
            raise RuntimeError(
                f"Volume probe on {self.host['name']} did not report "
                f"{', '.join(down or sorted(required_paths))} healthy: {health}"
            )
        others = sorted(str(row.get("path")) for row in rows if not row.get("up"))
        print(f"WARNING: volume probe on {self.host['name']} reports other unhealthy paths: "
              f"{', '.join(others) or health}", file=sys.stderr, flush=True)

    def _sync_volume_probe(self, old_data, new_data, *, recovering=False):
        if not self.mac:
            return
        home = Path(self.host["home"])
        config_path = home / ".local/lib/nativelink-volume/volume-health.json"
        plist_path = home / f"Library/LaunchAgents/{VOLUME_PROBE_LABEL}.plist"
        external = bool(new_data) and Path(new_data).is_relative_to(self.volumes_root)
        missing = [str(path) for path in (config_path, plist_path)
                   if not path.is_file() or path.is_symlink()]
        if missing:
            message = (f"Volume probe on {self.host['name']} is not installed: "
                       f"{', '.join(missing)} is missing or a symlink; "
                       "run install-volume-probe.py on the host")
            if recovering:
                print(f"WARNING: {message}", file=sys.stderr, flush=True)
            elif external:
                raise RuntimeError(message)
            return
        probe_cfg = json.loads(config_path.read_text())
        current_paths = list(probe_cfg.get("paths") or [])
        updated_paths = update_volume_probe_paths(
            current_paths, old_data, new_data, volumes_root=self.volumes_root
        )
        if updated_paths == current_paths:
            return
        probe_cfg["paths"] = updated_paths
        save(config_path, probe_cfg)
        target = f"{self._macos_domain()}/{VOLUME_PROBE_LABEL}"
        self._stop_macos_service(target)
        self._start_macos_service(target, plist_path)
        required = [new_data]
        # A restore needs only the data path itself; activating an external
        # path also needs its volume root.
        if external and not recovering:
            depth = len(self.volumes_root.parts) + 1
            required.append(str(Path(*Path(new_data).parts[:depth])))
        self._check_volume_probe(required, int(probe_cfg.get("port", 9111)))

    def snapshot(self, bootstrap=False):
        directory = self.root / "release-snapshots" / str(time.time_ns())
        directory.mkdir(parents=True)
        binary = self.active_binary()
        live_data = self._live_capacity()[2]
        shutil.copy2(binary, directory / "nativelink")
        shutil.copy2(self.root / self.config, directory / self.config)
        if self.mac:
            shutil.copy2(self.root / "action-env.sh", directory / "action-env.sh")
            shutil.copy2(self.service, directory / "service")
            if log_service.uses_logger(self.service.read_bytes()):
                for name in log_service.FILES:
                    shutil.copy2(self.installed_path(name), directory / name)
        else:
            # Restore through a final ExecStart drop-in, leaving all existing
            # host resource limits and service settings intact.
            home = self.host["home"]
            (directory / "service").write_text(
                f"[Service]\nExecStart=\nExecStart={home}/nativelink/nativelink {home}/nativelink/{self.config}\n")
        record = {"directory": str(directory), "data": live_data,
                  "version": self.state.get("version", "imported"),
                  "files": {p.name: digest(p) for p in directory.iterdir()}}
        if bootstrap:
            record["bootstrap"] = True
        return record, binary

    def check_snapshot(self, record, allow_bootstrap=False):
        directory = Path(record["directory"])
        if (directory.parent != self.root / "release-snapshots" or directory.is_symlink()
                or directory.resolve() != directory or not directory.is_dir()):
            raise RuntimeError("Invalid rollback snapshot directory")
        expected = {"nativelink", "service", self.config}
        if self.mac:
            expected.add("action-env.sh")
            if log_service.uses_logger((directory / "service").read_bytes()):
                expected.update(log_service.FILES)
        if set(record["files"]) != expected or {p.name for p in directory.iterdir()} != expected:
            raise RuntimeError("Incomplete or unexpected rollback snapshot files")
        for name, checksum in record["files"].items():
            if digest(directory / name) != checksum or (directory / name).is_symlink():
                raise RuntimeError(f"Rollback snapshot checksum mismatch: {name}")
        if record.get("bootstrap"):
            if not allow_bootstrap:
                raise RuntimeError("Bootstrap rollback to unsigned baseline is not permitted")
        else:
            self.signature(directory / "nativelink")
        return directory

    def write_installation(self, directory, verify_signature=True):
        if verify_signature:
            self.signature(directory / "nativelink")
        if self.mac and log_service.uses_logger((directory / "service").read_bytes()):
            # Establish the pipe before publishing either plist: even a reboot
            # mid-install must not let launchd create a regular file in its place.
            log_service.prepare(directory)
        for name in ("nativelink", self.config, "action-env.sh"):
            path = directory / name
            if path.exists():
                atomic(self.root / name, path.read_bytes(), 0o755 if name != self.config else 0o644)
                if digest(self.root / name) != digest(path):
                    raise RuntimeError(f"Installed checksum mismatch: {name}")
        if self.mac:
            for name in log_service.FILES:
                path = directory / name
                destination = self.installed_path(name)
                if path.exists():
                    atomic(destination, path.read_bytes())
                    if digest(destination) != digest(path):
                        raise RuntimeError(f"Installed checksum mismatch: {name}")
                else:
                    destination.unlink(missing_ok=True)
            if not log_service.uses_logger((directory / "service").read_bytes()):
                log_service.remove_endpoint(self.host["home"])
        atomic(self.service, (directory / "service").read_bytes())
        if digest(self.service) != digest(directory / "service"):
            raise RuntimeError("Installed service checksum mismatch")
        if verify_signature:
            self.signature(self.root / "nativelink")

    def _record_owned(self, state, snapshot=None, release=None):
        snapshots = list(state.get("owned_snapshots", []))
        if snapshot and all(s["directory"] != snapshot["directory"] for s in snapshots):
            snapshots.append(snapshot)
        state["owned_snapshots"] = snapshots
        releases = list(state.get("owned_releases", []))
        if release and str(release) not in releases:
            releases.append(str(release))
        state["owned_releases"] = sorted(releases)

    def recovery_probe(self, target_release=None):
        if target_release:
            candidate = Path(target_release)
            try:
                if (candidate.parent == self.root / "releases"
                        and not candidate.is_symlink()
                        and candidate.exists()
                        and candidate.resolve() == candidate):
                    verify(candidate)
                    probe = candidate / "release-probe"
                    if probe.is_file() and not probe.is_symlink():
                        return probe
            except (OSError, ValueError, KeyError):
                pass
        return self.release / "release-probe"

    def _snapshot_capacity(self, snapshot):
        directory = Path(snapshot["directory"])
        service = (directory / "service").read_bytes() if self.mac else b""
        return capacity(self.host, (directory / self.config).read_bytes(), service)

    def _snapshot_slots(self, snapshot):
        return self._snapshot_capacity(snapshot)[0]

    def _live_capacity(self):
        return capacity(self.host, (self.root / self.config).read_bytes(),
                        self.service.read_bytes() if self.mac else b"")

    def _live_slots(self):
        return self._live_capacity()[0]

    def recover(self, snapshot, probe_release=None):
        is_bootstrap = bool(snapshot.get("bootstrap")) and self._can_bootstrap()
        directory = self.check_snapshot(snapshot, allow_bootstrap=is_bootstrap)
        if is_bootstrap:
            print(
                f"WARNING: ONE-TIME BOOTSTRAP ROLLBACK on {self.host['name']}: "
                f"restoring unsigned/ad-hoc baseline from {directory} "
                f"(sha256={snapshot['files']['nativelink']}) without signature verification",
                file=sys.stderr, flush=True,
            )
        restored_slots, _restored_cap, restored_data = self._snapshot_capacity(snapshot)
        # Drain the candidate if it registered. Under `rollback --release
        # <known-good>`, both self.host and the snapshot carry the older count
        # while the running candidate may report its live installed count.
        pending_slots = {self.host["slots"], restored_slots}
        prior_live_data = self.host["data"]
        try:
            live_slots, _live_cap, prior_live_data = self._live_capacity()
            pending_slots.add(live_slots)
        except (OSError, ValueError, KeyError, xml.parsers.expat.ExpatError):
            pass
        pending_slots = tuple(sorted(pending_slots))
        old_id = ""
        try:
            worker = self.scheduler.worker(self.host, expected_slots=pending_slots)
            old_id = worker["id"]
            if not worker["is_draining"]:
                self.scheduler.drain(self.host, expected_slots=pending_slots)
        except (RuntimeError, OSError) as error:
            print(f"Recovery after scheduler failure: {error}", flush=True)
        self.stop()
        self.write_installation(directory, verify_signature=not is_bootstrap)
        self.start()
        self._sync_volume_probe(prior_live_data, restored_data, recovering=True)
        self.scheduler.healthy(
            self.host, self.recovery_probe(probe_release), old_id,
            expected_slots=restored_slots)

    def deploy(self):
        manifest = self.preflight()
        if self.state.get("pending"):
            raise RuntimeError("Interrupted transaction; run rollback before deploying")
        files = self.release / "hosts" / self.host["name"]
        installed = {name: self.installed_path(name)
                     for name in (p.name for p in files.iterdir())}
        if (self.state.get("version") == manifest["version"]
                and digest(self.root / "nativelink") == digest(self.release / "nativelink")
                and all(path.exists() and digest(path) == digest(files / name)
                        for name, path in installed.items())):
            self._ensure_logger_started()
            self._sync_volume_probe(self.host.get("previous_data"), self.host["data"])
            self.scheduler.healthy(self.host, self.release / "release-probe", "")
            return
        previous, binary = self.snapshot(bootstrap=self._bootstrap_baseline)
        old_state = copy.deepcopy(self.state)
        self.state["pending"] = previous
        self.state["pending_release"] = str(self.release)
        save(self.state_path, self.state)
        try:
            old_id = self.scheduler.drain(self.host, expected_slots=self._installed_slots)
        except BaseException as error:
            try:
                worker = self.scheduler.worker(self.host, expected_slots=self._installed_slots)
                released = not worker["is_draining"] and not worker.get("is_paused", False)
            except (RuntimeError, OSError):
                released = False
            if released:
                self.state = old_state
                save(self.state_path, self.state)
                shutil.rmtree(self.check_snapshot(previous, allow_bootstrap=bool(previous.get("bootstrap"))))
                if isinstance(error, Exception):
                    raise RestoredAfterFailure(str(error)) from error
            raise
        try:
            self.stop()
            with tempfile.TemporaryDirectory(dir=self.root) as temp:
                staged = Path(temp)
                for path in (self.release / "hosts" / self.host["name"]).iterdir():
                    shutil.copy2(path, staged / path.name)
                shutil.copy2(self.release / "nativelink", staged / "nativelink")
                self.write_installation(staged)
            self.start()
            self._sync_volume_probe(previous["data"], self.host["data"])
            self.scheduler.healthy(self.host, self.release / "release-probe", old_id)
        except BaseException as error:
            self.recover(previous, probe_release=old_state.get("release"))
            self.state = copy.deepcopy(old_state)
            self._record_owned(self.state, snapshot=previous, release=self.release)
            if previous.get("bootstrap"):
                self._record_bootstrap_rollback(self.state, previous, self.release)
            save(self.state_path, self.state)
            if isinstance(error, Exception):
                raise RestoredAfterFailure(str(error)) from error
            raise
        is_bootstrap = bool(previous.get("bootstrap"))
        self.state = {"version": manifest["version"], "release": str(self.release),
                      "signed_baseline": True,
                      "previous_release": None if is_bootstrap else old_state.get("release"),
                      "previous": None if is_bootstrap else previous,
                      "owned_snapshots": list(old_state.get("owned_snapshots", [])),
                      "owned_releases": list(old_state.get("owned_releases", [])),
                      "superseded_binaries": list(old_state.get("superseded_binaries", []))}
        if "bootstrap_rollback" in old_state:
            self.state["bootstrap_rollback"] = copy.deepcopy(old_state["bootstrap_rollback"])
        self._record_owned(self.state, snapshot=previous, release=self.release)
        if binary != self.root / "nativelink":
            self.state["superseded_binaries"].append({"path": str(binary), "sha256": digest(binary)})
        save(self.state_path, self.state)
        try:
            self.cleanup()
        except Exception as error:
            print(f"WARNING: post-deploy cleanup failed on {self.host['name']} "
                  f"(deployment succeeded): {error}", file=sys.stderr, flush=True)

    def rollback(self):
        verify(self.release)
        was_pending = bool(self.state.get("pending"))
        record = self.state.get("pending") or self.state.get("previous")
        if not record:
            raise RuntimeError("No previous installation recorded")
        is_bootstrap = bool(record.get("bootstrap")) and was_pending and self._can_bootstrap()
        self.check_snapshot(record, allow_bootstrap=is_bootstrap)
        probe_release = (self.state.get("release") if was_pending
                         else self.state.get("previous_release"))
        self.recover(record, probe_release=probe_release)
        self.state.pop("pending", None)
        pending_release = self.state.pop("pending_release", None)
        self.state["version"] = record["version"]
        if was_pending:
            self._record_owned(self.state, snapshot=record,
                               release=pending_release or self.pending_release)
            if is_bootstrap:
                self._record_bootstrap_rollback(
                    self.state, record, pending_release or self.pending_release)
        else:
            self.state["release"] = self.state.get("previous_release")
        # Keep the same previous snapshot: repeating an explicit rollback
        # restores the same saved version and never toggles to the candidate.
        save(self.state_path, self.state)

    def recover_pending(self):
        manifest = verify(self.release)
        committed_candidate = (
            self.state.get("release") == str(self.pending_release)
            or (self.pending_release == self.release
                and self.state.get("version") == manifest["version"])
        )
        if self.state.get("pending"):
            self.rollback()
        elif committed_candidate:
            if self.state.get("previous"):
                self.rollback()
            else:
                committed_release = (
                    Path(self.state["release"]) if self.state.get("release") else self.release
                )
                self._verify_installed_matches_release(committed_release)
                self._ensure_registered_service_started()
                self.scheduler.healthy(
                    self.host, self.recovery_probe(str(committed_release)), "",
                    expected_slots=self._live_slots(),
                )
                print(
                    f"recover_pending on {self.host['name']}: committed bootstrap release "
                    f"{self.state.get('version')} is signed and healthy with no previous "
                    f"snapshot to restore; clearing pending fence without rollback",
                    file=sys.stderr, flush=True,
                )
        else:
            # The controller may lose the SSH connection before this host
            # reaches its snapshot, or after it has already restored safely.
            # Prove the unchanged baseline is healthy instead of requiring a
            # snapshot that could not have been created yet.
            binary = self.active_binary()
            try:
                self.signature(binary)
            except (subprocess.CalledProcessError, RuntimeError):
                if not self._can_bootstrap():
                    raise
                self._verify_bootstrap_rollback_files(binary)
                if self.state.get("bootstrap_rollback"):
                    print(
                        f"WARNING: recover_pending on {self.host['name']} verified unsigned/ad-hoc "
                        f"baseline {binary} against recorded bootstrap rollback checksums",
                        file=sys.stderr, flush=True,
                    )
                else:
                    print(
                        f"WARNING: recover_pending on {self.host['name']} found unsigned/ad-hoc "
                        f"baseline {binary} before snapshot creation",
                        file=sys.stderr, flush=True,
                    )
            self._ensure_registered_service_started()
            self.scheduler.healthy(
                self.host, self.recovery_probe(self.state.get("release")), "",
                expected_slots=self._live_slots())

    def cleanup(self):
        keep = (self.state.get("previous") or {}).get("directory")
        for record in list(self.state.get("owned_snapshots", [])):
            if record["directory"] == keep:
                continue
            directory = Path(record["directory"])
            if directory.parent != self.root / "release-snapshots" or directory.is_symlink():
                raise RuntimeError("Invalid rollback snapshot directory")
            if directory.exists():
                directory = self.check_snapshot(record, allow_bootstrap=bool(record.get("bootstrap")))
                self.cleanup_store(record["data"])
                shutil.rmtree(directory)
            self.state["owned_snapshots"] = [
                s for s in self.state.get("owned_snapshots", [])
                if s["directory"] != record["directory"]
            ]
            save(self.state_path, self.state)
        for record in list(self.state.get("superseded_binaries", [])):
            path = Path(record["path"])
            if path.parent != self.root or path.is_symlink() or path.name == "nativelink":
                raise RuntimeError("Unsafe superseded binary path")
            if path.exists():
                if digest(path) != record["sha256"]:
                    raise RuntimeError(f"Superseded binary changed since deployment: {path}")
                path.unlink()
            self.state["superseded_binaries"] = [
                b for b in self.state.get("superseded_binaries", [])
                if b["path"] != record["path"]
            ]
            save(self.state_path, self.state)
        keep_releases = {self.state.get("release"), self.state.get("previous_release")}
        for name in sorted(set(self.state.get("owned_releases", []))):
            if name in keep_releases:
                continue
            path = Path(name)
            if (path.parent != self.root / "releases" or path.is_symlink()
                    or (path.exists() and path.resolve() != path)):
                raise RuntimeError("Unsafe retired release path")
            if path.exists():
                verify(path)
                shutil.rmtree(path)
            self.state["owned_releases"] = sorted(
                r for r in set(self.state.get("owned_releases", [])) if r != name
            )
            save(self.state_path, self.state)

    def cleanup_store(self, name):
        # Only paths captured from an installation this deploy replaced are
        # eligible. Current, rollback and declared previous_data stores are retained.
        prev_data = (self.state.get("previous") or {}).get("data")
        if name in {self.host["data"], prev_data, self.host.get("previous_data")}:
            return
        path = Path(name)
        allowed = {
            self.root,
            Path(self.host["home"]) / "nativelink-data",
            Path("/mnt/ssd/nativelink-linux-worker"),
            self.volumes_root / "build-storage/nativelink",
            self.volumes_root / "ssd/nativelink",
        }
        if path.parent not in allowed or path.resolve() != path or not path.name.startswith(("v", "worker-v")):
            raise RuntimeError(f"Unsafe retired store path: {path}")
        vol_parts = self.volumes_root.parts
        if self.mac and path.parts[:len(vol_parts)] == vol_parts:
            volume = Path(*path.parts[:len(vol_parts) + 1])
            if not volume.is_dir() or not self._is_mount(volume):
                return
        if path.exists():
            shutil.rmtree(path)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", choices=("preflight", "deploy", "rollback", "recover_pending",
                                           "grant_local_network", "check_developer_tools"))
    parser.add_argument("release", type=Path)
    parser.add_argument("host")
    parser.add_argument("team")
    parser.add_argument("--admin", default="http://127.0.0.1:19781")
    parser.add_argument("--pending-release", type=Path, default=None)
    args = parser.parse_args()
    host = next(h for h in inventory(args.release / "hosts.json")["hosts"] if h["name"] == args.host)
    expected = "Darwin" if host["platform"].startswith("darwin") else "Linux"
    if (socket.gethostname().split(".")[0] != host["name"] or platform.system() != expected
            or Path.home() != Path(host["home"]) or os.getuid() == 0):
        raise RuntimeError("Wrong host, OS, login user or home directory")
    os.environ.setdefault("XDG_RUNTIME_DIR", f"/run/user/{os.getuid()}")
    root = Path(host["home"]) / "nativelink"
    with (root / ".release.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        def interrupted(signum, _frame):
            # Ignore further termination while cleaning up the interrupted command.
            for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
                signal.signal(sig, signal.SIG_IGN)
            raise RuntimeError(f"Interrupted by signal {signum}; cleaning up interrupted command")
        for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
            signal.signal(sig, interrupted)
        pending_release = args.pending_release.resolve() if args.pending_release else None
        install = Installation(args.release.resolve(), host, args.team, Scheduler(args.admin),
                               pending_release=pending_release)
        try:
            if args.command == "check_developer_tools":
                install.verify_developer_tools()
            else:
                getattr(install, args.command)()
                if args.command == "deploy":
                    # After the deploy has committed, so a missing grant
                    # reports loudly without rolling back a healthy worker.
                    install.verify_developer_tools()
        except developer_tools.DeveloperToolsError as error:
            print(f"DEVELOPER TOOLS CHECK FAILED on {host['name']}: {error}",
                  file=sys.stderr, flush=True)
            sys.exit(DEVELOPER_TOOLS_EXIT_CODE)
        except RestoredAfterFailure as error:
            print(f"{args.command} failed and restored previous worker on {host['name']}: {error}",
                  file=sys.stderr, flush=True)
            sys.exit(RESTORED_EXIT_CODE)
        print(f"{args.command} succeeded: {host['name']}", flush=True)


if __name__ == "__main__":
    main()
