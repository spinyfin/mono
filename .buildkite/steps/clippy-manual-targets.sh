#!/usr/bin/env bash
# clippy-manual-targets.sh — Clippy for Rust targets that `//...` skips.
#
# Bazel target wildcards skip targets tagged `manual`, so the main
# build + Clippy invocation never lints them (for example
# //tools/boss/engine/core:tmux_recovery_integration_test and the macOS-only
# //tools/boss/engine/core:coordinator_codex_live_test). This sources into a
# step after ci-env.sh and provides clippy_manual_targets, which lints exactly
# those targets with --output_groups=clippy_checks only: they are linted but
# neither built nor executed. Credentialed live tests are never run.
#
# Integrity (integrity-bazel.sh) and required macOS PR/merge coverage
# (mac-app-build.sh) both call clippy_manual_targets with no arguments so the
# selected set cannot drift. bazel-build-test.sh passes the same exclusions as
# its //... build. mac_app_build_decision.py uses MANUAL_RUST_QUERY, which
# must stay the same expression as the cquery below (mac_app_build_decision_test
# compares them).
#
# Usage: clippy_manual_targets [-//excluded/pattern/... ...]
# Each argument is a negative pattern (leading "-") limiting the scope to match
# the calling step's own target set.

clippy_manual_targets() {
  local scope="//..."
  local universe="//..."
  local pattern
  for pattern in "$@"; do
    scope+=" except ${pattern#-}"
    universe+=",${pattern}"
  done

  # `query` does not register --compilation_mode or build-only configs
  # (--config=ci-strip, --config=ci-remote). CI_BAZEL_FLAGS carries those after
  # ci-env.sh appends step flags, and REPOBIN_BAZEL_FLAGS still includes
  # --config=ci-remote when the step executes remotely. Use `cquery` with the
  # step's own flags so the config is valid and the just-finished Clippy build's
  # analysis cache is reused. The bazel() wrapper merges stderr into stdout, so
  # a captured invocation would treat progress/warning text as labels: call the
  # real binary and keep stderr on the step log.
  # Restrict the analysis universe too: `except` filters query results but
  # still configures excluded targets when cquery infers its universe. Those
  # macOS targets cannot be analyzed on Linux agents.
  local bazel_bin="${CI_REAL_BAZEL:-}"
  if [[ -z "$bazel_bin" ]]; then
    bazel_bin="$(type -P bazel || true)"
  fi
  if [[ -z "$bazel_bin" ]]; then
    echo "[clippy-manual] error: bazel binary not found" >&2
    return 1
  fi

  local query_status=0
  local targets
  # shellcheck disable=SC2086 # startup and CI_BAZEL_FLAGS are word lists.
  targets=$("$bazel_bin" \
    ${CI_BAZEL_STARTUP_FLAGS:-} \
    cquery \
    ${CI_BAZEL_FLAGS:-} \
    --universe_scope="$universe" \
    --keep_going --noshow_progress --color=no --curses=no \
    --output=starlark --starlark:expr='str(target.label)' \
    "attr(tags, '\\bmanual\\b', kind('rust_.* rule', ${scope}))") || query_status=$?
  if ((query_status != 0)); then
    echo "[clippy-manual] manual-target query FAILED (exit ${query_status})" >&2
    if [[ -n "$targets" ]]; then
      echo "[clippy-manual] query stdout (discarded):" >&2
      printf '%s\n' "$targets" >&2
    fi
    return 1
  fi

  local labels="" line
  while IFS= read -r line; do
    case "$line" in
      @@//*) line="${line#@@}" ;;
      @//*) line="${line#@}" ;;
    esac
    [[ "$line" == //* ]] || continue
    line="${line%% *}"
    labels+="${labels:+ }${line}"
  done <<< "$targets"
  if [[ -z "$labels" ]]; then
    echo "[clippy-manual] no manual Rust targets"
    return 0
  fi
  # Word splitting of the label list is intended; labels contain no spaces.
  # shellcheck disable=SC2086
  bazel_verify_only build --skip_incompatible_explicit_targets --aspects=@rules_rust//rust:defs.bzl%rust_clippy_aspect --output_groups=clippy_checks --verbose_failures --keep_going -- $labels
}
