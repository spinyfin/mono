"""Check and provision macOS disk/removable-volume TCC access for the signed worker."""

import json
import os
from pathlib import Path
import plistlib
import re
import shlex
import shutil
import signal
import socket
import subprocess
import tempfile
import textwrap
import time
import uuid

from health import Scheduler


IDENTIFIER = "com.brianduff.nativelink"


class VolumeAccessDenied(RuntimeError):
    """The signed worker lacks a verified macOS disk or removable-volume TCC grant."""


def launchctl(*args):
    return subprocess.run(["/bin/launchctl", *args], text=True, capture_output=True)


def require(result):
    if result.returncode:
        detail = (result.stderr or result.stdout).strip()
        raise RuntimeError(f"{' '.join(map(str, result.args))}: {detail}")
    return result.stdout


def external_volumes():
    """Return mounted /Volumes/* roots backed by external disks without touching /Volumes."""
    result = subprocess.run(
        ["/usr/sbin/diskutil", "list", "-plist", "external"],
        capture_output=True,
    )
    if result.returncode != 0:
        detail = (result.stderr or result.stdout).decode("utf-8", errors="replace").strip()
        raise RuntimeError(f"diskutil list -plist external failed: {detail}")
    try:
        payload = plistlib.loads(result.stdout)
    except Exception as error:
        raise RuntimeError(f"Cannot parse diskutil external volume plist: {error}") from error
    if not isinstance(payload, dict):
        raise RuntimeError("Unexpected diskutil external volume plist structure")
    mounts = set()
    for disk in payload.get("AllDisksAndPartitions", []):
        if not isinstance(disk, dict):
            continue
        entries = [disk, *disk.get("Partitions", []), *disk.get("APFSVolumes", [])]
        for entry in entries:
            if not isinstance(entry, dict):
                continue
            mount = entry.get("MountPoint")
            if isinstance(mount, str) and mount.startswith("/Volumes/") and len(Path(mount).parts) == 3:
                mounts.add(mount.rstrip("/"))
    return sorted(mounts)


def designated_requirement(binary):
    result = subprocess.run(
        ["/usr/bin/codesign", "-d", "-r-", str(binary)],
        text=True,
        capture_output=True,
    )
    if result.returncode != 0:
        detail = (result.stderr or result.stdout).strip()
        raise RuntimeError(f"Cannot read designated requirement of {binary}: {detail}")
    combined = f"{result.stdout}\n{result.stderr}"
    match = re.search(r"^designated =>\s*(.+)$", combined, re.MULTILINE)
    if not match:
        raise RuntimeError(f"No designated requirement found on {binary}")
    return match[1].strip()


def verify_designated_requirements(installed_binary, candidate_binary, team, signer):
    """Require both the installed path and staged candidate to carry the exact signed identity.

    macOS TCC keys standalone-executable disk grants (Full Disk Access and
    Removable Volumes) to the executable's absolute path plus its designated
    requirement. An unsigned/ad-hoc binary at ~/nativelink/nativelink cannot
    hold a grant that survives replacing it with the signed candidate.
    """
    installed = Path(installed_binary)
    candidate = Path(candidate_binary)
    signer = Path(signer)
    if not installed.is_file() or installed.is_symlink():
        raise VolumeAccessDenied(
            f"Active Mac worker binary is missing or not a regular file: {installed}"
        )
    if not candidate.is_file() or candidate.is_symlink():
        raise RuntimeError(f"Staged Mac worker binary is missing or not a regular file: {candidate}")
    env = {**os.environ, "BOSS_DEVELOPER_TEAM_ID": team}
    installed_check = subprocess.run(
        ["bash", str(signer), "verify-tool", str(installed), IDENTIFIER],
        text=True,
        capture_output=True,
        env=env,
    )
    if installed_check.returncode != 0:
        detail = (installed_check.stderr or installed_check.stdout).strip()
        raise VolumeAccessDenied(
            f"Installed Mac worker {installed} is not Developer ID-signed as {IDENTIFIER} "
            f"(team {team}): {detail}. macOS TCC keys standalone-executable disk grants to "
            f"{installed} plus its designated requirement, so an ad-hoc/unsigned baseline "
            "cannot hold a grant across signed upgrades. Drain and boot out the unsigned "
            "worker, install the signed binary with install-macos-worker.sh, and run "
            "grant-volume-access."
        )
    require(
        subprocess.run(
            ["bash", str(signer), "verify-tool", str(candidate), IDENTIFIER],
            text=True,
            capture_output=True,
            env=env,
        )
    )
    installed_req = designated_requirement(installed)
    candidate_req = designated_requirement(candidate)
    if installed_req != candidate_req:
        raise VolumeAccessDenied(
            f"Designated requirement mismatch between installed {installed} ({installed_req}) "
            f"and candidate {candidate} ({candidate_req}); TCC disk grants would not carry over."
        )
    return installed_req


