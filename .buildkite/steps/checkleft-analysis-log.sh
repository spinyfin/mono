#!/usr/bin/env bash
# Capture analysis-cache discards after the CI bootstrap, including provisioning
# and Clippy subprocesses whose successful stderr is otherwise hidden.
ci_checkleft_analysis_start() {
  local output_base
  output_base="$("${CI_REAL_BAZEL:?}" $BAZEL_STARTUP_FLAGS info $CI_BAZEL_FLAGS output_base)"
  CI_CHECKLEFT_JAVA_LOG="${output_base}/java.log"
  CI_CHECKLEFT_LOG_OFFSET=0
  if [[ -f "$CI_CHECKLEFT_JAVA_LOG" ]]; then
    CI_CHECKLEFT_LOG_OFFSET="$(wc -c < "$CI_CHECKLEFT_JAVA_LOG")"
  fi
  ci_set_exit_trap 'ci_checkleft_analysis_finish'
}

ci_checkleft_analysis_finish() {
  local report="${CI_EXECLOG_DIR:?}/checkleft-analysis-discards.txt"
  if [[ ! -r "$CI_CHECKLEFT_JAVA_LOG" ]]; then
    echo "[checkleft-analysis] java.log unavailable: ${CI_CHECKLEFT_JAVA_LOG}"
    return 0
  fi
  tail -c "+$((CI_CHECKLEFT_LOG_OFFSET + 1))" "$CI_CHECKLEFT_JAVA_LOG" |
    awk 'tolower($0) ~ /discarding analysis cache/ { print; count++ }
      END { printf "[checkleft-analysis] post-bootstrap discard_events=%d\n", count }' > "$report"
  cat "$report"
}
