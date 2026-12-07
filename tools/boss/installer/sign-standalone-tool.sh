#!/bin/bash
# Sourced by sign-boss-app.sh: share identity import, cleanup and verification
# with Boss rather than maintaining a second keychain implementation.

cmd_tool() {
  [[ $# -eq 3 ]] || usage
  local command="$1" binary="$2" identifier="$3"
  local identifier_re='^[A-Za-z0-9]+([.-][A-Za-z0-9]+)+$'
  local team_re='^[A-Z0-9]{10}$'
  [[ "${identifier}" =~ ${identifier_re} ]] || die "invalid tool identifier: ${identifier}"
  TEAM="${BOSS_DEVELOPER_TEAM_ID:-}"
  [[ "${TEAM}" =~ ${team_re} ]] || die "BOSS_DEVELOPER_TEAM_ID must be a 10-character Apple team id."
  require_tools codesign od tr sed
  [[ -f "${binary}" && ! -L "${binary}" ]] || die "expected a regular Mach-O file: ${binary}"
  is_macho "${binary}" || die "not a Mach-O: ${binary}"

  # Pin the Apple Developer ID chain, team and identifier, never the cdhash,
  # certificate fingerprint or version. Renewing the same team's cert keeps it.
  local requirement="identifier \"${identifier}\" and anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] and certificate leaf[field.1.2.840.113635.100.6.1.13] and certificate leaf[subject.OU] = \"${TEAM}\""
  if [[ "${command}" == sign-tool ]]; then
    resolve_identity
    probe_private_key
    # Native executables need no JIT, library-validation or sandbox exceptions.
    codesign --force --options runtime --timestamp --identifier "${identifier}" \
      --requirements "=designated => ${requirement}" \
      ${KEYCHAIN_ARGS[@]+"${KEYCHAIN_ARGS[@]}"} -s "${IDENTITY_HASH}" "${binary}" ||
      die "codesign failed for ${binary}."
  fi
  codesign --verify --strict --verbose=2 -R "=${requirement}" "${binary}" ||
    die "codesign --verify --strict rejected ${binary}."
  verify_signature "${binary}" "${identifier}" "${binary##*/}"
  # Also reject extra per-build constraints that would pass today's signature
  # check but cause the next upgrade to lose its privacy grants.
  local actual expected
  actual="$(codesign -d -r- "${binary}" 2>/dev/null)" || die "cannot read tool requirement"
  actual="$(printf '%s' "${actual}" | sed 's/^designated => //; s@/\* exists \*/@@g' | tr -d '"[:space:]')"
  expected="$(printf '%s' "${requirement}" | tr -d '"[:space:]')"
  [[ "${actual}" == "${expected}" ]] || die "tool designated requirement differs from the stable Developer ID requirement."
  log "standalone tool verified: ${binary}"
}
