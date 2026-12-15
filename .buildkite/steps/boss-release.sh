#!/usr/bin/env bash
# boss-release.sh — post-merge release step.
#
# Loads shake credentials, stubs GhosttyKit, builds an opt Boss.app zip, signs
# and notarizes the app in it, and delegates version resolution, tagging,
# notes, draft creation, and shipping to //tools/release.
#
# When BOSS_RELEASE_R2 is enabled (the default), `bin/release ship` uploads the
# signed zip and sidecar to Cloudflare R2, verifies them via S3 HEAD and the
# public origin, atomically writes `boss/latest.json` (the ship point), and
# prunes older releases. A separate non-blocking Buildkite step
# (`boss-release-github-mirror`) then copies the shipped zip from R2 to the
# GitHub draft and publishes it asynchronously. Setting
# `BOSS_RELEASE_GITHUB_MIRROR=0` ships to R2 only and leaves GitHub drafts
# waiting. Setting `BOSS_RELEASE_R2=0` restores the direct GitHub `upload` +
# `publish` flow. Setting both to `0` refuses to start before building.
#
# The uploaded Boss.app is signed with a Developer ID Application certificate
# under the hardened runtime, notarized and stapled by
# tools/boss/installer/sign-boss-app.sh. This step runs on whichever Mac in
# the macos-arm64 pool picks it up, so the signing identity is not installed
# on any of them: it is read from the Buildkite secrets as a password-protected
# .p12 and imported into a keychain that exists only for the job (see
# boss-signing-env.sh). There is no ad-hoc or unsigned fallback: a run without
# the signing identity or the notary credentials fails before a tag is pushed
# or a draft release is created.
#
# Asset name Boss-1.0.N.zip and tag scheme boss-v1.0.N are unchanged.
#
# Only triggered on the main branch (see the boss-release `if:` in
# pipeline-verify.yml).
#
# Secret sources (in priority order):
#   1. Env var already set (Pipeline Settings → Environment Variables).
#   2. Buildkite native secrets store via `buildkite-agent secret get`.
#
# See tools/boss/docs/buildkite-release-setup.md,
# tools/boss/docs/buildkite-shake-secrets-setup.md and
# tools/boss/docs/boss-app-signing.md.
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/boss-release-r2-env.sh"

# Refuse to start before building when both release destinations are disabled.
if [[ "${BOSS_RELEASE_R2:-1}" == "0" && "${BOSS_RELEASE_GITHUB_MIRROR:-1}" == "0" ]]; then
  echo "ERROR: both BOSS_RELEASE_R2=0 and BOSS_RELEASE_GITHUB_MIRROR=0 are set; at least one release destination must be enabled." >&2
  exit 1
fi

# Recheck under the release concurrency lock: another build may have shipped
# since the decision step admitted this one.
source "$(dirname "${BASH_SOURCE[0]}")/boss-release-skip.sh"

# This step may execute its bazel actions on the remote macOS workers; ci-env.sh
# decides whether it does (see remote-execution.sh). For this step, opting in is
# a decision about the shake credentials, which the build below passes through
# --define: the compile action that embeds them, with its environment, and
# every binary built from it are sent to the workers and kept in the remote
# cache. That is accepted because the same values are compiled into the app
# this step publishes, so the cache holds nothing the release does not. A step
# whose secrets must stay on the agent must not copy this line.
CI_REMOTE_EXECUTION_ALLOWED=1
# Tool-install builds opt to match the other release steps. The Boss.app
# compile below adds --config=release and the shake credential --defines (to
# stamp the binary and embed secrets without re-keying every tool build), so
# it discards the analysis cache once when those flags appear -- that command
# is the documented exception.
CI_BAZEL_STEP_FLAGS="--compilation_mode=opt"
source "$(dirname "${BASH_SOURCE[0]}")/ci-env.sh"

die() { echo "ERROR: $*" >&2; exit 1; }
log() { echo "--- :rocket: $*"; }

CONFIG="tools/boss/release.toml"

log "[boss-release] releasing"
echo "[boss-release] agent: $(uname -a)"

[[ -x bin/release ]] || die "bin/release is missing; ci-env.sh should have installed it via repobin (REPOBIN.toml tools.release)"

# ── read secrets ──────────────────────────────────────────────────────────────

# Also provides load_signing_settings and with_signing_env for publishing.
source "$(dirname "${BASH_SOURCE[0]}")/boss-release-build.sh"
log "[boss-release] preparing release build credentials"
ci_boss_release_build_setup

