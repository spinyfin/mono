#!/bin/bash
#
# Tests for where boss-release.sh signs the app it publishes.
#
# The real step runs here against stand-ins for everything it calls: the
# signer, bin/release, bazel, unzip and plutil. What is under test is the
# step's own ordering and failure handling:
#
#   - the signing identity is checked before `release prepare`, so a host that
#     cannot sign creates no tag and no draft release;
#   - what is uploaded is the zip the signer wrote, never the zip bazel built;
#   - any failure of the signer stops the step before upload and publish;
#   - the identity comes from the Buildkite secrets as a .p12 and its password,
#     so the step behaves the same on every Mac in the pool: without them it
#     stops before `release prepare`, and a setting that names something
#     installed on one Mac is refused rather than used;
#   - boss-signing-preflight.sh, the on-demand pool check, runs the same
#     identity check and never tags, builds or publishes.
#
# tools/boss/installer:sign_boss_app_test covers the signer itself.
#
# Fixture files are written with printf, not here-documents: bash 3.2 (the
# macOS /bin/bash) backs here-documents with files under /tmp regardless of
# TMPDIR, and the sandbox denies that.

set -euo pipefail

workspace="${TEST_SRCDIR:?}/${TEST_WORKSPACE:?}"
step_sh="${workspace}/.buildkite/steps/boss-release.sh"

failures=0
case_name="setup"
fail() {
  echo "FAIL [${case_name}]: $*" >&2
  failures=$((failures + 1))
}

tmpdir="$(mktemp -d "${TEST_TMPDIR:-/tmp}/boss-release-signing.XXXXXX")"
trap 'rm -rf "$tmpdir"' EXIT

readonly SETTING_NAMES="BOSS_DEVELOPER_ID_APPLICATION BOSS_DEVELOPER_TEAM_ID BOSS_DEVELOPER_ID_P12_BASE64 BOSS_DEVELOPER_ID_P12_PASSWORD BOSS_CODESIGN_KEYCHAIN BOSS_CODESIGN_KEYCHAIN_PASSWORD AC_KEYCHAIN_PROFILE APP_STORE_CONNECT_KEY_ID APP_STORE_CONNECT_ISSUER_ID APP_STORE_CONNECT_PRIVATE_KEY"
readonly STORE_SECRET="not-a-real-notary-key"
readonly ENV_SECRET="not-a-real-keychain-password"
# Stand-ins for the exported identity and its password. The signer is a
# stand-in too, so the .p12 only has to be recognisable, not importable.
readonly P12_SECRET="bm90LWEtcmVhbC1wMTI="
readonly P12_PASSWORD_SECRET="not-a-real-p12-password"

# ---------------------------------------------------------------------------
# The step invokes the signer by a path relative to the checkout. That path
# must name the real script, executable, with the two subcommands the step
# uses.
# ---------------------------------------------------------------------------

sign_tool_path="$(sed -n 's/^SIGN_TOOL="\(.*\)"$/\1/p' "$step_sh")"
if [[ "$sign_tool_path" != "tools/boss/installer/sign-boss-app.sh" ]]; then
  fail "boss-release.sh should invoke tools/boss/installer/sign-boss-app.sh, found '${sign_tool_path}'"
fi
real_signer="${workspace}/${sign_tool_path}"
if [[ ! -f "$real_signer" || ! -x "$real_signer" ]]; then
  fail "${sign_tool_path} is missing or not executable, so the step could not run it"
else
  usage_rc=0
  usage="$(bash "$real_signer" 2>&1)" || usage_rc=$?
  if [[ "$usage_rc" -ne 2 ]]; then
    fail "sign-boss-app.sh with no arguments should exit 2, got ${usage_rc}"
  fi
  for subcommand in "sign-boss-app.sh preflight [--notary]" "sign-boss-app.sh release-zip <in.zip> <out.zip>"; do
    if [[ "$usage" != *"$subcommand"* ]]; then
      fail "sign-boss-app.sh no longer offers '${subcommand}', which the step calls"
    fi
  done
fi

# ---------------------------------------------------------------------------
# Fixture checkout: an untagged HEAD on top of a tagged commit, so the step's
# cheap already-released skip is not taken and it goes on to `prepare`.
# ---------------------------------------------------------------------------

repo="${tmpdir}/repo"
git init --bare "${tmpdir}/origin.git" >/dev/null
git clone "${tmpdir}/origin.git" "$repo" >/dev/null 2>&1
git -C "$repo" config user.email "test@example.com"
git -C "$repo" config user.name "Test"
mkdir -p "${repo}/tools/boss"
cp "${workspace}/tools/boss/release.toml" "${repo}/tools/boss/release.toml"
printf 'v1\n' > "${repo}/file.txt"
git -C "$repo" add file.txt tools/boss/release.toml
git -C "$repo" commit -m "commit 1" >/dev/null
git -C "$repo" tag boss-v1.0.6
git -C "$repo" push origin HEAD:main --tags >/dev/null 2>&1
printf 'v2\n' > "${repo}/file.txt"
git -C "$repo" commit -am "commit 2 untagged" >/dev/null
git -C "$repo" push origin HEAD:main >/dev/null 2>&1

