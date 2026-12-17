#!/bin/bash
#
# Tests for the cheap already-tagged skip boss-release.sh runs before
# ci-env.sh builds //tools/release.
#
# Fixture files are written with printf, not here-documents: bash 3.2 (the
# macOS /bin/bash) backs here-documents with files under /tmp regardless of
# TMPDIR, and the sandbox denies that.

set -euo pipefail

workspace="${TEST_SRCDIR:?}/${TEST_WORKSPACE:?}"
# shellcheck source=../fetch-boss-tags.sh
source "${workspace}/.buildkite/steps/fetch-boss-tags.sh"
# shellcheck source=../boss-head-release-tag.sh
source "${workspace}/.buildkite/steps/boss-head-release-tag.sh"

failures=0
fail() {
  echo "FAIL: $*" >&2
  failures=$((failures + 1))
}

assert_eq() {
  local expected="$1" actual="$2" msg="$3"
  if [[ "$expected" != "$actual" ]]; then
    fail "${msg}: expected '${expected}', got '${actual}'"
  fi
}

tmpdir="$(mktemp -d "${TEST_TMPDIR:-/tmp}/boss-head-release-tag.XXXXXX")"
trap 'rm -rf "$tmpdir"' EXIT

# ---------------------------------------------------------------------------
# Config loading from tools/boss/release.toml.
# ---------------------------------------------------------------------------

if ! ci_boss_load_release_config "${workspace}/tools/boss/release.toml"; then
  fail "expected tools/boss/release.toml to parse"
fi
assert_eq "spinyfin/mono" "$CI_BOSS_RELEASE_REPO" "release.toml repo"
assert_eq "boss-v" "$CI_BOSS_RELEASE_TAG_PREFIX" "release.toml tag_prefix"
assert_eq "1.0" "$CI_BOSS_RELEASE_MAJOR_MINOR" "release.toml major_minor"
assert_eq "https://downloads.dubh.dev" "$CI_BOSS_RELEASE_R2_PUBLIC_URL" "release.toml r2.public_url"
for required_path in \
  "tools/boss/" \
  ".buildkite/steps/boss-release.sh" \
  ".buildkite/pipeline.yml" \
  ".buildkite/pipeline-verify.yml" \
  ".buildkite/steps/bazel-step-flags.sh" \
  ".buildkite/steps/boss-release-build.sh" \
  ".buildkite/steps/boss-release-output.py" \
  ".buildkite/steps/boss-release-skip.sh" \
  ".buildkite/steps/boss-release-decide.sh" \
  ".buildkite/steps/boss-release-warm.sh"
do
  if ! printf '%s\n' "$CI_BOSS_RELEASE_CHANGE_PATHS" | grep -qxF "$required_path"; then
    fail "release.toml change_paths missing ${required_path}: ${CI_BOSS_RELEASE_CHANGE_PATHS}"
  fi
done

if ci_boss_load_release_config "${tmpdir}/does-not-exist.toml"; then
  fail "missing release.toml should fail config load"
fi

printf '%s\n' 'repo = "x/y"' 'tag_prefix = "v"' '[version]' 'scheme = "alpha-counter"' \
  > "${tmpdir}/alpha.toml"
if ci_boss_load_release_config "${tmpdir}/alpha.toml"; then
  fail "non-patch-counter scheme should fail config load"
fi

printf '%s\n' 'repo = "x/y"' 'tag_prefix = "v"' 'change_paths = [oops]' \
  '[version]' 'scheme = "patch-counter"' 'major_minor = "1.0"' \
  > "${tmpdir}/bad-paths.toml"
if ci_boss_load_release_config "${tmpdir}/bad-paths.toml"; then
  fail "malformed change_paths should fail config load"
fi

printf '%s\n' 'repo = "x/y"' 'tag_prefix = "v"' 'change_paths = [' \
  '  "tool/",' '  "ci.yml",' ']' \
  '[version]' 'scheme = "patch-counter"' 'major_minor = "1.0"' \
  > "${tmpdir}/multiline-paths.toml"
if ! ci_boss_load_release_config "${tmpdir}/multiline-paths.toml"; then
  fail "multi-line change_paths should parse"
fi
if ! printf '%s\n' "$CI_BOSS_RELEASE_CHANGE_PATHS" | grep -qxF "tool/"; then
  fail "multi-line change_paths missing tool/: ${CI_BOSS_RELEASE_CHANGE_PATHS}"
fi
if ! printf '%s\n' "$CI_BOSS_RELEASE_CHANGE_PATHS" | grep -qxF "ci.yml"; then
  fail "multi-line change_paths missing ci.yml: ${CI_BOSS_RELEASE_CHANGE_PATHS}"
fi

printf '%s\n' 'repo = "x/y"' 'tag_prefix = "v"' 'change_paths = [' '"tool/"' \
  '[version]' 'scheme = "patch-counter"' 'major_minor = "1.0"' \
  > "${tmpdir}/unclosed-paths.toml"
if ci_boss_load_release_config "${tmpdir}/unclosed-paths.toml"; then
  fail "unclosed change_paths should fail config load"
fi

# Re-load real config for the remaining unit checks.
ci_boss_load_release_config "${workspace}/tools/boss/release.toml"

# ---------------------------------------------------------------------------
# Version-family matching agrees with tools/release via the shared corpus.
# ---------------------------------------------------------------------------

