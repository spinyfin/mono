#!/bin/bash
#
# Tests for changelog-release.sh helpers: a persistently failing gh api commit
# lookup must fail the nested command substitution (not become an empty SHA),
# and an existing GIT_SSH_COMMAND is preserved when keepalives are appended.
set -euo pipefail

workspace="${TEST_SRCDIR:?}/${TEST_WORKSPACE:?}"
script="${workspace}/.buildkite/steps/changelog-release.sh"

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

tmpdir="$(mktemp -d "${TEST_TMPDIR:-/tmp}/changelog-release.XXXXXX")"
export TMPDIR="${tmpdir}"
trap 'rm -rf "$tmpdir"' EXIT

stubdir="${tmpdir}/bin"
mkdir -p "${stubdir}"

real_git="$(command -v git)"
# printf, not here-documents: bash 3.2 backs heredocs with files under /tmp
# regardless of TMPDIR, and the sandbox denies that.
printf '%s\n' \
  '#!/bin/bash' \
  'set -euo pipefail' \
  'args=()' \
  'while [[ $# -gt 0 ]]; do' \
  '  case "$1" in' \
  '    -c) shift 2 ;;' \
  '    --progress) shift ;;' \
  '    *) args+=("$1"); shift ;;' \
  '  esac' \
  'done' \
  'if [[ ${#args[@]} -gt 0 && "${args[0]}" == "fetch" ]]; then' \
  '  exit 0' \
  'fi' \
  "exec \"${real_git}\" \"\${args[@]}\"" \
  > "${stubdir}/git"
chmod +x "${stubdir}/git"

printf '%s\n' \
  '#!/bin/bash' \
  'set -euo pipefail' \
  'echo "HTTP 500 Internal Server Error" >&2' \
  'exit 1' \
  > "${stubdir}/gh"
chmod +x "${stubdir}/gh"

export PATH="${stubdir}:${PATH}"

repo="${tmpdir}/repo"
mkdir -p "${repo}"
"${real_git}" init -q "${repo}"
"${real_git}" -C "${repo}" config user.email "test@example.com"
"${real_git}" -C "${repo}" config user.name "Test"
echo seed > "${repo}/file.txt"
"${real_git}" -C "${repo}" add file.txt
"${real_git}" -C "${repo}" commit -qm "seed"

# shellcheck source=../changelog-release.sh
source "${script}"

# --- existing GIT_SSH_COMMAND is preserved ---
GIT_SSH_COMMAND='ssh -i /tmp/deploy-key -o IdentitiesOnly=yes -o StrictHostKeyChecking=yes'
merged="$(_git_ssh_command)"
unset GIT_SSH_COMMAND
case "${merged}" in
  ssh\ -i\ /tmp/deploy-key*) ;;
  *) fail "merged ssh command dropped the existing identity: ${merged}" ;;
esac
[[ "${merged}" == *IdentitiesOnly=yes* ]] || fail "IdentitiesOnly was dropped: ${merged}"
[[ "${merged}" == *StrictHostKeyChecking=yes* ]] || fail "StrictHostKeyChecking was dropped: ${merged}"
[[ "${merged}" == *ServerAliveInterval=15* ]] || fail "ServerAliveInterval was not appended: ${merged}"
[[ "${merged}" == *ConnectTimeout=30* ]] || fail "ConnectTimeout was not appended: ${merged}"

GIT_SSH_COMMAND='ssh -o ConnectTimeout=10'
merged="$(_git_ssh_command)"
unset GIT_SSH_COMMAND
connect_count="$(printf '%s' "${merged}" | grep -o 'ConnectTimeout=' | wc -l | tr -d ' ')"
assert_eq "1" "${connect_count}" "existing ConnectTimeout should not be duplicated"
[[ "${merged}" == *ConnectTimeout=10* ]] || fail "existing ConnectTimeout=10 was replaced: ${merged}"

# --- exhausted gh api lookup must fail closed, before any tag is created ---
set +e
(
  cd "${repo}"
  LAST_SHA="$(_resolve_tag_sha "changelog-v0.1.0")" || exit 1
  "${real_git}" tag "changelog-v-should-not-exist"
  exit 0
)
lookup_rc=$?
set -e
if [[ "${lookup_rc}" -eq 0 ]]; then
  fail "exhausted gh api commit lookup returned success (exit ${lookup_rc})"