# ---------------------------------------------------------------------------
# What bazel "built": a Boss.app tree stamped 1.0.7. A fixture zip is a text
# file naming the tree it holds; the unzip stand-in copies that tree out.
# ---------------------------------------------------------------------------

trees="${tmpdir}/trees"
built_app="${trees}/built/Boss.app"
mkdir -p "${built_app}/Contents/Resources/bin"
printf '%s\n' 'CFBundleShortVersionString=1.0.7' 'CFBundleVersion=1.0.7' 'BossFullVersion=1.0.7' \
  > "${built_app}/Contents/Info.plist"
printf '%s\n' '#!/bin/bash' 'echo "boss 1.0.7"' > "${built_app}/Contents/Resources/bin/boss"
printf '%s\n' '#!/bin/bash' 'echo "bossctl 1.0.7"' > "${built_app}/Contents/Resources/bin/bossctl"
chmod +x "${built_app}/Contents/Resources/bin/boss" "${built_app}/Contents/Resources/bin/bossctl"
mkdir -p "${tmpdir}/bazel-out/darwin_arm64-opt/bin/tools/boss/app-macos"
built_zip="${tmpdir}/bazel-out/darwin_arm64-opt/bin/tools/boss/app-macos/Boss.zip"
printf '%s\n' "${trees}/built" > "$built_zip"

# ---------------------------------------------------------------------------
# Stand-ins. Each one appends what it was asked to do to TRACE_FILE.
# ---------------------------------------------------------------------------

stub_bin="${tmpdir}/stub-bin"
mkdir -p "$stub_bin"

printf '%s\n' \
  '#!/bin/bash' \
  'echo "bazel $1" >> "${TRACE_FILE}"' \
  'for name in ${STUB_SETTING_NAMES}; do' \
  '  if env | grep -q "^${name}="; then echo "leak bazel ${name}" >> "${TRACE_FILE}"; fi' \
  'done' \
  'case "$1" in' \
  '  build|test)' \
  '    printf "flags" >> "${TRACE_FILE}"' \
  '    for arg in "${@:2}"; do' \
  '      case "$arg" in --build_event_json_file=*|--nobuild_event_json_file_path_conversion) continue ;; esac' \
  '      printf " %q" "$arg" >> "${TRACE_FILE}"' \
  '    done' \
  '    printf "\n" >> "${TRACE_FILE}"' \
  '    for arg in "$@"; do' \
  '      case "$arg" in' \
  '        --build_event_json_file=*)' \
  '          printf "%s\n" "{\"id\":{\"namedSet\":{\"id\":\"zip\"}},\"namedSetOfFiles\":{\"files\":[{\"name\":\"Boss.zip\",\"uri\":\"file://${STUB_BAZEL_ZIP}\"}]}}" "{\"id\":{\"targetCompleted\":{\"label\":\"//tools/boss/app-macos:Boss\"}},\"completed\":{\"success\":true,\"outputGroup\":[{\"name\":\"default\",\"fileSets\":[{\"id\":\"zip\"}]}]}}" "{\"finished\":{\"overallSuccess\":true,\"exitCode\":{\"name\":\"SUCCESS\"}}}" > "${arg#*=}" ;;' \
  '      esac' \
  '    done ;;' \
  '  *) exit 97 ;;' \
  'esac' \
  > "${stub_bin}/bazel"

# unzip -q <zip> -d <dir>
printf '%s\n' \
  '#!/bin/bash' \
  'cp -R "$(cat "$2")/." "$4/"' \
  > "${stub_bin}/unzip"

# plutil -extract <key> raw -o - <plist>
printf '%s\n' \
  '#!/bin/bash' \
  'sed -n "s/^$2=//p" "$6"' \
  > "${stub_bin}/plutil"

# buildkite-agent: answers `secret get` from STUB_SECRET_STORE and traces
# `pipeline upload` (for queuing boss-release-github-mirror).
printf '%s\n' \
  '#!/bin/bash' \
  'if [[ "$1 $2" == "secret get" ]]; then' \
  '  if [[ -f "${STUB_SECRET_STORE}/$3" ]]; then' \
  '    cat "${STUB_SECRET_STORE}/$3"' \
  '    exit 0' \
  '  fi' \
  '  exit 1' \
  'fi' \
  'if [[ "$1 $2" == "pipeline upload" ]]; then' \
  '  echo "pipeline-upload key=${BOSS_RELEASE_MIRROR_STEP_KEY:-} $3" >> "${TRACE_FILE}"' \
  '  exit 0' \
  'fi' \
  'exit 1' \
  > "${stub_bin}/buildkite-agent"
