#!/usr/bin/env bash
set -euo pipefail
workspace="${TEST_SRCDIR:?}/${TEST_WORKSPACE:?}"
library="${workspace}/.buildkite/steps/boss-release-r2-env.sh"
tmp="$(mktemp -d "${TEST_TMPDIR:-/tmp}/r2-env.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT

# Fake the secret store and annotation endpoint, keeping values out of logs.
buildkite-agent() {
  case "$1 $2" in
    'secret get') [[ "${MISSING:-0}" != 1 ]] || return 1; printf '%s' "store-$3" ;;
    'annotate --style') printf '%s\n' warning >> "$tmp/trace" ;;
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
MISSING=1
if with_r2_env check_keys unused unused 2>"$tmp/error"; then exit 1; fi
unset MISSING

# Exercise the production wrapper: resolution must be credential-free and
# only the resolved binary can receive secrets. R2 failure remains a warning.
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
mirror_boss_to_r2 --tag boss-v1.0.1
[[ "$(cat "$tmp/trace")" == $'resolve\nship' ]]
SHIP_RC=1
mirror_boss_to_r2 --tag boss-v1.0.1 2>"$tmp/warning"
[[ "$(tail -1 "$tmp/trace")" == warning ]]
: > "$tmp/trace"
BOSS_RELEASE_R2=0 mirror_boss_to_r2 --tag boss-v1.0.1
[[ ! -s "$tmp/trace" ]]
if grep -qE 'override-secret|store-BOSS_R2_SECRET_ACCESS_KEY' "$tmp/error" "$tmp/warning"; then exit 1; fi
echo 'R2 credentials, executable resolution, switch and warning flow passed'
