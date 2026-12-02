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
printf 'WARNING: Discarding analysis cache\nwarning: discarding analysis cache\n' >> "$CI_CHECKLEFT_JAVA_LOG"
ci_checkleft_analysis_finish
grep -q 'discard_events=2' "$report"
if grep -q 'old:' "$report"; then
  echo 'included a discard from before the measurement' >&2
  exit 1
fi
# A missing log must be reported as unavailable, never as zero discards.
CI_CHECKLEFT_JAVA_LOG="${TEST_TMPDIR}/missing.log"
ci_checkleft_analysis_finish > "${TEST_TMPDIR}/unavailable.txt"
grep -q 'java.log unavailable' "${TEST_TMPDIR}/unavailable.txt"
