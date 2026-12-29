#!/usr/bin/env bash
# mac-app-build.sh — build and test Apple Swift targets on a macos-arm64 agent.
# Linux agents have no Swift toolchain; this step runs on Zakalwe-1 instead.
# Also builds the installer/pkg targets whose boss_pkg_payload rule transitively
# depends on //tools/boss/app-macos:Boss and therefore requires macOS.
# After that build it Clippy-lints the same unscoped `manual` rust_* set as
# integrity-bazel.sh (compile + Clippy only; those tests are not executed), and
# tests every non-`manual` test that only runs on macOS (macos_only_tests.py).
set -euo pipefail

# This step may execute its bazel actions on the remote macOS workers; ci-env.sh
# decides whether it does (see remote-execution.sh). It qualifies because
# nothing it passes to bazel is a credential and its build and
# test commands are run only for their result.
CI_REMOTE_EXECUTION_ALLOWED=1
CI_BAZEL_VERIFY_ONLY=1
source "$(dirname "${BASH_SOURCE[0]}")/ci-env.sh"
source "$(dirname "${BASH_SOURCE[0]}")/clippy-manual-targets.sh"

echo "--- :package: [mac-app-build] preparing app packaging"

# rules_swift_package_manager's swift_deps module extension runs
# `swift package describe` during every Bazel analysis, which needs a
# GhosttyKit.xcframework at the gitignored ThirdParty/ path (see the script
# for the full rationale). Materialize a parse-only stub if it's absent.
tools/boss/app-macos/scripts/stub-ghosttykit-xcframework.sh

# Boss.app assembly (the macos_application bundle, the staged .pkg payload, the
# unsigned .pkg, the release driver, and the test that inspects the payload)
# is the slowest stage and almost never fails when everything else here passes. A pull-request build
# or a merge-queue build therefore builds and tests
# everything except those targets. Builds of main, release branches and tags,
# and the mono-integrity pipeline (integrity-bazel.sh builds //...), still
# assemble. The decision is derived from the build's own branch metadata, so
# there is nothing to remember to set; anything not clearly a PR or queue build
# assembles. Native merge_group events also skip assembly regardless of branch name.
# Release checks also assemble and run the bundle-dependent installer tests
# here, so their coverage gates publication independently of cache warming.
assemble_app=1
if [[ -z "${BUILDKITE_TAG:-}" ]]; then
  case "${BUILDKITE_BRANCH:-}" in
    main | release*) ;;
    gh-readonly-queue/*) assemble_app=0 ;;
    *)
      if [[ -n "${BUILDKITE_PULL_REQUEST:-}" && "${BUILDKITE_PULL_REQUEST}" != "false" ]]; then
        assemble_app=0
      fi
      ;;
  esac
fi

# Native merge groups use the same artifact-independent target set as PRs.
# Building a payload test also builds its data dependencies, including Boss.app.
if [[ "${BUILDKITE_GITHUB_EVENT:-}" == "merge_group" ]]; then
  assemble_app=0
fi

echo "--- :bazel: [mac-app-build] building"
if ((assemble_app)); then
  echo "[mac-app-build] assembling Boss.app and the installer payload"
  bazel_verify_only build //tools/boss/app-macos/... //tools/boss/app-ios/... //tools/boss/installer/... //lib/swift/... //tools/capture-service/macos/...
else
  echo "[mac-app-build] skipping debug Boss.app assembly; building artifact-independent targets"
  bazel_verify_only build -- //tools/boss/app-macos/... //tools/boss/app-ios/... //tools/boss/installer/... //lib/swift/... //tools/capture-service/macos/... -//tools/boss/app-macos:Boss -//tools/boss/installer:boss_pkg_payload -//tools/boss/installer:boss_pkg_unsigned -//tools/boss/installer:release -//tools/boss/installer:boss_pkg_payload_contains_engine_binary_test -//tools/boss/installer:sign_boss_app_plan_test
fi

# Wildcards skip `manual` Rust targets. Linux bazel-build-test lints the
# compatible ones and skips the rest with --skip_incompatible_explicit_targets;
# that skip is a no-op for macOS-only live tests and must not be the required
# coverage. Lint the same unscoped set as integrity-bazel.sh (compile + Clippy
# only; the tests are not run and need no credentials).
echo "--- :bazel: [mac-app-build] manual-target Clippy"
if ! clippy_manual_targets; then
  echo "^^^ +++"
  echo "[mac-app-build] manual-target Clippy FAILED"
  exit 1
fi

# Outside the directories tested below, some tests only run on macOS.
# bazel-build-test skips them whenever it lands on a Linux agent, and passes, so
# this step is where they have to run. macos_only_tests.py derives the set from
# the Bazel graph; mac_app_build_decision.py uses the same file to decide which
# changes run this step. An empty or failed selection fails the step.
echo "--- :bazel: [mac-app-build] selecting macOS-only tests"
if ! selection=$(python3 "$(dirname "${BASH_SOURCE[0]}")/macos_only_tests.py"); then
  echo "^^^ +++"
  echo "[mac-app-build] selecting the macOS-only tests FAILED"
  exit 1
fi
echo "${selection}"
macos_only_tests=()
while IFS= read -r label; do
  macos_only_tests+=("${label}")
done <<<"${selection}"

# Run every macOS Swift test target, not just BossTests, so the UpdateCore
# module's tests (UpdateChecker / UpdateDownloader — the self-update download,
# verification, quarantine-strip, and staging logic) gate merges too.
# --build_tests_only prevents the wildcard from also building Boss.app. The
# wildcard picks up both //tools/boss/app-macos:BossTests and
# //tools/boss/app-macos/Tests/UpdateCore:UpdateTests.
#
# The selection is listed label by label, and Bazel aborts on a listed target
# that cannot build on this host, where a wildcard would skip it. A test can be
# that for a reason only the host knows: the tmux bundle guard is incompatible
# on a Mac with no tmux to bundle, which an external repository rule decides.
# --skip_incompatible_explicit_targets reports such a test as SKIPPED instead.
echo "--- :test_tube: [mac-app-build] testing macOS app and macOS-only tests"
bazel_verify_only test --skip_incompatible_explicit_targets --build_tests_only --test_output=errors //tools/boss/app-macos/... //tools/boss/app-ios/... //lib/swift/... //tools/capture-service/macos/... "${macos_only_tests[@]}"

# Gate the bundled-engine layout: boss_pkg_payload_contains_engine_binary_test
# asserts the packaged .pkg payload actually contains the engine binary at the
# name/path release.sh expects. bazel-build-test.sh excludes
# //tools/boss/installer/... entirely (its boss_pkg_payload rule needs the
# Swift/macOS toolchain this step provides), so this is the only CI step that
# can run it.
echo "--- :test_tube: [mac-app-build] testing installer"
if ((assemble_app)); then
  bazel_verify_only test --build_tests_only --test_output=errors //tools/boss/installer/...
else
  bazel_verify_only test --build_tests_only --test_output=errors -- //tools/boss/installer/... -//tools/boss/installer:boss_pkg_payload_contains_engine_binary_test -//tools/boss/installer:sign_boss_app_plan_test
fi

echo "[mac-app-build] ok"