corpus="${workspace}/tools/release/src/testdata/boss-version-family-cases.txt"
checked=0
while IFS= read -r line || [[ -n "$line" ]]; do
  [[ -n "$line" && "$line" != \#* ]] || continue
  tag="${line%% *}"
  want="${line##* }"
  status=0
  ci_boss_release_tag_matches "$tag" || status=$?
  if [[ "$want" == "yes" && "$status" -ne 0 ]]; then
    fail "expected ${tag} to match version family"
  elif [[ "$want" == "no" && "$status" -eq 0 ]]; then
    fail "expected ${tag} not to match version family"
  fi
  checked=$((checked + 1))
done < "$corpus"
if (( checked == 0 )); then
  fail "shared corpus ${corpus} had no cases"
fi

# Skip messages match prepare's AlreadyReleased / NoRelevantChanges log lines.
assert_eq \
  "release skipped: HEAD is already boss-v1.0.1102 — re-releasing the same commit is a no-op" \
  "$(ci_boss_already_released_skip_message "boss-v1.0.1102")" \
  "already-released skip message"
assert_eq \
  "release skipped: no release-affecting changes since boss-v1.0.1102" \
  "$(ci_boss_no_relevant_changes_skip_message "boss-v1.0.1102")" \
  "no-relevant-changes skip message"

# Path matching agrees with should_skip in tools/release/src/decision.rs.
if ! ci_boss_path_matches_change_path "tools/boss/release.toml" "tools/boss/"; then
  fail "directory prefix should match a child path"
fi
if ! ci_boss_path_matches_change_path "tools/boss" "tools/boss/"; then
  fail "directory prefix should match the trimmed path exactly"
fi
if ci_boss_path_matches_change_path "tools/boss-extra/x.md" "tools/boss"; then
  fail "sibling path should not match a prefix"
fi
if ! ci_boss_path_matches_change_path ".buildkite/steps/boss-release.sh" ".buildkite/steps/boss-release.sh"; then
  fail "exact file path should match"
fi
CI_BOSS_RELEASE_CHANGE_PATHS=$'tools/boss/\n.buildkite/steps/boss-release.sh'
if ! ci_boss_changes_affect_release $'docs/readme.md\ntools/boss/src/lib.rs'; then
  fail "a configured path among others should be relevant"
fi
if ci_boss_changes_affect_release $'docs/readme.md\n.buildkite/steps/checks.sh'; then
  fail "docs-only changes should not be relevant"
fi
# A config's change_paths, as parsed, drive the skip decision.
printf '%s\n' \
  'repo = "o/r"' \
  'tag_prefix = "boss-v"' \
  'title_prefix = "Boss"' \
  'change_paths = [' \
  '  "app/", # trailing comment' \
  '  "pipeline.yml",' \
  ']' \
  '[version]' \
  'scheme = "patch-counter"' \
  'major_minor = "1.0"' >"${tmpdir}/change-paths.toml"
if ! ci_boss_load_release_config "${tmpdir}/change-paths.toml"; then
  fail "change-paths fixture should parse"
fi
assert_eq "Boss" "$CI_BOSS_RELEASE_TITLE_PREFIX" "fixture title_prefix"
if ! ci_boss_changes_affect_release $'docs/readme.md\napp/src/lib.rs'; then
  fail "a change under a parsed directory path should be relevant"
fi
if ! ci_boss_changes_affect_release "pipeline.yml"; then
  fail "a change to a parsed file path should be relevant"
fi
if ci_boss_changes_affect_release $'docs/readme.md\napps/other.rs'; then
  fail "changes outside the parsed paths should not be relevant"
fi

# Only a draft the mirror can publish counts as waiting on GitHub.
CI_BOSS_R2_MANIFEST_ROWS=$'boss-v1.0.3\tabc123'
pending_with_rows() {
  CI_BOSS_RELEASE_ROWS="$1"
  ci_boss_r2_has_pending_github_drafts
}
if pending_with_rows $'untagged-1\ttrue\tcheckleft-v0.9.0\nuntagged-2\ttrue\tcheckleft 0.9.0'; then
  fail "another product's untagged draft must not queue a mirror"
fi
if pending_with_rows $'untagged-1\ttrue\tBoss 1.0.2\nuntagged-2\ttrue\t'; then
  fail "an untagged draft for another version, or with no claim, must not queue a mirror"
fi
if ! pending_with_rows $'untagged-1\ttrue\tboss-v1.0.3'; then
  fail "an untagged draft claiming a listed tag should queue a mirror"
fi
if ! pending_with_rows $'untagged-1\ttrue\tBoss 1.0.3'; then
  fail "an untagged draft titled for a listed version should queue a mirror"
fi
if ! pending_with_rows $'boss-v1.0.3\ttrue\t'; then
  fail "a tagged draft for a listed release should queue a mirror"
fi
if pending_with_rows $'boss-v1.0.3\tfalse\t\nuntagged-1\ttrue\tBoss 1.0.3'; then
  fail "a published listed release must not queue a mirror"
fi
CI_BOSS_R2_MANIFEST_ROWS=""
CI_BOSS_RELEASE_ROWS=""

# Restore the real config's change_paths after the matcher cases.
ci_boss_load_release_config "${workspace}/tools/boss/release.toml"

# Latest published family tag is the max matching published row, not GitHub order
# and not another release family.
got="$(printf '%s\n' \
  $'checkleft-v0.9.0\tfalse' \
  $'boss-v1.0.2\tfalse' \
  $'boss-v1.0.4\ttrue' \
  $'boss-v1.0.3\tfalse' \
  | ci_boss_select_latest_published_family_tag || true)"
assert_eq "boss-v1.0.3" "$got" "latest published family tag ignores drafts and other families"

got="$(printf '%s\n' $'boss-v1.0.3\ttrue' | ci_boss_row_draft_for_tag "boss-v1.0.3")"
assert_eq "true" "$got" "draft flag for HEAD tag"

if printf '%s\n' $'boss-v1.0.1\ttrue' | ci_boss_select_latest_published_family_tag; then
  fail "draft-only rows should not select a published family tag"
fi

# ---------------------------------------------------------------------------
# Fixture origin + agent checkout (Buildkite-style tagless fetch).
# ---------------------------------------------------------------------------

git init --bare "${tmpdir}/origin.git" >/dev/null
git clone "${tmpdir}/origin.git" "${tmpdir}/work" >/dev/null 2>&1
git -C "${tmpdir}/work" config user.email "test@example.com"
git -C "${tmpdir}/work" config user.name "Test"

mkdir -p "${tmpdir}/work/tools/boss"
cp "${workspace}/tools/boss/release.toml" "${tmpdir}/work/tools/boss/release.toml"
printf 'v1\n' > "${tmpdir}/work/file.txt"
git -C "${tmpdir}/work" add file.txt tools/boss/release.toml
git -C "${tmpdir}/work" commit -m "commit 1" >/dev/null
git -C "${tmpdir}/work" tag boss-v1.0.1
git -C "${tmpdir}/work" tag other-v1.0.0
git -C "${tmpdir}/work" push origin HEAD:main --tags >/dev/null 2>&1

printf 'v2\n' > "${tmpdir}/work/file.txt"
git -C "${tmpdir}/work" commit -am "commit 2" >/dev/null
c2_sha="$(git -C "${tmpdir}/work" rev-parse HEAD)"
git -C "${tmpdir}/work" tag boss-v1.0.2
git -C "${tmpdir}/work" tag boss-v1.0.stale
git -C "${tmpdir}/work" push origin HEAD:main --tags >/dev/null 2>&1

printf 'v3\n' > "${tmpdir}/work/file.txt"
git -C "${tmpdir}/work" commit -am "commit 3 untagged" >/dev/null
c3_sha="$(git -C "${tmpdir}/work" rev-parse HEAD)"
git -C "${tmpdir}/work" push origin HEAD:main >/dev/null 2>&1

printf 'v4\n' > "${tmpdir}/work/file.txt"
git -C "${tmpdir}/work" commit -am "commit 4 overflow tag" >/dev/null
c4_sha="$(git -C "${tmpdir}/work" rev-parse HEAD)"
git -C "${tmpdir}/work" tag boss-v1.0.18446744073709551616
git -C "${tmpdir}/work" push origin HEAD:main --tags >/dev/null 2>&1

clone_at() {
  local dest="$1" sha="$2"
  git clone -b main "${tmpdir}/origin.git" "$dest" >/dev/null 2>&1
  git -C "$dest" fetch --no-tags origin "$sha" >/dev/null 2>&1
  git -C "$dest" checkout -f "$sha" >/dev/null 2>&1
}

# Tagged HEAD after fetch: highest matching tag, ignoring boss-v1.0.stale.
clone_at "${tmpdir}/tagged" "$c2_sha"
ci_fetch_boss_tags "${tmpdir}/tagged" origin >/dev/null 2>&1
got="$(ci_boss_head_release_tag "${tmpdir}/tagged" || true)"
assert_eq "boss-v1.0.2" "$got" "tagged HEAD after fetch"

# Untagged HEAD: parent is tagged, HEAD is not.
clone_at "${tmpdir}/untagged" "$c3_sha"
ci_fetch_boss_tags "${tmpdir}/untagged" origin >/dev/null 2>&1
if tag="$(ci_boss_head_release_tag "${tmpdir}/untagged")"; then
  fail "untagged HEAD should not report a release tag, got ${tag}"
fi

# Overflow-only HEAD: > u64::MAX tag is ignored.
clone_at "${tmpdir}/overflow" "$c4_sha"
ci_fetch_boss_tags "${tmpdir}/overflow" origin >/dev/null 2>&1
if tag="$(ci_boss_head_release_tag "${tmpdir}/overflow")"; then
  fail "u64-overflow tag should be ignored, got ${tag}"
fi

# Two matching tags on HEAD: pick the highest counter.
git -C "${tmpdir}/work" tag boss-v1.0.3 "$c2_sha"
git -C "${tmpdir}/work" push origin "refs/tags/boss-v1.0.3" >/dev/null 2>&1
ci_fetch_boss_tags "${tmpdir}/tagged" origin >/dev/null 2>&1
got="$(ci_boss_head_release_tag "${tmpdir}/tagged" || true)"
assert_eq "boss-v1.0.3" "$got" "highest matching tag on HEAD"

# Large u64 counter comparison without signed 64-bit bash overflow.
git -C "${tmpdir}/work" tag boss-v1.0.18446744073709551615 "$c4_sha"
git -C "${tmpdir}/work" push origin "refs/tags/boss-v1.0.18446744073709551615" >/dev/null 2>&1
ci_fetch_boss_tags "${tmpdir}/overflow" origin >/dev/null 2>&1
got="$(ci_boss_head_release_tag "${tmpdir}/overflow" || true)"
assert_eq "boss-v1.0.18446744073709551615" "$got" "u64::MAX tag selected over overflow tag"

# ---------------------------------------------------------------------------
# bazel + gh stubs: verify published skip vs draft/resume-draft/error fallthrough.
# ---------------------------------------------------------------------------

stub_bin="${tmpdir}/stub-bin"
mkdir -p "$stub_bin"
printf '%s\n' '#!/bin/bash' 'echo "bazel invoked: $*" >> "${TRACE_FILE}"' 'exit 97' > "${stub_bin}/bazel"
chmod +x "${stub_bin}/bazel"

printf '%s\n' \
  '#!/bin/bash' \
  'echo "gh invoked: $*" >> "${TRACE_FILE}"' \
  'if [[ "$1" == "api" ]]; then' \
  '  if [[ "${STUB_GH_FAIL:-}" == "1" ]]; then' \
  '    echo "${STUB_GH_STDERR:-gh: HTTP 401}" >&2' \
  '    exit 1' \
  '  fi' \
  '  if [[ -n "${STUB_GH_RELEASE_ROWS+x}" ]]; then' \
  '    printf "%s\n" "$STUB_GH_RELEASE_ROWS"' \
  '  else' \
  '    printf "%s\t%s\n" "boss-v1.0.3" "false"' \
  '  fi' \
  '  exit 0' \
  'fi' \
  'echo "unexpected gh invocation: $*" >&2' \
  'exit 1' \
  > "${stub_bin}/gh"
chmod +x "${stub_bin}/gh"

# Stub curl for credential-free R2 manifest reads (defaults to HTTP 404 = nothing shipped yet).
printf '%s\n' \
  '#!/bin/bash' \
  'out_file=""' \
  'url=""' \
  'while (( $# > 0 )); do' \
  '  case "$1" in' \
  '    -o) out_file="$2"; shift 2 ;;' \
  '    -w|-H|--connect-timeout|--max-time) shift 2 ;;' \
  '    -sS|-s|-S) shift ;;' \
  '    *) url="$1"; shift ;;' \
  '  esac' \
  'done' \
  'echo "curl invoked: ${url}" >> "${TRACE_FILE}"' \
  'if [[ "${STUB_R2_FAIL:-}" == "1" ]]; then' \
  '  echo "${STUB_R2_STDERR:-curl: (28) timed out}" >&2' \
  '  exit 28' \
  'fi' \
  'if [[ -n "${STUB_R2_HTTP_CODE:-}" ]]; then' \
  '  [[ -z "$out_file" ]] || printf "%s" "${STUB_R2_BODY:-}" > "$out_file"' \
  '  printf "%s" "${STUB_R2_HTTP_CODE}"' \
  '  exit 0' \
  'fi' \
  'if [[ -n "${STUB_R2_MANIFEST_JSON:-}" ]]; then' \
  '  [[ -z "$out_file" ]] || printf "%s" "${STUB_R2_MANIFEST_JSON}" > "$out_file"' \
  '  printf "200"' \
  '  exit 0' \
  'fi' \
  '[[ -z "$out_file" ]] || : > "$out_file"' \
  'printf "404"' \
  > "${stub_bin}/curl"
chmod +x "${stub_bin}/curl"

export PATH="${stub_bin}:$PATH"

TRACE_FILE="${tmpdir}/trace"
STDERR_FILE="${tmpdir}/step.err"
export TRACE_FILE
: > "$TRACE_FILE"
: > "$STDERR_FILE"

steps_dir="${tmpdir}/steps"
mkdir -p "$steps_dir"
cp "${workspace}/.buildkite/steps/boss-release.sh" "$steps_dir/"
cp "${workspace}/.buildkite/steps/fetch-boss-tags.sh" "$steps_dir/"
cp "${workspace}/.buildkite/steps/boss-head-release-tag.sh" "$steps_dir/"
cp "${workspace}/.buildkite/steps/boss-signing-env.sh" "$steps_dir/"
cp "${workspace}/.buildkite/steps/boss-release-r2-env.sh" "$steps_dir/"
cp "${workspace}/.buildkite/steps/boss-release-skip.sh" "$steps_dir/"
cp "${workspace}/.buildkite/steps/boss-release-build.sh" "$steps_dir/"
cp "${workspace}/.buildkite/steps/boss-release-decide.sh" "$steps_dir/"
cp "${workspace}/.buildkite/steps/boss-release-warm.sh" "$steps_dir/"
cp "${workspace}/.buildkite/steps/boss-release-output.py" "$steps_dir/"
cp "${workspace}/.buildkite/steps/bazel-step-flags.sh" "$steps_dir/"
cp "${workspace}/.buildkite/steps/bep_test_events.py" "$steps_dir/"

printf '%s\n' '#!/bin/bash' 'echo prepare-invoked >> "${TRACE_FILE}"' 'exit 0' > "${tmpdir}/fake-release"
chmod +x "${tmpdir}/fake-release"
# boss-release.sh checks the signing identity before `prepare`. A stand-in
# that reports success lets these cases reach `prepare`;
# boss_release_signing_flow_test covers what the step does with the real answer.
printf '%s\n' '#!/bin/bash' 'echo "sign-boss-app invoked: $*" >> "${TRACE_FILE}"' 'exit 0' > "${tmpdir}/fake-sign"
chmod +x "${tmpdir}/fake-sign"
printf '%s\n' \
  'echo "ci-env stub sourced" >> "${TRACE_FILE}"' \
  'mkdir -p bin tools/boss/installer' \
  "cp '${tmpdir}/fake-release' bin/release" \
  "cp '${tmpdir}/fake-sign' tools/boss/installer/sign-boss-app.sh" \
  > "${steps_dir}/ci-env.sh"

export BOSS_SHAKE_APP_ID=test
export BOSS_SHAKE_INSTALLATION_ID=test
export BOSS_SHAKE_PRIVATE_KEY_PEM=test
# The step refuses to go on without the signing identity's two secrets; the
# stand-in signer never reads them.
export BOSS_DEVELOPER_ID_P12_BASE64=dGVzdA==
export BOSS_DEVELOPER_ID_P12_PASSWORD=test
export BOSS_R2_ACCESS_KEY_ID=test-r2-id
export BOSS_R2_SECRET_ACCESS_KEY=test-r2-secret

run_stub_step() {
  local repo="$1"
  (
    cd "$repo"
    export TMPDIR="$tmpdir"
    bash "${steps_dir}/boss-release.sh"
  ) 2>"$STDERR_FILE"
}

assert_stderr_has() {
  local needle="$1" msg="$2"
  if ! grep -qF "$needle" "$STDERR_FILE"; then
    fail "${msg}: stderr=$(cat "$STDERR_FILE")"
  fi
}

assert_stderr_lacks() {
  local needle="$1" msg="$2"
  if grep -qF "$needle" "$STDERR_FILE"; then
    fail "${msg}: stderr=$(cat "$STDERR_FILE")"
  fi
}

# 1. Scheduled + HEAD is the latest published family release: skips before ci-env/bazel.
: > "$TRACE_FILE"
if ! out="$(BUILDKITE_SOURCE=schedule run_stub_step "${tmpdir}/tagged")"; then
  fail "scheduled published tagged boss-release.sh should exit 0"
fi
assert_eq \
  "release skipped: HEAD is already boss-v1.0.3 — re-releasing the same commit is a no-op" \
  "$out" \
  "scheduled published skip output"
if grep -q 'ci-env stub sourced' "$TRACE_FILE"; then
  fail "scheduled published should not source ci-env.sh: $(cat "$TRACE_FILE")"
fi
if grep -q 'bazel invoked' "$TRACE_FILE"; then
  fail "scheduled published invoked bazel: $(cat "$TRACE_FILE")"
fi
assert_stderr_lacks "release early-skip not taken" "scheduled published should skip without a fall-through log"

# 2. UI trigger + HEAD is the latest published family release: also skips.
: > "$TRACE_FILE"
if ! out="$(BUILDKITE_SOURCE=ui run_stub_step "${tmpdir}/tagged")"; then
  fail "ui published tagged boss-release.sh should exit 0"
fi
assert_eq \
  "release skipped: HEAD is already boss-v1.0.3 — re-releasing the same commit is a no-op" \
  "$out" \
  "ui published skip output"
if grep -q 'ci-env stub sourced' "$TRACE_FILE"; then
  fail "ui published should not source ci-env.sh: $(cat "$TRACE_FILE")"
fi

# 3. Scheduled + stranded draft: reaches authoritative recovery in prepare.
: > "$TRACE_FILE"
if ! (BUILDKITE_SOURCE=schedule STUB_GH_RELEASE_ROWS=$'boss-v1.0.2\tfalse\nboss-v1.0.3\ttrue' \
  run_stub_step "${tmpdir}/tagged"); then
  fail "scheduled draft tagged boss-release.sh should exit 0 through stub prepare"
fi
if ! grep -q 'prepare-invoked' "$TRACE_FILE"; then
  fail "scheduled draft HEAD should invoke bin/release prepare: $(cat "$TRACE_FILE")"
fi
assert_stderr_has "release early-skip not taken: release is a draft" "scheduled draft should reach recovery"

# 4. UI trigger + stranded draft: reaches prepare and logs the reason.
: > "$TRACE_FILE"
if ! (BUILDKITE_SOURCE=ui STUB_GH_RELEASE_ROWS=$'boss-v1.0.2\tfalse\nboss-v1.0.3\ttrue' \
  run_stub_step "${tmpdir}/tagged"); then
  fail "ui draft tagged boss-release.sh should exit 0 through stub prepare"
fi
if ! grep -q 'prepare-invoked' "$TRACE_FILE"; then
  fail "ui draft tagged HEAD should invoke bin/release prepare: $(cat "$TRACE_FILE")"
fi
assert_stderr_has "release early-skip not taken: release is a draft" "ui draft should log fall-through"

# 5. Scheduled + published + RELEASE_RESUME_DRAFT=1: reaches prepare.
: > "$TRACE_FILE"
if ! (BUILDKITE_SOURCE=schedule RELEASE_RESUME_DRAFT=1 run_stub_step "${tmpdir}/tagged"); then
  fail "RELEASE_RESUME_DRAFT=1 should exit 0 through stub prepare"
fi
if ! grep -q 'prepare-invoked' "$TRACE_FILE"; then
  fail "RELEASE_RESUME_DRAFT=1 should invoke bin/release prepare: $(cat "$TRACE_FILE")"
fi
assert_stderr_has "release early-skip not taken: resume-draft set" "RESUME_DRAFT should log fall-through"

# 6. Scheduled + published + CHECKLEFT_RESUME_DRAFT=1 fallback: reaches prepare.
: > "$TRACE_FILE"
if ! (BUILDKITE_SOURCE=schedule CHECKLEFT_RESUME_DRAFT=1 run_stub_step "${tmpdir}/tagged"); then
  fail "CHECKLEFT_RESUME_DRAFT=1 should exit 0 through stub prepare"
fi
if ! grep -q 'prepare-invoked' "$TRACE_FILE"; then
  fail "CHECKLEFT_RESUME_DRAFT=1 should invoke bin/release prepare: $(cat "$TRACE_FILE")"
fi
assert_stderr_has "release early-skip not taken: resume-draft set" "CHECKLEFT_RESUME_DRAFT should log fall-through"

# 7. Scheduled + gh error: reaches prepare and logs captured stderr.
: > "$TRACE_FILE"
if ! (BUILDKITE_SOURCE=schedule STUB_GH_FAIL=1 STUB_GH_STDERR="gh: HTTP 401" \
  run_stub_step "${tmpdir}/tagged"); then
  fail "gh error should fall through to stub prepare"
fi
if ! grep -q 'prepare-invoked' "$TRACE_FILE"; then
  fail "gh error should invoke bin/release prepare: $(cat "$TRACE_FILE")"
fi
assert_stderr_has "release early-skip not taken: gh error: gh: HTTP 401" "gh error should log captured stderr"

# 8. Scheduled + untagged HEAD with no release-affecting changes: skip.
: > "$TRACE_FILE"
if ! out="$(BUILDKITE_SOURCE=schedule run_stub_step "${tmpdir}/untagged")"; then
  fail "scheduled untagged no-relevant-changes boss-release.sh should exit 0"
fi
assert_eq \
  "release skipped: no release-affecting changes since boss-v1.0.3" \
  "$out" \
  "scheduled no-relevant-changes skip output"
if grep -q 'ci-env stub sourced\|prepare-invoked' "$TRACE_FILE"; then
  fail "scheduled no-relevant-changes should not source ci-env or prepare: $(cat "$TRACE_FILE")"
fi

# 8b. UI + untagged HEAD: change detection does not apply; reaches prepare.
: > "$TRACE_FILE"
if ! (BUILDKITE_SOURCE=ui run_stub_step "${tmpdir}/untagged"); then
  fail "ui untagged boss-release.sh should exit 0 through stub prepare"
fi
if ! grep -q 'ci-env stub sourced' "$TRACE_FILE"; then
  fail "ui untagged HEAD should source ci-env.sh: $(cat "$TRACE_FILE")"
fi
if ! grep -q 'prepare-invoked' "$TRACE_FILE"; then
  fail "ui untagged HEAD should invoke bin/release prepare: $(cat "$TRACE_FILE")"
fi
if grep -q 'bazel invoked' "$TRACE_FILE"; then
  fail "ui untagged path invoked bazel: $(cat "$TRACE_FILE")"
fi
signing_check_step="$(grep -n 'sign-boss-app invoked: preflight --notary' "$TRACE_FILE" | head -1 | cut -d: -f1)"
prepare_step="$(grep -n 'prepare-invoked' "$TRACE_FILE" | head -1 | cut -d: -f1)"
if [[ -z "$signing_check_step" || -z "$prepare_step" ]] || (( signing_check_step >= prepare_step )); then
  fail "ui untagged HEAD should check the signing identity before bin/release prepare: $(cat "$TRACE_FILE")"
fi
assert_stderr_lacks "release early-skip not taken" "ui untagged HEAD should not log a family-tag fall-through"

# 9. HEAD carries an older published family tag than GitHub's latest: prepare.
: > "$TRACE_FILE"
if ! out="$(BUILDKITE_SOURCE=ui STUB_GH_RELEASE_ROWS=$'boss-v1.0.3\tfalse\nboss-v1.0.4\tfalse\ncheckleft-v0.9.0\tfalse' \
  run_stub_step "${tmpdir}/tagged")"; then
  fail "older published HEAD should exit 0 through stub prepare"
fi
if ! grep -q 'prepare-invoked' "$TRACE_FILE"; then
  fail "older published HEAD should invoke bin/release prepare: $(cat "$TRACE_FILE")"
fi
if [[ "$out" == release\ skipped:* ]]; then
  fail "older published HEAD should not skip, stdout=${out}"
fi
assert_stderr_has "release early-skip not taken: newer published release exists" \
  "older published HEAD should log that a newer family release exists"

# 10. Invalid release.toml: reaches prepare and logs parse failure.
clone_at "${tmpdir}/bad-config" "$c2_sha"
ci_fetch_boss_tags "${tmpdir}/bad-config" origin >/dev/null 2>&1
printf '%s\n' 'repo = "spinyfin/mono"' 'tag_prefix = "boss-v"' \
  '[version]' 'scheme = "alpha-counter"' 'major_minor = "1.0"' \
  > "${tmpdir}/bad-config/tools/boss/release.toml"
: > "$TRACE_FILE"
if ! (BUILDKITE_SOURCE=schedule run_stub_step "${tmpdir}/bad-config"); then
  fail "invalid release.toml should exit 0 through stub prepare"
fi
if ! grep -q 'prepare-invoked' "$TRACE_FILE"; then
  fail "invalid release.toml should invoke bin/release prepare: $(cat "$TRACE_FILE")"
fi
assert_stderr_has "release early-skip not taken: release.toml parse failed" \
  "invalid release.toml should log parse failure"

# Ordering: fetch + already-tagged skip must precede sourcing ci-env.sh, and
# prepare must still run after that skip.
step_sh="${workspace}/.buildkite/steps/boss-release.sh"
skip_sh="${workspace}/.buildkite/steps/boss-release-skip.sh"
fetch_line="$(grep -nF 'if ! ci_fetch_boss_tags; then' "$skip_sh" | head -1 | cut -d: -f1)"
skip_pat='tag="$(ci_boss_head_release_tag)"'
skip_line="$(grep -nF "$skip_pat" "$skip_sh" | head -1 | cut -d: -f1)"
env_line="$(grep -nF '/ci-env.sh"' "$step_sh" | head -1 | cut -d: -f1)"
# The signing check sits between them: after ci-env.sh, so the cheap skip stays
# cheap, and before prepare, which pushes the tag and creates the draft.
signing_pat='"${SIGN_TOOL}" preflight --notary'
signing_line="$(grep -nF "$signing_pat" "$step_sh" | head -1 | cut -d: -f1)"
prepare_pat='TAG="$(bin/release prepare'
prepare_line="$(grep -nF "$prepare_pat" "$step_sh" | head -1 | cut -d: -f1)"
if [[ -z "$fetch_line" || -z "$skip_line" || -z "$env_line" || -z "$signing_line" || -z "$prepare_line" ]]; then
  fail "expected fetch and skip in boss-release-skip.sh, and ci-env source, signing check, and prepare in boss-release.sh"
elif (( fetch_line >= skip_line || env_line >= signing_line || signing_line >= prepare_line )); then
  fail "expected fetch (${fetch_line}) < skip (${skip_line}) in boss-release-skip.sh, then ci-env (${env_line}) < signing check (${signing_line}) < prepare (${prepare_line}) in boss-release.sh"
fi

source_line="$(grep -nF '/boss-release-skip.sh"' "$step_sh" | head -1 | cut -d: -f1)"
if [[ -z "$source_line" ]] || ((source_line >= env_line)); then
  fail "release must recheck idempotency before provisioning tools"
fi

# Dry-run the real uploader with local tags and the GitHub stub.
printf '%s\n' \
  '#!/bin/bash' \
  'if [[ "$1 $2 $3" == "step get id" ]]; then exit 1; fi' \
  'echo "upload key=${BOSS_RELEASE_MIRROR_STEP_KEY:-} $*" >> "${TRACE_FILE}"' \
  > "${stub_bin}/buildkite-agent"
chmod +x "${stub_bin}/buildkite-agent"
unset STUB_GH_FAIL RELEASE_RESUME_DRAFT CHECKLEFT_RESUME_DRAFT STUB_R2_FAIL STUB_R2_HTTP_CODE STUB_R2_MANIFEST_JSON
export STUB_GH_RELEASE_ROWS=$'boss-v1.0.3\tfalse'
for source_kind in schedule ui api; do
  for state in tagged untagged; do
    : > "$TRACE_FILE"
    (
      cd "${tmpdir}/${state}"
      BUILDKITE_SOURCE="$source_kind" bash "${steps_dir}/boss-release-decide.sh"
    )
    if [[ "$state" == tagged ]]; then
      if grep -q 'upload\|bazel invoked\|ci-env' "$TRACE_FILE"; then
        fail "already released $source_kind must upload no verification or warm jobs"
      fi
    elif [[ "$source_kind" == schedule ]]; then
      if grep -q 'upload\|bazel invoked\|ci-env' "$TRACE_FILE"; then
        fail "scheduled no-relevant-changes must upload no verification or warm jobs: $(cat "$TRACE_FILE")"
      fi
    elif ! grep -qF 'pipeline upload .buildkite/pipeline-verify.yml' "$TRACE_FILE"; then
      fail "new commit $source_kind must upload the release fragment: $(cat "$TRACE_FILE")"
    fi
  done
done

printf 'touched\n' > "${tmpdir}/work/tools/boss/touched.txt"
git -C "${tmpdir}/work" add tools/boss/touched.txt
git -C "${tmpdir}/work" commit -m "release affecting" >/dev/null
git -C "${tmpdir}/work" push origin HEAD:main >/dev/null 2>&1
relevant_sha="$(git -C "${tmpdir}/work" rev-parse HEAD)"
clone_at "${tmpdir}/relevant" "$relevant_sha"
: > "$TRACE_FILE"
(
  cd "${tmpdir}/relevant"
  BUILDKITE_SOURCE=schedule bash "${steps_dir}/boss-release-decide.sh"
)
if ! grep -qF 'pipeline upload .buildkite/pipeline-verify.yml' "$TRACE_FILE"; then
  fail "scheduled relevant changes must upload the release fragment: $(cat "$TRACE_FILE")"
fi
if ! grep -qF "pipeline-boss-release-warm.yml" "$TRACE_FILE"; then
  fail "untagged relevant HEAD must warm: $(cat "$TRACE_FILE")"
fi
: > "$TRACE_FILE"
if ! (BUILDKITE_SOURCE=schedule run_stub_step "${tmpdir}/relevant"); then
  fail "scheduled relevant-changes boss-release.sh should exit 0 through stub prepare"
fi
if ! grep -q 'prepare-invoked' "$TRACE_FILE"; then
  fail "scheduled relevant-changes HEAD should invoke bin/release prepare: $(cat "$TRACE_FILE")"
fi

export STUB_GH_RELEASE_ROWS=$'boss-v1.0.2\tfalse\nboss-v1.0.3\ttrue'
for source_kind in schedule ui api; do
  : > "$TRACE_FILE"
  (
    cd "${tmpdir}/tagged"
    BUILDKITE_SOURCE="$source_kind" bash "${steps_dir}/boss-release-decide.sh"
  )
  if ! grep -qF 'pipeline upload .buildkite/pipeline-verify.yml' "$TRACE_FILE"; then
    fail "draft HEAD $source_kind must upload the release fragment: $(cat "$TRACE_FILE")"
  fi
  if grep -qF "pipeline-boss-release-warm.yml" "$TRACE_FILE"; then
    fail "draft tagged HEAD must not warm again: $(cat "$TRACE_FILE")"
  fi
done
: > "$TRACE_FILE"
(
  cd "${tmpdir}/tagged"
  BUILDKITE_SOURCE=schedule RELEASE_RESUME_DRAFT=1 bash "${steps_dir}/boss-release-decide.sh"
)
if ! grep -qF 'pipeline upload .buildkite/pipeline-verify.yml' "$TRACE_FILE"; then
  fail "scheduled draft with RELEASE_RESUME_DRAFT=1 must upload the release fragment: $(cat "$TRACE_FILE")"
fi

if ! grep -qF "pipeline-boss-release-warm.yml" "$TRACE_FILE"; then
  fail "explicit draft recovery must warm: $(cat "$TRACE_FILE")"
fi

# ---------------------------------------------------------------------------
# R2 manifest skip + pending GitHub mirror queuing in decide and skip scripts.
# ---------------------------------------------------------------------------

r2_manifest_for_c2="{\"schema_version\":1,\"product\":\"boss\",\"generated_at\":\"2026-12-16T00:00:00Z\",\"releases\":[{\"version\":\"1.0.3\",\"tag\":\"boss-v1.0.3\",\"commit\":\"${c2_sha}\",\"published_at\":\"2026-12-16T00:00:00Z\",\"zip_key\":\"boss/v1.0.3/0123456789abcdef/Boss-1.0.3.zip\",\"sha256_key\":\"boss/v1.0.3/0123456789abcdef/Boss-1.0.3.zip.sha256\",\"size\":100,\"sha256\":\"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\",\"notes_url\":\"\",\"notes\":\"\"}]}"

# 11. R2 shipped boss-v1.0.3 (still a GitHub draft) at HEAD (c2_sha):
#     - boss-release-skip.sh skips as AlreadyReleased without building or touching draft;
#     - boss-release-decide.sh queues the mirror catch-up step BEFORE skipping,
#       and does NOT upload pipeline-verify.yml!
: > "$TRACE_FILE"
if ! out="$(BUILDKITE_SOURCE=schedule STUB_GH_RELEASE_ROWS=$'boss-v1.0.2\tfalse\nboss-v1.0.3\ttrue' \
  STUB_R2_MANIFEST_JSON="$r2_manifest_for_c2" run_stub_step "${tmpdir}/tagged")"; then
  fail "R2-shipped draft HEAD should skip cleanly in boss-release.sh"
fi
assert_eq \
  "release skipped: HEAD is already boss-v1.0.3 — re-releasing the same commit is a no-op" \
  "$out" \
  "R2-shipped draft HEAD skip message"
if grep -q 'ci-env stub sourced\|prepare-invoked' "$TRACE_FILE"; then
  fail "R2-shipped draft HEAD must not source ci-env or prepare: $(cat "$TRACE_FILE")"
fi

: > "$TRACE_FILE"
(
  cd "${tmpdir}/tagged"
  BUILDKITE_SOURCE=schedule STUB_GH_RELEASE_ROWS=$'boss-v1.0.2\tfalse\nboss-v1.0.3\ttrue' \
    STUB_R2_MANIFEST_JSON="$r2_manifest_for_c2" \
    bash "${steps_dir}/boss-release-decide.sh"
) >/dev/null
if ! grep -qF 'upload key=boss-release-github-mirror-catchup pipeline upload .buildkite/pipeline-boss-release-mirror.yml' "$TRACE_FILE"; then
  fail "decide must queue mirror catch-up when a listed R2 release is still a GitHub draft: $(cat "$TRACE_FILE")"
fi
if grep -qF 'pipeline-verify.yml' "$TRACE_FILE"; then
  fail "decide must still skip pipeline-verify.yml when HEAD is already shipped on R2: $(cat "$TRACE_FILE")"
fi

# 12. Same state with BOSS_RELEASE_GITHUB_MIRROR=0: still skips, does NOT queue mirror.
: > "$TRACE_FILE"
(
  cd "${tmpdir}/tagged"
  BUILDKITE_SOURCE=schedule BOSS_RELEASE_GITHUB_MIRROR=0 \
    STUB_GH_RELEASE_ROWS=$'boss-v1.0.2\tfalse\nboss-v1.0.3\ttrue' \
    STUB_R2_MANIFEST_JSON="$r2_manifest_for_c2" \
    bash "${steps_dir}/boss-release-decide.sh"
) >/dev/null
if grep -q 'pipeline-boss-release-mirror.yml\|pipeline-verify.yml' "$TRACE_FILE"; then
  fail "BOSS_RELEASE_GITHUB_MIRROR=0 must not queue mirror catch-up: $(cat "$TRACE_FILE")"
fi

# 13. Scheduled untagged HEAD (c3_sha) with no Boss changes since R2-shipped boss-v1.0.3 (still a GH draft):
#     decide queues mirror catch-up AND skips pipeline-verify.yml as NoRelevantChanges!
: > "$TRACE_FILE"
out="$(
  cd "${tmpdir}/untagged"
  BUILDKITE_SOURCE=schedule STUB_GH_RELEASE_ROWS=$'boss-v1.0.2\tfalse\nboss-v1.0.3\ttrue' \
    STUB_R2_MANIFEST_JSON="$r2_manifest_for_c2" \
    bash "${steps_dir}/boss-release-decide.sh"
)"
assert_eq \
  "release skipped: no release-affecting changes since boss-v1.0.3" \
  "$out" \
  "scheduled NoRelevantChanges against R2-shipped release"
if ! grep -qF 'pipeline-boss-release-mirror.yml' "$TRACE_FILE"; then
  fail "untagged no-changes decide must still queue mirror for waiting R2 draft: $(cat "$TRACE_FILE")"
fi
if grep -qF 'pipeline-verify.yml' "$TRACE_FILE"; then
  fail "untagged no-changes decide must not upload pipeline-verify.yml: $(cat "$TRACE_FILE")"
fi

# 14. R2 manifest read error when R2 is on: skip falls through to prepare (never guesses).
: > "$TRACE_FILE"
if ! (BUILDKITE_SOURCE=schedule STUB_GH_RELEASE_ROWS=$'boss-v1.0.3\tfalse' \
  STUB_R2_HTTP_CODE=503 run_stub_step "${tmpdir}/tagged"); then
  fail "R2 error should fall through to stub prepare"
fi
if ! grep -q 'prepare-invoked' "$TRACE_FILE"; then
  fail "R2 error when R2 is on must fall through to prepare: $(cat "$TRACE_FILE")"
fi
assert_stderr_has "release early-skip not taken: r2 manifest error: HTTP 503" "R2 error should log reason"

# 15. R2 manifest read error when BOSS_RELEASE_R2=0: warns and falls back to GitHub state.
: > "$TRACE_FILE"
if ! out="$(BUILDKITE_SOURCE=schedule BOSS_RELEASE_R2=0 STUB_GH_RELEASE_ROWS=$'boss-v1.0.3\tfalse' \
  STUB_R2_HTTP_CODE=503 run_stub_step "${tmpdir}/tagged")"; then
  fail "BOSS_RELEASE_R2=0 should fall back to GitHub when R2 is unreadable"
fi
assert_eq \
  "release skipped: HEAD is already boss-v1.0.3 — re-releasing the same commit is a no-op" \
  "$out" \
  "BOSS_RELEASE_R2=0 fallback skip output"
if grep -q 'ci-env stub sourced\|prepare-invoked' "$TRACE_FILE"; then
  fail "BOSS_RELEASE_R2=0 fallback should still skip without building: $(cat "$TRACE_FILE")"
fi

# 16. Both BOSS_RELEASE_R2=0 and BOSS_RELEASE_GITHUB_MIRROR=0: decide refuses to start.
: > "$TRACE_FILE"
rc=0
(
  cd "${tmpdir}/relevant"
  BUILDKITE_SOURCE=ui BOSS_RELEASE_R2=0 BOSS_RELEASE_GITHUB_MIRROR=0 \
    bash "${steps_dir}/boss-release-decide.sh"
) >/dev/null 2>"$STDERR_FILE" || rc=$?
if (( rc == 0 )); then
  fail "decide must fail when both BOSS_RELEASE_R2=0 and BOSS_RELEASE_GITHUB_MIRROR=0"
fi
assert_stderr_has "both BOSS_RELEASE_R2=0 and BOSS_RELEASE_GITHUB_MIRROR=0" "both-off error message"
if grep -q 'pipeline upload' "$TRACE_FILE"; then
  fail "both-off must not upload any pipeline: $(cat "$TRACE_FILE")"
fi

if ((failures > 0)); then
  echo "${failures} failure(s)" >&2
  exit 1
fi
echo "ok"