# ── signing identity and notary credentials ──────────────────────────────────
# tools/boss/docs/boss-app-signing.md says what each setting is. They come
# from the Buildkite secrets, never from this Mac: load_signing_settings stops
# the step here if the identity's .p12 or its password is missing, or if a
# setting that names something installed on one Mac is present. The values
# are not exported, so they never reach the environment of `bazel build` or
# the later `release` subcommands; with_signing_env hands them to
# sign-boss-app.sh alone.
load_signing_settings

# When R2 is the release gate, missing R2 credentials must fail loudly before
# `prepare` pushes a tag or creates a draft — never silently fall back to GitHub.
if [[ "${BOSS_RELEASE_R2:-1}" != "0" ]]; then
  check_r2_credentials
fi

# This runs before `prepare` on purpose. `prepare` pushes the tag and creates
# the draft release. Avoid consuming a bounded scheduled recovery attempt:
# a run that cannot sign or reach Apple's notary service has to stop here,
# with nothing published and nothing to clean up. The check imports the
# identity the same way the release does and proves the certificate is a
# Developer ID Application certificate of the configured team, that its
# private key can be used without a prompt, and that the notary credentials
# are accepted. It signs nothing that ships, and the imported identity is
# removed again when it returns.
SIGN_TOOL="tools/boss/installer/sign-boss-app.sh"
log "[boss-release] checking the signing identity and notary credentials"
with_signing_env "${SIGN_TOOL}" preflight --notary

# prepare: skip/idempotency, next boss-v1.0.N, tag HEAD, draft GitHub Release.
# Prints the tag on stdout, or nothing when this run is a no-op (exit 0).
# The tag is pushed before the build so workspace-status.sh can
# `git describe --exact-match` and stamp the binary with 1.0.N.
# `--config=release` turns on `--stamp` so build_info_rs and the
# version plist consume that tag; check builds stay on the 0.0.0-dev
# placeholder and keep their action cache across releases.
log "[boss-release] prepare"
TAG="$(bin/release prepare --config "${CONFIG}")"
if [[ -z "${TAG}" ]]; then
  exit 0
fi
echo "[boss-release] release tag: ${TAG}"

# ── GhosttyKit stub ───────────────────────────────────────────────────────────
# swift_deps runs `swift package describe` during Bazel analysis, which needs a
# GhosttyKit.xcframework at the gitignored ThirdParty/ path (see the script for
# the full rationale). Materialize a parse-only stub if it's absent.
log "[boss-release] preparing app packaging"
tools/boss/app-macos/scripts/stub-ghosttykit-xcframework.sh

# BEP comes from this exact opt/release invocation, never the bazel-bin
# symlink (which may still point at mac-app-build's fastbuild configuration).
# It contains command options, including defines: keep it private and remove it;
# do not upload it as an artifact or print its contents.
BUILD_REPORT="$(mktemp -d "${TMPDIR:-/tmp}/boss-release-build.XXXXXX")"
ci_set_exit_trap "rm -rf -- $(printf '%q' "${BUILD_REPORT}")"
log "[boss-release] building //tools/boss/app-macos:Boss (opt)"
bazel build "${BUILD_FLAGS[@]}" --build_event_json_file="${BUILD_REPORT}/events.json" \
  --nobuild_event_json_file_path_conversion //tools/boss/app-macos:Boss
ZIP_PATH=$(python3 "$(dirname "${BASH_SOURCE[0]}")/boss-release-output.py" "${BUILD_REPORT}/events.json")
rm -rf "${BUILD_REPORT}"
[[ -f "${ZIP_PATH}" ]] || die "Boss.zip not found at build output path: ${ZIP_PATH}"
echo "[boss-release] Boss.zip: ${ZIP_PATH}"

# ── verify stamped version in Boss.zip ───────────────────────────────────────
# Release correctness depends on --config=release flipping the stamp_flag select
# so Boss.app's Info.plist and bundled binaries embed the tag-derived version
# instead of the unstamped 0.0.0-dev placeholder. The build output is checked
# before it is sent to the notary service, and the signed zip is checked again
# before upload, because that one is the file people download.
EXPECTED_VERSION="${TAG#boss-v}"

