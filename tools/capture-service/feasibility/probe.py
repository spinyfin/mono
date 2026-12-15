#!/usr/bin/env python3
"""Read-only macOS fleet feasibility probe for remote screenshot capture.

Collects host session, display, power/lock, toolchain, and render-profile
facts, exercises one isolated Boss.app ``--capture-to`` invocation inside the
console user's GUI domain, and verifies path-specific LaunchServices
registration, ``lsregister -u`` removal, readback absence, and temporary
bundle deletion.

Safety invariants:
- Never reboots, locks, or sleeps the host.
- Never modifies privacy/TCC grants or stops/touches NativeLink.
- Never resets the LaunchServices database or unregisters by bundle ID.
- Never touches production Boss state or sockets.
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import plistlib
import pwd
import re
import shutil
import socket
import stat
import struct
import subprocess
import sys
import tempfile
import time
from typing import Callable, Optional
import uuid
import zipfile

SCHEMA_VERSION = 1
LSREGISTER_PATH = (
    "/System/Library/Frameworks/CoreServices.framework/Frameworks/"
    "LaunchServices.framework/Support/lsregister"
)
DEFAULT_CAPTURE_TIMEOUT_SECONDS = 60.0
LAUNCHD_POLL_INTERVAL_SECONDS = 0.2
PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"
_OUTPUT_TAIL_LIMIT = 4000


@dataclass(frozen=True)
class CommandResult:
    returncode: int
    stdout: str
    stderr: str
    timed_out: bool = False
    error: Optional[str] = None


CommandRunner = Callable[..., CommandResult]
ColorProfileLookup = Callable[[], dict[str, str]]


def default_run_command(
    argv: list[str],
    *,
    env: Optional[dict[str, str]] = None,
    timeout: Optional[float] = 30.0,
) -> CommandResult:
    try:
        proc = subprocess.run(
            argv,
            env=env,
            capture_output=True,
            text=True,
            timeout=timeout,
            check=False,
        )
        return CommandResult(
            returncode=proc.returncode,
            stdout=proc.stdout,
            stderr=proc.stderr,
        )
    except subprocess.TimeoutExpired as exc:
        stdout = exc.stdout.decode("utf-8", errors="replace") if isinstance(exc.stdout, bytes) else (exc.stdout or "")
        stderr = exc.stderr.decode("utf-8", errors="replace") if isinstance(exc.stderr, bytes) else (exc.stderr or "")
        return CommandResult(
            returncode=-1,
            stdout=stdout,
            stderr=stderr,
            timed_out=True,
            error=f"command timed out after {timeout}s",
        )
    except OSError as exc:
        return CommandResult(
            returncode=-1,
            stdout="",
            stderr="",
            error=str(exc),
        )


def _tail(text: str, limit: int = _OUTPUT_TAIL_LIMIT) -> str:
    if len(text) <= limit:
        return text
    return text[-limit:]


def _elapsed_ms(start_monotonic: float) -> int:
    return int(round((time.monotonic() - start_monotonic) * 1000))


def _canonical_path(path: Path | str) -> str:
    return os.path.realpath(str(path)).rstrip("/")


def _candidate_search_paths(home: str) -> list[str]:
    paths: list[str] = []
    env_path = os.environ.get("PATH", "")
    for entry in env_path.split(os.pathsep):
        if entry and entry not in paths:
            paths.append(entry)
    for extra in (
        f"{home}/bin",
        f"{home}/.local/bin",
        "/opt/homebrew/bin",
        "/usr/local/bin",
        "/usr/bin",
        "/bin",
    ):
        if extra not in paths:
            paths.append(extra)
    return paths


def resolve_tool_binary(
    names: list[str],
    home: str,
    which_fn: Callable[[str, str], Optional[str]] = lambda cmd, path: shutil.which(cmd, path=path),
) -> Optional[str]:
    search_path = os.pathsep.join(_candidate_search_paths(home))
    for name in names:
        found = which_fn(name, search_path)
        if found:
            return found
    return None


def parse_launchctl_gui(stdout: str) -> dict:
    """Extract session and domain metadata from ``launchctl print gui/<uid>``."""
    info: dict = {
        "domain_type": None,
        "session_type": None,
        "creator": None,
        "asid": None,
        "active_count": None,
        "service_count": None,
        "active_service_count": None,
        "aqua_session_active": False,
    }
    patterns = {
        "domain_type": r"^\s*type\s*=\s*(.+?)\s*$",
        "session_type": r"^\s*session\s*=\s*(.+?)\s*$",
        "creator": r"^\s*creator\s*=\s*(.+?)\s*$",
        "asid": r"^\s*asid\s*=\s*(.+?)\s*$",
        "active_count": r"^\s*active count\s*=\s*(\d+)\s*$",
        "service_count": r"^\s*service count\s*=\s*(\d+)\s*$",
        "active_service_count": r"^\s*active service count\s*=\s*(\d+)\s*$",
    }
    for line in stdout.splitlines():
        for field, pattern in patterns.items():
            if info[field] is not None:
                continue
            match = re.match(pattern, line)
            if match:
                val = match.group(1).strip()
                if field.endswith("_count"):
                    info[field] = int(val)
                else:
                    info[field] = val
                break
    info["aqua_session_active"] = (info["session_type"] == "Aqua")
    return info


def parse_launchctl_service(stdout: str) -> dict:
    """Parse running state, pid, and last exit code from ``launchctl print gui/<uid>/<label>``."""
    state = None
    pid = None
    last_exit_code = None
    never_exited = False
    for line in stdout.splitlines():
        if state is None:
            match = re.match(r"^\s*state\s*=\s*(.+?)\s*$", line)
            if match:
                state = match.group(1).strip()
                continue
        if pid is None:
            match = re.match(r"^\s*pid\s*=\s*(\d+)\s*$", line)
            if match:
                pid = int(match.group(1))
                continue
        if last_exit_code is None and not never_exited:
            match = re.match(r"^\s*last exit code\s*=\s*(.+?)\s*$", line)
            if match:
                raw = match.group(1).strip()
                if "never exited" in raw:
                    never_exited = True
                else:
                    code_match = re.match(r"^(-?\d+)", raw)
                    if code_match:
                        last_exit_code = int(code_match.group(1))
    return {
        "state": state,
        "pid": pid,
        "last_exit_code": last_exit_code,
        "never_exited": never_exited,
    }


def parse_ioreg_screen_locked(stdout: str) -> Optional[bool]:
    """Read ``CGSSessionScreenIsLocked`` from ``ioreg -n Root -d1 -a`` XML plist."""
    if not stdout.strip():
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


def parse_pmset(stdout: str) -> dict:
    """Parse key-value settings from ``pmset -g``."""
    settings: dict[str, str] = {}
    in_settings = False
    for line in stdout.splitlines():
        stripped = line.strip()
        if not stripped:
            continue
        if stripped.startswith("Currently in use:"):
            in_settings = True
            continue
        if not in_settings and stripped.endswith(":"):
            continue
        parts = re.split(r"\s{2,}", stripped, maxsplit=1)
        if len(parts) == 2:
            key, value = parts[0].strip(), parts[1].strip()
            settings[key] = value
        elif in_settings:
            tokens = stripped.split(None, 1)
            if len(tokens) == 2:
                settings[tokens[0]] = tokens[1]
    return settings


def _parse_dimension_pair(raw: Optional[str]) -> Optional[tuple[int, int]]:
    if not raw:
        return None
    match = re.search(r"(\d+)\s*x\s*(\d+)", raw)
    if not match:
        return None
    return int(match.group(1)), int(match.group(2))


def _parse_refresh_hz(raw: Optional[str]) -> Optional[float]:
    if not raw:
        return None
    match = re.search(r"@\s*([0-9]+(?:\.[0-9]+)?)\s*Hz", raw, re.IGNORECASE)
    if not match:
        return None
    return float(match.group(1))


def default_display_color_profiles() -> dict[str, str]:
    """Query ColorSync display profile names by CGDirectDisplayID on macOS."""
    if sys.platform != "darwin":
        return {}
    try:
        import ctypes

        cg = ctypes.CDLL("/System/Library/Frameworks/CoreGraphics.framework/CoreGraphics")
        cs = ctypes.CDLL(
            "/System/Library/Frameworks/ApplicationServices.framework/Frameworks/"
            "ColorSync.framework/ColorSync"
        )
        cf = ctypes.CDLL("/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation")

        cg.CGGetOnlineDisplayList.argtypes = [
            ctypes.c_uint32,
            ctypes.POINTER(ctypes.c_uint32),
            ctypes.POINTER(ctypes.c_uint32),
        ]
        cg.CGGetOnlineDisplayList.restype = ctypes.c_int32

        cs.ColorSyncProfileCreateWithDisplayID.argtypes = [ctypes.c_uint32]
        cs.ColorSyncProfileCreateWithDisplayID.restype = ctypes.c_void_p
        cs.ColorSyncProfileCopyDescriptionString.argtypes = [ctypes.c_void_p]
        cs.ColorSyncProfileCopyDescriptionString.restype = ctypes.c_void_p

        cf.CFStringGetCString.argtypes = [
            ctypes.c_void_p,
            ctypes.c_char_p,
            ctypes.c_long,
            ctypes.c_uint32,
        ]
        cf.CFStringGetCString.restype = ctypes.c_bool
        cf.CFRelease.argtypes = [ctypes.c_void_p]

        max_displays = 32
        displays = (ctypes.c_uint32 * max_displays)()
        count = ctypes.c_uint32(0)
        if cg.CGGetOnlineDisplayList(max_displays, displays, ctypes.byref(count)) != 0:
            return {}

        profiles: dict[str, str] = {}
        k_cf_string_encoding_utf8 = 0x08000100
        for idx in range(count.value):
            did = int(displays[idx])
            profile = cs.ColorSyncProfileCreateWithDisplayID(did)
            if not profile:
                continue
            try:
                desc = cs.ColorSyncProfileCopyDescriptionString(profile)
                if desc:
                    try:
                        buf = ctypes.create_string_buffer(512)
                        if cf.CFStringGetCString(desc, buf, len(buf), k_cf_string_encoding_utf8):
                            profiles[str(did)] = buf.value.decode("utf-8", errors="replace")
                    finally:
                        cf.CFRelease(desc)
            finally:
                cf.CFRelease(profile)
        return profiles
    except Exception:
        return {}


def parse_displays(
    system_profiler_json: str,
    color_profiles: Optional[dict[str, str]] = None,
) -> list[dict]:
    """Parse attached displays from ``system_profiler SPDisplaysDataType -json``."""
    data = json.loads(system_profiler_json)
    profiles = color_profiles or {}
    items: list[dict] = []
    for gpu in data.get("SPDisplaysDataType", []):
        if not isinstance(gpu, dict):
            continue
        for display in gpu.get("spdisplays_ndrvs", []) or []:
            if not isinstance(display, dict):
                continue
            display_id = display.get("_spdisplays_displayID")
            display_id_str = str(display_id) if display_id is not None else None
            pixels_raw = display.get("_spdisplays_pixels") or display.get("spdisplays_pixelresolution")
            res_raw = display.get("_spdisplays_resolution") or display.get("spdisplays_resolution")
            pixel_dims = _parse_dimension_pair(pixels_raw)
            logical_dims = _parse_dimension_pair(res_raw)
            scale: Optional[float] = None
            if pixel_dims and logical_dims and logical_dims[0] > 0:
                scale = round(pixel_dims[0] / logical_dims[0], 2)
            elif pixel_dims:
                scale = 1.0
            items.append(
                {
                    "name": display.get("_name"),
                    "display_id": display_id_str,
                    "online": display.get("spdisplays_online") == "spdisplays_yes",
                    "main": display.get("spdisplays_main") == "spdisplays_yes",
                    "mirror": display.get("spdisplays_mirror") == "spdisplays_on",
                    "pixel_width": pixel_dims[0] if pixel_dims else None,
                    "pixel_height": pixel_dims[1] if pixel_dims else None,
                    "logical_width": logical_dims[0] if logical_dims else None,
                    "logical_height": logical_dims[1] if logical_dims else None,
                    "scale": scale,
                    "refresh_hz": _parse_refresh_hz(res_raw),
                    "color_profile": profiles.get(display_id_str) if display_id_str else None,
                    "connection_type": display.get("spdisplays_connection_type"),
                }
            )
    return items


def parse_png_dimensions(path: Path) -> tuple[int, int]:
    """Validate PNG signature + IHDR chunk and return (width, height)."""
    with path.open("rb") as stream:
        header = stream.read(24)
    if len(header) < 24 or header[:8] != PNG_SIGNATURE or header[12:16] != b"IHDR":
        raise ValueError(f"Not a valid PNG image: {path}")
    width, height = struct.unpack(">II", header[16:24])
    if width <= 0 or height <= 0:
        raise ValueError(f"Invalid PNG dimensions {width}x{height} in {path}")
    return width, height


def parse_lsregister_bundles(dump_text: str) -> list[dict[str, Optional[str]]]:
    """Extract bundle path and identifier entries from ``lsregister -dump``."""
    bundles: list[dict[str, Optional[str]]] = []
    # Blocks are separated by lines of dashes in lsregister -dump output.
    blocks = re.split(r"\n-{20,}\n", dump_text)
    for block in blocks:
        path_val = None
        identifier_val = None
        for line in block.splitlines():
            if path_val is None:
                path_match = re.match(r"^\s*path:\s*(.+?)\s*$", line)
                if path_match:
                    raw = path_match.group(1).strip()
                    # Strip trailing LaunchServices database unit id, e.g. " (0xdb4)".
                    raw = re.sub(r"\s+\(0x[0-9a-fA-F]+\)\s*$", "", raw)
                    path_val = raw.rstrip("/")
                    continue
            if identifier_val is None:
                id_match = re.match(r"^\s*identifier:\s*(.+?)\s*$", line)
                if id_match:
                    identifier_val = id_match.group(1).strip()
        if path_val is not None:
            bundles.append({"path": path_val, "identifier": identifier_val})
    return bundles


def _matches_bundle_path(entry_path: str, target_paths: set[str]) -> bool:
    normalized = entry_path.rstrip("/")
    if normalized in target_paths:
        return True
    try:
        return os.path.realpath(normalized).rstrip("/") in target_paths
    except OSError:
        return False


def collect_console_session(
    run_cmd: CommandRunner,
    current_user: dict,
) -> dict:
    stat_res = run_cmd(["stat", "-f", "%Su", "/dev/console"])
    console_user = stat_res.stdout.strip() if stat_res.returncode == 0 else None
    console_uid: Optional[int] = None
    if console_user:
        id_res = run_cmd(["id", "-u", console_user])
        if id_res.returncode == 0 and id_res.stdout.strip().isdigit():
            console_uid = int(id_res.stdout.strip())
    gui_domain = f"gui/{current_user['uid']}"

    launchctl_res = run_cmd(["launchctl", "print", gui_domain])
    parsed = parse_launchctl_gui(launchctl_res.stdout) if launchctl_res.returncode == 0 else {
        "domain_type": None,
        "session_type": None,
        "creator": None,
        "asid": None,
        "active_count": None,
        "service_count": None,
        "active_service_count": None,
        "aqua_session_active": False,
    }
    ioreg_res = run_cmd(["ioreg", "-n", "Root", "-d1", "-a"])
    screen_locked = parse_ioreg_screen_locked(ioreg_res.stdout) if ioreg_res.returncode == 0 else None

    error = None
    if launchctl_res.returncode != 0:
        error = launchctl_res.error or _tail(launchctl_res.stderr or launchctl_res.stdout).strip() or (
            f"launchctl print {gui_domain} exited {launchctl_res.returncode}"
        )

    return {
        "console_user": console_user,
        "console_uid": console_uid,
        "matches_current_user": (console_user == current_user["username"]),
        "gui_domain": gui_domain,
        "launchctl_ok": launchctl_res.returncode == 0,
        "aqua_session_active": parsed["aqua_session_active"],
        "session_type": parsed["session_type"],
        "domain_type": parsed["domain_type"],
        "creator": parsed["creator"],
        "asid": parsed["asid"],
        "active_count": parsed["active_count"],
        "service_count": parsed["service_count"],
        "active_service_count": parsed["active_service_count"],
        "screen_locked": screen_locked,
        "error": error,
    }


def _read_defaults_int(run_cmd: CommandRunner, argv: list[str]) -> Optional[int]:
    res = run_cmd(argv)
    if res.returncode != 0:
        return None
    raw = res.stdout.strip()
    try:
        return int(raw)
    except ValueError:
        return None


def collect_power_and_lock(run_cmd: CommandRunner) -> dict:
    pmset_res = run_cmd(["pmset", "-g"])
    pmset_ok = pmset_res.returncode == 0
    pmset_parsed = parse_pmset(pmset_res.stdout) if pmset_ok else {}
    screensaver = {
        "idle_time": _read_defaults_int(
            run_cmd, ["defaults", "-currentHost", "read", "com.apple.screensaver", "idleTime"]
        ),
        "ask_for_password": _read_defaults_int(
            run_cmd, ["defaults", "read", "com.apple.screensaver", "askForPassword"]
        ),
        "ask_for_password_delay": _read_defaults_int(
            run_cmd, ["defaults", "read", "com.apple.screensaver", "askForPasswordDelay"]
        ),
    }
    error = None
    if not pmset_ok:
        error = pmset_res.error or _tail(pmset_res.stderr or pmset_res.stdout).strip() or (
            f"pmset -g exited {pmset_res.returncode}"
        )
    return {
        "pmset_ok": pmset_ok,
        "pmset": pmset_parsed,
        "pmset_raw": _tail(pmset_res.stdout) if pmset_ok else None,
        "screensaver": screensaver,
        "error": error,
    }


def collect_displays(
    run_cmd: CommandRunner,
    color_profiles_fn: ColorProfileLookup,
) -> dict:
    sp_res = run_cmd(["system_profiler", "SPDisplaysDataType", "-json"], timeout=30.0)
    if sp_res.returncode != 0:
        return {
            "ok": False,
            "count": 0,
            "items": [],
            "error": sp_res.error or _tail(sp_res.stderr or sp_res.stdout).strip() or (
                f"system_profiler exited {sp_res.returncode}"
            ),
        }
    try:
        profiles = color_profiles_fn()
        items = parse_displays(sp_res.stdout, profiles)
    except Exception as exc:
        return {
            "ok": False,
            "count": 0,
            "items": [],
            "error": f"failed to parse display info: {exc}",
        }
    return {
        "ok": True,
        "count": len(items),
        "items": items,
        "error": None,
    }


def _probe_tool_version(
    run_cmd: CommandRunner,
    names: list[str],
    home: str,
    version_args: list[str],
    which_fn: Callable[[str, str], Optional[str]],
) -> dict:
    binary = resolve_tool_binary(names, home, which_fn=which_fn)
    if not binary:
        return {"path": None, "version": None, "ok": False, "error": f"{names[0]} not found on PATH"}
    res = run_cmd([binary, *version_args], timeout=15.0)
    first_line = (res.stdout or res.stderr).strip().splitlines()
    version = first_line[0].strip() if first_line else None
    if res.returncode != 0:
        return {
            "path": binary,
            "version": version,
            "ok": False,
            "error": res.error or _tail(res.stderr or res.stdout).strip() or f"exited {res.returncode}",
        }
    return {"path": binary, "version": version, "ok": True, "error": None}


def collect_versions(
    run_cmd: CommandRunner,
    home: str,
    which_fn: Callable[[str, str], Optional[str]] = lambda cmd, path: shutil.which(cmd, path=path),
) -> dict:
    sw_res = run_cmd(["sw_vers"])
    macos: dict[str, Optional[str]] = {
        "product_name": None,
        "product_version": None,
        "build_version": None,
    }
    if sw_res.returncode == 0:
        for line in sw_res.stdout.splitlines():
            if ":" not in line:
                continue
            key, val = [part.strip() for part in line.split(":", 1)]
            if key == "ProductName":
                macos["product_name"] = val
            elif key == "ProductVersion":
                macos["product_version"] = val
            elif key == "BuildVersion":
                macos["build_version"] = val

    xcode_res = run_cmd(["xcodebuild", "-version"], timeout=15.0)
    dev_dir_res = run_cmd(["xcode-select", "-p"], timeout=10.0)
    xcode_version = None
    xcode_build = None
    if xcode_res.returncode == 0:
        for line in xcode_res.stdout.splitlines():
            stripped = line.strip()
            if stripped.startswith("Xcode "):
                xcode_version = stripped.removeprefix("Xcode ").strip()
            elif stripped.startswith("Build version "):
                xcode_build = stripped.removeprefix("Build version ").strip()
    xcode = {
        "version": xcode_version,
        "build": xcode_build,
        "developer_dir": dev_dir_res.stdout.strip() if dev_dir_res.returncode == 0 else None,
        "ok": xcode_res.returncode == 0,
        "error": None if xcode_res.returncode == 0 else (
            xcode_res.error or _tail(xcode_res.stderr or xcode_res.stdout).strip()
            or f"xcodebuild exited {xcode_res.returncode}"
        ),
    }

    return {
        "macos": macos,
        "xcode": xcode,
        "bazel": _probe_tool_version(run_cmd, ["bazel", "bazelisk"], home, ["--version"], which_fn),
        "cube": _probe_tool_version(run_cmd, ["cube"], home, ["--version"], which_fn),
        "jj": _probe_tool_version(run_cmd, ["jj"], home, ["--version"], which_fn),
    }


def _detect_timezone(run_cmd: CommandRunner) -> Optional[str]:
    res = run_cmd(["readlink", "/etc/localtime"])
    if res.returncode == 0:
        target = res.stdout.strip()
        marker = "zoneinfo/"
        if marker in target:
            return target.split(marker, 1)[1]
    return datetime.now().astimezone().tzname()


def collect_render_profile(run_cmd: CommandRunner) -> dict:
    locale_res = run_cmd(["defaults", "read", "-g", "AppleLocale"])
    locale_val = locale_res.stdout.strip() if locale_res.returncode == 0 and locale_res.stdout.strip() else None

    langs_res = run_cmd(["defaults", "read", "-g", "AppleLanguages"])
    languages: list[str] = []
    if langs_res.returncode == 0:
        languages = re.findall(r'"([^"]+)"', langs_res.stdout)
        if not languages:
            for line in langs_res.stdout.splitlines():
                token = line.strip().strip('",()')
                if token:
                    languages.append(token)

    appearance_res = run_cmd(["defaults", "read", "-g", "AppleInterfaceStyle"])
    if appearance_res.returncode == 0 and appearance_res.stdout.strip():
        appearance = appearance_res.stdout.strip()
    else:
        appearance = "Light"

    auto_res = run_cmd(["defaults", "read", "-g", "AppleInterfaceStyleSwitchesAutomatically"])
    auto_switch = auto_res.returncode == 0 and auto_res.stdout.strip() in ("1", "true", "YES")

    return {
        "locale": locale_val,
        "languages": languages,
        "timezone": _detect_timezone(run_cmd),
        "appearance": appearance,
        "appearance_auto_switch": auto_switch,
    }


def stage_boss_bundle(
    probe_dir: Path,
    *,
    boss_zip: Optional[Path] = None,
    boss_app: Optional[Path] = None,
) -> Path:
    """Extract or copy Boss.app into a probe-owned staging directory."""
    stage_root = (probe_dir / "staged").resolve()
    stage_root.mkdir(parents=True, exist_ok=True)
    if boss_zip is not None:
        with zipfile.ZipFile(boss_zip, "r") as archive:
            for info in archive.infolist():
                member = Path(info.filename)
                if member.is_absolute() or ".." in member.parts:
                    raise ValueError(f"Unsafe path in Boss zip archive: {info.filename}")
                dest = stage_root / member
                unix_mode = (info.external_attr >> 16) & 0o177777
                if stat.S_ISLNK(unix_mode):
                    target = archive.read(info).decode("utf-8")
                    if Path(target).is_absolute():
                        raise ValueError(f"Absolute symlink in Boss zip archive: {info.filename} -> {target}")
                    resolved_target = (dest.parent / target).resolve()
                    if resolved_target != stage_root and stage_root not in resolved_target.parents:
                        raise ValueError(f"Escaping symlink in Boss zip archive: {info.filename} -> {target}")
                    dest.parent.mkdir(parents=True, exist_ok=True)
                    if dest.exists() or dest.is_symlink():
                        dest.unlink()
                    os.symlink(target, dest)
                elif info.is_dir():
                    dest.mkdir(parents=True, exist_ok=True)
                else:
                    dest.parent.mkdir(parents=True, exist_ok=True)
                    with archive.open(info, "r") as src, dest.open("wb") as out:
                        shutil.copyfileobj(src, out)
                    perm = unix_mode & 0o7777
                    if perm:
                        os.chmod(dest, perm)
        candidate = stage_root / "Boss.app"
        if not candidate.is_dir():
            matches = list(stage_root.glob("**/Boss.app"))
            if len(matches) != 1:
                raise FileNotFoundError(f"Expected one Boss.app in {boss_zip}, found {len(matches)}")
            candidate = matches[0]
        return candidate
    if boss_app is not None:
        if not boss_app.is_dir():
            raise FileNotFoundError(f"Boss.app directory not found: {boss_app}")
        dest = stage_root / "Boss.app"
        shutil.copytree(boss_app, dest, symlinks=True)
        return dest
    raise ValueError("Either boss_zip or boss_app is required to stage Boss.app")


def _read_bundle_id(bundle_path: Path) -> Optional[str]:
    info_plist = bundle_path / "Contents" / "Info.plist"
    if not info_plist.is_file():
        return None
    try:
        data = plistlib.loads(info_plist.read_bytes())
        value = data.get("CFBundleIdentifier")
        return str(value) if value else None
    except Exception:
        return None


def _read_bundle_executable(bundle_path: Path) -> Path:
    info_plist = bundle_path / "Contents" / "Info.plist"
    exec_name = "Boss"
    if info_plist.is_file():
        try:
            data = plistlib.loads(info_plist.read_bytes())
            if data.get("CFBundleExecutable"):
                exec_name = str(data["CFBundleExecutable"])
        except Exception:
            pass
    return bundle_path / "Contents" / "MacOS" / exec_name


def run_isolated_boss_capture(
    run_cmd: CommandRunner,
    probe_dir: Path,
    staged_bundle: Path,
    *,
    gui_domain: str,
    aqua_session_active: bool,
    home_dir: str,
    timeout_seconds: float,
    poll_interval_seconds: float = LAUNCHD_POLL_INTERVAL_SECONDS,
    sleep_fn: Callable[[float], None] = time.sleep,
) -> tuple[dict, dict]:
    """Launch Boss.app in ``gui/<uid>`` with isolated env and record capture metrics."""
    token = uuid.uuid4().hex[:12]
    job_label = f"com.brianduff.capture-probe.{token}"
    socket_path = probe_dir / "boss.sock"
    output_path = probe_dir / "capture.png"
    child_tmpdir = probe_dir / "child-tmp"
    child_tmpdir.mkdir(parents=True, exist_ok=True)
    stdout_path = probe_dir / "boss-stdout.log"
    stderr_path = probe_dir / "boss-stderr.log"
    plist_path = probe_dir / f"{job_label}.plist"
    executable = _read_bundle_executable(staged_bundle)

    cleanup_info = {
        "bootout_ran": False,
        "bootout_rc": None,
    }
    report: dict = {
        "attempted": False,
        "ok": False,
        "launch_method": "launchctl_bootstrap_gui",
        "gui_domain": gui_domain,
        "job_label": job_label,
        "staged_bundle_path": _canonical_path(staged_bundle),
        "socket_path": str(socket_path),
        "output_path": str(output_path),
        "timings_ms": {
            "capture_ms": None,
        },
        "exit_code": None,
        "launchctl_print_rc": None,
        "termination_text": "",
        "timed_out": False,
        "png_exists": False,
        "png_bytes": None,
        "png_width": None,
        "png_height": None,
        "png_sha256": None,
        "stdout_tail": "",
        "stderr_tail": "",
        "error": None,
    }

    if not aqua_session_active:
        report["error"] = f"Aqua GUI session is not active for {gui_domain}"
        return report, cleanup_info

    if not executable.is_file():
        report["error"] = f"Staged Boss executable not found: {executable}"
        return report, cleanup_info

    # Explicitly construct a minimal environment with a probe-private
    # BOSS_SOCKET_PATH, BOSS_ENGINE_AUTOSTART=0, and NO BOSS_EVENTS_SOCKET.
    job_env = {
        "BOSS_SOCKET_PATH": str(socket_path),
        "BOSS_ENGINE_AUTOSTART": "0",
        "HOME": home_dir,
        "TMPDIR": str(child_tmpdir),
        "PATH": "/usr/bin:/bin:/usr/sbin:/sbin",
    }
    assert "BOSS_EVENTS_SOCKET" not in job_env

    plist_payload = {
        "Label": job_label,
        "LimitLoadToSessionType": "Aqua",
        "ProgramArguments": [
            str(executable),
            "--capture-to",
            str(output_path),
        ],
        "EnvironmentVariables": job_env,
        "WorkingDirectory": str(probe_dir),
        "StandardOutPath": str(stdout_path),
        "StandardErrorPath": str(stderr_path),
        "RunAtLoad": True,
        "KeepAlive": False,
        "AbandonProcessGroup": False,
    }
    plist_path.write_bytes(plistlib.dumps(plist_payload))

    report["attempted"] = True
    start = time.monotonic()
    service_target = f"{gui_domain}/{job_label}"
    bootstrapped = False
    try:
        bootstrap_res = run_cmd(["launchctl", "bootstrap", gui_domain, str(plist_path)], timeout=20.0)
        if bootstrap_res.returncode != 0:
            report["error"] = (
                bootstrap_res.error
                or _tail(bootstrap_res.stderr or bootstrap_res.stdout).strip()
                or f"launchctl bootstrap {gui_domain} exited {bootstrap_res.returncode}"
            )
            return report, cleanup_info
        bootstrapped = True

        deadline = start + timeout_seconds
        while True:
            inspect_res = run_cmd(["launchctl", "print", service_target], timeout=10.0)
            report["launchctl_print_rc"] = inspect_res.returncode
            report["termination_text"] = _tail(inspect_res.stdout + inspect_res.stderr)
            if inspect_res.returncode != 0:
                report["error"] = inspect_res.error or (
                    f"launchctl print exited {inspect_res.returncode}: {report['termination_text']}"
                )
                break
            parsed = parse_launchctl_service(inspect_res.stdout)
            if parsed["state"] == "not running" and parsed["pid"] is None and not parsed["never_exited"]:
                report["exit_code"] = parsed["last_exit_code"]
                break
            if time.monotonic() >= deadline:
                report["timed_out"] = True
                report["error"] = f"Boss capture timed out after {timeout_seconds}s"
                break
            sleep_fn(poll_interval_seconds)
    finally:
        if bootstrapped:
            bootout_res = run_cmd(["launchctl", "bootout", service_target], timeout=20.0)
            cleanup_info["bootout_ran"] = True
            cleanup_info["bootout_rc"] = bootout_res.returncode

    report["timings_ms"]["capture_ms"] = _elapsed_ms(start)
    if stdout_path.is_file():
        report["stdout_tail"] = _tail(stdout_path.read_text(encoding="utf-8", errors="replace"))
    if stderr_path.is_file():
        report["stderr_tail"] = _tail(stderr_path.read_text(encoding="utf-8", errors="replace"))

    if output_path.is_file():
        report["png_exists"] = True
        data = output_path.read_bytes()
        report["png_bytes"] = len(data)
        report["png_sha256"] = hashlib.sha256(data).hexdigest()
        try:
            width, height = parse_png_dimensions(output_path)
            report["png_width"] = width
            report["png_height"] = height
        except ValueError as exc:
            report["error"] = report["error"] or str(exc)

    if not report["timed_out"] and report["error"] is None:
        if report["exit_code"] is None:
            report["error"] = "Boss capture termination has no numeric exit status"
        elif report["exit_code"] != 0:
            report["error"] = f"Boss capture exited with code {report['exit_code']}"
        elif not report["png_exists"]:
            report["error"] = "Boss capture exited without creating the PNG file"
        elif report["png_width"] is None or report["png_height"] is None:
            report["error"] = "Boss capture PNG dimensions could not be validated"
        else:
            report["ok"] = True

    return report, cleanup_info


def launch_services_result(staged_bundle: Optional[Path] = None) -> dict:
    """Stable schema for skipped, failed, and completed checks."""
    return {
        "attempted": False,
        "ok": False,
        "bundle_path": str(staged_bundle) if staged_bundle else None,
        "bundle_realpath": _canonical_path(staged_bundle) if staged_bundle else None,
        "bundle_id": _read_bundle_id(staged_bundle) if staged_bundle else None,
        "registered_before_explicit_register": False,
        "explicit_register_ran": False,
        "explicit_register_rc": None,
        "registered_before_unregister": False,
        "unregister_rc": None,
        "absent_after_unregister": False,
        "other_bundle_id_paths_before": [],
        "other_bundle_id_paths_after": [],
        "other_bundle_id_paths_preserved": True,
        "timings_ms": {
            "dump_before_ms": None,
            "explicit_register_ms": None,
            "unregister_ms": None,
            "dump_after_ms": None,
        },
        "cleanup_error": None,
        "error": "launch services check skipped",
    }


def run_launch_services_check(
    run_cmd: CommandRunner,
    staged_bundle: Path,
    *,
    lsregister_path: str = LSREGISTER_PATH,
) -> dict:
    """Verify path-specific ``lsregister -u`` removal and database readback."""
    raw_path = str(staged_bundle).rstrip("/")
    canonical = _canonical_path(staged_bundle)
    target_paths = {raw_path, canonical}
    bundle_id = _read_bundle_id(staged_bundle)

    result = launch_services_result(staged_bundle)
    result.update(attempted=True, error=None)

    def dump_bundles() -> tuple[Optional[list[dict[str, Optional[str]]]], int, Optional[str]]:
        t0 = time.monotonic()
        res = run_cmd([lsregister_path, "-dump"], timeout=60.0)
        elapsed = _elapsed_ms(t0)
        if res.returncode != 0:
            err = res.error or _tail(res.stderr or res.stdout).strip() or (
                f"lsregister -dump exited {res.returncode}"
            )
            return None, elapsed, err
        return parse_lsregister_bundles(res.stdout), elapsed, None

    def find_matches(bundles: list[dict[str, Optional[str]]]) -> tuple[bool, list[str]]:
        present = False
        other_paths: list[str] = []
        for entry in bundles:
            entry_path = entry["path"] or ""
            if _matches_bundle_path(entry_path, target_paths):
                present = True
            elif bundle_id and entry.get("identifier") == bundle_id:
                other_paths.append(entry_path)
        return present, sorted(set(other_paths))

    other_before: list[str] = []
    present_before_unreg = False
    try:
        bundles_before, dump_before_ms, dump_err = dump_bundles()
        result["timings_ms"]["dump_before_ms"] = dump_before_ms
        if bundles_before is None:
            result["error"] = dump_err
            return result

        present_initial, other_before = find_matches(bundles_before)
        result["registered_before_explicit_register"] = present_initial
        result["other_bundle_id_paths_before"] = other_before

        present_before_unreg = present_initial
        if not present_initial:
            t_reg = time.monotonic()
            reg_res = run_cmd([lsregister_path, "-f", canonical], timeout=30.0)
            result["timings_ms"]["explicit_register_ms"] = _elapsed_ms(t_reg)
            result["explicit_register_ran"] = True
            result["explicit_register_rc"] = reg_res.returncode
            if reg_res.returncode != 0:
                result["error"] = reg_res.error or _tail(reg_res.stderr or reg_res.stdout).strip() or (
                    f"lsregister -f exited {reg_res.returncode}"
                )
                return result
            bundles_mid, _, mid_err = dump_bundles()
            if bundles_mid is None:
                result["error"] = mid_err
                return result
            present_before_unreg, _ = find_matches(bundles_mid)

        result["registered_before_unregister"] = present_before_unreg

    except Exception as exc:
        result["error"] = f"LaunchServices check error: {exc}"
    finally:
        try:
            # Unregister ONLY this exact probe-owned bundle path (never -kill/-r/-all or bundle id).
            try:
                t_unreg = time.monotonic()
                unreg_res = run_cmd([lsregister_path, "-u", canonical], timeout=30.0)
                result["timings_ms"]["unregister_ms"] = _elapsed_ms(t_unreg)
                result["unregister_rc"] = unreg_res.returncode
                if unreg_res.returncode != 0:
                    result["cleanup_error"] = unreg_res.error or _tail(unreg_res.stderr or unreg_res.stdout).strip() or (
                        f"lsregister -u exited {unreg_res.returncode}"
                    )

            except Exception as exc:
                result["cleanup_error"] = f"LaunchServices unregister error: {exc}"

            bundles_after, dump_after_ms, after_err = dump_bundles()
            result["timings_ms"]["dump_after_ms"] = dump_after_ms
            if bundles_after is None:
                result["cleanup_error"] = result["cleanup_error"] or after_err
            else:
                present_after, other_after = find_matches(bundles_after)
                result["absent_after_unregister"] = not present_after
                result["other_bundle_id_paths_after"] = other_after
                result["other_bundle_id_paths_preserved"] = set(other_before).issubset(set(other_after))

                if result["error"] or result["cleanup_error"]:
                    pass
                elif not present_before_unreg:
                    result["error"] = "Probe bundle path never appeared in LaunchServices database before unregister"
                elif present_after:
                    result["error"] = f"Probe bundle path remained in LaunchServices database after lsregister -u: {canonical}"
                elif not result["other_bundle_id_paths_preserved"]:
                    result["error"] = "Unregistering probe bundle path removed unrelated registrations for the same bundle id"
                else:
                    result["ok"] = True
        except Exception as exc:
            result["cleanup_error"] = f"LaunchServices cleanup error: {exc}"

    return result


def collect_report(
    *,
    boss_zip: Optional[Path] = None,
    boss_app: Optional[Path] = None,
    skip_capture: bool = False,
    capture_timeout: float = DEFAULT_CAPTURE_TIMEOUT_SECONDS,
    host_name: Optional[str] = None,
    run_cmd: CommandRunner = default_run_command,
    color_profiles_fn: ColorProfileLookup = default_display_color_profiles,
    which_fn: Callable[[str, str], Optional[str]] = lambda cmd, path: shutil.which(cmd, path=path),
    lsregister_path: str = LSREGISTER_PATH,
    temp_root: Optional[Path] = None,
    poll_interval_seconds: float = LAUNCHD_POLL_INTERVAL_SECONDS,
    sleep_fn: Callable[[float], None] = time.sleep,
) -> dict:
    """Collect the complete per-host feasibility report and clean up probe state."""
    uid = os.getuid()
    pw = pwd.getpwuid(uid)
    current_user = {
        "username": pw.pw_name,
        "uid": uid,
        "home": pw.pw_dir,
    }
    hostname = host_name or socket.gethostname().split(".")[0]

    console_session = collect_console_session(run_cmd, current_user)
    power_and_lock = collect_power_and_lock(run_cmd)
    displays = collect_displays(run_cmd, color_profiles_fn)
    versions = collect_versions(run_cmd, current_user["home"], which_fn=which_fn)
    render_profile = collect_render_profile(run_cmd)

    boss_capture: dict = {"attempted": False, "ok": False, "error": "capture skipped"}
    launch_services = launch_services_result()
    cleanup: dict = {
        "bootout_ran": False,
        "bootout_rc": None,
        "temp_dir_removed": False,
        "temp_dir_absent": True,
        "error": None,
    }

    if not skip_capture:
        probe_dir = None
        staged_bundle = None
        try:
            probe_dir = Path(tempfile.mkdtemp(prefix="boss-capture-probe-", dir=str(temp_root) if temp_root else None))
            cleanup["temp_dir_absent"] = False
            stage_start = time.monotonic()
            staged_bundle = stage_boss_bundle(probe_dir, boss_zip=boss_zip, boss_app=boss_app)
            stage_ms = _elapsed_ms(stage_start)

            boss_capture["attempted"] = True
            boss_capture, bootout_info = run_isolated_boss_capture(
                run_cmd,
                probe_dir,
                staged_bundle,
                gui_domain=console_session["gui_domain"],
                aqua_session_active=console_session["aqua_session_active"],
                home_dir=current_user["home"],
                timeout_seconds=capture_timeout,
                poll_interval_seconds=poll_interval_seconds,
                sleep_fn=sleep_fn,
            )
            boss_capture["timings_ms"]["stage_ms"] = stage_ms
            if boss_capture["timings_ms"].get("capture_ms") is not None:
                boss_capture["timings_ms"]["total_ms"] = stage_ms + boss_capture["timings_ms"]["capture_ms"]
            else:
                boss_capture["timings_ms"]["total_ms"] = stage_ms
            cleanup.update(bootout_info)

        except Exception as exc:
            boss_capture["ok"] = False
            boss_capture["error"] = f"probe staging/execution error: {exc}"
        finally:
            if staged_bundle is not None:
                try:
                    launch_services = run_launch_services_check(
                        run_cmd, staged_bundle, lsregister_path=lsregister_path,
                    )
                except Exception as exc:
                    launch_services = launch_services_result(staged_bundle)
                    launch_services["error"] = f"LaunchServices error: {exc}"
            if probe_dir is not None:
                try:
                    shutil.rmtree(probe_dir)
                    cleanup["temp_dir_removed"] = True
                except Exception as exc:
                    cleanup["error"] = f"failed to remove probe temp dir {probe_dir}: {exc}"
                cleanup["temp_dir_absent"] = not probe_dir.exists()


    return {
        "schema_version": SCHEMA_VERSION,
        "collected_at_utc": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "hostname": hostname,
        "current_user": current_user,
        "console_session": console_session,
        "power_and_lock": power_and_lock,
        "displays": displays,
        "versions": versions,
        "render_profile": render_profile,
        "boss_capture": boss_capture,
        "launch_services": launch_services,
        "cleanup": cleanup,
    }


def main(argv: Optional[list[str]] = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    source_group = parser.add_mutually_exclusive_group()
    source_group.add_argument("--boss-zip", type=Path, help="Path to a Boss.zip archive containing Boss.app")
    source_group.add_argument("--boss-app", type=Path, help="Path to an existing Boss.app bundle directory")
    parser.add_argument(
        "--skip-capture",
        action="store_true",
        help="Skip staging Boss.app, isolated capture, and LaunchServices checks",
    )
    parser.add_argument(
        "--capture-timeout",
        type=float,
        default=DEFAULT_CAPTURE_TIMEOUT_SECONDS,
        help="Maximum seconds to wait for isolated Boss --capture-to",
    )
    parser.add_argument("--host-name", help="Logical inventory hostname for report metadata")
    parser.add_argument("--json-out", type=Path, help="Optional path to also write the JSON report")
    args = parser.parse_args(argv)

    if not args.skip_capture and args.boss_zip is None and args.boss_app is None:
        parser.error("provide --boss-zip or --boss-app (or pass --skip-capture)")
    if args.capture_timeout <= 0:
        parser.error("--capture-timeout must be positive")

    report = collect_report(
        boss_zip=args.boss_zip,
        boss_app=args.boss_app,
        skip_capture=args.skip_capture,
        capture_timeout=args.capture_timeout,
        host_name=args.host_name,
    )
    serialized = json.dumps(report, indent=2, sort_keys=True) + "\n"
    if args.json_out is not None:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(serialized, encoding="utf-8")
    sys.stdout.write(serialized)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
