#!/usr/bin/env bash
# End-to-end regression fixture running the real checkleft binary through
# ci_run_checks_with_scope_guard on both PR and merge_group paths.
#
# Reproduces the PR #5149 / #5212 coverage gap:
# - Base commit contains an untouched file violating the new rule.
# - Change edits only CHECKS.yaml (tightening a changed_lines_only: true rule).
# - Plain `bin/checkleft run` exits 0 (misses the untouched file).
# - `ci_run_checks_with_scope_guard` exits 1 and flags the untouched file in
#   both PR and merge_group paths, while preserving metadata checks and the
#   fast path for ordinary changes.
set -euo pipefail

export TMPDIR="$TEST_TMPDIR"

runfiles="${TEST_SRCDIR}/${TEST_WORKSPACE}"
steps_dir="${runfiles}/.buildkite/steps"
checkleft_bin="${runfiles}/tools/checkleft/checkleft"

source "${steps_dir}/checkleft-run.sh"

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

init_fixture_repo() {
  local repo="$1"
  mkdir -p "${repo}/bin" "${repo}/sub" "${repo}/src"
  ln -s "$checkleft_bin" "${repo}/bin/checkleft"
  git -C "$repo" init -q
  git -C "$repo" symbolic-ref HEAD refs/heads/main
  git -C "$repo" config user.email test@example.com
  git -C "$repo" config user.name "Test User"

  cat_root_checks "$repo" 'UNUSED_OLD_TOKEN' 'Old token.'
  cat_sub_checks "$repo" 'UNUSED_SUB_TOKEN' 'Old sub token.'

  printf 'LEGACY_ROOT_VIOLATION\n' > "${repo}/src/untouched.txt"
  printf 'clean\n' > "${repo}/src/clean.txt"
  printf 'LEGACY_SUB_VIOLATION\n' > "${repo}/sub/untouched.txt"

  git -C "$repo" add CHECKS.yaml sub/CHECKS.yaml src/untouched.txt src/clean.txt sub/untouched.txt
  git -C "$repo" commit -q -m "base"
}

cat_root_checks() {
  local repo="$1" pattern="$2" message="$3"
  printf '%s\n' \
    'checks:' \
    '  - id: test/metadata-no-wip' \
    '    check: text/forbidden-pattern' \
    '    scope: changeset' \
    '    policy:' \
    '      severity: error' \
    '    config:' \
    '      surfaces:' \
    '        - changeset' \
    '      patterns:' \
    '        - name: no-forbidden-commit-token' \
    "          pattern: 'FORBIDDEN_COMMIT_TOKEN'" \
    '          message: "Forbidden token in commit message."' \
    '          severity: error' \
    '  - id: test/root-rule' \
    '    check: text/forbidden-pattern' \
    '    include:' \
    '      - "src/**/*.txt"' \
    '    policy:' \
    '      severity: error' \
    '      changed_lines_only: true' \
    '    config:' \
    '      surfaces:' \
    '        - files' \
    '      patterns:' \
    '        - name: root-pattern' \
    "          pattern: '${pattern}'" \
    "          message: \"${message}\"" \
    '          severity: error' \
    > "${repo}/CHECKS.yaml"
}

cat_sub_checks() {
  local repo="$1" pattern="$2" message="$3"
  printf '%s\n' \
    'checks:' \
    '  - id: test/sub-rule' \
    '    check: text/forbidden-pattern' \
    '    include:' \
    '      - "**/*.txt"' \
    '    policy:' \
    '      severity: error' \
    '      changed_lines_only: true' \
    '    config:' \
    '      surfaces:' \
    '        - files' \
    '      patterns:' \
    '        - name: sub-pattern' \
    "          pattern: '${pattern}'" \
    "          message: \"${message}\"" \
    '          severity: error' \
    > "${repo}/sub/CHECKS.yaml"
}

run_in_repo() {
  local repo="$1"
  local mode="$2"
  shift 2
  # Bazel sh_test uses a clean tmpdir; env -i keeps host CI vars from leaking in.
  env -i PATH="$PATH" HOME="$TEST_TMPDIR" TMPDIR="$TEST_TMPDIR" GIT_CONFIG_NOSYSTEM=1 "$@" \
    python3 -c '
import os, subprocess, sys
repo, steps_dir, mode = sys.argv[1], sys.argv[2], sys.argv[3]
os.chdir(repo)
if mode == "plain":
    rc = subprocess.call(["bin/checkleft", "run"])
else:
    rc = subprocess.call([
        "bash", "-euo", "pipefail", "-c",
        "source \"$1/checkleft-run.sh\"; ci_run_checks_with_scope_guard \"$1\"",
        "_", steps_dir,
    ])
sys.exit(rc)
' "$repo" "$steps_dir" "$mode"
}

