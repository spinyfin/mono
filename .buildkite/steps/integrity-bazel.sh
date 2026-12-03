#!/usr/bin/env bash
# integrity-bazel.sh — full-repo bazel build + Clippy + test on macOS.
#
# Runs bazel build //... followed by bazel test //... on a macos-arm64 agent.
# Unlike the PR pipeline's bazel-build/bazel-test steps (Linux, Swift excluded),
# this step runs on macOS and covers the full //... target set — including
# //tools/boss/app-macos/... and //tools/boss/installer/... that require the
# Swift/macOS toolchain.
#
# GhosttyKit stub: rules_swift_package_manager runs `swift package describe`
# during Bazel analysis.  A stub xcframework satisfies the SPM manifest parse
# without requiring a real GhosttyKit build.  Same setup as mac-app-build.sh
# and boss-release.sh.
set -euo pipefail

# This step may execute its bazel actions on remote workers; ci-env.sh
# decides whether it does (see remote-execution.sh). It qualifies because
# nothing it passes to bazel is a credential and its build and
# test commands are run only for their result.
CI_REMOTE_EXECUTION_ALLOWED=1
CI_BAZEL_VERIFY_ONLY=1
source "$(dirname "${BASH_SOURCE[0]}")/ci-env.sh"
source "$(dirname "${BASH_SOURCE[0]}")/clippy-manual-targets.sh"

echo "--- [integrity-bazel] verifying"
echo "[integrity-bazel] agent: $(uname -a)"

# swift_deps runs `swift package describe` during Bazel analysis, which needs
# a GhosttyKit.xcframework at the gitignored ThirdParty/ path (see the script
# for the full rationale). Materialize a parse-only stub if it's absent.
tools/boss/app-macos/scripts/stub-ghosttykit-xcframework.sh

echo "--- [integrity-bazel] bazel build + Clippy //..."
# Keep the default build outputs and lint all Rust targets, including tests.
if ! bazel_verify_only build --aspects=@rules_rust//rust:defs.bzl%rust_clippy_aspect --output_groups=+clippy_checks --verbose_failures --keep_going //...; then
  echo "^^^ +++"
  echo "[integrity-bazel] build/Clippy FAILED"
  exit 1
fi

# `//...` skips manual-tagged targets; lint them too (not built or run).
if ! clippy_manual_targets; then
  echo "^^^ +++"
  echo "[integrity-bazel] manual-target Clippy FAILED"
  exit 1
fi

echo "--- [integrity-bazel] bazel test //..."
bazel_verify_only test --test_output=errors --keep_going //...

echo "[integrity-bazel] ok"