# curl stub for boss-release-skip.sh's credential-free R2 manifest check (404 = empty).
printf '%s\n' \
  '#!/bin/bash' \
  'out_file=""' \
  'while (( $# > 0 )); do' \
  '  case "$1" in' \
  '    -o) out_file="$2"; shift 2 ;;' \
  '    -w|-H|--connect-timeout|--max-time) shift 2 ;;' \
  '    *) shift ;;' \
  '  esac' \
  'done' \
  '[[ -z "$out_file" ]] || : > "$out_file"' \
  'printf "404"' \
  > "${stub_bin}/curl"
chmod +x "${stub_bin}/bazel" "${stub_bin}/unzip" "${stub_bin}/plutil" "${stub_bin}/buildkite-agent" "${stub_bin}/curl"

# The signer. `release-zip` writes a zip holding a copy of the input tree with
# a marker in it, which is how the test tells the signed zip from the built
# one.
printf '%s\n' \
  '#!/bin/bash' \
  'echo "sign $*" >> "${TRACE_FILE}"' \
  'for name in ${STUB_SETTING_NAMES}; do' \
  '  if env | grep -q "^${name}="; then' \
  '    echo "sign-env $1 ${name}=${!name}" >> "${TRACE_FILE}"' \
  '  fi' \
  'done' \
  'case "$1" in' \
  '  preflight)' \
  '    if [[ "${STUB_PREFLIGHT_RC:-0}" != 0 ]]; then' \
  '      echo "stub signer: no usable signing identity" >&2' \
  '      exit "${STUB_PREFLIGHT_RC}"' \
  '    fi' \
  '    ;;' \
  '  release-zip)' \
  '    if [[ "${STUB_RELEASE_ZIP_RC:-0}" != 0 ]]; then' \
  '      echo "stub signer: notarization failed" >&2' \
  '      exit "${STUB_RELEASE_ZIP_RC}"' \
  '    fi' \
  '    if [[ "${STUB_SIGNER_WRITES_NO_ZIP:-}" == 1 ]]; then' \
  '      exit 0' \
  '    fi' \
  '    tree="$(mktemp -d "${STUB_TREES}/signed.XXXXXX")"' \
  '    cp -R "$(cat "$2")/." "${tree}/"' \
  '    echo signed > "${tree}/Boss.app/Contents/signed-by-stub"' \
  '    if [[ -n "${STUB_SIGNED_VERSION:-}" ]]; then' \
  '      printf "%s\n" "CFBundleShortVersionString=${STUB_SIGNED_VERSION}" \' \
  '        "CFBundleVersion=${STUB_SIGNED_VERSION}" "BossFullVersion=${STUB_SIGNED_VERSION}" \' \
  '        > "${tree}/Boss.app/Contents/Info.plist"' \
  '    fi' \
  '    printf "%s\n" "${tree}" > "$3"' \
  '    ;;' \
  'esac' \
  'exit 0' \
  > "${tmpdir}/fake-sign"

# bin/release. `upload` records the asset it was handed and whether, at that
# moment, the asset was the signer's zip.
printf '%s\n' \
  '#!/bin/bash' \
  'echo "release $*" >> "${TRACE_FILE}"' \
  'for name in ${STUB_SETTING_NAMES}; do' \
  '  if env | grep -q "^${name}="; then echo "leak release ${name}" >> "${TRACE_FILE}"; fi' \
  'done' \
  'case "$1" in' \
  '  executable-path) printf "%s\n" "$0" ;;' \
  '  ship)' \
  '    [[ -n "${BOSS_R2_ACCESS_KEY_ID:-}" && -n "${BOSS_R2_SECRET_ACCESS_KEY:-}" ]] || exit 96' \
  '    for arg in "$@"; do' \
  '      case "${arg}" in' \
  '        Boss-*=*)' \
  '          asset="${arg#*=}"' \
  '          echo "ship-asset ${asset}" >> "${TRACE_FILE}"' \
  '          if [[ -f "${asset}" && -f "$(cat "${asset}")/Boss.app/Contents/signed-by-stub" ]]; then' \
  '            echo "ship-asset-is-signed" >> "${TRACE_FILE}"' \
  '          fi' \
  '          ;;' \
  '      esac' \
  '    done' \
  '    if [[ "${STUB_SHIP_RC:-0}" != 0 ]]; then' \
  '      echo "stub release: R2 ship failed" >&2' \
  '      exit "${STUB_SHIP_RC}"' \
  '    fi' \
  '    ;;' \
  '  prepare)' \
  '    if [[ "${STUB_PREPARE_EMPTY:-}" != 1 ]]; then' \
  '      echo "boss-v1.0.7"' \
  '    fi' \
  '    ;;' \
  '  upload)' \
  '    for arg in "$@"; do' \
  '      case "${arg}" in' \
  '        Boss-*=*)' \
  '          asset="${arg#*=}"' \
  '          echo "upload-asset ${asset}" >> "${TRACE_FILE}"' \
  '          if [[ -f "${asset}" && -f "$(cat "${asset}")/Boss.app/Contents/signed-by-stub" ]]; then' \
  '            echo "upload-asset-is-signed" >> "${TRACE_FILE}"' \
  '          fi' \
  '          ;;' \
  '      esac' \
  '    done' \
  '    ;;' \
  'esac' \
  'exit 0' \
  > "${tmpdir}/fake-release"

