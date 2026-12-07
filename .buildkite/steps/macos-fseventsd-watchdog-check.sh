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
CI_FSEVENTSD_WATCHDOG_MAX_AGE_SECS="${CI_FSEVENTSD_WATCHDOG_MAX_AGE_SECS:-900}"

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

  local detail rc=0
  detail="$(
    "$py_bin" -c '
import json, os, sys, time

plist, script, state_path, max_age_s, now_override = sys.argv[1:6]
max_age = float(max_age_s)
now = float(now_override) if now_override else time.time()

if not os.path.isfile(plist):
    sys.exit(f"missing LaunchDaemon plist {plist}")
if not os.path.isfile(script) or not os.access(script, os.X_OK):
    sys.exit(f"missing or non-executable watchdog script {script}")
if not os.path.isfile(state_path):
    sys.exit(f"missing watchdog state file {state_path} (daemon has never completed a check)")
try:
    with open(state_path, encoding="utf-8") as fh:
        state = json.load(fh)
    if not isinstance(state, dict):
        raise ValueError("state root is not an object")
    ts = float(state["timestamp"])
    last_action = str(state.get("last_action", ""))
    restarts = int(state.get("restarts_total", 0))
except (OSError, ValueError, KeyError, TypeError) as err:
    sys.exit(f"unreadable watchdog state file {state_path}: {err}")

if ts <= 0 or last_action in ("", "init", "restart_pending"):
    sys.exit(f"watchdog state at {state_path} has not completed a check (last_action={last_action!r})")
if last_action == "restart_failed":
    sys.exit(f"watchdog last restart attempt failed (state={state_path}); see /private/var/log/fseventsd-watchdog.log")
age = now - ts
if age > max_age:
    sys.exit(f"watchdog state at {state_path} is stale ({age:.0f}s old > {max_age:.0f}s max); com.brianduff.fseventsd-watchdog is stopped or wedged")
print(f"last_action={last_action} age={age:.0f}s restarts_total={restarts}")
' "$CI_FSEVENTSD_WATCHDOG_PLIST" "$CI_FSEVENTSD_WATCHDOG_SCRIPT" "$CI_FSEVENTSD_WATCHDOG_STATE" "$CI_FSEVENTSD_WATCHDOG_MAX_AGE_SECS" "${CI_FSEVENTSD_WATCHDOG_NOW:-}" 2>&1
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