def _reserve_ports(count):
    sockets = []
    try:
        for _ in range(count):
            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sock.bind(("127.0.0.1", 0))
            sockets.append(sock)
        return [sock.getsockname()[1] for sock in sockets]
    finally:
        for sock in sockets:
            sock.close()


def _probe_config(directory, host_name, ports, entrypoint):
    client_port, worker_port, admin_port = ports
    return {
        "stores": [
            {
                "name": "CAS_MAIN_STORE",
                "filesystem": {
                    "content_path": str(directory / "cas-content"),
                    "temp_path": str(directory / "cas-tmp"),
                    "eviction_policy": {"max_bytes": 100000000},
                },
            },
            {
                "name": "AC_MAIN_STORE",
                "filesystem": {
                    "content_path": str(directory / "ac-content"),
                    "temp_path": str(directory / "ac-tmp"),
                    "eviction_policy": {"max_bytes": 100000000},
                },
            },
            {
                "name": "WORKER_FAST_SLOW_STORE",
                "fast_slow": {
                    "fast": {
                        "filesystem": {
                            "content_path": str(directory / "worker-content"),
                            "temp_path": str(directory / "worker-tmp"),
                            "eviction_policy": {"max_bytes": 100000000},
                        },
                    },
                    "fast_direction": "get",
                    "slow": {"ref_store": {"name": "CAS_MAIN_STORE"}},
                },
            },
        ],
        "schedulers": [
            {
                "name": "MAIN_SCHEDULER",
                "simple": {
                    "supported_platform_properties": {
                        "cpu_count": "minimum",
                        "OSFamily": "exact",
                        "container-image": "priority",
                    },
                },
            },
        ],
        "workers": [
            {
                "local": {
                    "name": f"{host_name}-tcc-",
                    "worker_api_endpoint": {
                        "uri": f"grpc://127.0.0.1:{worker_port}",
                        "timeout": 5,
                    },
                    "cas_fast_slow_store": "WORKER_FAST_SLOW_STORE",
                    "upload_action_result": {"ac_store": "AC_MAIN_STORE"},
                    "work_directory": str(directory / "work"),
                    "entrypoint": str(entrypoint),
                    "max_inflight_tasks": 1,
                    "platform_properties": {
                        "cpu_count": {"values": ["1"]},
                        "OSFamily": {"values": ["macos"]},
                        "container-image": {"values": [""]},
                        "worker-host": {"values": [host_name]},
                    },
                },
            },
        ],
        "servers": [
            {
                "name": "public",
                "listener": {"http": {"socket_address": f"127.0.0.1:{client_port}"}},
                "services": {
                    "cas": [{"cas_store": "CAS_MAIN_STORE"}],
                    "ac": [{"ac_store": "AC_MAIN_STORE"}],
                    "bytestream": [{"cas_store": "CAS_MAIN_STORE"}],
                    "execution": [{"cas_store": "CAS_MAIN_STORE", "scheduler": "MAIN_SCHEDULER"}],
                    "capabilities": [
                        {
                            "remote_execution": {"scheduler": "MAIN_SCHEDULER"},
                            "remote_cache_compression": True,
                        }
                    ],
                    "health": {},
                },
            },
            {
                "name": "worker_api",
                "listener": {"http": {"socket_address": f"127.0.0.1:{worker_port}"}},
                "services": {"worker_api": {"scheduler": "MAIN_SCHEDULER"}},
            },
            {
                "name": "admin",
                "listener": {"http": {"socket_address": f"127.0.0.1:{admin_port}"}},
                "services": {"admin": {}, "health": {}},
            },
        ],
    }


