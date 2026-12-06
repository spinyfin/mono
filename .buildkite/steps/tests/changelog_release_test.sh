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

if [[ "${failures}" -ne 0 ]]; then
  echo "${failures} failure(s)" >&2
  exit 1
fi
echo "PASS"
