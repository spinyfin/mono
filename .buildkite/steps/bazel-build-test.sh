#!/usr/bin/env bash
# bazel-build-test.sh — build + Clippy, then test //... in one step.
# Combines the former bazel-build and bazel-test steps so the test phase
# reuses the build phase's local bazel outputs instead of re-analyzing and
# rebuilding on a different agent (the bazel-any queue mixes darwin/linux
# hosts, so cross-step reuse wasn't guaranteed). bazel test already builds
# what it needs, but running an explicit build first keeps a plain build
# breakage attributable on its own, before any test ever runs.
# Apple-only Swift targets (//tools/boss/app-macos/..., //tools/boss/app-ios/...)
# and the macOS installer package (//tools/boss/installer/...) are excluded
# here; they run on the mac-app-build step on a macos-arm64 agent.
# //tools/boss/installer/... is excluded because boss_pkg_payload transitively
# depends on //tools/boss/app-macos:Boss (Swift), which has no Linux toolchain.
set -euo pipefail

# This step may execute its bazel actions on remote workers; ci-env.sh
# decides whether it does (see remote-execution.sh). It qualifies because
# nothing it passes to bazel is a credential and its build and
# test commands are run only for their result.
CI_REMOTE_EXECUTION_ALLOWED=1
CI_BAZEL_VERIFY_ONLY=1
source "$(dirname "${BASH_SOURCE[0]}")/ci-env.sh"
source "$(dirname "${BASH_SOURCE[0]}")/clippy-manual-targets.sh"

echo "--- [bazel-build] building and checking Clippy"

# Add to the default output groups so normal binaries still build. The same
# wildcard includes rust_test targets, covering their #[cfg(test)] code.
# Diagnostic policy is shared with normal builds through .bazelrc.
# Empty in a merge queue build, which stops at the first error. The test phase
# below always keeps going.
keep_going="$(ci_build_keep_going_flag)"
# shellcheck disable=SC2086 # unquoted so that an empty value adds no argument.
if ! bazel_verify_only build --aspects=@rules_rust//rust:defs.bzl%rust_clippy_aspect --output_groups=+clippy_checks --verbose_failures $keep_going -- //... -//tools/boss/app-macos/... -//tools/boss/app-ios/... -//tools/boss/installer/... -//lib/swift/... -//tools/capture-service/macos/...; then
  echo "^^^ +++"
  echo "[bazel-build] build/Clippy FAILED"
  exit 1
fi

# `//...` skips manual-tagged targets; lint them too (not built or run).
if ! clippy_manual_targets -//tools/boss/app-macos/... -//tools/boss/app-ios/... -//tools/boss/installer/... -//lib/swift/... -//tools/capture-service/macos/...; then
  echo "^^^ +++"
  echo "[bazel-build] manual-target Clippy FAILED"
  exit 1
fi

echo "[bazel-build] ok"

echo "--- [bazel-test] testing"

# Use a fresh directory so an agent checkout cannot report a previous job's BEP.
report_dir=$(mktemp -d "${TMPDIR:-/tmp}/bazel-flaky.XXXXXX")
test_status=0
# Before any test runs, mark the commit for the flaky-test gate below: a result
# the gate then fails to record keeps later builds of the commit red.
if ! python3 "$(dirname "${BASH_SOURCE[0]}")/flaky_test_gate.py" arm; then
  echo "^^^ +++"
  echo "[bazel-test] FAILED: flaky-test gate could not mark the commit (see above)"
  exit 1
fi
# ci-env's SIGTERM handler exits through this finalizer too. Preserve known
# flaky results even when Bazel or an upload is interrupted. A failed record
# write must exit 1 rather than trigger the infrastructure retry policy.
flaky_gate_finished=0
flaky_gate_on_exit() {
  if ((flaky_gate_finished == 0)); then
    python3 "$(dirname "${BASH_SOURCE[0]}")/flaky_test_gate.py" --interrupted "${report_dir}/events.json" "${report_dir}" || _CI_STEP_EXIT_STATUS=1
  fi
}
ci_set_exit_trap 'flaky_gate_on_exit'
# Preserve retry evidence even with minimal remote output downloads.
bazel_verify_only test --flaky_test_attempts=2 --remote_download_regex='.*testlogs/.*\.(log|xml)$' --build_event_json_file="${report_dir}/events.json" --nobuild_event_json_file_path_conversion --test_output=errors --keep_going -- //... -//tools/boss/app-macos/... -//tools/boss/app-ios/... -//tools/boss/installer/... -//lib/swift/... -//tools/capture-service/macos/... || test_status=$?

upload_status=0
python3 "$(dirname "${BASH_SOURCE[0]}")/upload-failed-test-logs.py" "${report_dir}/events.json" "${report_dir}/failed-test-logs" || upload_status=$?

report_status=0
python3 "$(dirname "${BASH_SOURCE[0]}")/report-flaky-tests.py" "${report_dir}/events.json" "${report_dir}" || report_status=$?
# A branch build fails when a test it adds or changes passed only on retry,
# whatever else happened: the gate also records that against the commit.
gate_status=0
python3 "$(dirname "${BASH_SOURCE[0]}")/flaky_test_gate.py" "${report_dir}/events.json" "${report_dir}" || gate_status=$?
flaky_gate_finished=1
if ((report_status == 0 && upload_status == 0 && gate_status == 0)); then
  rm -rf "$report_dir"
fi
# A reporting error must stay visible, and must never hide a test failure.
if ((test_status != 0)); then
  echo "^^^ +++"
  echo "[bazel-test] FAILED"
  if ((gate_status != 0)); then exit 1; fi
  exit "$test_status"
fi

if ((upload_status != 0)); then
  exit "$upload_status"
fi

if ((report_status != 0)); then
  echo "[bazel-test] flaky reporting FAILED"
  exit "$report_status"
fi

if ((gate_status != 0)); then
  echo "^^^ +++"
  echo "[bazel-test] FAILED: flaky-test gate (see above)"
  exit "$gate_status"
fi
echo "[bazel-test] ok"