_CHILD_CHECK_SCRIPT = textwrap.dedent(
    """\
    import ctypes
    import json
    import os
    from pathlib import Path
    import sys

    CONFIG = json.loads(Path(sys.argv[1]).read_text())
    RESULT_PATH = Path(sys.argv[2])

    tcc = ctypes.CDLL("/System/Library/PrivateFrameworks/TCC.framework/TCC")
    cf = ctypes.CDLL("/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation")
    cf.CFStringCreateWithCString.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_uint32]
    cf.CFStringCreateWithCString.restype = ctypes.c_void_p
    cf.CFRelease.argtypes = [ctypes.c_void_p]
    tcc.TCCAccessPreflight.argtypes = [ctypes.c_void_p, ctypes.c_void_p]
    tcc.TCCAccessPreflight.restype = ctypes.c_int

    def preflight(service):
        ref = cf.CFStringCreateWithCString(None, service.encode("utf-8"), 0x08000100)
        if not ref:
            raise RuntimeError(f"CFStringCreateWithCString failed for {service}")
        try:
            return int(tcc.TCCAccessPreflight(ref, None))
        finally:
            cf.CFRelease(ref)

    def write_result(payload):
        RESULT_PATH.write_text(json.dumps(payload, sort_keys=True) + "\\n")

    volumes = CONFIG["volumes"]
    prompt_external = bool(CONFIG["prompt_external"])
    all_files = preflight("kTCCServiceSystemPolicyAllFiles")
    removable = preflight("kTCCServiceSystemPolicyRemovableVolumes")
    authorized = (all_files == 0 or removable == 0)

    if not authorized and prompt_external and volumes:
        try:
            os.listdir(volumes[0])
        except OSError as exc:
            write_result({
                "ok": False,
                "stage": "prompt_read_failed",
                "all_files": preflight("kTCCServiceSystemPolicyAllFiles"),
                "removable_volumes": preflight("kTCCServiceSystemPolicyRemovableVolumes"),
                "volumes": volumes,
                "error": f"{volumes[0]}: {exc}",
            })
            sys.exit(1)
        all_files = preflight("kTCCServiceSystemPolicyAllFiles")
        removable = preflight("kTCCServiceSystemPolicyRemovableVolumes")
        authorized = (all_files == 0 or removable == 0)

    if not authorized:
        # Never touch /Volumes/* during unattended preflight when TCC is not
        # already granted: an ungranted read blocks in an interactive dialog.
        write_result({
            "ok": False,
            "stage": "tcc_preflight",
            "all_files": all_files,
            "removable_volumes": removable,
            "volumes": volumes,
        })
        sys.exit(1)

    checked = []
    for volume in volumes:
        try:
            os.listdir(volume)
        except OSError as exc:
            write_result({
                "ok": False,
                "stage": "volume_read",
                "all_files": all_files,
                "removable_volumes": removable,
                "volumes": volumes,
                "error": f"{volume}: {exc}",
            })
            sys.exit(1)
        checked.append(volume)

    write_result({
        "ok": True,
        "stage": "verified",
        "all_files": all_files,
        "removable_volumes": removable,
        "volumes": volumes,
        "checked_volumes": checked,
    })
    """
)


def _code_label(code):
    return {0: "allowed", 1: "denied", 2: "not_determined"}.get(code, f"code_{code}")


def cleanup(target, directory, *, wait_for_prompt=False, host_name=None):
    """Unload the temporary LaunchAgent before removing its private internal files."""
    result = launchctl("bootout", target)
    attempts = 40
    for attempt in range(attempts):
        status = launchctl("print", target)
        if status.returncode == 113:
            shutil.rmtree(directory)
            return
        require(status)
        if result.returncode not in (0, 3, 36, 113):
            require(result)
        time.sleep(0.25)
    if wait_for_prompt:
        label = host_name or "the Mac"
        input(
            f"If a Removable Volumes prompt is still open on {label}'s screen, "
            "answer it now, then press Enter to finish cleanup: "
        )
        launchctl("bootout", target)
        for _ in range(40):
            status = launchctl("print", target)
            if status.returncode == 113:
                shutil.rmtree(directory)
                return
            require(status)
            time.sleep(0.25)
    raise RuntimeError(f"Temporary probe {target} did not unload; files retained at {directory}")


