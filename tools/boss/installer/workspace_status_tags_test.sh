#!/usr/bin/env bash
# workspace-status.sh must stamp the highest boss-v* tag when a commit carries
# several, in both a plain git checkout and a jj workspace.
set -euo pipefail

SCRIPT="$PWD/tools/boss/installer/workspace-status.sh"
[[ -f "${SCRIPT}" ]] || { echo "FAIL: ${SCRIPT} not found" >&2; exit 1; }

WORK="${TEST_TMPDIR:?}"
export HOME="${WORK}/home" GIT_CONFIG_NOSYSTEM=1
export GIT_AUTHOR_NAME=test GIT_AUTHOR_EMAIL=test@example.invalid
export GIT_COMMITTER_NAME=test GIT_COMMITTER_EMAIL=test@example.invalid
mkdir -p "${HOME}" "${WORK}/bin"

# A jj that only answers the queries the script makes, for the commit in
# $FAKE_JJ_COMMIT. It fails when that is unset, as jj does outside a workspace.
# Written with printf: a here-document needs a temp file the sandbox may refuse.
printf '%s\n' \
  '#!/usr/bin/env bash' \
  '[[ -n "${FAKE_JJ_COMMIT:-}" ]] || exit 1' \
  'case "${*: -1}" in' \
  '  commit_id) printf "%s" "${FAKE_JJ_COMMIT}" ;;' \
  '  "commit_id.short(7)") printf "%s" "${FAKE_JJ_COMMIT:0:7}" ;;' \
  '  *) printf "false" ;;' \
  'esac' \
  > "${WORK}/bin/jj"
chmod +x "${WORK}/bin/jj"
export PATH="${WORK}/bin:${PATH}"

expect_version() {
  local label="$1" expected="$2" actual
  actual=$(bash "${SCRIPT}" | sed -n 's/^STABLE_BOSS_VERSION //p')
  if [[ "${actual}" != "${expected}" ]]; then
    echo "FAIL: ${label}: got '${actual}', expected '${expected}'" >&2
    exit 1
  fi
}

git init -q "${WORK}/repo"
cd "${WORK}/repo"
git commit -q --allow-empty -m release
# By name these order 100, 101, 99: git describe picks 100, and a reverse name sort picks 99.
git tag boss-v1.0.99
git tag boss-v1.0.100
git tag boss-v1.0.101
expect_version "git, two tags on HEAD" "1.0.101"

git commit -q --allow-empty -m next
SHORT=$(git rev-parse --short HEAD)
expect_version "git, past a doubly tagged commit" "1.0.101-dev-${SHORT}"

git checkout -q HEAD~1
HEAD_SHA=$(git rev-parse HEAD)
git init -q --bare "${WORK}/workspace/.jj/repo/store/git"
git push -q "${WORK}/workspace/.jj/repo/store/git" HEAD:refs/heads/main --tags
cd "${WORK}/workspace"
export FAKE_JJ_COMMIT="${HEAD_SHA}"
expect_version "jj, two tags on the working commit" "1.0.101"

echo "PASS"
