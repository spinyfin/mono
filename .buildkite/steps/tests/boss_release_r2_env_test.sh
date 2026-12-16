#!/usr/bin/env bash
set -euo pipefail
workspace="${TEST_SRCDIR:?}/${TEST_WORKSPACE:?}"
library="${workspace}/.buildkite/steps/boss-release-r2-env.sh"
mirror_sh="${workspace}/.buildkite/steps/boss-release-mirror.sh"
mirror_yml="${workspace}/.buildkite/pipeline-boss-release-mirror.yml"
tmp="$(mktemp -d "${TEST_TMPDIR:-/tmp}/r2-env.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT

# Fake the secret store, keeping values out of logs.
buildkite-agent() {
  case "$1 $2" in
    'secret get') [[ "${MISSING:-0}" != 1 ]] || return 1; printf '%s' "store-$3" ;;
    *) return 1 ;;
  esac
}
export BOSS_R2_ACCESS_KEY_ID='override-id'
export BOSS_R2_SECRET_ACCESS_KEY='override-secret'
source "$library"
[[ -z "${BOSS_R2_ACCESS_KEY_ID:-}${BOSS_R2_SECRET_ACCESS_KEY:-}" ]]
if env | grep -q '^BOSS_R2_.*KEY'; then exit 1; fi
check_keys() {
  [[ "$BOSS_R2_ACCESS_KEY_ID" == "$1" && "$BOSS_R2_SECRET_ACCESS_KEY" == "$2" ]]
}
with_r2_env check_keys override-id override-secret
[[ -z "${BOSS_R2_ACCESS_KEY_ID:-}${BOSS_R2_SECRET_ACCESS_KEY:-}" ]]
R2_SETTINGS=()
with_r2_env check_keys store-BOSS_R2_ACCESS_KEY_ID store-BOSS_R2_SECRET_ACCESS_KEY

# check_r2_credentials succeeds when secrets exist and leaves caller env clean.
check_r2_credentials
[[ -z "${BOSS_R2_ACCESS_KEY_ID:-}${BOSS_R2_SECRET_ACCESS_KEY:-}" ]]
MISSING=1
if check_r2_credentials 2>"$tmp/error"; then exit 1; fi
if with_r2_env check_keys unused unused 2>>"$tmp/error"; then exit 1; fi
unset MISSING

# Exercise the production wrapper: resolution must be credential-free, only the
# resolved binary can receive secrets, and a ship failure fails loudly.
bin/release() {
  [[ "$1" == executable-path ]]
  [[ -z "${BOSS_R2_ACCESS_KEY_ID:-}${BOSS_R2_SECRET_ACCESS_KEY:-}" ]]
  printf '%s\n' resolve >> "$tmp/trace"
  printf '%s\n' fake_release_binary
}
fake_release_binary() {
  check_keys store-BOSS_R2_ACCESS_KEY_ID store-BOSS_R2_SECRET_ACCESS_KEY
  [[ "$1" == ship ]]
  printf '%s\n' ship >> "$tmp/trace"
  return "${SHIP_RC:-0}"
}
ship_boss_to_r2 --tag boss-v1.0.1
[[ "$(cat "$tmp/trace")" == $'resolve\nship' ]]
SHIP_RC=1
if ship_boss_to_r2 --tag boss-v1.0.1 2>"$tmp/ship-err"; then
  echo "expected ship_boss_to_r2 to fail loudly when ship fails" >&2
  exit 1
fi
unset SHIP_RC
if grep -qE 'override-secret|store-BOSS_R2_SECRET_ACCESS_KEY' "$tmp/error" "$tmp/ship-err"; then exit 1; fi

# Exercise boss-release-mirror.sh: credential-free, respects kill switch, runs mirror.
mirror_dir="${tmp}/mirror-run"
mkdir -p "${mirror_dir}/steps" "${mirror_dir}/repo"
cp "$mirror_sh" "${mirror_dir}/steps/boss-release-mirror.sh"
printf '%s\n' \
  'mkdir -p bin' \
  'printf "%s\n" "#!/usr/bin/env bash" "if env | grep -q ^BOSS_R2_.*KEY; then echo LEAK >&2; exit 99; fi" "echo mirror \$* >> \"${MIRROR_TRACE}\"" > bin/release' \
  'chmod +x bin/release' \
  > "${mirror_dir}/steps/ci-env.sh"

MIRROR_TRACE="${tmp}/mirror-trace"
export MIRROR_TRACE
: > "$MIRROR_TRACE"
(
  cd "${mirror_dir}/repo"
  BOSS_R2_ACCESS_KEY_ID='must-not-reach' BOSS_R2_SECRET_ACCESS_KEY='must-not-reach' \
    bash "${mirror_dir}/steps/boss-release-mirror.sh"
)
grep -qxF 'mirror mirror --config tools/boss/release.toml' "$MIRROR_TRACE"

: > "$MIRROR_TRACE"
(
  cd "${mirror_dir}/repo"
  BOSS_RELEASE_GITHUB_MIRROR=0 bash "${mirror_dir}/steps/boss-release-mirror.sh"
)
[[ ! -s "$MIRROR_TRACE" ]]

# Verify pipeline-boss-release-mirror.yml enforces non-blocking guarantees.
grep -qF 'soft_fail: true' "$mirror_yml"
grep -qF 'timeout_in_minutes: 60' "$mirror_yml"
grep -qF 'concurrency: 1' "$mirror_yml"
grep -qF 'concurrency_group: "mono-boss-release-github-mirror"' "$mirror_yml"
grep -qF 'bazel-execlogs/**/*' "$mirror_yml"

echo 'R2 credentials, ship gate, and mirror step checks passed'
