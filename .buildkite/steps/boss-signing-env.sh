#!/usr/bin/env bash
# boss-signing-env.sh — sourced by the steps that sign Boss.app
# (boss-release.sh, boss-signing-preflight.sh). Not a step by itself.
#
# Loads what tools/boss/installer/sign-boss-app.sh needs from the step's
# environment or the Buildkite secrets store, and runs the signer with it.
#
# Release jobs run on a pool of Macs and any of them can pick one up, so
# nothing here may depend on what is installed on a particular Mac. The
# signing identity (certificate and private key) arrives as a password-
# protected .p12 in two secrets; sign-boss-app.sh imports it into a keychain
# that exists only for the job. A setting that names something installed on
# one Mac (a keychain file, a notarytool keychain profile) is refused.
#
# tools/boss/docs/boss-app-signing.md says what each setting is and how to
# store it.
#
# Provides:
#   _read_secret <NAME>            print a setting's value, or nothing
#   load_secret_settings <NAME>... read the named settings
#   load_signing_settings          read the Mac release's settings; fail if the
#                                  identity is not provided the pool-wide way
#   with_signing_env <cmd>         run a command with the settings exported

# Secret sources, in priority order:
#   1. An environment variable already set (Pipeline Settings → Environment
#      Variables, or a local override).
#   2. The Buildkite secrets store, via `buildkite-agent secret get`.
_read_secret() {
  local name="$1"
  if [[ -n "${!name:-}" ]]; then
    printf '%s' "${!name}"
    return 0
  fi
  if command -v buildkite-agent &>/dev/null; then
    buildkite-agent secret get "$name" 2>/dev/null || true
  fi
}

# What the signer is given. None of the values is echoed. They are held in a
# non-exported array and exported only inside the subshell that runs
# sign-boss-app.sh, so the identity, its password and the notary key never
# reach the environment of `bazel build` or the `release` subcommands.
SIGNING_SETTINGS=()
# The requested names that have no value, each surrounded by spaces.
SIGNING_UNSET=" "

_signing_fail() {
  printf '%s\n' "ERROR: [boss-signing] $1" >&2
  shift
  if [[ $# -gt 0 ]]; then
    printf 'ERROR: [boss-signing] %s\n' "$@" >&2
  fi
  exit 1
}

# Read each named setting into SIGNING_SETTINGS and remove it from the
# environment. Which of them are required is for the caller to check.
load_secret_settings() {
  local name value
  SIGNING_SETTINGS=()
  SIGNING_UNSET=" "
  for name in "$@"; do
    value="$(_read_secret "${name}")"
    unset "${name}"
    if [[ -n "${value}" ]]; then
      SIGNING_SETTINGS+=("${name}=${value}")
    else
      SIGNING_UNSET+="${name} "
    fi
  done
}

load_signing_settings() {
  local name value
  local refused=() missing=()

  # Each of these points at something that lives on one Mac. They stay
  # available to sign-boss-app.sh for a run by hand, but a job that honoured
  # one would pass on the Mac that has it and fail on the next.
  for name in BOSS_CODESIGN_KEYCHAIN BOSS_CODESIGN_KEYCHAIN_PASSWORD AC_KEYCHAIN_PROFILE; do
    value="$(_read_secret "${name}")"
    unset "${name}"
    if [[ -n "${value}" ]]; then
      refused+=("${name}")
    fi
  done
  if ((${#refused[@]} > 0)); then
    _signing_fail "these settings are set, and each names something installed on a single Mac: ${refused[*]}" \
      "Release jobs run on any Mac in the pool, so the pipeline does not use them. Remove them" \
      "from the Buildkite secrets and the pipeline environment, and provide the signing identity as" \
      "BOSS_DEVELOPER_ID_P12_BASE64 with BOSS_DEVELOPER_ID_P12_PASSWORD and the notary credentials as" \
      "the three APP_STORE_CONNECT_* secrets. See tools/boss/docs/boss-app-signing.md." \
      "Nothing was signed, tagged or published."
  fi

  load_secret_settings \
    BOSS_DEVELOPER_ID_APPLICATION BOSS_DEVELOPER_TEAM_ID \
    BOSS_DEVELOPER_ID_P12_BASE64 BOSS_DEVELOPER_ID_P12_PASSWORD \
    APP_STORE_CONNECT_KEY_ID APP_STORE_CONNECT_ISSUER_ID \
    APP_STORE_CONNECT_PRIVATE_KEY
  for name in BOSS_DEVELOPER_ID_P12_BASE64 BOSS_DEVELOPER_ID_P12_PASSWORD; do
    if [[ "${SIGNING_UNSET}" == *" ${name} "* ]]; then
      missing+=("${name}")
    fi
  done

  # Without the .p12 the signer would look for a certificate installed on
  # whichever Mac this job landed on. That is the dependence on one machine
  # this step exists to avoid, so it is an error here rather than a fallback.
  # The other settings are checked, with their own messages, by the signer.
  if ((${#missing[@]} > 0)); then
    _signing_fail "missing Buildkite secrets: ${missing[*]}" \
      "The Developer ID signing identity is imported from these two secrets in every job, because" \
      "any Mac in the pool can run it and none of them has the certificate installed." \
      "Store the exported .p12 (base64) and its password as described in" \
      "tools/boss/docs/boss-app-signing.md. There is no ad-hoc or unsigned fallback." \
      "Nothing was signed, tagged or published."
  fi
}

# Run a command with the signing settings exported, in a subshell.
with_signing_env() {
  (
    for _kv in ${SIGNING_SETTINGS[@]+"${SIGNING_SETTINGS[@]}"}; do
      export "${_kv}"
    done
    "$@"
  )
}
