#!/bin/bash
#
# Script-level test for .buildkite/steps/macos-fseventsd-watchdog-check.sh
# and its wiring in .buildkite/steps/ci-env.sh.

set -euo pipefail

workspace="${TEST_SRCDIR:?}/${TEST_WORKSPACE:?}"
ci_env="${workspace}/.buildkite/steps/ci-env.sh"
check_sh="${workspace}/.buildkite/steps/macos-fseventsd-watchdog-check.sh"

failures=0
fail() {
  echo "FAIL: $*" >&2
  failures=$((failures + 1))
}

fixture="$(mktemp -d "${TEST_TMPDIR:?}/fseventsd-wd-check.XXXXXX")"
mkdir -p "${fixture}/bin"

annotate_log="${fixture}/annotations.log"
printf '%s\n' \
  '#!/bin/bash' \
  "printf '%s\n' \"\$*\" >> \"${annotate_log}\"" \
  > "${fixture}/bin/buildkite-agent"
chmod +x "${fixture}/bin/buildkite-agent"

# Verify ci-env.sh sources macos-fseventsd-watchdog-check.sh before repobin bootstrap.
python3 -c '
import sys
source = open(sys.argv[1], encoding="utf-8").read()
src_pos = source.index("source \"$(dirname \"${BASH_SOURCE[0]}\")/macos-fseventsd-watchdog-check.sh\"")
call_pos = source.index("ci_macos_check_fseventsd_watchdog \"$OS_TYPE\"", src_pos)
boot_pos = source.index("bazel build //tools/repobin:repobin", call_pos)
assert src_pos < call_pos < boot_pos
' "$ci_env"

run_check() {
  local os_type="$1" require_flag="$2"
  local out_file="${fixture}/stdout" err_file="${fixture}/stderr"
  : > "$annotate_log"
  local rc=0
  (
    PATH="${fixture}/bin:${PATH}" \
      CI_FSEVENTSD_WATCHDOG_PLIST="${fixture}/com.brianduff.fseventsd-watchdog.plist" \
      CI_FSEVENTSD_WATCHDOG_SCRIPT="${fixture}/fseventsd_watchdog.py" \
      CI_FSEVENTSD_WATCHDOG_STATE="${fixture}/state.json" \
      CI_FSEVENTSD_WATCHDOG_MAX_AGE_SECS="900" \
      CI_FSEVENTSD_WATCHDOG_WAIT_SECS="2" \
      CI_FSEVENTSD_WATCHDOG_NOW="1796100500" \
      CI_MACOS_REQUIRE_FSEVENTSD_WATCHDOG="$require_flag" \
      BUILDKITE_LABEL="Mac build" \
      BUILDKITE_JOB_ID="job-wd" \
      /bin/bash -c "set -euo pipefail; source '$check_sh'; ci_macos_check_fseventsd_watchdog '$os_type'"
  ) > "$out_file" 2> "$err_file" || rc=$?
  return "$rc"
}

# 1. Linux steps ignore the Darwin check completely.
rc=0
run_check linux 1 || rc=$?
[[ "$rc" -eq 0 ]] || fail "linux must skip check, got ${rc}"
[[ ! -s "${fixture}/stdout" && ! -s "${fixture}/stderr" ]] || fail "linux emitted unexpected output"

# 2. Pre-rollout Darwin host (no files yet, CI_MACOS_REQUIRE_FSEVENTSD_WATCHDOG unset):
#    warns loudly and posts warning annotation, but exits 0 so PRs ship inert.
rc=0
run_check darwin "" || rc=$?
[[ "$rc" -eq 0 ]] || fail "pre-rollout darwin should exit 0 with warning, got ${rc}"
grep -qxF "^^^ +++" "${fixture}/stdout" || fail "pre-rollout missing group expander"
grep -qF "NOT installed" "${fixture}/stderr" || fail "pre-rollout missing stderr warning"
grep -qF -- "--style warning" "$annotate_log" || fail "pre-rollout missing warning annotation"

