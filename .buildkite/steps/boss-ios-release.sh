#!/usr/bin/env bash
# One serialized release: skip, notes, tests, device build, sign, upload, VALID, tag.
set -euo pipefail
set +x

MARKETING_VERSION=1.0.0
IOS_RELEASE_DIR=$(dirname "${BASH_SOURCE[0]}")
IOS_CHANGE_PATHS=(
  tools/boss/app-ios tools/boss/protocol-client
  lib/swift/chat-image lib/swift/chat-presentation lib/swift/flow-layout
  lib/swift/friendly-date lib/swift/question-explanation lib/swift/table-layout
  .buildkite/steps/boss-ios-release.sh
)

ios_release_fail() { echo "boss-ios-release: $*" >&2; exit 1; }

ios_release_needed() {
  git fetch --prune --no-tags origin '+refs/tags/boss-ios-v*:refs/tags/boss-ios-v*' || ios_release_fail "could not fetch release tags"
  # Sort by build number, not version or tag creation date. Reject malformed tags.
  IOS_LAST_TAG=$(git tag --list 'boss-ios-v*' | \
    sed -nE 's/^(boss-ios-v[0-9]+\.[0-9]+\.[0-9]+-b([1-9][0-9]*))$/\2 \1/p' | \
    sort -nr | sed -n '1p' | cut -d ' ' -f 2) || ios_release_fail "could not list release tags"
  if [[ ${BUILDKITE_SOURCE:-} == schedule && -n $IOS_LAST_TAG ]]; then
    local rc=0
    git diff --quiet "$IOS_LAST_TAG" HEAD -- "${IOS_CHANGE_PATHS[@]}" || rc=$?
    case $rc in
      0) echo "boss-ios-release: no iOS changes since $IOS_LAST_TAG"; return 1 ;;
      1) ;;
      *) ios_release_fail "could not compare $IOS_LAST_TAG with HEAD (git diff exit $rc)" ;;
    esac
  fi
  return 0
}

ios_release_main() {
  if [[ ${BOSS_IOS_TESTFLIGHT_ENABLED:-} != 1 ]]; then
    echo "boss-ios-release: disabled (BOSS_IOS_TESTFLIGHT_ENABLED is not 1)"
    return 0
  fi
  [[ ${BUILDKITE_BRANCH:-} == main ]] || ios_release_fail "releases require main"
  [[ ${BUILDKITE_BUILD_NUMBER:-} =~ ^[1-9][0-9]*$ ]] || ios_release_fail "missing positive BUILDKITE_BUILD_NUMBER"
  [[ ${BUILDKITE_RETRY_COUNT:-0} == 0 ]] || ios_release_fail "start a new build; retries reuse Apple's build number"
  ios_release_needed || return 0

  source "${IOS_RELEASE_DIR}/boss-signing-env.sh"
  load_secret_settings BOSS_DEVELOPER_TEAM_ID BOSS_IOS_DISTRIBUTION_IDENTITY \
    BOSS_IOS_DISTRIBUTION_P12_BASE64 BOSS_IOS_DISTRIBUTION_P12_PASSWORD \
    BOSS_IOS_PROVISIONING_PROFILE_BASE64 APP_STORE_CONNECT_KEY_ID \
    APP_STORE_CONNECT_ISSUER_ID APP_STORE_CONNECT_PRIVATE_KEY
  [[ $SIGNING_UNSET == " " ]] || ios_release_fail "missing secrets:$SIGNING_UNSET"

  # The cheap skip path above never bootstraps repobin or Bazel.
  CI_REMOTE_EXECUTION_ALLOWED=1
  CI_BAZEL_STEP_FLAGS="--compilation_mode=opt"
  IOS_RELEASE_WORK=$(mktemp -d "${TMPDIR:-/tmp}/boss-ios-release.XXXXXX")
  trap 'rm -rf "$IOS_RELEASE_WORK"' EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM
  # ci-env chains this cleanup into its own watchdog/telemetry exit handler.
  source "${IOS_RELEASE_DIR}/ci-env.sh"
  local notes_args=() path empty_notes="No iOS changes since the last release."
  [[ -n $IOS_LAST_TAG ]] || empty_notes="Initial Boss iOS TestFlight release."
  for path in "${IOS_CHANGE_PATHS[@]}"; do
    if [[ $path == *.sh ]]; then notes_args+=(--path "$path"); else notes_args+=(--path "$path/**"); fi
  done
  # No previous release: produce the initial-release fallback, not the entire
  # monorepo history. Future notes start at the last Apple-accepted tag.
  bin/testflight notes --from "${IOS_LAST_TAG:-HEAD}" --to HEAD \
    --github-repo spinyfin/mono --empty-text "$empty_notes" \
    "${notes_args[@]}" >"$IOS_RELEASE_WORK/notes.txt"
  # Resolve the shim's target without credentials in any Bazel environment.
  bazel build --remote_download_outputs=toplevel //tools/testflight:testflight
  local testflight_path
  testflight_path=$(binary_path //tools/testflight:testflight)
  [[ -f $testflight_path && -x $testflight_path ]] || ios_release_fail "could not resolve the TestFlight executable"
  cp "$testflight_path" "$IOS_RELEASE_WORK/testflight"
  bazel test --compilation_mode=fastbuild //tools/boss/app-ios/... //lib/swift/...
  bazel build --ios_multi_cpus=arm64 --apple_platform_type=ios \
    --features=disable_legacy_signing --remote_download_outputs=toplevel //tools/boss/app-ios:BossIOS
  with_signing_env tools/boss/app-ios/scripts/sign-boss-ios.sh \
    bazel-bin/tools/boss/app-ios/BossIOS.ipa "$IOS_RELEASE_WORK/Boss.ipa" "$MARKETING_VERSION" "$BUILDKITE_BUILD_NUMBER"
  with_signing_env "$IOS_RELEASE_WORK/testflight" upload --validate --ipa "$IOS_RELEASE_WORK/Boss.ipa"
  with_signing_env "$IOS_RELEASE_WORK/testflight" finish --wait-valid \
    --bundle-id dev.spinyfin.bossios --build-number "$BUILDKITE_BUILD_NUMBER" --notes-file "$IOS_RELEASE_WORK/notes.txt"
  local tag="boss-ios-v${MARKETING_VERSION}-b${BUILDKITE_BUILD_NUMBER}"
  git tag "$tag" HEAD
  git push origin "refs/tags/$tag:refs/tags/$tag"
  echo "boss-ios-release: Apple accepted $tag"
}

if [[ ${BASH_SOURCE[0]} == "$0" ]]; then
  ios_release_main "$@"
fi
