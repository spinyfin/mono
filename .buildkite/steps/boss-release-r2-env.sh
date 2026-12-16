#!/usr/bin/env bash
# R2 keys are held in shell memory and exported to the release binary alone.
# Source before ci-env.sh so pipeline environment overrides cannot reach Bazel.
set +x
source "$(dirname "${BASH_SOURCE[0]}")/boss-signing-env.sh"
R2_SETTINGS=()
for r2_name in BOSS_R2_ACCESS_KEY_ID BOSS_R2_SECRET_ACCESS_KEY; do
  if [[ -n "${!r2_name:-}" ]]; then
    R2_SETTINGS+=("${r2_name}=${!r2_name}")
  fi
  unset "${r2_name}"
done
unset r2_name

with_r2_env() (
  set +x
  local setting name value
  for setting in "${R2_SETTINGS[@]+${R2_SETTINGS[@]}}"; do
    [[ -z "${setting}" ]] || declare "${setting}"
  done
  local settings=()
  for name in BOSS_R2_ACCESS_KEY_ID BOSS_R2_SECRET_ACCESS_KEY; do
    value="$(_read_secret "${name}")"
    if [[ -z "${value}" ]]; then
      echo "ERROR: missing ${name}; see buildkite-r2-secrets-setup.md" >&2
      return 1
    fi
    settings+=("${name}=${value}")
  done
  for setting in "${settings[@]}"; do export "${setting}"; done
  "$@"
)

mirror_boss_to_r2() {
  [[ "${BOSS_RELEASE_R2:-1}" != "0" ]] || return 0
  local release_binary
  # bin/release is a repobin shim and may build. Resolve it without secrets.
  if release_binary="$(bin/release executable-path)" &&
     with_r2_env "${release_binary}" ship "$@"; then
    return 0
  fi
  echo "warning: GitHub release is published; its R2 copy failed" >&2
  buildkite-agent annotate --style warning --context boss-release-r2 \
    'The GitHub release is published, but its R2 copy failed. Check the release log and the R2 provisioning runbook.' || true
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
  set -euo pipefail
  CI_REMOTE_EXECUTION_ALLOWED=1
  source "$(dirname "${BASH_SOURCE[0]}")/ci-env.sh"
  release_binary="$(bin/release executable-path)"
  with_r2_env "${release_binary}" r2-check --config tools/boss/release.toml
fi