printf '%s\n' '#!/bin/bash' 'echo "ghosttykit-stub" >> "${TRACE_FILE}"' > "${tmpdir}/fake-ghosttykit-stub"
chmod +x "${tmpdir}/fake-sign" "${tmpdir}/fake-release" "${tmpdir}/fake-ghosttykit-stub"

steps_dir="${tmpdir}/steps"
mkdir -p "$steps_dir"
cp "$step_sh" "$steps_dir/"
cp "${workspace}/.buildkite/steps/fetch-boss-tags.sh" "$steps_dir/"
cp "${workspace}/.buildkite/steps/boss-head-release-tag.sh" "$steps_dir/"
cp "${workspace}/.buildkite/steps/boss-signing-env.sh" "$steps_dir/"
cp "${workspace}/.buildkite/steps/boss-release-r2-env.sh" "$steps_dir/"
cp "${workspace}/.buildkite/steps/boss-release-skip.sh" "$steps_dir/"
cp "${workspace}/.buildkite/steps/boss-release-build.sh" "$steps_dir/"
cp "${workspace}/.buildkite/steps/boss-release-mode.sh" "$steps_dir/"
cp "${workspace}/.buildkite/steps/boss-release-decide.sh" "$steps_dir/"
cp "${workspace}/.buildkite/steps/boss-release-warm.sh" "$steps_dir/"
cp "${workspace}/.buildkite/steps/boss-release-output.py" "$steps_dir/"
cp "${workspace}/.buildkite/steps/bazel-step-flags.sh" "$steps_dir/"
cp "${workspace}/.buildkite/steps/bep_test_events.py" "$steps_dir/"

cp "${workspace}/.buildkite/steps/boss-signing-preflight.sh" "$steps_dir/"
# ci-env.sh installs the tools the step uses from the checkout and provides
# the step-level exit handler the step registers its scratch cleanup with.
printf '%s\n' \
  'echo "ci-env" >> "${TRACE_FILE}"' \
  'ci_set_exit_trap() {' \
  '  trap "$1" EXIT' \
  '}' \
  'mkdir -p bin tools/boss/installer tools/boss/app-macos/scripts' \
  "cp '${tmpdir}/fake-release' bin/release" \
  "cp '${tmpdir}/fake-sign' tools/boss/installer/sign-boss-app.sh" \
  "cp '${tmpdir}/fake-ghosttykit-stub' tools/boss/app-macos/scripts/stub-ghosttykit-xcframework.sh" \
  > "${steps_dir}/ci-env.sh"

export PATH="${stub_bin}:$PATH"
TRACE_FILE="${tmpdir}/trace"
OUTPUT_FILE="${tmpdir}/step.out"
step_tmp="${tmpdir}/step-tmp"
export TRACE_FILE
export STUB_BAZEL_ZIP="$built_zip"
export STUB_TREES="$trees"
export STUB_SETTING_NAMES="$SETTING_NAMES"
export STUB_SECRET_STORE="${tmpdir}/secret-store"
export BOSS_SHAKE_APP_ID=test
export BOSS_SHAKE_INSTALLATION_ID=test
export BOSS_SHAKE_PRIVATE_KEY_PEM=$'dummy key with spaces\nand a second line'

# begin <name>: a fresh case with every knob and signing setting cleared, and
# the identity where the pipeline keeps it: in the Buildkite secrets store.
begin() {
  case_name="$1"
  unset STUB_PREFLIGHT_RC STUB_RELEASE_ZIP_RC STUB_SIGNER_WRITES_NO_ZIP \
    STUB_SIGNED_VERSION STUB_PREPARE_EMPTY STUB_SHIP_RC \
    BOSS_RELEASE_R2 BOSS_RELEASE_GITHUB_MIRROR \
    BOSS_R2_ACCESS_KEY_ID BOSS_R2_SECRET_ACCESS_KEY
  local name
  for name in $SETTING_NAMES; do
    unset "$name"
  done
  rm -rf "$STUB_SECRET_STORE" "$step_tmp"
  mkdir -p "$STUB_SECRET_STORE" "$step_tmp"
  printf '%s' "$P12_SECRET" > "${STUB_SECRET_STORE}/BOSS_DEVELOPER_ID_P12_BASE64"
  printf '%s' "$P12_PASSWORD_SECRET" > "${STUB_SECRET_STORE}/BOSS_DEVELOPER_ID_P12_PASSWORD"
  printf '%s' "fixture-r2-id" > "${STUB_SECRET_STORE}/BOSS_R2_ACCESS_KEY_ID"
  printf '%s' "fixture-r2-secret" > "${STUB_SECRET_STORE}/BOSS_R2_SECRET_ACCESS_KEY"
  : > "$TRACE_FILE"
  : > "$OUTPUT_FILE"
}

