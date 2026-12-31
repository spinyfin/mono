#!/usr/bin/env bash
set -euo pipefail
workspace="${TEST_SRCDIR:?}/${TEST_WORKSPACE:?}"
step="$workspace/.buildkite/steps/boss-ios-release.sh"
root="${TEST_TMPDIR:?}/ios-release"
mkdir -p "$root/repo" "$root/bin"
git init --bare -q "$root/remote.git"
git -C "$root/repo" init -q
git -C "$root/repo" config user.name Test
git -C "$root/repo" config user.email test@example.invalid
git -C "$root/repo" remote add origin "$root/remote.git"
mkdir -p "$root/repo/tools/boss/app-ios"
echo initial >"$root/repo/tools/boss/app-ios/source"
git -C "$root/repo" add .
git -C "$root/repo" commit -qm initial
git -C "$root/repo" tag boss-ios-v9.0.0-b2
git -C "$root/repo" tag boss-ios-v1.0.0-b10
git -C "$root/repo" push -q origin --tags

# Run real Git in the fixture repository; only release services are stubbed.
export IOS_TEST_REPO="$root/repo" IOS_TEST_LOG="$root/log"
export IOS_TEST_GIT
IOS_TEST_GIT=$(command -v git)
git() { "$IOS_TEST_GIT" -C "$IOS_TEST_REPO" "$@"; }
export -f git
export PATH="$root/bin:$PATH"
source "$step"
export BUILDKITE_SOURCE=schedule BUILDKITE_BRANCH=main BUILDKITE_BUILD_NUMBER=11
if ios_release_needed; then echo 'unchanged schedule did not skip'; exit 1; fi
[[ $IOS_LAST_TAG == boss-ios-v1.0.0-b10 ]]
echo unrelated >"$root/repo/unrelated"
git add .; git commit -qm unrelated
if ios_release_needed; then echo 'unrelated change did not skip'; exit 1; fi
echo changed >>"$root/repo/tools/boss/app-ios/source"
git add .; git commit -qm ios
# A stale highest-numbered local tag (e.g. from a failed push) must be pruned
# against origin without touching unrelated local tags.
git tag boss-ios-v1.0.0-b99
git tag unrelated-local
ios_release_needed
[[ $IOS_LAST_TAG == boss-ios-v1.0.0-b10 ]]
[[ -z $(git tag --list boss-ios-v1.0.0-b99) ]]
[[ $(git tag --list unrelated-local) == unrelated-local ]]
git tag boss-ios-v1.0.0-b11; git push -q origin refs/tags/boss-ios-v1.0.0-b11:refs/tags/boss-ios-v1.0.0-b11
export BUILDKITE_SOURCE=ui
ios_release_needed
export BUILDKITE_SOURCE=schedule
git remote set-url origin "$root/missing.git"
if (ios_release_needed); then echo 'failed fetch was accepted'; exit 1; fi
git remote set-url origin "$root/remote.git"

# The disabled path must not even fetch, initialize Bazel, or load secrets.
export BOSS_IOS_TESTFLIGHT_ENABLED=0 BUILDKITE_BRANCH=feature
bash "$step"
export BOSS_IOS_TESTFLIGHT_ENABLED=1
if bash "$step"; then echo 'feature branch was accepted'; exit 1; fi
export BUILDKITE_BRANCH=main BUILDKITE_RETRY_COUNT=1
if bash "$step"; then echo 'job retry was accepted'; exit 1; fi
unset BUILDKITE_RETRY_COUNT

# A minimal checkout exercises the actual main function and secret loader.
mkdir -p "$root/fixture/.buildkite/steps" "$root/fixture/bin" "$root/fixture/tools/boss/app-ios/scripts"
cp "$step" "$root/fixture/.buildkite/steps/"
cp "$workspace/.buildkite/steps/boss-signing-env.sh" "$root/fixture/.buildkite/steps/"
printf '%s\n' '#!/bin/bash' 'test -z "${BOSS_IOS_DISTRIBUTION_P12_PASSWORD:-}"' \
  'binary_path() { bazel cquery "$@"; }' >"$root/fixture/.buildkite/steps/ci-env.sh"
