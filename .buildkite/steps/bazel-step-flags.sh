#!/bin/bash
# bazel-step-flags.sh -- extra analysis-affecting flags a CI step's tool-install
# shares with its main bazel command.
#
# Sourced by ci-env.sh (and by its test); defines functions only, no side
# effects. ci_resolve_bazel_step_flags prints a flag list on stdout.
#
# Why: repobin hardcodes --compilation_mode=opt, and bazel_verify_only selects
# --config=ci-strip. If the bootstrap `bazel build //tools/repobin:repobin`
# does not pass the same --config / -c / --define values as the command that
# follows, Bazel prints "Build option ... has changed, discarding analysis
# cache" and re-analyses the graph (a few seconds per step, more on //...).
# The flags resolved here are appended to CI_BAZEL_FLAGS and exported as
# REPOBIN_BAZEL_BUILD_FLAGS (which repobin appends to `build` / `cquery` only,
# for later `bin/<tool>` dispatches) so one server keeps the cache. `repobin install` itself only writes bin/ symlinks.
#
# A step may set CI_BAZEL_STEP_FLAGS before sourcing ci-env.sh; a non-empty
# value is used as-is. Otherwise:
#   CI_BAZEL_CHECKLEFT=1    → --compilation_mode=fastbuild
#                             plus, on Darwin only,
#                             --@rules_rust//rust/settings:pipelined_compilation=true
#                             (shared by checks.sh and integrity-checkleft.sh so
#                             repobin bootstrap and checkleft provisioning
#                             stay on one configuration; //tools/checkleft:checkleft_opt
#                             keeps checkleft's Wasmtime runtime in opt via a
#                             target-level transition)
#   CI_BAZEL_VERIFY_ONLY=1  → --config=ci-strip --compilation_mode=fastbuild
#                             plus Darwin-only pipelined_compilation=true
#                             --//tools/boss/installer:placeholder_build_identity=true
#                             (matches bazel_verify_only)
#   unset                   → --compilation_mode=fastbuild
#                             (fallback for a step that sets neither variable)
# Linux omits pipelined_compilation so it stays at the rules_rust default
# (false), matching `build:linux` in .bazelrc. Darwin keeps it on so macOS
# CI, workers (`build:agent`), and local Clippy share one action key.
# Undo Linux: flip `build:linux` in .bazelrc from false to true. Linux omits
# this command-line flag, so that bazelrc line is the only setting.
# The last flag makes the engine binaries compile a constant, obviously fake
# build identity (commit sha) instead of the real one, so a new commit does not
# recompile, relink or re-run Clippy on `engine` / `engine_fixture_test`. Release
# builds (--config=release) and local builds never get it; combined with --stamp
# it fails analysis, and sign-boss-app.sh refuses to package an engine carrying it.
#
# OFF SWITCH: set CI_BAZEL_REAL_BUILD_IDENTITY=1 in a verification step's
# environment (before sourcing ci-env.sh) to drop that flag and restore the real
# commit identity in that step's builds. It is the only setting involved.
#
# Release steps set CI_BAZEL_STEP_FLAGS=--compilation_mode=opt to match
# `bazel build -c opt`. --config=release and credential --defines stay on
# the Boss.app compile only: they stamp the binary and embed secrets, and must
# not re-key tool-install. That command is the documented exception.

# Darwin (macOS CI): pipelined_compilation=true so Clippy can consume
# dependency metadata. Linux: omit the flag (rules_rust default false),
# matching `build:linux` in .bazelrc. OS_TYPE is set by ci-env.sh; fall
# back to uname when this function is called from tests.
ci_pipelined_compilation_flag() {
  local os="${OS_TYPE:-$(uname -s | tr '[:upper:]' '[:lower:]')}"
  if [[ "$os" == "linux" ]]; then
    return 0
  fi
  printf '%s' "--@rules_rust//rust/settings:pipelined_compilation=true"
}

ci_resolve_bazel_step_flags() {
  if [[ -n "${CI_BAZEL_STEP_FLAGS:-}" ]]; then
    printf '%s\n' "$CI_BAZEL_STEP_FLAGS"
    return 0
  fi
  local pipelined
  pipelined="$(ci_pipelined_compilation_flag)"
  if [[ "${CI_BAZEL_CHECKLEFT:-}" == "1" ]]; then
    printf '%s\n' "--compilation_mode=fastbuild${pipelined:+ ${pipelined}}"
    return 0
  fi
  if [[ "${CI_BAZEL_VERIFY_ONLY:-}" == "1" ]]; then
    local flags="--config=ci-strip --compilation_mode=fastbuild${pipelined:+ ${pipelined}}"
    if [[ "${CI_BAZEL_REAL_BUILD_IDENTITY:-}" != "1" ]]; then
      flags="${flags} --//tools/boss/installer:placeholder_build_identity=true"
    fi
    printf '%s\n' "$flags"
    return 0
  fi
  printf '%s\n' "--compilation_mode=fastbuild"
}

# Fold the resolved step flags into the CI bazel exports. REPOBIN_BAZEL_FLAGS
# is what repobin passes to every command, including `bazel query`, so it
# captures CI_BAZEL_FLAGS before the step flags are appended. The step flags
# go on CI_BAZEL_FLAGS and REPOBIN_BAZEL_BUILD_FLAGS (build / cquery only).
ci_export_bazel_step_flags() {
  CI_BAZEL_STEP_FLAGS="$(ci_resolve_bazel_step_flags)"
  export CI_BAZEL_STEP_FLAGS
  export REPOBIN_BAZEL_FLAGS="$CI_BAZEL_FLAGS"
  export CI_BAZEL_FLAGS="$CI_BAZEL_FLAGS${CI_BAZEL_STEP_FLAGS:+ ${CI_BAZEL_STEP_FLAGS}}"
  export REPOBIN_BAZEL_BUILD_FLAGS="$CI_BAZEL_STEP_FLAGS"
}

# Both Mac release steps use exactly this configuration. Credentials use
# --define because rules_rust includes them in the rustc action cache key and
# environment for option_env!; --action_env alone does not. A remote failure
# fails the step: ci-remote already sets --noremote_local_fallback, and this
# command must not override it. If the workers stop answering after prepare
# has pushed the tag, retry the step once the executor is healthy. Plain
# bazel build with toplevel downloads, rather than bazel_verify_only, puts
# the zip on the agent for signing. Warm overrides only output selection and
# downloads: its aspect retains these configurations but builds no stamped tail.
# Never print this array: it contains the shake credentials embedded in the app.
ci_boss_release_build_flags() {
  BUILD_FLAGS=(
    --config=release
    -c opt
    --define=BOSS_SHAKE_APP_ID="$BOSS_SHAKE_APP_ID"
    --define=BOSS_SHAKE_INSTALLATION_ID="$BOSS_SHAKE_INSTALLATION_ID"
    --define=BOSS_SHAKE_PRIVATE_KEY_PEM="$BOSS_SHAKE_PRIVATE_KEY_PEM"
    --remote_download_outputs=toplevel
  )
}