# run_step [script]: runs the real boss-release.sh (or another step script) in
# the fixture checkout.
run_step() {
  local script="${1:-boss-release.sh}"
  step_rc=0
  (
    cd "$repo"
    export TMPDIR="$step_tmp"
    BUILDKITE_SOURCE=ui bash "${steps_dir}/${script}"
  ) >"$OUTPUT_FILE" 2>&1 || step_rc=$?
  # Whatever happened, the step leaves nothing behind in its temp directory:
  # the signed zip and the trees it unpacked to check are scratch.
  if [[ -n "$(find "$step_tmp" -mindepth 1 | head -1)" ]]; then
    fail "the step left files in its temp directory: $(find "$step_tmp" -mindepth 1 | head -5)"
  fi
  # No setting value is echoed by the step itself.
  if grep -qF -e "$STORE_SECRET" -e "$ENV_SECRET" -e "$P12_SECRET" -e "$P12_PASSWORD_SECRET" "$OUTPUT_FILE"; then
    fail "the step printed a secret value"
  fi
}

# The trace line number of the first entry starting with <text>, or nothing.
trace_step() {
  awk -v needle="$1" 'index($0, needle) == 1 { print NR; exit }' "$TRACE_FILE"
}

expect_trace() {
  if [[ -z "$(trace_step "$1")" ]]; then
    fail "expected '$1' to have happened; trace: $(tr '\n' '|' < "$TRACE_FILE"); output: $(cat "$OUTPUT_FILE")"
  fi
}

refute_trace() {
  if [[ -n "$(trace_step "$1")" ]]; then
    fail "'$1' must not have happened; trace: $(tr '\n' '|' < "$TRACE_FILE")"
  fi
}

# expect_order <text>...: each happened, in this order.
expect_order() {
  local previous=0 needle step
  for needle in "$@"; do
    step="$(trace_step "$needle")"
    if [[ -z "$step" ]]; then
      fail "expected '${needle}' to have happened; trace: $(tr '\n' '|' < "$TRACE_FILE"); output: $(cat "$OUTPUT_FILE")"
      return 0
    fi
    if (( step <= previous )); then
      fail "'${needle}' happened at step ${step}, not after step ${previous}; trace: $(tr '\n' '|' < "$TRACE_FILE")"
      return 0
    fi
    previous="$step"
  done
}

expect_failed() {
  if [[ "$step_rc" -eq 0 ]]; then
    fail "the step should have failed, but exited 0"
  fi
}

expect_nothing_published() {
  refute_trace "release upload"
  refute_trace "release publish"
  refute_trace "release ship"
  refute_trace "pipeline-upload"
}

# ---------------------------------------------------------------------------
# 1. Default (R2-gated) release: identity checked, tagged, built, signed,
#    shipped to R2 (instead of upload+publish), and mirror step queued.
# ---------------------------------------------------------------------------

begin "release"
run_step
release_flags="$(grep '^flags ' "$TRACE_FILE" | head -1)"
if [[ "$step_rc" -ne 0 ]]; then
  fail "the step should succeed, exited ${step_rc}: $(cat "$OUTPUT_FILE")"
fi
expect_order \
  "ci-env" \
  "sign preflight --notary" \
  "release prepare" \
  "bazel build" \
  "sign release-zip ${built_zip} " \
  "release executable-path" \
  "release ship" \
  "pipeline-upload key=boss-release-github-mirror .buildkite/pipeline-boss-release-mirror.yml"
refute_trace "release upload"
refute_trace "release publish"
asset="$(sed -n 's/^ship-asset //p' "$TRACE_FILE")"
signed_out="$(sed -n "s|^sign release-zip ${built_zip} ||p" "$TRACE_FILE")"
if [[ -z "$asset" || "$asset" != "$signed_out" ]]; then
  fail "the shipped asset '${asset}' is not the zip the signer wrote ('${signed_out}')"
fi
if [[ "$asset" == "$built_zip" ]]; then
  fail "the zip bazel built was shipped unsigned"
fi
expect_trace "ship-asset-is-signed"
if ! grep -qF "[boss-release] shipping Boss-1.0.7.zip to R2" "$OUTPUT_FILE"; then
  fail "the ship log should name the versioned zip: $(cat "$OUTPUT_FILE")"
fi
if [[ "$(grep -c '^sign release-zip ' "$TRACE_FILE")" -ne 1 ]]; then
  fail "the app should be signed exactly once"
fi
if ! grep -qF "verified version 1.0.7 in the signed, notarized Boss.zip" "$OUTPUT_FILE"; then
  fail "the step should check the version in the signed zip before shipping it: $(cat "$OUTPUT_FILE")"
fi
if [[ -e "$asset" ]]; then
  fail "the signed zip should be removed when the step exits: ${asset}"
fi

