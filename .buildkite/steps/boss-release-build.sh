#!/usr/bin/env bash
# Shared by the warm and publishing steps. Credentials stay on the Boss compile
# command, out of CI_BAZEL_FLAGS / repobin and out of verification jobs.
source "$(dirname "${BASH_SOURCE[0]}")/boss-signing-env.sh"
source "$(dirname "${BASH_SOURCE[0]}")/bazel-step-flags.sh"

ci_boss_release_build_setup() {
  BOSS_SHAKE_APP_ID=$(_read_secret BOSS_SHAKE_APP_ID)
  BOSS_SHAKE_INSTALLATION_ID=$(_read_secret BOSS_SHAKE_INSTALLATION_ID)
  BOSS_SHAKE_PRIVATE_KEY_PEM=$(_read_secret BOSS_SHAKE_PRIVATE_KEY_PEM)
  export BOSS_SHAKE_APP_ID BOSS_SHAKE_INSTALLATION_ID BOSS_SHAKE_PRIVATE_KEY_PEM

  missing=()
  [[ -z "${BOSS_SHAKE_APP_ID:-}" ]]           && missing+=("BOSS_SHAKE_APP_ID")
  [[ -z "${BOSS_SHAKE_INSTALLATION_ID:-}" ]]  && missing+=("BOSS_SHAKE_INSTALLATION_ID")
  [[ -z "${BOSS_SHAKE_PRIVATE_KEY_PEM:-}" ]]  && missing+=("BOSS_SHAKE_PRIVATE_KEY_PEM")

  if (( ${#missing[@]} > 0 )); then
    die "Missing Buildkite secrets: ${missing[*]}
  Set these in the Buildkite secrets store or in Pipeline Settings → Environment Variables.
  See tools/boss/docs/buildkite-shake-secrets-setup.md for step-by-step instructions."
  fi

  echo "[boss-release] credentials loaded (APP_ID=[REDACTED])"

  ci_boss_release_build_flags
}
