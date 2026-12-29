#!/bin/bash
#
# End-to-end test for .buildkite/steps/mac-app-build-decide.sh: the real script
# and the real decision run against a git checkout, with `bazel` and
# `buildkite-agent` replaced by recording stubs. It checks which pipeline
# fragment each outcome uploads, and that every path that is not an explicit
# skip (a failed query, a crashed or silent decision, a stuck bazel server, a
# job stopped half way) ends with the real mac-app-build step uploaded.
#
# Fixture files are written with printf, not here-documents: bash 3.2 (the
# macOS /bin/bash) backs here-documents with files under /tmp regardless of
# TMPDIR, and the sandbox denies that.

set -uo pipefail

workspace="${TEST_SRCDIR:?}/${TEST_WORKSPACE:?}"

failures=0
fail() {
  echo "FAIL: $*" >&2
  failures=$((failures + 1))
}

tmpdir="$(mktemp -d "${TEST_TMPDIR:-/tmp}/mac-app-build-decide.XXXXXX")"
trap 'rm -rf "$tmpdir"' EXIT
export TMPDIR="$tmpdir"

git_as_test() {
  git -c user.email=test@example.com -c user.name=Test -c init.defaultBranch=main "$@"
}

# A repository with the step's two directories, an engine the app depends on,
# and files nothing depends on.
origin="${tmpdir}/origin.git"
work="${tmpdir}/work"
git_as_test init --quiet --bare "$origin"
git_as_test clone --quiet "$origin" "$work" 2> /dev/null
# Name the branch explicitly: init.defaultBranch is ignored by an older git.
git --git-dir="$origin" symbolic-ref HEAD refs/heads/main
git -C "$work" symbolic-ref HEAD refs/heads/main
mkdir -p "${work}/.buildkite/steps" "${work}/tools/boss/app-macos" "${work}/tools/boss/installer" \
  "${work}/tools/boss/app-ios" \
  "${work}/tools/boss/engine/core/src" "${work}/docs" "${work}/lib/swift/diff-viewer" \
  "${work}/tools/capture-service/macos"
cp "${workspace}/.buildkite/steps/mac-app-build-decide.sh" \
  "${workspace}/.buildkite/steps/mac_app_build_decision.py" \
  "${workspace}/.buildkite/steps/macos_only_tests.py" \
  "${workspace}/.buildkite/steps/exec_with_timeout.py" \
  "${workspace}/.buildkite/steps/bazel-startup-flags.sh" \
  "${workspace}/.buildkite/steps/bazel-server-lock.sh" "${work}/.buildkite/steps/"
cp "${workspace}/.buildkite/pipeline-mac-app-build.yml" \
  "${workspace}/.buildkite/pipeline-mac-app-build-skipped.yml" "${work}/.buildkite/"
printf 'module(name = "fixture")\n' > "${work}/MODULE.bazel"
printf '{"moduleExtensions": {}}\n' > "${work}/MODULE.bazel.lock"
: > "${work}/lib/swift/diff-viewer/BUILD.bazel"
: > "${work}/tools/capture-service/macos/BUILD.bazel"
: > "${work}/tools/boss/app-macos/BUILD.bazel"
: > "${work}/tools/boss/app-ios/BUILD.bazel"
: > "${work}/tools/boss/installer/BUILD.bazel"
: > "${work}/tools/boss/engine/core/BUILD.bazel"
echo 'fn main() {}' > "${work}/tools/boss/engine/core/src/main.rs"
echo 'guide' > "${work}/docs/guide.md"
git_as_test -C "$work" add -A
git_as_test -C "$work" commit --quiet -m "initial"
git_as_test -C "$work" push --quiet origin HEAD:main

# An agent's checkout is cloned once and afterwards only fetches the commit it
# builds, so its own copy of main falls behind. Clone it now, then move main on.
agent="${tmpdir}/agent"
git_as_test clone --quiet "$origin" "$agent" 2> /dev/null

echo 'fn main() { later(); }' > "${work}/tools/boss/engine/core/src/main.rs"
git_as_test -C "$work" commit --quiet -am "engine change that is already on main"
git_as_test -C "$work" push --quiet origin HEAD:main

