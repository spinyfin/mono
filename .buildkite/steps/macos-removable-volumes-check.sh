#!/bin/bash
# macos-removable-volumes-check.sh -- fail fast without prompting when a macOS
# CI agent with external /Volumes/* storage lacks TCC disk authorization.
#
# Sourced by ci-env.sh (and by its test); defines functions only, no side
# effects.
#
# Why: macOS attributes CI subprocesses (git, bazel, java, toolchains) to the
# responsible LaunchAgent binary (/opt/homebrew/Cellar/buildkite-agent@3/<ver>/
# bin/buildkite-agent). Because Homebrew builds are ad-hoc signed in versioned
# Cellar directories, a `brew upgrade buildkite-agent@3` or a new host without
# Full Disk Access / Removable Volumes permission loses its TCC grant. Touching
# /Volumes/ssd or /Volumes/build-storage then raises an interactive GUI prompt
# that blocks every process accessing that volume.
#
# `diskutil list -plist external` queries diskmanagementd over XPC without
# touching /Volumes/*, and `TCCAccessPreflight` queries tccd with preflight=yes,
# which never prompts and returns immediately (0=allowed, 1=denied,
# 2=not_determined). Running this before disk-cache setup or Bazel guarantees
# an ungranted CI agent fails the job cleanly instead of wedging the host.

_ci_removable_volumes_hostname() {
  local host
  host="$(hostname -s 2>/dev/null || true)"
  if [[ -z "$host" ]]; then
    host="$(hostname 2>/dev/null || uname -n 2>/dev/null || echo unknown-mac)"
  fi
  printf '%s\n' "$host"
}

ci_macos_check_removable_volumes() {
  local os_type="$1"
  [[ "$os_type" == "darwin" ]] || return 0

  local host py_bin detail rc=0
  host="$(_ci_removable_volumes_hostname)"
  py_bin="/usr/bin/python3"
  if [[ ! -x "$py_bin" ]]; then
    py_bin="python3"
  fi

  detail="$("$py_bin" -c '
import ctypes
import os
from pathlib import Path
import plistlib
import subprocess
import sys

plist_override = os.environ.get("CI_MACOS_TCC_EXTERNAL_PLIST_FILE", "")
if plist_override:
    raw = Path(plist_override).read_bytes()
else:
    proc = subprocess.run(
        ["/usr/sbin/diskutil", "list", "-plist", "external"],
        capture_output=True,
        check=False,
    )
    if proc.returncode != 0:
        msg = (proc.stderr or proc.stdout).decode("utf-8", errors="replace").strip()
        print(f"diskutil list -plist external failed (exit {proc.returncode}): {msg}")
        sys.exit(1)
    raw = proc.stdout

payload = plistlib.loads(raw)
mounts = set()
for disk in payload.get("AllDisksAndPartitions", []):
    if not isinstance(disk, dict):
        continue
    for entry in (disk, *disk.get("Partitions", []), *disk.get("APFSVolumes", [])):
        if not isinstance(entry, dict):
            continue
        mount = entry.get("MountPoint")
        if isinstance(mount, str) and mount.startswith("/Volumes/") and len(Path(mount).parts) == 3:
            mounts.add(mount.rstrip("/"))
volumes = sorted(mounts)
if not volumes:
    print("no external /Volumes/* mounts")
    sys.exit(0)

override = os.environ.get("CI_MACOS_TCC_PREFLIGHT_OVERRIDE", "")
if override:
    parts = [int(x.strip()) for x in override.split(",")]
    if len(parts) != 2:
        raise ValueError("CI_MACOS_TCC_PREFLIGHT_OVERRIDE must be all_files,removable")
    all_files, removable = parts
else:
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

    all_files = preflight("kTCCServiceSystemPolicyAllFiles")
    removable = preflight("kTCCServiceSystemPolicyRemovableVolumes")

labels = {0: "allowed", 1: "denied", 2: "not_determined"}
summary = (
    f"FullDiskAccess={labels.get(all_files, all_files)} "
    f"RemovableVolumes={labels.get(removable, removable)} "
    f"external_volumes={volumes}"
)
print(summary)
if all_files != 0 and removable != 0:
    sys.exit(1)
' 2>&1)" || rc=$?

  if [[ "$rc" -ne 0 ]]; then
    echo "^^^ +++"
    echo "[ci-env] error: macOS external-volume TCC preflight FAILED on ${host}: ${detail}. Refusing to touch /Volumes/* so buildkite-agent cannot trigger a host-blocking Removable Volumes dialog (for example after a Homebrew buildkite-agent upgrade). Grant Full Disk Access to the active buildkite-agent binary in System Settings > Privacy & Security > Full Disk Access (see tools/remote-execution/nativelink/macos-worker-signing.md)." >&2
    if command -v buildkite-agent > /dev/null 2>&1; then
      buildkite-agent annotate --style error --context "ci-macos-removable-volumes-${BUILDKITE_JOB_ID:-failed}" \
        "${BUILDKITE_LABEL:-A step} failed on \`${host}\`: \`buildkite-agent\` lacks macOS Full Disk Access / Removable Volumes authorization (${detail}). Refused before touching external storage so the host does not block on an interactive privacy prompt. Grant Full Disk Access to the active \`buildkite-agent\` binary; see \`tools/remote-execution/nativelink/macos-worker-signing.md\`." || true
    fi
    return 1
  fi

  echo "--- [ci-env] macOS external-volume TCC (${host}): ok (${detail})"
  return 0
}