# ---------------------------------------------------------------------------
# 1b. Kill switches and R2 gate failures.
# ---------------------------------------------------------------------------

begin "R2 ship failure fails the release without falling back to GitHub"
export STUB_SHIP_RC=1
run_step
expect_failed
expect_trace "release ship"
refute_trace "release upload"
refute_trace "release publish"
refute_trace "pipeline-upload"

begin "missing R2 credentials fail before prepare and never fall back to GitHub"
rm -f "${STUB_SECRET_STORE}/BOSS_R2_ACCESS_KEY_ID"
run_step
expect_failed
refute_trace "release prepare"
refute_trace "bazel"
expect_nothing_published
if ! grep -qF "missing BOSS_R2_ACCESS_KEY_ID" "$OUTPUT_FILE"; then
  fail "expected missing R2 secret error: $(cat "$OUTPUT_FILE")"
fi

begin "BOSS_RELEASE_GITHUB_MIRROR=0 ships to R2 without queuing the mirror step"
export BOSS_RELEASE_GITHUB_MIRROR=0
run_step
if [[ "$step_rc" -ne 0 ]]; then
  fail "R2-only release should succeed, exited ${step_rc}: $(cat "$OUTPUT_FILE")"
fi
expect_trace "release ship"
refute_trace "release upload"
refute_trace "release publish"
refute_trace "pipeline-upload"

begin "BOSS_RELEASE_R2=0 restores the legacy GitHub upload + publish flow without R2 secrets"
export BOSS_RELEASE_R2=0
rm -f "${STUB_SECRET_STORE}/BOSS_R2_ACCESS_KEY_ID" "${STUB_SECRET_STORE}/BOSS_R2_SECRET_ACCESS_KEY"
run_step
if [[ "$step_rc" -ne 0 ]]; then
  fail "BOSS_RELEASE_R2=0 fallback should succeed, exited ${step_rc}: $(cat "$OUTPUT_FILE")"
fi
expect_order \
  "ci-env" \
  "sign preflight --notary" \
  "release prepare" \
  "bazel build" \
  "sign release-zip ${built_zip} " \
  "release upload" \
  "release publish"
refute_trace "release ship"
refute_trace "pipeline-upload"
expect_trace "upload-asset-is-signed"

begin "both BOSS_RELEASE_R2=0 and BOSS_RELEASE_GITHUB_MIRROR=0 refuse to start before building"
export BOSS_RELEASE_R2=0
export BOSS_RELEASE_GITHUB_MIRROR=0
run_step
expect_failed
refute_trace "ci-env"
refute_trace "sign "
refute_trace "release prepare"
refute_trace "bazel"
expect_nothing_published
if ! grep -qF "both BOSS_RELEASE_R2=0 and BOSS_RELEASE_GITHUB_MIRROR=0" "$OUTPUT_FILE"; then
  fail "expected both-off error message: $(cat "$OUTPUT_FILE")"
fi

# ---------------------------------------------------------------------------
# 2. No usable signing identity: the step fails before `prepare`, so no tag is
#    pushed, no draft is created, nothing is built and nothing is published.
# ---------------------------------------------------------------------------

begin "warm release build"
run_step boss-release-warm.sh
if [[ "$step_rc" -ne 0 ]]; then
  fail "warm step failed: $(cat "$OUTPUT_FILE")"
fi
warm_flags="$(grep '^flags ' "$TRACE_FILE" | head -1 | sed 's@ --remote_download_outputs=minimal@@; s@ --aspects=[^ ]*@@; s@ --output_groups=[^ ]*@@')"
if [[ "$warm_flags" != "$release_flags" ]]; then
  fail "warm and release build flags differ"
fi
refute_trace "bazel test"
expect_trace "flags --config=release -c opt"
for flag in --remote_download_outputs=minimal \
  --aspects=//.buildkite:release_warm.bzl%release_warm \
  --output_groups=boss_release_unstamped; do
  if ! grep -qF -- "$flag" "$TRACE_FILE"; then
    fail "warm build missing $flag"
  fi
done
refute_trace "sign "
refute_trace "release "
refute_trace "bazel cquery"

begin "no signing identity"
export STUB_PREFLIGHT_RC=1
run_step
expect_failed
expect_trace "sign preflight --notary"
refute_trace "release prepare"
refute_trace "bazel"
refute_trace "sign release-zip"
expect_nothing_published
if ! grep -qF "stub signer: no usable signing identity" "$OUTPUT_FILE"; then
  fail "the signer's explanation should reach the build log: $(cat "$OUTPUT_FILE")"
fi

# ---------------------------------------------------------------------------
# 3. Nothing to release: `prepare` prints no tag and the step stops cleanly.
#    The identity is still checked first, so a host that lost its certificate
#    is noticed on a quiet day rather than at the next release.
# ---------------------------------------------------------------------------