fi
if "${real_git}" -C "${repo}" rev-parse --verify "refs/tags/changelog-v-should-not-exist" >/dev/null 2>&1; then
  fail "a tag was created after an exhausted commit lookup"
fi

# --- GitHub HTTP 422 'No commit found for SHA' is confirmed missing, with no retries ---
gh_422_count="${tmpdir}/gh-422-count"
: > "${gh_422_count}"
printf '%s\n' \
  '#!/bin/bash' \
  'set -euo pipefail' \
  "echo x >> \"${gh_422_count}\"" \
  'echo "gh: No commit found for SHA: changelog-v0.1.0 (HTTP 422)" >&2' \
  'exit 1' \
  > "${stubdir}/gh"
chmod +x "${stubdir}/gh"

set +e
sha_422="$(
  cd "${repo}"
  _resolve_tag_sha "changelog-v0.1.0"
)"
rc_422=$?
set -e
assert_eq "0" "${rc_422}" "HTTP 422 'No commit found for SHA' should return success"
assert_eq "" "${sha_422}" "HTTP 422 'No commit found for SHA' should resolve to empty SHA"
gh_422_calls="$(wc -l < "${gh_422_count}" | tr -d ' ')"
assert_eq "1" "${gh_422_calls}" "HTTP 422 'No commit found for SHA' must not retry"

# --- _git_unshallow retries with linear backoff and logs attempt numbers ---
unshallow_sleeps="${tmpdir}/unshallow-sleeps"
unshallow_stderr="${tmpdir}/unshallow-stderr"
: > "${unshallow_sleeps}"
unshallow_stubdir="${tmpdir}/unshallow-bin"
mkdir -p "${unshallow_stubdir}"
printf '%s\n' \
  '#!/bin/bash' \
  'set -euo pipefail' \
  'args=()' \
  'while [[ $# -gt 0 ]]; do' \
  '  case "$1" in' \
  '    -c) shift 2 ;;' \
  '    --progress) shift ;;' \
  '    *) args+=("$1"); shift ;;' \
  '  esac' \
  'done' \
  'if [[ ${#args[@]} -ge 2 && "${args[0]}" == "rev-parse" && "${args[1]}" == "--is-shallow-repository" ]]; then' \
  '  echo "true"' \
  '  exit 0' \
  'fi' \
  'if [[ ${#args[@]} -ge 2 && "${args[0]}" == "fetch" && "${args[1]}" == "--unshallow" ]]; then' \
  '  echo "fatal: simulated transient unshallow error" >&2' \
  '  exit 128' \
  'fi' \
  "exec \"${real_git}\" \"\${args[@]}\"" \
  > "${unshallow_stubdir}/git"
chmod +x "${unshallow_stubdir}/git"

set +e
(
  export PATH="${unshallow_stubdir}:${PATH}"
  sleep() { echo "$1" >> "${unshallow_sleeps}"; }
  _git_unshallow
) 2>"${unshallow_stderr}"
unshallow_rc=$?
set -e
if [[ "${unshallow_rc}" -eq 0 ]]; then
  fail "_git_unshallow should fail when all 3 attempts fail"
fi
recorded_sleeps="$(tr '\n' ' ' < "${unshallow_sleeps}" | sed 's/[[:space:]]*$//')"
assert_eq "5 10" "${recorded_sleeps}" "_git_unshallow should sleep 5s then 10s between attempts"
if ! grep -q "git fetch --unshallow attempt 1/3 failed" "${unshallow_stderr}"; then
  fail "_git_unshallow did not log attempt 1/3: $(cat "${unshallow_stderr}")"
fi
if ! grep -q "git fetch --unshallow attempt 2/3 failed" "${unshallow_stderr}"; then
  fail "_git_unshallow did not log attempt 2/3: $(cat "${unshallow_stderr}")"
fi

if [[ "${failures}" -ne 0 ]]; then
  echo "${failures} failure(s)" >&2
  exit 1
fi
echo "PASS"
