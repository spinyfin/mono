"""Shared service-installation primitives for NativeLink and capture-service.

Launchd bootstrap/teardown, atomic writes, and the pinned SSH options used by
the restricted deployment channel. NativeLink keeps drain, scheduler, and
health adapters in install.py / controller.py / health.py.
"""

import hashlib
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import tarfile
import tempfile
import time


def digest(path):
    with Path(path).open("rb") as stream:
        value = hashlib.sha256()
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            value.update(chunk)
        return value.hexdigest()


def verify_files(root, manifest):
    """Validate that root matches manifest['files'] with no symlinks or escapes."""
    root = Path(root)
    expected = manifest["files"]
    if not isinstance(expected, dict):
        raise ValueError("manifest files must be an object")
    actual = {str(p.relative_to(root)) for p in root.rglob("*") if p.is_file()}
    if actual != set(expected) | {"manifest.json"}:
        raise ValueError("Unexpected or missing release files")
    resolved_root = root.resolve()
    for name, checksum in expected.items():
        path = root / name
        if path.is_symlink() or not path.resolve().is_relative_to(resolved_root):
            raise ValueError(f"Unsafe release path: {name}")
        if digest(path) != checksum:
            raise ValueError(f"Checksum mismatch: {name}")
    return manifest


def strict_unpack(archive, checksum, destination, verify_root):
    """Verify archive digest, strictly extract regular files only, then validate."""
    archive = Path(archive)
    destination = Path(destination)
    if digest(archive) != checksum:
        raise ValueError("Archive checksum mismatch")
    destination.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=destination.parent) as temp:
        root = Path(temp)
        resolved_root = root.resolve()
        with tarfile.open(archive) as tar:
            members = tar.getmembers()
            names = set()
            for member in members:
                path = root / member.name
                if (member.name in names or not member.isfile()
                        or not path.resolve().is_relative_to(resolved_root)
                        or Path(member.name).is_absolute()):
                    raise ValueError(f"Unsafe archive member: {member.name}")
                names.add(member.name)
            # Only regular files with validated paths; no links or devices.
            for member in members:
                path = root / member.name
                path.parent.mkdir(parents=True, exist_ok=True)
                with tar.extractfile(member) as src, path.open("wb") as dst:
                    shutil.copyfileobj(src, dst)
                path.chmod(member.mode & 0o755)
        verify_root(root)
        if destination.exists():
            verify_root(destination)
            if destination.is_symlink() or (
                    destination / "manifest.json").read_bytes() != (root / "manifest.json").read_bytes():
                raise ValueError(f"Refusing to overwrite different release {destination}")
            return
        root.rename(destination)


LAUNCHD_POLL_SECONDS = 0.1
# launchd's default ExitTimeOut before escalating SIGTERM to SIGKILL is 20 s.
LAUNCHD_STOP_ATTEMPTS = 300
LAUNCHD_BOOTSTRAP_ATTEMPTS = 100


def run(*args):
    args = tuple(map(str, args))
    proc = subprocess.run(args, check=False, text=True, capture_output=True)
    if proc.returncode != 0:
        detail = (proc.stderr or proc.stdout or "").strip()
        suffix = f": {detail}" if detail else ""
        raise RuntimeError(f"{shlex.join(args)} failed (exit {proc.returncode}){suffix}")
    return (proc.stdout or "").strip()


def atomic(path, data, mode=0o644):
    path = Path(path)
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


def ssh_options(identity, known_hosts):
    """Pinned SSH/SCP options for the restricted fleet deployment channel."""
    return [
        "-o", "BatchMode=yes", "-o", "ConnectTimeout=10",
        "-o", "StrictHostKeyChecking=yes", "-o", "IdentitiesOnly=yes",
        "-o", f"UserKnownHostsFile={known_hosts}", "-i", str(identity),
    ]


def macos_domain(uid=None):
    return f"gui/{os.getuid() if uid is None else uid}"


def macos_target(label, uid=None):
    return f"{macos_domain(uid)}/{label}"


def stop_macos_service(target):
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
            detail = (bootout.stderr or bootout.stdout or "").strip()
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


def start_macos_service(target, plist_path, domain=None, run_cmd=None):
    domain = macos_domain() if domain is None else domain
    run_cmd = run if run_cmd is None else run_cmd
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
        detail = (last_result.stderr or last_result.stdout or "").strip()
        domain_check = subprocess.run(
            ["launchctl", "print", domain], capture_output=True, text=True
        )
        if domain_check.returncode != 0:
            domain_detail = (domain_check.stderr or domain_check.stdout or "").strip()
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
    # NativeLink tests patch install.run; pass that in as run_cmd.
    run_cmd("launchctl", "kickstart", target)
    run_cmd("launchctl", "print", target)
