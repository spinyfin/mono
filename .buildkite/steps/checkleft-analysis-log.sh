#!/usr/bin/env bash
# Capture analysis-cache discards after the CI bootstrap, including provisioning
# and Clippy subprocesses whose successful stderr is otherwise hidden.
#
# java.log is a symlink to the current Bazel server's log. If the server
# restarts mid-step, the symlink moves to a fresh file and a byte offset
# recorded against the old file is stale. A restarted server also has no
# analysis cache to discard, so the expensive "lost the whole server" case
# would otherwise report discard_events=0. Record server_pid and the resolved
# log path at start, compare them at finish, and report a restart explicitly.

ci_checkleft_java_log_real() {
  local log="$1"
  if [[ -L "$log" ]]; then
    readlink "$log"
  elif [[ -e "$log" ]]; then
    printf '%s\n' "$log"
  fi
}

ci_checkleft_analysis_start() {
  local output_base
  output_base="$("${CI_REAL_BAZEL:?}" $BAZEL_STARTUP_FLAGS info $CI_BAZEL_FLAGS output_base)"
  CI_CHECKLEFT_JAVA_LOG="${output_base}/java.log"
  CI_CHECKLEFT_SERVER_PID="$("${CI_REAL_BAZEL}" $BAZEL_STARTUP_FLAGS info $CI_BAZEL_FLAGS server_pid)"
  CI_CHECKLEFT_JAVA_LOG_REAL="$(ci_checkleft_java_log_real "$CI_CHECKLEFT_JAVA_LOG")"
  CI_CHECKLEFT_LOG_OFFSET=0
  if [[ -f "$CI_CHECKLEFT_JAVA_LOG" ]]; then
    CI_CHECKLEFT_LOG_OFFSET="$(wc -c < "$CI_CHECKLEFT_JAVA_LOG")"
  fi
  ci_set_exit_trap 'ci_checkleft_analysis_finish'
}

ci_checkleft_analysis_finish() {
  local report="${CI_EXECLOG_DIR:?}/checkleft-analysis-discards.txt"
  local restarted=0
  local finish_pid=""
  local finish_real=""
  local start_pid="${CI_CHECKLEFT_SERVER_PID:-}"
  local start_real="${CI_CHECKLEFT_JAVA_LOG_REAL:-}"
  local offset="${CI_CHECKLEFT_LOG_OFFSET:-0}"

  if [[ -n "${CI_REAL_BAZEL:-}" ]]; then
    finish_pid="$("${CI_REAL_BAZEL}" $BAZEL_STARTUP_FLAGS info $CI_BAZEL_FLAGS server_pid 2>/dev/null || true)"
    if [[ -n "$start_pid" && -n "$finish_pid" && "$finish_pid" != "$start_pid" ]]; then
      restarted=1
    fi
  fi
  if [[ -n "${CI_CHECKLEFT_JAVA_LOG:-}" && -e "$CI_CHECKLEFT_JAVA_LOG" ]]; then
    finish_real="$(ci_checkleft_java_log_real "$CI_CHECKLEFT_JAVA_LOG")"
  fi
  if [[ -n "$start_real" && -n "$finish_real" && "$finish_real" != "$start_real" ]]; then
    restarted=1
  fi
  if (( restarted )); then
    # The recorded offset indexes the previous server's log. Scan the new
    # file from the start; a fresh server typically has nothing to discard.
    offset=0
  fi

  {
    if (( restarted )); then
      printf '[checkleft-analysis] bazel server restarted start_pid=%s finish_pid=%s start_log=%s finish_log=%s\n' \
        "${start_pid:-unknown}" "${finish_pid:-unknown}" \
        "${start_real:-unknown}" "${finish_real:-unknown}"
    fi
    if [[ ! -r "${CI_CHECKLEFT_JAVA_LOG:-}" ]]; then
      printf '[checkleft-analysis] java.log unavailable: %s\n' "${CI_CHECKLEFT_JAVA_LOG:-unset}"
      printf '[checkleft-analysis] post-bootstrap discard_events=unavailable server_restarted=%d\n' "$restarted"
    else
      tail -c "+$((offset + 1))" "$CI_CHECKLEFT_JAVA_LOG" |
        awk -v restarted="$restarted" '
          tolower($0) ~ /discarding analysis cache/ { print; count++ }
          END { printf "[checkleft-analysis] post-bootstrap discard_events=%d server_restarted=%d\n", count, restarted }
        '
    fi
  } > "$report"
  cat "$report"
}