# --- Case 1: root CHECKS.yaml config-only rule change (PR + merge_group) ----
repo_root="${TEST_TMPDIR}/root-rule"
init_fixture_repo "$repo_root"
base_sha="$(git -C "$repo_root" rev-parse HEAD)"

git -C "$repo_root" checkout -q -b feature/root-rule
cat_root_checks "$repo_root" 'LEGACY_ROOT_VIOLATION' 'Legacy root violation must be fixed.'
git -C "$repo_root" add CHECKS.yaml
git -C "$repo_root" commit -q -m "tighten root rule"
pr_sha="$(git -C "$repo_root" rev-parse HEAD)"

# PR path: plain checkleft misses it (exit 0); guard catches untouched file (exit 1).
run_in_repo "$repo_root" plain \
  BUILDKITE=true BUILDKITE_PULL_REQUEST=42 BUILDKITE_PULL_REQUEST_BASE_BRANCH=main BUILDKITE_BRANCH=feature/root-rule \
  > "${TEST_TMPDIR}/pr-plain.out" 2>&1 || fail "expected plain PR checkleft run to miss untouched violation: $(cat "${TEST_TMPDIR}/pr-plain.out")"
echo "BEFORE (PR, plain checkleft run): exit=0 (missed src/untouched.txt)"

pr_rc=0
run_in_repo "$repo_root" guard \
  BUILDKITE=true BUILDKITE_PULL_REQUEST=42 BUILDKITE_PULL_REQUEST_BASE_BRANCH=main BUILDKITE_BRANCH=feature/root-rule \
  > "${TEST_TMPDIR}/pr-guard.out" 2>&1 || pr_rc=$?
(( pr_rc == 1 )) || fail "expected PR guard to exit 1, got ${pr_rc}: $(cat "${TEST_TMPDIR}/pr-guard.out")"
grep -q 'src/untouched.txt' "${TEST_TMPDIR}/pr-guard.out" || fail "PR guard output missing src/untouched.txt"
echo "AFTER  (PR, scope guard): exit=1 (caught src/untouched.txt)"

# merge_group path: real merge commit with GITHUB_EVENT_PATH.
git -C "$repo_root" checkout -q -b gh-readonly-queue/main/pr-42-abc "$base_sha"
git -C "$repo_root" merge -q --no-ff "$pr_sha" -m "merge pr 42"
event_json="${TEST_TMPDIR}/merge-group-event.json"
printf '{"merge_group":{"base_sha":"%s"}}\n' "$base_sha" > "$event_json"

run_in_repo "$repo_root" plain \
  GITHUB_ACTIONS=true GITHUB_EVENT_NAME=merge_group GITHUB_EVENT_PATH="$event_json" \
  > "${TEST_TMPDIR}/mg-plain.out" 2>&1 || fail "expected plain merge_group checkleft run to miss untouched violation: $(cat "${TEST_TMPDIR}/mg-plain.out")"
echo "BEFORE (merge_group, plain checkleft run): exit=0 (missed src/untouched.txt)"

mg_rc=0
run_in_repo "$repo_root" guard \
  GITHUB_ACTIONS=true GITHUB_EVENT_NAME=merge_group GITHUB_EVENT_PATH="$event_json" \
  > "${TEST_TMPDIR}/mg-guard.out" 2>&1 || mg_rc=$?
(( mg_rc == 1 )) || fail "expected merge_group guard to exit 1, got ${mg_rc}: $(cat "${TEST_TMPDIR}/mg-guard.out")"
grep -q 'src/untouched.txt' "${TEST_TMPDIR}/mg-guard.out" || fail "merge_group guard output missing src/untouched.txt"
echo "AFTER  (merge_group, scope guard): exit=1 (caught src/untouched.txt)"

# --- Case 2: nested CHECKS.yaml config-only rule change (PR + merge_group) --
repo_sub="${TEST_TMPDIR}/sub-rule"
init_fixture_repo "$repo_sub"
sub_base_sha="$(git -C "$repo_sub" rev-parse HEAD)"

git -C "$repo_sub" checkout -q -b feature/sub-rule
cat_sub_checks "$repo_sub" 'LEGACY_SUB_VIOLATION' 'Legacy sub violation must be fixed.'
git -C "$repo_sub" add sub/CHECKS.yaml
git -C "$repo_sub" commit -q -m "tighten sub rule"
sub_pr_sha="$(git -C "$repo_sub" rev-parse HEAD)"