# verify_release_zip <zip>: the zip holds a Boss.app whose Info.plist and
# bundled command line tools report EXPECTED_VERSION.
verify_release_zip() {
  local zip="$1" verify_dir
  # An explicit template, because a bare `mktemp -d` on macOS ignores TMPDIR.
  verify_dir=$(mktemp -d "${TMPDIR:-/tmp}/boss-release-verify.XXXXXX")
  (
    # Subshell keeps this cleanup trap isolated from ci-env.sh's outer EXIT trap.
    trap 'rm -rf "${verify_dir}"' EXIT
    unzip -q "${zip}" -d "${verify_dir}"

    APP_PLIST="${verify_dir}/Boss.app/Contents/Info.plist"
    [[ -f "${APP_PLIST}" ]] || die "Boss.app/Contents/Info.plist missing from ${zip}"

    for key in CFBundleShortVersionString CFBundleVersion BossFullVersion; do
      actual=$(plutil -extract "${key}" raw -o - "${APP_PLIST}" 2>/dev/null || true)
      if [[ "${actual}" != "${EXPECTED_VERSION}" ]] || [[ "${actual}" == *-dev-* ]]; then
        die "Version mismatch in ${APP_PLIST} for ${key}: got '${actual}', expected '${EXPECTED_VERSION}' (no -dev-)"
      fi
    done

    actual_boss_ver=$("${verify_dir}/Boss.app/Contents/Resources/bin/boss" --version)
    if [[ "${actual_boss_ver}" != "boss ${EXPECTED_VERSION}" ]]; then
      die "Version mismatch for bundled boss --version: got '${actual_boss_ver}', expected 'boss ${EXPECTED_VERSION}'"
    fi

    actual_bossctl_ver=$("${verify_dir}/Boss.app/Contents/Resources/bin/bossctl" --version)
    if [[ "${actual_bossctl_ver}" != "bossctl ${EXPECTED_VERSION}" ]]; then
      die "Version mismatch for bundled bossctl --version: got '${actual_bossctl_ver}', expected 'bossctl ${EXPECTED_VERSION}'"
    fi
  )
}

log "[boss-release] verifying stamped version in Boss.zip"
verify_release_zip "${ZIP_PATH}"
echo "[boss-release] verified version ${EXPECTED_VERSION} in Info.plist, boss, and bossctl"

# ── sign, notarize and staple ────────────────────────────────────────────────
# The zip bazel built holds an ad-hoc signed app, whose identity is a hash of
# its contents and so changes with every build. sign-boss-app.sh signs every
# Mach-O in it and then the bundle with the Developer ID Application identity,
# has Apple notarize it, staples the ticket, and writes the zip only after
# `codesign --verify --deep --strict` and Gatekeeper accept the app extracted
# from that zip. A failure anywhere in it fails this step: the build output is
# never uploaded in its place.
SIGNED_DIR="$(mktemp -d "${TMPDIR:-/tmp}/boss-release-signed.XXXXXX")"
# Expand the path now, as the EXIT handler runs it later as a string.
ci_set_exit_trap "rm -rf -- $(printf '%q' "${SIGNED_DIR}")"
SIGNED_ZIP="${SIGNED_DIR}/Boss.zip"

log "[boss-release] signing and notarizing Boss.app"
with_signing_env "${SIGN_TOOL}" release-zip "${ZIP_PATH}" "${SIGNED_ZIP}"
[[ -f "${SIGNED_ZIP}" ]] || die "sign-boss-app.sh reported success but wrote no zip at ${SIGNED_ZIP}"

log "[boss-release] verifying stamped version in the signed Boss.zip"
verify_release_zip "${SIGNED_ZIP}"
echo "[boss-release] verified version ${EXPECTED_VERSION} in the signed, notarized Boss.zip"

if [[ "${BOSS_RELEASE_R2:-1}" == "0" ]]; then
  log "[boss-release] uploading Boss-${EXPECTED_VERSION}.zip (BOSS_RELEASE_R2=0)"
  bin/release upload --config "${CONFIG}" --tag "${TAG}" \
    --asset "Boss-{version}.zip=${SIGNED_ZIP}"

  log "[boss-release] publishing ${TAG} (BOSS_RELEASE_R2=0)"
  bin/release publish --config "${CONFIG}" --tag "${TAG}"

  log "[boss-release] done — release ${TAG} published on GitHub (R2 disabled)"
else
  log "[boss-release] shipping Boss-${EXPECTED_VERSION}.zip to R2"
  ship_boss_to_r2 --config "${CONFIG}" --tag "${TAG}" \
    --asset "Boss-{version}.zip=${SIGNED_ZIP}"

  if [[ "${BOSS_RELEASE_GITHUB_MIRROR:-1}" != "0" ]]; then
    log "[boss-release] queuing GitHub mirror step"
    if ! BOSS_RELEASE_MIRROR_STEP_KEY="boss-release-github-mirror" \
      buildkite-agent pipeline upload .buildkite/pipeline-boss-release-mirror.yml; then
      echo "warning: release ${TAG} shipped on R2, but queuing the GitHub mirror step failed; a later build will retry" >&2
    fi
  else
    echo "[boss-release] GitHub mirror disabled (BOSS_RELEASE_GITHUB_MIRROR=0); draft ${TAG} stays on GitHub until mirrored"
  fi

  log "[boss-release] done — release ${TAG} shipped on R2"
fi
