"""One Mac's capture-service install, rollback, permission preflight and smoke."""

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
import shutil
import signal
import socket
import subprocess
import sys
import tarfile
import tempfile
import time

import service_install
from service_install import atomic, digest, run, save, start_macos_service, stop_macos_service

RESTORED_EXIT_CODE = 75
PREFLIGHT_EXIT_CODE = 77
SERVICE_LABEL = "com.brianduff.capture-service"
WATCHDOG_LABEL = "com.brianduff.capture-watchdog"
HELPER_IDENTIFIER = "com.brianduff.capture-helper"
SERVICE_IDENTIFIER = "com.brianduff.capture-service"
RUNNER_IDENTIFIER = "com.brianduff.capture-runner"
INSTALL_DIRNAME = "capture-service"
BINARIES = ("capture-service", "capture-runner", "capture-helper", "cube")
IDENTIFIERS = {
    "capture-service": SERVICE_IDENTIFIER,
    "capture-runner": RUNNER_IDENTIFIER,
    "capture-helper": HELPER_IDENTIFIER,
}


class RestoredAfterFailure(RuntimeError):
    """Deploy failed, but the previous installation was restored and verified."""


class PreflightFailed(RuntimeError):
    """GUI session or privacy grant is missing; nothing was installed."""


def load_json(path):
    value = json.loads(Path(path).read_text(encoding="utf-8"))
    if not isinstance(value, dict):
        raise ValueError(f"{path} must be a JSON object")
    return value


def verify_release(root):
    root = Path(root)
    manifest = load_json(root / "manifest.json")
    if manifest.get("product") != "capture-service":
        raise ValueError("Release is not a capture-service bundle")
    if manifest.get("platform") != "darwin-arm64":
        raise ValueError("Wrong release platform")
    expected = manifest["files"]
    actual = {str(p.relative_to(root)) for p in root.rglob("*") if p.is_file()}
    if actual != set(expected) | {"manifest.json"}:
        raise ValueError("Unexpected or missing release files")
    for name, checksum in expected.items():
        path = root / name
        if path.is_symlink() or not path.resolve().is_relative_to(root.resolve()):
            raise ValueError(f"Unsafe release path: {name}")
        if digest(path) != checksum:
            raise ValueError(f"Checksum mismatch: {name}")
    return manifest


def unpack(archive, checksum, destination):
    archive = Path(archive)
    destination = Path(destination)
    if digest(archive) != checksum:
        raise ValueError("Archive checksum mismatch")
    destination.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=destination.parent) as temp:
        root = Path(temp)
        with tarfile.open(archive) as tar:
            members = tar.getmembers()
            names = set()
            for member in members:
                path = root / member.name
                if (member.name in names or not member.isfile()
                        or not path.resolve().is_relative_to(root.resolve())
                        or Path(member.name).is_absolute()):
                    raise ValueError(f"Unsafe archive member: {member.name}")
                names.add(member.name)
            for member in members:
                path = root / member.name
                path.parent.mkdir(parents=True, exist_ok=True)
                with tar.extractfile(member) as src, path.open("wb") as dst:
                    shutil.copyfileobj(src, dst)
                path.chmod(member.mode & 0o755)
        verify_release(root)
        if destination.exists():
            verify_release(destination)
            if destination.is_symlink() or (
                    destination / "manifest.json").read_bytes() != (root / "manifest.json").read_bytes():
                raise ValueError(f"Refusing to overwrite different release {destination}")
            return
        root.rename(destination)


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