# 3. CI_MACOS_REQUIRE_FSEVENTSD_WATCHDOG=1 with missing installation fails closed (exit 1).
rc=0
run_check darwin "1" || rc=$?
[[ "$rc" -eq 1 ]] || fail "required missing watchdog must exit 1, got ${rc}"
grep -qF "missing LaunchDaemon plist" "${fixture}/stderr" || fail "missing plist error not reported: $(cat "${fixture}/stderr")"
grep -qF -- "--style error" "$annotate_log" || fail "missing error annotation"

# 4. Installed plist present, but script or state missing -> fails closed even without require env var!
printf '<plist/>' > "${fixture}/com.brianduff.fseventsd-watchdog.plist"
rc=0
run_check darwin "" || rc=$?
[[ "$rc" -eq 1 ]] || fail "installed plist without script/state must exit 1, got ${rc}"
grep -qF "missing or non-executable watchdog script" "${fixture}/stderr" || fail "missing script not reported"

printf '#!/usr/bin/env python3\n' > "${fixture}/fseventsd_watchdog.py"
chmod +x "${fixture}/fseventsd_watchdog.py"
rc=0
run_check darwin "" || rc=$?
[[ "$rc" -eq 1 ]] || fail "installed plist+script without state.json must exit 1, got ${rc}"
grep -qF "missing watchdog state file" "${fixture}/stderr" || fail "missing state.json not reported"

# 5. Stale state (>900s old) -> fails closed.
printf '%s\n' '{"timestamp": 1796099000.0, "last_action": "ok", "restarts_total": 1}' > "${fixture}/state.json"
rc=0
run_check darwin "" || rc=$?
[[ "$rc" -eq 1 ]] || fail "stale state.json must exit 1, got ${rc}"
grep -qF "is stale" "${fixture}/stderr" || fail "stale state error not reported: $(cat "${fixture}/stderr")"

# 6. restart_failed state -> fails closed.
printf '%s\n' '{"timestamp": 1796100450.0, "last_action": "restart_failed", "restarts_total": 0}' > "${fixture}/state.json"
rc=0
run_check darwin "" || rc=$?
[[ "$rc" -eq 1 ]] || fail "restart_failed state must exit 1, got ${rc}"
grep -qF "last restart attempt failed" "${fixture}/stderr" || fail "restart_failed error not reported"

# 7. Fresh healthy state -> succeeds cleanly (exit 0, no error annotation).
printf '%s\n' '{"timestamp": 1796100440.0, "last_action": "restarted", "restarts_total": 2}' > "${fixture}/state.json"
rc=0
run_check darwin "1" || rc=$?
[[ "$rc" -eq 0 ]] || fail "healthy watchdog must exit 0, got ${rc}; stderr=$(cat "${fixture}/stderr")"
grep -qF "fseventsd watchdog (" "${fixture}/stdout" || fail "healthy stdout line missing"
[[ ! -s "$annotate_log" ]] || fail "healthy check should not post annotations: $(cat "$annotate_log")"

# A fresh but repeatedly unmeasurable daemon is unhealthy; one miss is tolerated.
for count in 1 2; do
  printf '{"timestamp":1796100450,"last_action":"unavailable","consecutive_measurement_failures":%s}\n' "$count" > "${fixture}/state.json"
  rc=0
  run_check darwin 1 || rc=$?
  [[ "$rc" -eq "$((count - 1))" ]] || fail "unexpected unavailable health for count=$count"
done

# Pending attempts wait for their completed outcome, and fail after a bound.
for outcome in restarted restart_failed timeout; do
  printf '%s\n' '{"timestamp":1796100500,"last_action":"restart_pending"}' > "${fixture}/state.json"
  writer=""
  if [[ "$outcome" != timeout ]]; then
    (
      sleep 0.5
      printf '{"timestamp":1796100500,"last_action":"%s"}\n' "$outcome" > "${fixture}/next.json"
      mv "${fixture}/next.json" "${fixture}/state.json"
    ) &
    writer=$!
  fi
  rc=0
  run_check darwin 1 || rc=$?
  if [[ -n "$writer" ]]; then wait "$writer"; fi
  expected=1
  if [[ "$outcome" == restarted ]]; then expected=0; fi
  [[ "$rc" -eq "$expected" ]] || fail "pending -> $outcome returned $rc"
done

if [[ "$failures" -ne 0 ]]; then
  echo "${failures} assertion(s) failed" >&2
  exit 1
fi
echo "ok"
