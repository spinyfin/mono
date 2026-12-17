#!/usr/bin/env bash
# Best-effort cache population, independent of the publishing step's lock.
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
# Keep --stamp and all analysis flags identical to release. Select only safe
# dependency outputs, rather than building a different --nostamp app. Replacing
# the default output group prevents building the version leaves and their
# binaries, version plist, bundle and signing actions. Nothing is needed locally.
bazel build "${BUILD_FLAGS[@]}" --remote_download_outputs=minimal \
  --aspects=//.buildkite:release_warm.bzl%release_warm \
  --output_groups=boss_release_unstamped //tools/boss/app-macos:Boss