# commit_on_branch <branch> <path>: a branch cut from the new main that changes
# one file. Prints its commit.
commit_on_branch() {
  local branch="$1" path="$2"
  {
    git_as_test -C "$work" checkout --quiet -B "$branch" main
    echo "change on ${branch}" >> "${work}/${path}"
    git_as_test -C "$work" commit --quiet -am "${branch}"
    git_as_test -C "$work" push --quiet origin "HEAD:refs/heads/${branch}"
  } >&2
  git_as_test -C "$work" rev-parse HEAD
}
docs_sha="$(commit_on_branch docs-only docs/guide.md)"
engine_sha="$(commit_on_branch engine-only tools/boss/engine/core/src/main.rs)"

# What the stub bazel answers `bazel query` with.
printf '%s\n' \
  '{"type":"RULE","rule":{"name":"//lib/swift/diff-viewer:DiffModel","ruleClass":"swift_library","ruleInput":[]}}' \
  '{"type":"RULE","rule":{"name":"//tools/capture-service/macos:capture-helper","ruleClass":"macos_command_line_application","ruleInput":[]}}' \
  '{"type":"RULE","rule":{"name":"//tools/boss/app-macos:Boss","ruleClass":"macos_application","ruleInput":["//tools/boss/engine/core:engine","@swiftpkg_sparkle//:Sparkle"]}}' \
  '{"type":"RULE","rule":{"name":"//tools/boss/app-ios:boss_client_kit","ruleClass":"swift_library","ruleInput":[]}}' \
  '{"type":"RULE","rule":{"name":"//tools/boss/installer:boss_pkg_payload","ruleClass":"boss_pkg_payload","ruleInput":["//tools/boss/app-macos:Boss"]}}' \
  '{"type":"RULE","rule":{"name":"//tools/boss/engine/core:engine","ruleClass":"rust_binary","ruleInput":["//tools/boss/engine/core:src/main.rs"]}}' \
  '{"type":"RULE","rule":{"name":"//tools/boss/engine/core:opencode_dispatch_test","ruleClass":"rust_test","ruleInput":["//tools/boss/engine/core:engine"],"attribute":[{"name":"target_compatible_with","type":"LABEL_LIST","stringListValue":["@platforms//os:osx"]}]}}' \
  > "${tmpdir}/graph.jsonl"
printf '%s\n' \
  '//lib/swift/diff-viewer:BUILD.bazel' \
  '//tools/capture-service/macos:BUILD.bazel' \
  '//tools/boss/app-macos:BUILD.bazel' \
  '//tools/boss/app-ios:BUILD.bazel' \
  '//tools/boss/installer:BUILD.bazel' \
  '//tools/boss/engine/core:BUILD.bazel' \
  '@rules_rust//rust:defs.bzl' \
  > "${tmpdir}/buildfiles.txt"

# The stubs record what they were asked to do. bazel answers the lock probe
# and the two queries; buildkite-agent answers the three subcommands the step
# uses.
stubs="${tmpdir}/stubs"
mkdir -p "$stubs"
printf '%s\n' \
  '#!/bin/bash' \
  'printf "%s\n" "$*" >> "${STUB_LOG}.bazel"' \
  'case " $* " in' \
  '  *" info "*) exit "${STUB_BAZEL_INFO_STATUS:-0}" ;;' \
  '  *" query "*)' \
  '    if [[ "${STUB_BAZEL_QUERY_STATUS:-0}" != "0" ]]; then' \
  '      echo "ERROR: query failed" >&2' \
  '      exit "$STUB_BAZEL_QUERY_STATUS"' \
  '    fi' \
  '    case " $* " in' \
  '      *" --output=streamed_jsonproto "*) cat "$STUB_GRAPH" ;;' \
  '      *" --output=label "*) cat "$STUB_BUILDFILES" ;;' \
  '      *) exit 2 ;;' \
  '    esac' \
  '    ;;' \
  '  *) exit 2 ;;' \
  'esac' \
  > "${stubs}/bazel"