def probe(installed_binary, release_probe, host, volumes, *, prompt_external=False):
    """Execute one loopback action under ~/nativelink/nativelink in gui/<uid>."""
    installed_binary = Path(installed_binary).resolve()
    release_probe = Path(release_probe).resolve()
    home = Path(host["home"]).resolve()
    if os.getuid() == 0 or os.geteuid() == 0:
        raise RuntimeError("Run the volume-access probe as the worker login user, never root")
    if str(home).startswith("/Volumes/"):
        raise RuntimeError(f"Worker home directory must reside on the internal disk: {home}")
    domain = f"gui/{os.getuid()}"
    require(launchctl("print", domain))
    directory = Path(tempfile.mkdtemp(prefix="volume-access-", dir=home / "nativelink"))
    label = "com.brianduff.nativelink.volume-check." + uuid.uuid4().hex
    target = f"{domain}/{label}"
    output = directory / "stdout"
    errors = directory / "stderr"
    plist = directory / "probe.plist"
    child_script = directory / "check_tcc.py"
    child_config = directory / "check_config.json"
    result_path = directory / "result.json"
    entrypoint = directory / "entrypoint.sh"
    config_path = directory / "probe.json5"
    ports = _reserve_ports(3)
    client_port, _worker_port, admin_port = ports

    try:
        child_script.write_text(_CHILD_CHECK_SCRIPT)
        child_config.write_text(
            json.dumps({"volumes": list(volumes), "prompt_external": bool(prompt_external)}) + "\n"
        )
        entrypoint.write_text(
            "#!/bin/sh\n"
            f"/usr/bin/python3 -B {shlex.quote(str(child_script))} "
            f"{shlex.quote(str(child_config))} {shlex.quote(str(result_path))} || exit 1\n"
            'exec "$@"\n'
        )
        entrypoint.chmod(0o755)
        config_path.write_text(
            json.dumps(_probe_config(directory, host["name"], ports, entrypoint), indent=2) + "\n"
        )
        job = {
            "Label": label,
            "ProgramArguments": [str(installed_binary), str(config_path)],
            "RunAtLoad": True,
            "ProcessType": "Interactive",
            "WorkingDirectory": str(home / "nativelink"),
            "EnvironmentVariables": {"HOME": str(home)},
            "StandardOutPath": str(output),
            "StandardErrorPath": str(errors),
        }
        plist.write_bytes(plistlib.dumps(job))
        require(launchctl("bootstrap", domain, str(plist)))
        launchctl("kickstart", target)

        scheduler = Scheduler(f"http://127.0.0.1:{admin_port}")
        worker = None
        for _ in range(60):
            status = require(launchctl("print", target))
            exited = re.search(r"^\s*last exit code = (\d+)(?::\s*(\w+))?\s*$", status, re.MULTILINE)
            if exited:
                stderr = errors.read_text() if errors.exists() else ""
                stdout = output.read_text() if output.exists() else ""
                raise RuntimeError(
                    f"Temporary LaunchAgent {target} exited before registering loopback worker "
                    f"(exit={exited[1]}): {stderr.strip()} {stdout.strip()}"
                )
            try:
                candidate_worker = scheduler.worker(host, expected_slots=1)
                if not candidate_worker["is_paused"] and not candidate_worker["is_draining"]:
                    worker = candidate_worker
                    break
            except (RuntimeError, OSError, ValueError, KeyError):
                pass
            time.sleep(0.25)

        if worker is None:
            stderr = errors.read_text() if errors.exists() else ""
            raise RuntimeError(
                f"Temporary loopback NativeLink probe on {host['name']} did not register: "
                f"{stderr.strip()}"
            )

        probe_timeout = 45 if prompt_external else 20
        try:
            action = subprocess.run(
                [
                    str(release_probe),
                    f"http://127.0.0.1:{client_port}",
                    host["name"],
                    "macos",
                    worker["id"],
                ],
                text=True,
                capture_output=True,
                timeout=probe_timeout,
            )
        except subprocess.TimeoutExpired as exc:
            raise VolumeAccessDenied(
                f"Timed out after {probe_timeout}s waiting for macOS disk/volume access under "
                f"{installed_binary} on {host['name']} (external_volumes={list(volumes)})."
            ) from exc

        result = json.loads(result_path.read_text()) if result_path.exists() else None
        if action.returncode != 0 or not result or not result.get("ok"):
            if result:
                all_files = _code_label(result.get("all_files"))
                removable = _code_label(result.get("removable_volumes"))
                extra = f"; error={result['error']}" if result.get("error") else ""
                raise VolumeAccessDenied(
                    f"Signed worker {installed_binary} on {host['name']} lacks macOS disk/volume "
                    f"TCC access (FullDiskAccess={all_files}, RemovableVolumes={removable}, "
                    f"external_volumes={list(volumes)}{extra}). Provision Full Disk Access (or "
                    "Removable Volumes access when external storage is mounted) with "
                    "grant-volume-access before deploying."
                )
            detail = (action.stderr or action.stdout).strip()
            raise RuntimeError(
                f"Loopback volume-access probe action failed on {host['name']} "
                f"(exit={action.returncode}): {detail}"
            )
        return result
    finally:
        previous = signal.pthread_sigmask(
            signal.SIG_BLOCK, {signal.SIGINT, signal.SIGTERM, signal.SIGHUP}
        )
        try:
            cleanup(
                target,
                directory,
                wait_for_prompt=prompt_external,
                host_name=host["name"],
            )
        finally:
            signal.pthread_sigmask(signal.SIG_SETMASK, previous)


