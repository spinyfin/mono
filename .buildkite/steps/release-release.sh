#!/usr/bin/env bash
# Builds the source checkout's release CLI for the two supported platforms.
# Release-state work (versioning, drafts, checksums, and publishing) belongs to
# bin/release; this script owns only Buildkite fan-out and product builds.
set -euo pipefail

RELEASE_LOG_PREFIX="release-release"
# Match `bazel build -c opt` below. Override ci-env.sh's default fastbuild so
# tool-install does not discard the analysis cache when the product build starts.
CI_BAZEL_STEP_FLAGS="--compilation_mode=opt"
source "$(dirname "${BASH_SOURCE[0]}")/ci-env.sh"

CONFIG="tools/release/release.toml"
TARGET="//tools/release:release"

# die(), release_tag(), and binary_path() are shared with checkleft-release.sh
# and live in ci-env.sh (parameterised by RELEASE_LOG_PREFIX above) so the two
# release step scripts don't carry byte-identical copies.

phase_prepare() {
  echo "--- :rocket: [release-release] prepare"
  echo "[release-release] agent: $(uname -a)"
  # Deliberately runs in opt (inherited from CI_BAZEL_STEP_FLAGS) so this
  # gate shares the analysis cache and compiled crates with tool-install's
  # bin/release build; neither test target relies on debug_assert!-only
  # checks.
  bazel test //tools/release:release_lib_test //tools/testflight:testflight_lib_test
  local tag
  tag="$(bin/release prepare --config "${CONFIG}")"
  if [[ -z "${tag}" ]]; then
    echo "[release-release] prepare skipped — no build phases to upload"
    return
  fi
  if buildkite-agent step get id --step "release-publish" &>/dev/null; then
    echo "[release-release] build phases for ${tag} are already present"
  else
    echo "[release-release] prepared ${tag}; uploading build phases"
    buildkite-agent pipeline upload .buildkite/pipeline-release-builds.yml
  fi
}

phase_linux() {
  echo "--- :rocket: [release-release] linux"
  [[ "$(uname -s)" == "Linux" ]] || die "linux phase must run on Linux (got $(uname -s))"
  local tag path
  release_tag || return
  tag="${RELEASE_TAG}"
  echo "--- :bazel: [release-release] building release assets"
  bazel build --remote_download_outputs=toplevel -c opt "${TARGET}"
  path="$(binary_path "${TARGET}")"
  echo "--- :arrow_up: [release-release] uploading release assets"
  bin/release upload --config "${CONFIG}" --tag "${tag}" \
    --asset "release-x86_64-unknown-linux-gnu=${path}"
}

phase_darwin() {
  echo "--- :rocket: [release-release] darwin"
  [[ "$(uname -s)" == "Darwin" ]] || die "darwin phase must run on macOS (got $(uname -s))"
  local tag path testflight_path
  release_tag || return
  tag="${RELEASE_TAG}"
  echo "--- :bazel: [release-release] building release assets"
  bazel build --remote_download_outputs=toplevel -c opt "${TARGET}" //tools/testflight:testflight
  path="$(binary_path "${TARGET}")"
  testflight_path="$(binary_path "//tools/testflight:testflight")"
  echo "--- :arrow_up: [release-release] uploading release assets"
  bin/release upload --config "${CONFIG}" --tag "${tag}" \
    --asset "release-aarch64-apple-darwin=${path}" \
    --asset "testflight-aarch64-apple-darwin=${testflight_path}"
}

phase_publish() {
  echo "--- :rocket: [release-release] publish"
  local tag
  release_tag || return
  tag="${RELEASE_TAG}"
  bin/release publish --config "${CONFIG}" --tag "${tag}"
}

case "${1:-}" in
  prepare) phase_prepare ;;
  linux) phase_linux ;;
  darwin) phase_darwin ;;
  publish) phase_publish ;;
  *) die "usage: $0 <prepare|linux|darwin|publish>" ;;
esac
