#!/bin/bash
# macos-fseventsd-watchdog-check.sh -- verify the root fseventsd watchdog on
# macOS CI hosts before running Bazel commands.
#
# Sourced by ci-env.sh (and by its test); defines functions only, no side
# effects.
#
# Why: on the 16 GB macOS CI/RBE hosts, fseventsd leaks anonymous memory into
# internal-disk swap (up to 20-21 GB footprint / 16 GB swap on zakalwe on
# 2026-12-06, taking free disk space to 106 MB). The root LaunchDaemon
# com.brianduff.fseventsd-watchdog mitigates this by restarting fseventsd above
# 512 MiB physical footprint and writing world-readable state to
# /private/var/db/fseventsd-watchdog/state.json every 3 minutes.
#
# Enforcement modes on Darwin:
#   - Once any watchdog file is installed on the host (/Library/LaunchDaemons/
#     com.brianduff.fseventsd-watchdog.plist, the libexec script, or state.json)
#     OR CI_MACOS_REQUIRE_FSEVENTSD_WATCHDOG=1 is set in the agent environment
#     hook, a missing file, stale state (>900 s old), or restart_failed outcome
#     fails the step closed (returns 1) and posts a Buildkite error annotation.
#   - Before initial host rollout (none of the files exist yet and
#     CI_MACOS_REQUIRE_FSEVENTSD_WATCHDOG is unset), emits a loud warning and
#     Buildkite warning annotation without blocking builds while rollout is
#     pending.

CI_FSEVENTSD_WATCHDOG_PLIST="${CI_FSEVENTSD_WATCHDOG_PLIST:-/Library/LaunchDaemons/com.brianduff.fseventsd-watchdog.plist}"
CI_FSEVENTSD_WATCHDOG_SCRIPT="${CI_FSEVENTSD_WATCHDOG_SCRIPT:-/usr/local/libexec/fseventsd-monitor/fseventsd_watchdog.py}"
CI_FSEVENTSD_WATCHDOG_STATE="${CI_FSEVENTSD_WATCHDOG_STATE:-/private/var/db/fseventsd-watchdog/state.json}"

_ci_fseventsd_watchdog_hostname() {
  local host
  host="$(hostname -s 2>/dev/null || true)"
  if [[ -z "$host" ]]; then
    host="$(hostname 2>/dev/null || uname -n 2>/dev/null || echo unknown-mac)"
  fi
  printf '%s\n' "$host"
}

ci_macos_check_fseventsd_watchdog() {
  local os_type="$1"
  [[ "$os_type" == "darwin" ]] || return 0

  local host require py_bin
  host="$(_ci_fseventsd_watchdog_hostname)"
  require="${CI_MACOS_REQUIRE_FSEVENTSD_WATCHDOG:-}"

  if [[ ! -e "$CI_FSEVENTSD_WATCHDOG_PLIST" && ! -e "$CI_FSEVENTSD_WATCHDOG_SCRIPT" && ! -e "$CI_FSEVENTSD_WATCHDOG_STATE" && "$require" != "1" ]]; then
    echo "^^^ +++"
    echo "[ci-env] warning: fseventsd watchdog (com.brianduff.fseventsd-watchdog) is NOT installed on ${host}. Run \`sudo /usr/bin/python3 <checkout>/tools/remote-execution/fseventsd/install-fseventsd-monitor.py\` on ${host} and set CI_MACOS_REQUIRE_FSEVENTSD_WATCHDOG=1 in the agent environment hook (see tools/remote-execution/README.md, \"fseventsd monitoring\")." >&2
    if command -v buildkite-agent > /dev/null 2>&1; then
      buildkite-agent annotate --style warning --context "ci-macos-fseventsd-watchdog-${BUILDKITE_JOB_ID:-unset}" \
        "${BUILDKITE_LABEL:-A step} on \`${host}\`: root \`fseventsd\` watchdog (\`com.brianduff.fseventsd-watchdog\`) is not yet installed. Roll out with \`sudo /usr/bin/python3 <checkout>/tools/remote-execution/fseventsd/install-fseventsd-monitor.py\` and see \`tools/remote-execution/README.md\`, \"fseventsd monitoring\"." || true
    fi
    return 0
  fi

  py_bin="/usr/bin/python3"
  if [[ ! -x "$py_bin" ]]; then
    py_bin="python3"
  fi

  local detail checker rc=0
  local -a args
  detail="$(
    if [[ ! -f "$CI_FSEVENTSD_WATCHDOG_PLIST" ]]; then
      echo "missing LaunchDaemon plist $CI_FSEVENTSD_WATCHDOG_PLIST"
      exit 1
    fi
    if [[ ! -f "$CI_FSEVENTSD_WATCHDOG_SCRIPT" || ! -x "$CI_FSEVENTSD_WATCHDOG_SCRIPT" ]]; then
      echo "missing or non-executable watchdog script $CI_FSEVENTSD_WATCHDOG_SCRIPT"
      exit 1
    fi
    if [[ ! -f "$CI_FSEVENTSD_WATCHDOG_STATE" ]]; then
      echo "missing watchdog state file $CI_FSEVENTSD_WATCHDOG_STATE"
      exit 1
    fi
    checker="$(dirname "${BASH_SOURCE[0]}")/../../tools/remote-execution/fseventsd/fseventsd_watchdog.py"
    args=(--check-state "$CI_FSEVENTSD_WATCHDOG_STATE")
    if [[ -n "${CI_FSEVENTSD_WATCHDOG_MAX_AGE_SECS:-}" ]]; then
      args+=(--max-age "$CI_FSEVENTSD_WATCHDOG_MAX_AGE_SECS")
    fi
    if [[ -n "${CI_FSEVENTSD_WATCHDOG_NOW:-}" ]]; then
      args+=(--now "$CI_FSEVENTSD_WATCHDOG_NOW")
    fi
    if [[ -n "${CI_FSEVENTSD_WATCHDOG_WAIT_SECS:-}" ]]; then
      args+=(--wait-seconds "$CI_FSEVENTSD_WATCHDOG_WAIT_SECS")
    fi
    "$py_bin" "$checker" "${args[@]}" 2>&1
  )" || rc=$?

  if [[ "$rc" -ne 0 ]]; then
    echo "^^^ +++"
    echo "[ci-env] error: fseventsd watchdog check FAILED on ${host}: ${detail}. Repair with \`sudo /usr/bin/python3 <checkout>/tools/remote-execution/fseventsd/install-fseventsd-monitor.py\` (see tools/remote-execution/README.md, \"fseventsd monitoring\")." >&2
    if command -v buildkite-agent > /dev/null 2>&1; then
      buildkite-agent annotate --style error --context "ci-macos-fseventsd-watchdog-${BUILDKITE_JOB_ID:-failed}" \
        "${BUILDKITE_LABEL:-A step} failed on \`${host}\`: root \`fseventsd\` watchdog check failed (${detail}). Repair with \`sudo /usr/bin/python3 <checkout>/tools/remote-execution/fseventsd/install-fseventsd-monitor.py\` and inspect \`/private/var/log/fseventsd-watchdog.log\`." || true
    fi
    return 1
  fi

  echo "--- [ci-env] fseventsd watchdog (${host}): ok (${detail})"
  return 0
}