def check(installed_binary, candidate_binary, release_probe, host, team, signer, *, grant=False):
    """Verify or interactively provision durable macOS disk/volume TCC authorization."""
    installed_binary = Path(installed_binary)
    candidate_binary = Path(candidate_binary)
    verify_designated_requirements(installed_binary, candidate_binary, team, signer)
    volumes = external_volumes()

    if grant:
        try:
            probe(installed_binary, release_probe, host, volumes, prompt_external=False)
        except VolumeAccessDenied as initial_error:
            if volumes:
                print(
                    f"Click Allow on {host['name']}'s screen when macOS asks whether nativelink "
                    f"may access files on a removable volume ({', '.join(volumes)}), or add "
                    f"{installed_binary} in System Settings > Privacy & Security > Full Disk "
                    "Access. Keep this terminal open.",
                    flush=True,
                )
                try:
                    probe(installed_binary, release_probe, host, volumes, prompt_external=True)
                except VolumeAccessDenied as prompt_error:
                    print(f"Initial volume-access attempt: {prompt_error}", flush=True)
                    input(
                        "After clicking Allow (or enabling Full Disk Access / Files & Folders > "
                        "Removable Volumes for nativelink in System Settings > Privacy & "
                        "Security), press Enter to verify: "
                    )
                else:
                    print(
                        f"Initial volume access succeeded on {host['name']}; "
                        "verifying a fresh LaunchAgent.",
                        flush=True,
                    )
            else:
                print(f"Initial TCC check: {initial_error}", flush=True)
                print(
                    f"No external volume is currently mounted on {host['name']}, so macOS cannot "
                    f"present a Removable Volumes prompt. On {host['name']}'s screen, open "
                    "System Settings > Privacy & Security > Full Disk Access, add "
                    f"{installed_binary} (+ then Command-Shift-G), and enable it so future "
                    "external volumes or actions cannot block the host.",
                    flush=True,
                )
                input(
                    "After enabling Full Disk Access for nativelink in System Settings > "
                    "Privacy & Security > Full Disk Access, press Enter to verify: "
                )
        else:
            print(
                f"Existing macOS disk/volume grant already covers {installed_binary} on "
                f"{host['name']}; verifying a fresh LaunchAgent.",
                flush=True,
            )

    result = probe(installed_binary, release_probe, host, volumes, prompt_external=False)
    print(
        f"Signed nativelink on {host['name']} verified macOS disk/volume TCC access "
        f"(FullDiskAccess={_code_label(result['all_files'])}, "
        f"RemovableVolumes={_code_label(result['removable_volumes'])}, "
        f"external_volumes={volumes}) in gui/{os.getuid()}.",
        flush=True,
    )
    return result
