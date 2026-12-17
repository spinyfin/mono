#!/usr/bin/env bash
# Populate the release cache before the publishing step acquires its lock.
# Same Mac queue, remote policy, tool mode and Boss flags as boss-release.sh.
# Shake credentials may reach the same remote workers/cache as the release app;
# signing credentials are neither loaded nor exported here.
set -euo pipefail
CI_REMOTE_EXECUTION_ALLOWED=1
CI_BAZEL_STEP_FLAGS="--compilation_mode=opt"
source "$(dirname "${BASH_SOURCE[0]}")/ci-env.sh"
die() { echo "ERROR: $*" >&2; exit 1; }
echo "--- :key: [boss-release-warm] preparing release build credentials"
source "$(dirname "${BASH_SOURCE[0]}")/boss-release-build.sh"
ci_boss_release_build_setup
echo "--- :package: [boss-release-warm] preparing app packaging"
tools/boss/app-macos/scripts/stub-ghosttykit-xcframework.sh
echo "--- :bazel: [boss-release-warm] warming the opt release build cache"
bazel build "${BUILD_FLAGS[@]}" //tools/boss/app-macos:Boss
# These two tests require a complete bundle. Keep them gating publication,
# using the already-built opt app rather than rebuilding a fastbuild bundle.
echo "--- :test_tube: [boss-release-warm] testing release packaging and signing plan"
bazel test "${BUILD_FLAGS[@]}" --test_output=errors \
  //tools/boss/installer:boss_pkg_payload_contains_engine_binary_test \
  //tools/boss/installer:sign_boss_app_plan_test