printf '%s\n' \
  '#!/bin/bash' \
  'case "$1 $2" in' \
  '  "step get")' \
  '    if [[ "$*" != "step get id --step mac-app-build-branch" ]]; then' \
  '      echo "unexpected buildkite-agent $*" >> "$STUB_LOG"' \
  '      exit 2' \
  '    fi' \
  '    calls=$(($(cat "${STUB_LOG}.step-get" 2> /dev/null || echo 0) + 1))' \
  '    echo "$calls" > "${STUB_LOG}.step-get"' \
  '    if [[ -n "${STUB_STEP_APPEARS_ON_CALL:-}" && "$calls" -ge "$STUB_STEP_APPEARS_ON_CALL" ]]; then' \
  '      exit 0' \
  '    fi' \
  '    exit "${STUB_STEP_EXISTS_STATUS:-1}"' \
  '    ;;' \
  '  "pipeline upload")' \
  '    if [[ "${STUB_UPLOAD_FAILS:-}" == "all" || "${STUB_UPLOAD_FAILS:-}" == "$3" ]]; then' \
  '      echo "upload-failed $3" >> "$STUB_LOG"' \
  '      exit 1' \
  '    fi' \
  '    echo "upload $3" >> "$STUB_LOG"' \
  '    ;;' \
  '  "annotate --style") echo "annotate $3" >> "$STUB_LOG" ;;' \
  '  *)' \
  '    echo "unexpected buildkite-agent $*" >> "$STUB_LOG"' \
  '    exit 2' \
  '    ;;' \
  'esac' \
  > "${stubs}/buildkite-agent"
chmod +x "${stubs}/bazel" "${stubs}/buildkite-agent"

RUN=".buildkite/pipeline-mac-app-build.yml"
SKIPPED=".buildkite/pipeline-mac-app-build-skipped.yml"

# checkout <sha>: put the agent on a commit the way Buildkite does.
checkout() {
  git_as_test -C "$agent" fetch --quiet --no-tags origin "$1" 2> /dev/null
  git_as_test -C "$agent" -c advice.detachedHead=false checkout --quiet -f "$1"
  git_as_test -C "$agent" clean -ffxdq
}

# decide [VAR=value ...]: run the step in the agent checkout. Sets `status`,
# `actions` (what the stub buildkite-agent was asked to do, one per line) and
# `output`.
decide() {
  export STUB_LOG="${tmpdir}/stub.log"
  rm -f "$STUB_LOG" "${STUB_LOG}.bazel" "${STUB_LOG}.step-get"
  status=0
  output="$(
    cd "$agent" && env PATH="${stubs}:${PATH}" BUILDKITE_BRANCH="feature" \
      STUB_GRAPH="${tmpdir}/graph.jsonl" STUB_BUILDFILES="${tmpdir}/buildfiles.txt" \
      "$@" bash .buildkite/steps/mac-app-build-decide.sh 2>&1
  )" || status=$?
  actions="$(cat "$STUB_LOG" 2> /dev/null)"
}

expect() {
  local name="$1" want_status="$2" want_actions="$3"
  if [[ "$status" != "$want_status" || "$actions" != "$want_actions" ]]; then
    fail "${name}: expected exit ${want_status} and actions [${want_actions//$'\n'/; }], got exit ${status} and [${actions//$'\n'/; }]"
    echo "$output" >&2
  fi
}

# 1. A docs-only change skips: the skipped step is uploaded and nothing else.
#    The agent's own main is one commit behind; without fetching it the merge
#    base would be older and the diff would contain the engine change that is
#    already on main.
checkout "$docs_sha"
decide
expect "docs-only change" 0 "upload ${SKIPPED}"$'\n'"annotate info"
[[ "$output" == *"mac-app-build skipped: no macOS app/installer targets affected"* ]] \
  || fail "docs-only change: the log does not say why it skipped"
grep -q -- "--max_idle_secs=300 query .*--output=streamed_jsonproto" "${STUB_LOG}.bazel" \
  || fail "the query did not start bazel with CI's startup options: $(cat "${STUB_LOG}.bazel")"

# 2. The startup rc file for the agent's OS is passed when the checkout has one.
os_type="$(uname -s | tr '[:upper:]' '[:lower:]')"
: > "${agent}/.ci.${os_type}.startup.bazelrc"
decide
expect "docs-only change with a startup rc" 0 "upload ${SKIPPED}"$'\n'"annotate info"
grep -q -- "--max_idle_secs=300 --bazelrc=.ci.${os_type}.startup.bazelrc query " "${STUB_LOG}.bazel" \
  || fail "the query did not pass the startup rc file: $(cat "${STUB_LOG}.bazel")"