begin "nothing to release"
export STUB_PREPARE_EMPTY=1
run_step
if [[ "$step_rc" -ne 0 ]]; then
  fail "a no-op run should exit 0, exited ${step_rc}: $(cat "$OUTPUT_FILE")"
fi
expect_order "sign preflight --notary" "release prepare"
refute_trace "bazel"
refute_trace "sign release-zip"
expect_nothing_published

# ---------------------------------------------------------------------------
# 4. Signing or notarization fails after the build: nothing is uploaded, and
#    in particular the unsigned build is not uploaded in its place.
# ---------------------------------------------------------------------------

begin "signer fails"
export STUB_RELEASE_ZIP_RC=1
run_step
expect_failed
expect_order "bazel build" "sign release-zip"
expect_nothing_published

begin "signer reports success but writes no zip"
export STUB_SIGNER_WRITES_NO_ZIP=1
run_step
expect_failed
expect_trace "sign release-zip"
expect_nothing_published
if ! grep -qF "reported success but wrote no zip" "$OUTPUT_FILE"; then
  fail "expected the missing zip to be named: $(cat "$OUTPUT_FILE")"
fi

begin "signed zip holds the wrong version"
export STUB_SIGNED_VERSION=9.9.9
run_step
expect_failed
expect_trace "sign release-zip"
expect_nothing_published
if ! grep -qF "got '9.9.9', expected '1.0.7'" "$OUTPUT_FILE"; then
  fail "expected a version mismatch for the signed zip: $(cat "$OUTPUT_FILE")"
fi

# ---------------------------------------------------------------------------
# 5. Settings reach the signer from the step's environment and from the
#    Buildkite secrets store; a setting with no value reaches it as unset.
# ---------------------------------------------------------------------------

begin "settings reach the signer"
export BOSS_DEVELOPER_ID_APPLICATION="Developer ID Application: Example Org (ABCDE12345)"
export APP_STORE_CONNECT_KEY_ID="$ENV_SECRET"
export APP_STORE_CONNECT_ISSUER_ID=""
printf '%s' "ABCDE12345" > "${STUB_SECRET_STORE}/BOSS_DEVELOPER_TEAM_ID"
printf '%s' "$STORE_SECRET" > "${STUB_SECRET_STORE}/APP_STORE_CONNECT_PRIVATE_KEY"
run_step
if [[ "$step_rc" -ne 0 ]]; then
  fail "the step should succeed, exited ${step_rc}: $(cat "$OUTPUT_FILE")"
fi
for subcommand in preflight release-zip; do
  expect_trace "sign-env ${subcommand} BOSS_DEVELOPER_ID_APPLICATION=Developer ID Application: Example Org (ABCDE12345)"
  expect_trace "sign-env ${subcommand} APP_STORE_CONNECT_KEY_ID=${ENV_SECRET}"
  expect_trace "sign-env ${subcommand} BOSS_DEVELOPER_TEAM_ID=ABCDE12345"
  expect_trace "sign-env ${subcommand} APP_STORE_CONNECT_PRIVATE_KEY=${STORE_SECRET}"
  # The identity itself: both halves, from the secrets store, to both calls.
  expect_trace "sign-env ${subcommand} BOSS_DEVELOPER_ID_P12_BASE64=${P12_SECRET}"
  expect_trace "sign-env ${subcommand} BOSS_DEVELOPER_ID_P12_PASSWORD=${P12_PASSWORD_SECRET}"
  refute_trace "sign-env ${subcommand} APP_STORE_CONNECT_ISSUER_ID="
  # Nothing that would point the signer at this particular Mac.
  refute_trace "sign-env ${subcommand} BOSS_CODESIGN_KEYCHAIN="
  refute_trace "sign-env ${subcommand} BOSS_CODESIGN_KEYCHAIN_PASSWORD="
  refute_trace "sign-env ${subcommand} AC_KEYCHAIN_PROFILE="
done
# Signing secrets must not reach bazel or bin/release.
refute_trace "leak "

# ---------------------------------------------------------------------------
# 6. The identity is not in the secrets: the step stops before the signer is
#    even asked, so a Mac that happens to have a certificate installed cannot
#    make the release pass there and fail on the next Mac.
# ---------------------------------------------------------------------------

# expect_stopped_before_signing <text the output must contain>...
expect_stopped_before_signing() {
  local text
  expect_failed
  refute_trace "sign "
  refute_trace "release prepare"
  refute_trace "bazel"
  expect_nothing_published
  for text in "$@"; do
    if ! grep -qF -- "$text" "$OUTPUT_FILE"; then
      fail "the build log should say '${text}': $(cat "$OUTPUT_FILE")"
    fi
  done
}

begin "identity secrets missing"
rm -f "${STUB_SECRET_STORE}/BOSS_DEVELOPER_ID_P12_BASE64" "${STUB_SECRET_STORE}/BOSS_DEVELOPER_ID_P12_PASSWORD"
run_step
expect_stopped_before_signing \
  "missing Buildkite secrets: BOSS_DEVELOPER_ID_P12_BASE64 BOSS_DEVELOPER_ID_P12_PASSWORD" \
  "tools/boss/docs/boss-app-signing.md" \
  "There is no ad-hoc or unsigned fallback." \
  "Nothing was signed, tagged or published."

