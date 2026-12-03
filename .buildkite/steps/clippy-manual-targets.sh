#!/usr/bin/env bash
# clippy-manual-targets.sh — Clippy for Rust targets that `//...` skips.
#
# Bazel target wildcards skip targets tagged `manual`, so the main
# build + Clippy invocation never lints them (for example
# //tools/boss/engine/core:tmux_recovery_integration_test). This sources into a
# step after ci-env.sh and provides clippy_manual_targets, which lints exactly
# those targets with --output_groups=clippy_checks only: they are linted but
# neither built nor executed.
#
# Usage: clippy_manual_targets [-//excluded/pattern/... ...]
# Each argument is a negative pattern (leading "-") limiting the scope to match
# the calling step's own target set.

clippy_manual_targets() {
  local scope="//..."
  local pattern
  for pattern in "$@"; do
    scope+=" except ${pattern#-}"
  done
  local targets
  if ! targets=$(bazel query --keep_going --output=label "attr(tags, '\\bmanual\\b', kind('rust_.* rule', ${scope}))"); then
    echo "[clippy-manual] manual-target query FAILED" >&2
    return 1
  fi
  if [[ -z "$targets" ]]; then
    echo "[clippy-manual] no manual Rust targets"
    return 0
  fi
  # Word splitting of the label list is intended; labels contain no spaces.
  # shellcheck disable=SC2086
  bazel_verify_only build --aspects=@rules_rust//rust:defs.bzl%rust_clippy_aspect --output_groups=clippy_checks --verbose_failures --keep_going -- $targets
}
