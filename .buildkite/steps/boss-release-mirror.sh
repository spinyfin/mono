#!/usr/bin/env bash
# boss-release-mirror.sh — asynchronous GitHub mirror step for Boss releases.
#
# Copies every Boss release listed in R2's boss/latest.json whose GitHub
# release is still a draft from the public R2 origin to GitHub, verifies
# GitHub's reported state, size and digest against the manifest, and publishes
# each draft newest first. Holds no signing, shake, or R2 credentials.
set -euo pipefail

if [[ "${BOSS_RELEASE_GITHUB_MIRROR:-1}" == "0" ]]; then
  echo "[boss-release-mirror] disabled via BOSS_RELEASE_GITHUB_MIRROR=0 — skipping"
  exit 0
fi

# Strip any inherited R2 credentials defensively: this step reads R2 through
# the public origin only.
unset BOSS_R2_ACCESS_KEY_ID BOSS_R2_SECRET_ACCESS_KEY

CI_REMOTE_EXECUTION_ALLOWED=1
source "$(dirname "${BASH_SOURCE[0]}")/ci-env.sh"

CONFIG="tools/boss/release.toml"
[[ -x bin/release ]] || {
  echo "ERROR: bin/release is missing; ci-env.sh should have installed it via repobin (REPOBIN.toml tools.release)" >&2
  exit 1
}

echo "--- [boss-release-mirror] mirroring shipped R2 releases to GitHub"
bin/release mirror --config "${CONFIG}"