printf '%s\n' '#!/bin/bash' 'set -eu' \
  'echo "testflight $*" >>"$IOS_TEST_LOG"' \
  'if [[ $1 == notes ]]; then test -z "${APP_STORE_CONNECT_PRIVATE_KEY:-}"; echo notes; else test -n "$APP_STORE_CONNECT_PRIVATE_KEY"; fi' \
  '[[ ${IOS_TEST_FAIL:-} != "$1" ]]' >"$root/fixture/bin/testflight"
printf '%s\n' '#!/bin/bash' 'set -eu' \
  'test -z "${BOSS_IOS_DISTRIBUTION_P12_PASSWORD:-}"' \
  'test -z "${APP_STORE_CONNECT_PRIVATE_KEY:-}"' \
  'echo "bazel $*" >>"$IOS_TEST_LOG"' \
  'if [[ $1 == cquery ]]; then echo "$IOS_TEST_FIXTURE/bin/testflight"; fi' \
  '[[ ${IOS_TEST_FAIL:-} != "$1" ]]' >"$root/bin/bazel"
printf '%s\n' '#!/bin/bash' 'set -eu' 'echo sign >>"$IOS_TEST_LOG"' \
  'test -n "$BOSS_IOS_DISTRIBUTION_P12_PASSWORD"' \
  'if [[ ${IOS_TEST_FAIL:-} == sign ]]; then exit 17; fi' 'touch "$2"' >"$root/fixture/tools/boss/app-ios/scripts/sign-boss-ios.sh"
chmod +x "$root/bin/bazel" "$root/fixture/bin/testflight" "$root/fixture/tools/boss/app-ios/scripts/sign-boss-ios.sh"
export IOS_TEST_FIXTURE="$root/fixture" BUILDKITE_SOURCE=ui
export BOSS_DEVELOPER_TEAM_ID=ABCDE12345 BOSS_IOS_DISTRIBUTION_IDENTITY=fixture
export BOSS_IOS_DISTRIBUTION_P12_BASE64=fixture BOSS_IOS_DISTRIBUTION_P12_PASSWORD=fixture
export BOSS_IOS_PROVISIONING_PROFILE_BASE64=fixture APP_STORE_CONNECT_KEY_ID=fixture
export APP_STORE_CONNECT_ISSUER_ID=fixture APP_STORE_CONNECT_PRIVATE_KEY=fixture

# Each command gets a new build number, just as the recovery instructions require.
for failure in notes test build sign upload finish none; do
  export IOS_TEST_FAIL=$failure
  export BUILDKITE_BUILD_NUMBER=$((BUILDKITE_BUILD_NUMBER + 1))
  : >"$IOS_TEST_LOG"
  rc=0
  # The pipeline's contract is a normal Buildkite checkout working directory.
  (cd "$IOS_TEST_FIXTURE"; bash .buildkite/steps/boss-ios-release.sh) >"$root/output" 2>&1 || rc=$?
  tag="boss-ios-v1.0.0-b$BUILDKITE_BUILD_NUMBER"
  if [[ $failure == none ]]; then
    if [[ $rc != 0 ]]; then cat "$root/output"; exit 1; fi
    git ls-remote --exit-code --tags origin "refs/tags/$tag"
    python3 -c '
import sys
lines = open(sys.argv[1]).read().splitlines()
test_cmd = next(line for line in lines if line.startswith("bazel test "))
assert "--compilation_mode=fastbuild" in test_cmd.split(), test_cmd
sign = lines.index("sign")
upload = next(i for i, line in enumerate(lines) if line.startswith("testflight upload --validate"))
finish = next(i for i, line in enumerate(lines) if line.startswith("testflight finish --wait-valid"))
assert sign < upload < finish, lines
' "$IOS_TEST_LOG"
  else
    [[ $rc != 0 ]] || { echo "accepted $failure failure"; cat "$root/output" "$IOS_TEST_LOG"; exit 1; }
    [[ -z $(git tag --list "$tag") ]] || { echo "tagged despite $failure failure"; exit 1; }
  fi
done
echo "boss_ios_release_test: skip, branch/retry guards, secret isolation and release failure handling passed"
