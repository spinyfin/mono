#!/usr/bin/env bash
# Temporary: times the release steps for the base commit and the PR head on CI
# agents. Signing, notarization and publication are left out of both sides.
# Usage: run.sh <prime|merge-bbt|merge-mac|bbt|mac|warm|release> <prev|main|branch>
set -euo pipefail
job="$1"
side="$2"
base_sha=65841ae90a84be82791e855c9df068bd51e7a5a6
repo="$PWD"

case "$side" in
  prev | main) sha="$base_sha" ;;
  branch) sha="$BUILDKITE_COMMIT" ;;
  *)
    echo "unknown side $side" >&2
    exit 2
    ;;
esac
git fetch --no-tags origin "$sha" "$base_sha"
git checkout --force --detach "$sha"

# A release normally contains new commits. Give each side its own equivalent
# source change in a widely used crate, so both rebuild the same set of actions
# without either reusing the other's results. Fixed author and date keep the
# commit id identical across one side's jobs.
if [[ "$side" != prev ]]; then
  marker="tools/boss/protocol/src/lib.rs"
  printf '\npub const RELEASE_MEASUREMENT_MARKER: &str = "%s-%s";\n' "$side" "$BUILDKITE_BUILD_ID" >>"$marker"
  GIT_AUTHOR_DATE='2026-01-01T00:00:00Z' GIT_COMMITTER_DATE='2026-01-01T00:00:00Z' \
    paths=("$marker")
  # The branch side must be the tree that will merge: without this harness.
  if [[ "$side" == branch ]]; then
    git checkout "$base_sha" -- .buildkite/pipeline.yml
    git rm -r --quiet .buildkite/measure
    paths+=(.buildkite/pipeline.yml .buildkite/measure)
  fi
  git -c user.name=measure -c user.email=measure@example.invalid \
    commit --quiet --no-verify -m "measurement input for $side" -- "${paths[@]}"
fi
echo "[measure] job=$job side=$side tree=$(git rev-parse HEAD) host=$(hostname)"

# Placeholders, identical on both sides: no real credential is read.
export BOSS_SHAKE_APP_ID=measurement
export BOSS_SHAKE_INSTALLATION_ID=measurement
export BOSS_SHAKE_PRIVATE_KEY_PEM=measurement

release_env() {
  export BUILDKITE_BRANCH=main BUILDKITE_SOURCE=schedule BUILDKITE_PULL_REQUEST=false
}

release_build() {
  export CI_REMOTE_EXECUTION_ALLOWED=1
  export CI_BAZEL_STEP_FLAGS="--compilation_mode=opt"
  source "$repo/.buildkite/steps/ci-env.sh"
  die() {
    echo "ERROR: $*" >&2
    exit 1
  }
  source "$repo/.buildkite/steps/boss-release-build.sh"
  ci_boss_release_build_setup

  # A local-only tag stands in for the one the publishing step pushes, so the
  # stamped outputs are rebuilt as they are in a release.
  local n=1
  [[ "$side" == main ]] && n=2
  [[ "$side" == branch ]] && n=3
  version="9.0.${BUILDKITE_BUILD_NUMBER}${n}"
  git tag "boss-v$version" HEAD
  ci_set_exit_trap "git tag -d boss-v$version >/dev/null"

  tools/boss/app-macos/scripts/stub-ghosttykit-xcframework.sh
  report="$(mktemp -d)"
  bazel build "${BUILD_FLAGS[@]}" --build_event_json_file="$report/events.json" \
    --nobuild_event_json_file_path_conversion //tools/boss/app-macos:Boss
  zip="$(python3 "$repo/.buildkite/steps/boss-release-output.py" "$report/events.json")"
  unzip -q "$zip" -d "$report/app"
  got="$(plutil -extract BossFullVersion raw -o - "$report/app/Boss.app/Contents/Info.plist")"
  [[ "$got" == "$version" ]] || die "stamped version $got, expected $version"
  echo "[measure] built and verified $version"
}

case "$job" in
  prime | release) release_build ;;
  merge-bbt | bbt) exec bash "$repo/.buildkite/steps/bazel-build-test.sh" ;;
  merge-mac)
    export BUILDKITE_BRANCH=main BUILDKITE_SOURCE=webhook BUILDKITE_PULL_REQUEST=false
    exec bash "$repo/.buildkite/steps/mac-app-build.sh"
    ;;
  mac)
    release_env
    exec bash "$repo/.buildkite/steps/mac-app-build.sh"
    ;;
  warm)
    release_env
    exec bash "$repo/.buildkite/steps/boss-release-warm.sh"
    ;;
  *)
    echo "unknown job $job" >&2
    exit 2
    ;;
esac
