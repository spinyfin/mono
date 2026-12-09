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
# that can leave affected I/O waiting for approval.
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
import os
from pathlib import Path
import sys

sys.path.insert(0, sys.argv[1])
from macos_tcc import external_volumes, tcc_preflight

plist_override = os.environ.get("CI_MACOS_TCC_EXTERNAL_PLIST_FILE", "")
if plist_override:
    from unittest.mock import patch
    import subprocess
    with patch("macos_tcc.subprocess.run", return_value=subprocess.CompletedProcess(
            [], 0, stdout=Path(plist_override).read_bytes(), stderr=b"")):
        volumes = external_volumes()
else:
    volumes = external_volumes()
if not volumes:
    print("no external /Volumes/* mounts")
    sys.exit(0)
override = os.environ.get("CI_MACOS_TCC_PREFLIGHT_OVERRIDE", "")
if override:
    all_files, removable = [int(x.strip()) for x in override.split(",")]
else:
    all_files = tcc_preflight("kTCCServiceSystemPolicyAllFiles")
    removable = tcc_preflight("kTCCServiceSystemPolicyRemovableVolumes")

labels = {0: "allowed", 1: "denied", 2: "not_determined"}
summary = (
    f"FullDiskAccess={labels.get(all_files, all_files)} "
    f"RemovableVolumes={labels.get(removable, removable)} "
    f"external_volumes={volumes}"
)
print(summary)
if all_files != 0 and removable != 0:
    sys.exit(1)
' "$(dirname "${BASH_SOURCE[0]}")/../../tools/remote-execution/nativelink/release" 2>&1)" || rc=$?

  if [[ "$rc" -ne 0 ]]; then
    echo "^^^ +++"
    echo "[ci-env] error: macOS external-volume TCC preflight FAILED on ${host}: ${detail}. Refusing to touch /Volumes/* so buildkite-agent cannot trigger a host-blocking Removable Volumes dialog (for example after a Homebrew buildkite-agent upgrade). Grant Full Disk Access to the active buildkite-agent binary in System Settings > Privacy & Security > Full Disk Access (see tools/remote-execution/nativelink/macos-worker-signing.md)." >&2
    if command -v buildkite-agent > /dev/null 2>&1; then
      buildkite-agent annotate --style error --context "ci-macos-removable-volumes-${BUILDKITE_JOB_ID:-failed}" \
        "${BUILDKITE_LABEL:-A step} failed on \`${host}\`: \`buildkite-agent\` lacks macOS Full Disk Access / Removable Volumes authorization (${detail}). Refused before touching external storage so the host does not block on an interactive privacy prompt. Grant Full Disk Access to the active \`buildkite-agent\` binary; see \`tools/remote-execution/nativelink/macos-worker-signing.md\`." || true
    fi
    # Disable every loaded Buildkite LaunchAgent before disconnecting the
    # current agent, so launchd cannot immediately put it back in rotation.
    local label
    if command -v launchctl > /dev/null 2>&1; then
      while IFS= read -r label; do
        [[ -n "$label" ]] || continue
        launchctl disable "gui/$(id -u)/${label}" || return 1
      done < <(launchctl list | awk 'NR > 1 && $3 ~ /buildkite/ {print $3}')
    fi
    if command -v buildkite-agent > /dev/null 2>&1; then
      buildkite-agent stop || true
    fi
    return 1
  fi

  echo "--- [ci-env] macOS external-volume TCC (${host}): ok (${detail})"
  return 0
}