class Installation:
    def __init__(self, release, host, team, capture_config, pending_release=None):
        self.release = Path(release)
        self.pending_release = Path(pending_release) if pending_release else self.release
        self.host = host
        self.team = team
        self.capture_config = capture_config
        self.root = Path(host["home"]) / INSTALL_DIRNAME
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
        missing = []
        user = pwd.getpwuid(os.getuid()).pw_name
        console = run_cmd(["stat", "-f", "%Su", "/dev/console"], capture_output=True, text=True)
        console_user = (console.stdout or "").strip() if console.returncode == 0 else ""
        if console_user != user:
            missing.append(
                f"console user is {console_user or 'unknown'}, expected {user}"
            )
        domain = service_install.macos_domain()
        printed = run_cmd(["launchctl", "print", domain], capture_output=True, text=True)
        parsed = parse_launchctl_gui(printed.stdout or "")
        if printed.returncode != 0 or not parsed["aqua_session_active"]:
            missing.append(f"Aqua GUI session is not active for {domain}")
        if self.capture_config.get("render", {}).get("require_unlocked", True):
            ioreg = run_cmd(["ioreg", "-n", "Root", "-d1", "-a"], capture_output=True, text=True)
            if ioreg.returncode == 0 and "CGSSessionScreenIsLocked</key><true" in (ioreg.stdout or "").replace("\n", ""):
                missing.append("screen is locked")
        return {
            "console_user": console_user,
            "matches_current_user": console_user == user,
            "aqua_session_active": parsed["aqua_session_active"],
            "missing": missing,
        }

    def helper_preflight(self, helper, run_cmd=subprocess.run):
        """Run the signed helper's preflight. The helper never requests a grant."""
        result = run_cmd([str(helper), "preflight"], capture_output=True, text=True)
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

    def drain(self, timeout_seconds=120, sleep=time.sleep):
        """Wait until no capture job is running. Does not touch NativeLink."""
        if not self._service_active(SERVICE_LABEL):
            return
        deadline = time.monotonic() + timeout_seconds
        busy_path = self.root / "spool" / "busy"
        while time.monotonic() < deadline:
            if not busy_path.exists():
                return
            sleep(0.5)
        raise RuntimeError(f"Timed out draining capture jobs on {self.host['name']}")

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
        config = {
            "hostname": self.hostname,
            "cert": str(self.root / "tls" / "server.pem"),
            "key": str(self.root / "tls" / "server-key.pem"),
            "client_ca": str(self.root / "tls" / "client-ca.pem"),
            "allowed_identities": [self.capture_config["tls"]["client_identity"]],
            "runner": {
                "service_root": str(self.root),
                "runner": str(self.root / "capture-runner"),
                "cube": str(self.root / "cube"),
                "bazel": tools.get("bazel", "/opt/homebrew/bin/bazel"),
                "jj": tools.get("jj", "/opt/homebrew/bin/jj"),
                "metrics_dir": str(self.root / "metrics"),
            },
        }
        atomic(self.root / "config.json", (json.dumps(config, indent=2) + "\n").encode())

    def write_installation(self):
        self.root.mkdir(parents=True, exist_ok=True)
        (self.root / "metrics").mkdir(exist_ok=True)
        (self.root / "tls").mkdir(exist_ok=True)
        for name in BINARIES:
            source = self.release / name
            atomic(self.root / name, source.read_bytes(), 0o755)
            if digest(self.root / name) != digest(source):
                raise RuntimeError(f"Installed checksum mismatch: {name}")
        self.write_plists()
        self.write_service_config()
        self._verify_binaries(self.root)

    def snapshot(self):
        if not (self.root / "capture-service").is_file():
            return None
        directory = self.root / "release-snapshots" / str(time.time_ns())
        directory.mkdir(parents=True)
        files = {}
        for name in (*BINARIES, "config.json"):
            path = self.root / name
            if path.is_file():
                shutil.copy2(path, directory / name)
                files[name] = digest(path)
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
            else:
                mode = 0o755 if name in BINARIES else 0o644
                atomic(self.root / name, path.read_bytes(), mode)
        tls_src = directory / "tls"
        if tls_src.is_dir():
            tls_dst = self.root / "tls"
            if tls_dst.exists():
                shutil.rmtree(tls_dst)
            shutil.copytree(tls_src, tls_dst)

    def install_tls(self, material):
        """Atomically install leaf + CA, keeping the previous leaf for overlap."""
        tls = self.root / "tls"
        tls.mkdir(parents=True, exist_ok=True)
        previous = tls / "server.pem"
        if previous.is_file() and not previous.is_symlink():
            atomic(tls / "previous-server.pem", previous.read_bytes(), 0o644)
        atomic(tls / "server.pem", material["cert"], 0o644)
        atomic(tls / "server-key.pem", material["key"], 0o600)
        atomic(tls / "client-ca.pem", material["ca"], 0o644)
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

    def deploy(self, tls_material=None, run_cmd=subprocess.run):
        manifest, _ = self.preflight(run_cmd=run_cmd)
        if self.state.get("pending"):
            raise RuntimeError("Interrupted transaction; run rollback before deploying")
        if (
            self.state.get("version") == manifest["version"]
            and (self.root / "capture-service").is_file()
            and digest(self.root / "capture-service") == digest(self.release / "capture-service")
        ):
            if not self._service_active(SERVICE_LABEL):
                self.start()
            return manifest
        previous = self.snapshot()
        old_state = copy.deepcopy(self.state)
        self.state["pending"] = previous
        self.state["pending_release"] = str(self.release)
        self.root.mkdir(parents=True, exist_ok=True)
        save(self.state_path, self.state)
        try:
            self.drain()
            self.stop()
            self.write_installation()
            if tls_material:
                self.install_tls(tls_material)
            self.start()
        except BaseException as error:
            if previous:
                self.restore_snapshot(previous)
                try:
                    self.start()
                except Exception:
                    pass
            self.state = copy.deepcopy(old_state)
            self.state["previous"] = previous
            save(self.state_path, self.state)
            if isinstance(error, Exception):
                raise RestoredAfterFailure(str(error)) from error
            raise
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
        record = self.state.get("pending") or self.state.get("previous")
        if not record:
            raise RuntimeError("No previous installation recorded")
        self.stop()
        self.restore_snapshot(record)
        self.start()
        self.state.pop("pending", None)
        self.state.pop("pending_release", None)
        self.state["version"] = record.get("version")
        self.state["release"] = self.state.get("previous_release")
        save(self.state_path, self.state)

    def recover_pending(self):
        if self.state.get("pending"):
            self.rollback()
            return
        if not self._service_active(SERVICE_LABEL):
            self.start()

    def smoke_helper(self, run_cmd=subprocess.run):
        helper = self.root / "capture-helper"
        report = self.helper_preflight(helper, run_cmd=run_cmd)
        if report["missing"]:
            raise RuntimeError(
                f"Smoke capture-helper preflight failed on {self.host['name']}: "
                + "; ".join(report["missing"])
            )
        return report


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
        choices=("preflight", "deploy", "rollback", "recover_pending", "drain", "smoke"),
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
        try:
            if args.command == "preflight":
                _, report = install.preflight()
                print(json.dumps(report, indent=2), flush=True)
            elif args.command == "deploy":
                install.deploy(tls_material=tls_material)
            elif args.command == "smoke":
                install.smoke_helper()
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
        print(f"{args.command} succeeded: {host['name']}", flush=True)


if __name__ == "__main__":
    main()
