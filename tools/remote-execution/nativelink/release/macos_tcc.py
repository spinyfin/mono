"""Shared non-prompting macOS external-volume discovery and TCC authorization."""

import ctypes
from pathlib import Path
import plistlib
import subprocess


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


def tcc_preflight(service):
    """Query macOS TCC without prompting (0=allowed, 1=denied, 2=not_determined)."""
    tcc = ctypes.CDLL("/System/Library/PrivateFrameworks/TCC.framework/TCC")
    cf = ctypes.CDLL("/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation")
    cf.CFStringCreateWithCString.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_uint32]
    cf.CFStringCreateWithCString.restype = ctypes.c_void_p
    cf.CFRelease.argtypes = [ctypes.c_void_p]
    tcc.TCCAccessPreflight.argtypes = [ctypes.c_void_p, ctypes.c_void_p]
    tcc.TCCAccessPreflight.restype = ctypes.c_int
    ref = cf.CFStringCreateWithCString(None, service.encode("utf-8"), 0x08000100)
    if not ref:
        raise RuntimeError(f"CFStringCreateWithCString failed for {service}")
    try:
        return int(tcc.TCCAccessPreflight(ref, None))
    finally:
        cf.CFRelease(ref)