sub_pr_rc=0
run_in_repo "$repo_sub" guard \
  BUILDKITE=true BUILDKITE_PULL_REQUEST=43 BUILDKITE_PULL_REQUEST_BASE_BRANCH=main BUILDKITE_BRANCH=feature/sub-rule \
  > "${TEST_TMPDIR}/sub-pr-guard.out" 2>&1 || sub_pr_rc=$?
(( sub_pr_rc == 1 )) || fail "expected nested PR guard to exit 1, got ${sub_pr_rc}: $(cat "${TEST_TMPDIR}/sub-pr-guard.out")"
grep -q 'sub/untouched.txt' "${TEST_TMPDIR}/sub-pr-guard.out" || fail "nested PR guard output missing sub/untouched.txt"

git -C "$repo_sub" checkout -q -b gh-readonly-queue/main/pr-43-abc "$sub_base_sha"
git -C "$repo_sub" merge -q --no-ff "$sub_pr_sha" -m "merge pr 43"
sub_mg_rc=0
run_in_repo "$repo_sub" guard \
  BUILDKITE=true BUILDKITE_PULL_REQUEST=false BUILDKITE_BRANCH=gh-readonly-queue/main/pr-43-abc \
  > "${TEST_TMPDIR}/sub-mg-guard.out" 2>&1 || sub_mg_rc=$?
(( sub_mg_rc == 1 )) || fail "expected nested merge_group guard to exit 1, got ${sub_mg_rc}: $(cat "${TEST_TMPDIR}/sub-mg-guard.out")"
grep -q 'sub/untouched.txt' "${TEST_TMPDIR}/sub-mg-guard.out" || fail "nested merge_group guard output missing sub/untouched.txt"

# --- Case 3: metadata check still fires alongside config change -------------
repo_meta="${TEST_TMPDIR}/meta"
init_fixture_repo "$repo_meta"
git -C "$repo_meta" checkout -q -b feature/meta
cat_root_checks "$repo_meta" 'LEGACY_ROOT_VIOLATION' 'Legacy root violation must be fixed.'
git -C "$repo_meta" add CHECKS.yaml
git -C "$repo_meta" commit -q -m "config edit with FORBIDDEN_COMMIT_TOKEN"
meta_rc=0
run_in_repo "$repo_meta" guard \
  BUILDKITE=true BUILDKITE_PULL_REQUEST=44 BUILDKITE_PULL_REQUEST_BASE_BRANCH=main BUILDKITE_BRANCH=feature/meta \
  > "${TEST_TMPDIR}/meta-guard.out" 2>&1 || meta_rc=$?
(( meta_rc == 1 )) || fail "expected metadata+config check to exit 1, got ${meta_rc}: $(cat "${TEST_TMPDIR}/meta-guard.out")"
grep -q 'test/metadata-no-wip' "${TEST_TMPDIR}/meta-guard.out" || fail "metadata check missing from output"
grep -q 'running full-scope checks' "${TEST_TMPDIR}/meta-guard.out" || fail "config change should also trigger full-scope checks"
grep -q 'src/untouched.txt' "${TEST_TMPDIR}/meta-guard.out" || fail "untouched violation missing alongside metadata failure"

# --- Case 4: ordinary change takes fast path (no --all) ---------------------
repo_fast="${TEST_TMPDIR}/fast"
init_fixture_repo "$repo_fast"
# Tighten rule on base commit itself so only an --all run would see src/untouched.txt.
cat_root_checks "$repo_fast" 'LEGACY_ROOT_VIOLATION' 'Legacy root violation.'
git -C "$repo_fast" add CHECKS.yaml
git -C "$repo_fast" commit -q -m "pre-existing rule on main"
git -C "$repo_fast" checkout -q -b feature/fast
printf 'clean 2\n' > "${repo_fast}/src/clean.txt"
git -C "$repo_fast" add src/clean.txt
git -C "$repo_fast" commit -q -m "ordinary clean edit"
fast_rc=0
run_in_repo "$repo_fast" guard \
  BUILDKITE=true BUILDKITE_PULL_REQUEST=45 BUILDKITE_PULL_REQUEST_BASE_BRANCH=main BUILDKITE_BRANCH=feature/fast \
  > "${TEST_TMPDIR}/fast-guard.out" 2>&1 || fast_rc=$?
(( fast_rc == 0 )) || fail "expected fast path to exit 0, got ${fast_rc}: $(cat "${TEST_TMPDIR}/fast-guard.out")"
if grep -q 'running full-scope checks' "${TEST_TMPDIR}/fast-guard.out"; then
  fail "fast path must not run full-scope checks"
fi

echo "PASS: checks_scope_e2e_test"