# 3. The build is not skipped on main, a merge-queue branch or a tag even if
#    the step is reached there.
for override in BUILDKITE_BRANCH=main BUILDKITE_BRANCH=gh-readonly-queue/main/pr-1-abc BUILDKITE_TAG=boss-v1.0.1; do
  decide "$override"
  expect "docs-only change with ${override}" 0 "upload ${RUN}"
  if grep -q " query " "${STUB_LOG}.bazel" 2> /dev/null; then
    fail "${override}: bazel query ran for a build that always runs"
  fi
done

# 4. An engine change runs the real step: the app bundles the engine.
checkout "$engine_sha"
decide
expect "engine-only change" 0 "upload ${RUN}"
[[ "$output" == *"tools/boss/engine/core/src/main.rs is an input of the step's targets"* ]] \
  || fail "engine-only change: the log does not name the file that is an input"

# Everything below is a docs-only change that would skip, with something broken.
checkout "$docs_sha"

# 5. The query fails: run in full, and say so on the build page.
decide STUB_BAZEL_QUERY_STATUS=7
expect "query failure" 0 "annotate warning"$'\n'"upload ${RUN}"
[[ "$output" == *"bazel query failed with exit status 7"* ]] || fail "query failure: the log does not show the cause"

# 6. The decision crashes, or ends without a verdict, or prints one that is
#    not a verdict.
for body in 'raise SystemExit(3)' 'pass' 'import sys; open(sys.argv[2], "w").write("maybe\n")'; do
  printf '%s\n' "$body" > "${agent}/.buildkite/steps/mac_app_build_decision.py"
  decide
  expect "decision that is [${body}]" 0 "annotate warning"$'\n'"upload ${RUN}"
done
checkout "$docs_sha"

# 7. An earlier job's command still holds this agent's bazel server and cannot
#    be stopped (the fixture has no startup rc file to locate it with).
decide STUB_BAZEL_INFO_STATUS=9
expect "stuck bazel server" 0 "annotate warning"$'\n'"upload ${RUN}"
if grep -q " query " "${STUB_LOG}.bazel"; then
  fail "stuck bazel server: bazel query ran against a held server"
fi

# 8. The skipped step cannot be uploaded: fall back to the real one.
decide STUB_UPLOAD_FAILS="$SKIPPED"
expect "skipped fragment upload failure" 0 "upload-failed ${SKIPPED}"$'\n'"upload ${RUN}"

# 9. Nothing can be uploaded: the job fails, so that it is retried.
decide STUB_UPLOAD_FAILS=all
[[ "$status" != "0" ]] || fail "upload failure: the step passed without uploading a mac-app-build step"

# 10. A retry of the job after the step was uploaded does nothing. If the
#     retry does not see the step at first, its upload is rejected (the key is
#     taken), and finding the step then is not a failure.
decide STUB_STEP_EXISTS_STATUS=0
expect "step already uploaded" 0 ""
decide STUB_UPLOAD_FAILS=all STUB_STEP_APPEARS_ON_CALL=2
expect "step uploaded by an earlier attempt, seen after a rejected upload" 0 \
  "upload-failed ${SKIPPED}"$'\n'"annotate info"

# 11. The job is stopped while it is deciding: the real step is uploaded before
#     it exits.
started="${tmpdir}/decision-started"
printf '%s\n' 'import time' "open('${started}', 'w').close()" 'time.sleep(600)' \
  > "${agent}/.buildkite/steps/mac_app_build_decision.py"
export STUB_LOG="${tmpdir}/stub.log"
rm -f "$STUB_LOG" "${STUB_LOG}.step-get" "$started"
(
  cd "$agent" && exec env PATH="${stubs}:${PATH}" BUILDKITE_BRANCH="feature" \
    bash .buildkite/steps/mac-app-build-decide.sh > "${tmpdir}/stopped.out" 2>&1
) &
job=$!
waited=0
while [[ ! -e "$started" && "$waited" -lt 300 ]]; do
  sleep 0.1
  waited=$((waited + 1))
done
[[ -e "$started" ]] || fail "stopped job: the decision never started"
kill -TERM "$job"
status=0
wait "$job" || status=$?
actions="$(cat "$STUB_LOG" 2> /dev/null)"
output="$(cat "${tmpdir}/stopped.out")"
expect "stopped job" 143 "upload ${RUN}"$'\n'"annotate warning"

if ((failures > 0)); then
  echo "${failures} failure(s)" >&2
  exit 1
fi
echo "PASS"
