#!/usr/bin/env bash
# Shared checkleft runner helpers for checks.sh and integrity-checkleft.sh.
#
# Keeping the full-scope invocation in one helper lets checks.sh reuse
# integrity-checkleft.sh's exact `bin/checkleft run --all` semantics without
# re-sourcing ci-env.sh (which owns tag sync, the remote watchdog, and the
# EXIT trap).

ci_run_checkleft() {
  RUST_LOG="${RUST_LOG:-checkleft::runner=info}" CLICOLOR_FORCE=1 bin/checkleft run "$@"
}

ci_run_checkleft_full_scope() {
  ci_run_checkleft --all
}

# Run normal diff+metadata checks first (preserving the fast path for ordinary
# changes and ensuring checkleft refreshes/deepens shallow history before git
# inspects the changed paths). When any CHECKS.yaml or CHECKS.toml changed at
# root or any depth, also run full-scope checks (--all) so untouched files and
# untouched lines are evaluated under the new rules.
ci_run_checks_with_scope_guard() {
  local steps_dir="$1"
  local normal_rc=0
  local scope_rc=0
  local full_rc=0
  local config_changes=""

  echo "--- [checks] running checks"
  # checkleft already defaults --show-progress off outside an interactive
  # terminal (see should_show_progress in tools/checkleft/src/main.rs), which
  # covers CI. Leave it on auto rather than forcing it, so the log stays
  # readable and the automated log-excerpt collector can find the failure.
  # Retain per-check elapsed_ms in real CI logs for configuration/cache regressions.
  ci_run_checkleft || normal_rc=$?

  # Exit 3 means checkleft could not determine the changeset; fail visibly
  # without running a second scope probe that would mask that error.
  if (( normal_rc == 3 )); then
    return "$normal_rc"
  fi

  config_changes="$(python3 "${steps_dir}/checkleft_scope.py")" || scope_rc=$?
  if (( scope_rc != 0 )); then
    echo "^^^ +++" >&2
    echo "[checks] error: failed to resolve CHECKS config change scope (exit ${scope_rc})." >&2
    if (( normal_rc != 0 )); then
      return "$normal_rc"
    fi
    return "$scope_rc"
  fi

  if [[ -z "$config_changes" ]]; then
    return "$normal_rc"
  fi

  echo "--- [checks] CHECKS config changed; running full-scope checks (--all)"
  printf '%s\n' "$config_changes"
  ci_run_checkleft_full_scope || full_rc=$?

  if (( normal_rc != 0 )); then
    return "$normal_rc"
  fi
  return "$full_rc"
}
