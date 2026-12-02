#!/usr/bin/env bash
set -euo pipefail
source "${TEST_SRCDIR}/${TEST_WORKSPACE}/.buildkite/steps/checkleft-analysis-log.sh"
CI_EXECLOG_DIR="${TEST_TMPDIR}"
CI_CHECKLEFT_JAVA_LOG="${TEST_TMPDIR}/java.log"
printf 'old: discarding analysis cache\n' > "$CI_CHECKLEFT_JAVA_LOG"
CI_CHECKLEFT_LOG_OFFSET="$(wc -c < "$CI_CHECKLEFT_JAVA_LOG")"
printf 'ordinary build\n' >> "$CI_CHECKLEFT_JAVA_LOG"
ci_checkleft_analysis_finish
report="${CI_EXECLOG_DIR}/checkleft-analysis-discards.txt"
grep -q 'discard_events=0' "$report"
grep -q 'server_restarted=0' "$report"
printf 'WARNING: Discarding analysis cache\nwarning: discarding analysis cache\n' >> "$CI_CHECKLEFT_JAVA_LOG"
ci_checkleft_analysis_finish
grep -q 'discard_events=2' "$report"
grep -q 'server_restarted=0' "$report"
if grep -q 'old:' "$report"; then
  echo 'included a discard from before the measurement' >&2
  exit 1
fi
# A missing log must be reported as unavailable, never as zero discards.
CI_CHECKLEFT_JAVA_LOG="${TEST_TMPDIR}/missing.log"
ci_checkleft_analysis_finish > "${TEST_TMPDIR}/unavailable.txt"
grep -q 'java.log unavailable' "${TEST_TMPDIR}/unavailable.txt"
grep -q 'discard_events=unavailable' "${TEST_TMPDIR}/unavailable.txt"
grep -q 'server_restarted=0' "${TEST_TMPDIR}/unavailable.txt"
if grep -q 'discard_events=0' "${TEST_TMPDIR}/unavailable.txt"; then
  echo 'unreadable log reported as zero discards' >&2
  exit 1
fi

# --- server restart: stale byte offset must not be applied -----------------
ci_set_exit_trap() { :; }
export BAZEL_STARTUP_FLAGS=""
export CI_BAZEL_FLAGS=""
output_base="${TEST_TMPDIR}/output-base"
mkdir -p "$output_base"
printf 'old-server: Discarding analysis cache\n' > "${output_base}/java.log.111"
ln -s java.log.111 "${output_base}/java.log"
printf '111\n' > "${TEST_TMPDIR}/mock-pid"
printf '%s\n' '#!/bin/bash' \
  'key=""' \
  'for arg in "$@"; do key="$arg"; done' \
  "case \"\$key\" in" \
  "  output_base) printf '%s\\n' '${output_base}' ;;" \
  "  server_pid) cat '${TEST_TMPDIR}/mock-pid' ;;" \
  "  *) printf 'unexpected bazel info %s\\n' \"\$*\" >&2; exit 1 ;;" \
  "esac" > "${TEST_TMPDIR}/mock-bazel"
chmod +x "${TEST_TMPDIR}/mock-bazel"
export CI_REAL_BAZEL="${TEST_TMPDIR}/mock-bazel"
CI_EXECLOG_DIR="${TEST_TMPDIR}/restart"
mkdir -p "$CI_EXECLOG_DIR"
ci_checkleft_analysis_start
[[ "$CI_CHECKLEFT_SERVER_PID" == "111" ]]
[[ "$CI_CHECKLEFT_JAVA_LOG_REAL" == "java.log.111" ]]
# Restart: new pid, new log file, symlink moves. The old offset points into
# a file the finish step no longer reads.
printf '222\n' > "${TEST_TMPDIR}/mock-pid"
printf 'new-server has no prior cache\n' > "${output_base}/java.log.222"
ln -sf java.log.222 "${output_base}/java.log"
ci_checkleft_analysis_finish > "${TEST_TMPDIR}/restarted.txt"
grep -q 'bazel server restarted' "${TEST_TMPDIR}/restarted.txt"
grep -q 'start_pid=111' "${TEST_TMPDIR}/restarted.txt"
grep -q 'finish_pid=222' "${TEST_TMPDIR}/restarted.txt"
grep -q 'server_restarted=1' "${TEST_TMPDIR}/restarted.txt"
if grep -q 'old-server' "${TEST_TMPDIR}/restarted.txt"; then
  echo 'applied a stale offset into the previous server log' >&2
  exit 1
fi
grep -q 'discard_events=0' "${TEST_TMPDIR}/restarted.txt"

# Same pid, but the java.log symlink moved: still a restart.
printf '111\n' > "${TEST_TMPDIR}/mock-pid"
printf 'old-server-2: Discarding analysis cache\n' > "${output_base}/java.log.111"
ln -sf java.log.111 "${output_base}/java.log"
ci_checkleft_analysis_start
printf 'fresh-log after swap\nWARNING: Discarding analysis cache\n' > "${output_base}/java.log.333"
ln -sf java.log.333 "${output_base}/java.log"
ci_checkleft_analysis_finish > "${TEST_TMPDIR}/symlink-moved.txt"
grep -q 'bazel server restarted' "${TEST_TMPDIR}/symlink-moved.txt"
grep -q 'server_restarted=1' "${TEST_TMPDIR}/symlink-moved.txt"
# Offset reset, so the new log's discard is counted rather than skipped.
grep -q 'discard_events=1' "${TEST_TMPDIR}/symlink-moved.txt"