begin "identity present, its password missing"
rm -f "${STUB_SECRET_STORE}/BOSS_DEVELOPER_ID_P12_PASSWORD"
run_step
expect_stopped_before_signing "missing Buildkite secrets: BOSS_DEVELOPER_ID_P12_PASSWORD"

begin "password present, identity missing"
rm -f "${STUB_SECRET_STORE}/BOSS_DEVELOPER_ID_P12_BASE64"
run_step
expect_stopped_before_signing "missing Buildkite secrets: BOSS_DEVELOPER_ID_P12_BASE64"

# ---------------------------------------------------------------------------
# 7. A setting that names something installed on one Mac is refused, whether
#    it arrives in the environment or from the secrets store, and its value is
#    not printed.
# ---------------------------------------------------------------------------

begin "a keychain on one Mac is refused"
export BOSS_CODESIGN_KEYCHAIN="/Users/agent/Library/Keychains/release.keychain-db"
export BOSS_CODESIGN_KEYCHAIN_PASSWORD="$ENV_SECRET"
run_step
expect_stopped_before_signing \
  "each names something installed on a single Mac: BOSS_CODESIGN_KEYCHAIN BOSS_CODESIGN_KEYCHAIN_PASSWORD" \
  "Nothing was signed, tagged or published."
if grep -qF "release.keychain-db" "$OUTPUT_FILE"; then
  fail "the refused setting's value was printed"
fi

begin "a notarytool keychain profile on one Mac is refused"
printf '%s' "boss-notary" > "${STUB_SECRET_STORE}/AC_KEYCHAIN_PROFILE"
run_step
expect_stopped_before_signing "each names something installed on a single Mac: AC_KEYCHAIN_PROFILE"

# ---------------------------------------------------------------------------
# 8. A .p12 the signer cannot import (wrong password, not a .p12): the signer
#    says so in its identity check and the step stops before `prepare`.
#    sign_boss_app_test pins that the real signer fails that check.
# ---------------------------------------------------------------------------

begin "identity cannot be imported"
export STUB_PREFLIGHT_RC=1
run_step
expect_failed
expect_trace "sign-env preflight BOSS_DEVELOPER_ID_P12_BASE64=${P12_SECRET}"
refute_trace "release prepare"
refute_trace "bazel"
refute_trace "sign release-zip"
expect_nothing_published

# ---------------------------------------------------------------------------
# 9. boss-signing-preflight.sh, the on-demand pool check: the same identity
#    check with the same settings, and nothing else.
# ---------------------------------------------------------------------------

mkdir -p "${repo}/tools/boss/installer"
cp "${tmpdir}/fake-sign" "${repo}/tools/boss/installer/sign-boss-app.sh"

begin "pool check"
printf '%s' "ABCDE12345" > "${STUB_SECRET_STORE}/BOSS_DEVELOPER_TEAM_ID"
run_step boss-signing-preflight.sh
if [[ "$step_rc" -ne 0 ]]; then
  fail "the pool check should succeed, exited ${step_rc}: $(cat "$OUTPUT_FILE")"
fi
expect_trace "sign preflight --notary"
expect_trace "sign-env preflight BOSS_DEVELOPER_ID_P12_BASE64=${P12_SECRET}"
expect_trace "sign-env preflight BOSS_DEVELOPER_ID_P12_PASSWORD=${P12_PASSWORD_SECRET}"
expect_trace "sign-env preflight BOSS_DEVELOPER_TEAM_ID=ABCDE12345"
if [[ "$(grep -c '^sign ' "$TRACE_FILE")" -ne 1 ]]; then
  fail "the pool check should call the signer exactly once: $(tr '\n' '|' < "$TRACE_FILE")"
fi
refute_trace "ci-env"
refute_trace "release "
refute_trace "bazel"
if ! grep -qF "can sign and notarize a Boss release from the Buildkite secrets alone" "$OUTPUT_FILE"; then
  fail "the pool check should say it passed: $(cat "$OUTPUT_FILE")"
fi

begin "pool check: identity secrets missing"
rm -f "${STUB_SECRET_STORE}/BOSS_DEVELOPER_ID_P12_BASE64"
run_step boss-signing-preflight.sh
expect_stopped_before_signing "missing Buildkite secrets: BOSS_DEVELOPER_ID_P12_BASE64"

begin "pool check: the signer's verdict is the step's verdict"
export STUB_PREFLIGHT_RC=1
run_step boss-signing-preflight.sh
expect_failed
if grep -qF "can sign and notarize" "$OUTPUT_FILE"; then
  fail "the pool check reported success although the signer failed"
fi

if ((failures > 0)); then
  echo "${failures} failure(s)" >&2
  exit 1
fi
echo "ok"
