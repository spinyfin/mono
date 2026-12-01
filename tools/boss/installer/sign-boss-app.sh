#!/usr/bin/env bash
#
# sign-boss-app.sh — Developer ID signing, verification and notarization of
# Boss.app.
#
# This is the only place a Boss.app gets its distribution signature. Both the
# Buildkite release step (.buildkite/steps/boss-release.sh) and the hand-run
# .pkg driver (release.sh) call it, so the two cannot drift apart.
#
# Why it exists: macOS keys privacy grants (Developer Tools, Files and
# Folders, Full Disk Access, ...) to an app's designated requirement. An
# ad-hoc signature's designated requirement is the build's own cdhash, so
# every update is a different app to macOS and loses its grants. A Developer
# ID signature's designated requirement is "this bundle identifier, signed by
# this Apple team", which is the same for every build. See
# tools/boss/docs/boss-app-signing.md.
#
# Usage:
#   sign-boss-app.sh preflight [--notary]
#       Prove the signing identity (and, with --notary, the notary
#       credentials) are usable. Signs nothing that ships.
#   sign-boss-app.sh plan <Boss.app>
#       Print what `sign` would sign, in order, without signing.
#   sign-boss-app.sh sign <Boss.app>
#       Sign every Mach-O inside-out, then the bundle, then verify.
#   sign-boss-app.sh notarize <Boss.app> <out.zip>
#       Notarize a signed app, staple the ticket, assess it with Gatekeeper
#       and write the distributable zip.
#   sign-boss-app.sh notarize-file <signed.pkg|dmg>
#       Notarize and staple an already signed installer package or disk image.
#   sign-boss-app.sh release-zip <in.zip> <out.zip>
#       Extract a zip holding Boss.app, then sign + notarize into <out.zip>.
#
# Required environment:
#   BOSS_DEVELOPER_ID_APPLICATION  The signing identity: the full name of a
#                                  "Developer ID Application: ..." certificate
#                                  or its SHA-1 hash. Never auto-detected.
#   BOSS_DEVELOPER_TEAM_ID         The 10-character Apple team id that
#                                  identity must belong to. It is what the
#                                  designated requirement pins, so it is
#                                  stated explicitly rather than inferred.
#
# Optional environment:
#   BOSS_CODESIGN_KEYCHAIN           Keychain file that holds the identity.
#   BOSS_CODESIGN_KEYCHAIN_PASSWORD  Unlocks BOSS_CODESIGN_KEYCHAIN first.
#   BOSS_CODESIGN_PROBE_TIMEOUT_SECONDS  Preflight trial-signature deadline
#                                        (default 60).
#   BOSS_NOTARY_TIMEOUT              `notarytool --timeout` (default 30m).
#
# Notary credentials (preflight --notary, notarize, notarize-file, release-zip), either:
#   AC_KEYCHAIN_PROFILE            a `notarytool store-credentials` profile
# or all of:
#   APP_STORE_CONNECT_KEY_ID       App Store Connect API key id
#   APP_STORE_CONNECT_ISSUER_ID    its issuer id
#   APP_STORE_CONNECT_PRIVATE_KEY  the .p8 private key text
#
# There is deliberately no ad-hoc mode, no "skip signing" switch and no
# identity auto-detection: a missing or unusable identity stops the caller
# with a non-zero exit and a message that names what is missing.
#
# Written for the macOS /bin/bash (3.2) and free of here-documents, so the
# hermetic test sandbox can run it against stub tools.

set -euo pipefail
# This script handles a keychain password and a notary private key: never
# trace it, even when the caller runs under `bash -x`.
set +x

readonly BUNDLE_ID="dev.spinyfin.bossmacapp"
readonly SIGNING_DOC="tools/boss/docs/boss-app-signing.md"
readonly DEVELOPER_ID_PREFIX="Developer ID Application: "

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
readonly SCRIPT_DIR
readonly APP_ENTITLEMENTS="${SCRIPT_DIR}/entitlements/app.entitlements"

WORK=""
IDENTITY=""
IDENTITY_HASH=""
IDENTITY_NAME=""
TEAM=""
KEYCHAIN=""
KEYCHAIN_ARGS=()
NOTARY_MODE=""
NOTARY_ARGS=()
APP_EXECUTABLE=""
PLAN=()

log() { printf '%s\n' "[sign-boss-app] $*"; }

die() {
  printf '%s\n' "ERROR: [sign-boss-app] $*" >&2
  exit 1
}

# The failure every caller must be able to recognise: no usable Developer ID
# identity. States what is missing, that nothing was signed, and where the
# fix is documented.
die_identity() {
  printf '%s\n' \
    "ERROR: [sign-boss-app] No usable Developer ID Application signing identity: $*" \
    "ERROR: [sign-boss-app] Boss is signed with a Developer ID Application certificate so macOS" \
    "ERROR: [sign-boss-app] privacy grants (Developer Tools and others) survive updates. There is no" \
    "ERROR: [sign-boss-app] ad-hoc or unsigned fallback, so nothing was signed and this run stops here." \
    "ERROR: [sign-boss-app] Install the certificate where this user can use it, then set" \
    "ERROR: [sign-boss-app] BOSS_DEVELOPER_ID_APPLICATION and BOSS_DEVELOPER_TEAM_ID. See ${SIGNING_DOC}." >&2
  exit 1
}

usage() {
  printf '%s\n' \
    "usage: sign-boss-app.sh preflight [--notary]" \
    "       sign-boss-app.sh plan <Boss.app>" \
    "       sign-boss-app.sh sign <Boss.app>" \
    "       sign-boss-app.sh notarize <Boss.app> <out.zip>" \
    "       sign-boss-app.sh notarize-file <signed.pkg|dmg>" \
    "       sign-boss-app.sh release-zip <in.zip> <out.zip>" >&2
  exit 2
}

cleanup() {
  if [[ -n "${WORK}" && -d "${WORK}" ]]; then
    rm -rf -- "${WORK}"
  fi
}
trap cleanup EXIT

# A private scratch directory, removed on exit. Holds the trial-signature
# file, the notary key file and the staging tree; nothing in it outlives the
# process.
make_work() {
  if [[ -z "${WORK}" ]]; then
    WORK="$(mktemp -d "${TMPDIR:-/tmp}/boss-sign.XXXXXX")"
    chmod 700 "${WORK}"
  fi
}

require_tools() {
  local tool
  for tool in "$@"; do
    command -v "${tool}" >/dev/null 2>&1 ||
      die "required tool '${tool}' is not on PATH; signing Boss.app needs the macOS command line tools"
  done
}

# Print the value of a `key=value` line from `codesign -d --verbose` output.
signature_field() {
  local info="$1" key="$2" line
  while IFS= read -r line; do
    if [[ "${line}" == "${key}="* ]]; then
      printf '%s' "${line#"${key}="}"
      return 0
    fi
  done < <(printf '%s\n' "${info}")
  return 0
}

# Run a command, but give up after <seconds>. Returns 124 on the deadline.
# Used only for the preflight trial signature, where the failure mode is
# codesign waiting forever on a keychain authorization dialog nobody sees.
run_with_deadline() {
  local seconds="$1"
  shift
  local hit="${WORK}/deadline-hit"
  rm -f "${hit}"
  "$@" &
  local pid=$!
  (
    elapsed=0
    while [[ "${elapsed}" -lt "${seconds}" ]]; do
      sleep 1
      elapsed=$((elapsed + 1))
    done
    : >"${hit}"
    kill -TERM "${pid}" 2>/dev/null
  ) </dev/null >/dev/null 2>&1 &
  local watchdog=$!
  local rc=0
  wait "${pid}" 2>/dev/null || rc=$?
  kill -TERM "${watchdog}" 2>/dev/null || true
  wait "${watchdog}" 2>/dev/null || true
  if [[ -e "${hit}" ]]; then
    return 124
  fi
  return "${rc}"
}

# ── signing identity ─────────────────────────────────────────────────────────

load_identity_settings() {
  IDENTITY="${BOSS_DEVELOPER_ID_APPLICATION:-}"
  TEAM="${BOSS_DEVELOPER_TEAM_ID:-}"
  KEYCHAIN="${BOSS_CODESIGN_KEYCHAIN:-}"

  if [[ -z "${IDENTITY}" ]]; then
    die_identity "BOSS_DEVELOPER_ID_APPLICATION is not set."
  fi
  if [[ "${IDENTITY}" == "-" ]]; then
    die_identity "BOSS_DEVELOPER_ID_APPLICATION is '-', which asks for an ad-hoc signature. Ad-hoc signing is refused."
  fi
  if [[ -z "${TEAM}" ]]; then
    die_identity "BOSS_DEVELOPER_TEAM_ID is not set. It names the Apple team the identity must belong to."
  fi
  local team_re='^[A-Z0-9]{10}$'
  if [[ ! "${TEAM}" =~ ${team_re} ]]; then
    die "BOSS_DEVELOPER_TEAM_ID must be a 10-character Apple team id (letters and digits), got '${TEAM}'."
  fi

  if [[ -n "${BOSS_CODESIGN_KEYCHAIN_PASSWORD:-}" && -z "${KEYCHAIN}" ]]; then
    die "BOSS_CODESIGN_KEYCHAIN_PASSWORD is set but BOSS_CODESIGN_KEYCHAIN is not; name the keychain it unlocks."
  fi
  KEYCHAIN_ARGS=()
  if [[ -n "${KEYCHAIN}" ]]; then
    if [[ ! -f "${KEYCHAIN}" ]]; then
      die_identity "BOSS_CODESIGN_KEYCHAIN names a keychain that does not exist: ${KEYCHAIN}"
    fi
    KEYCHAIN_ARGS=(--keychain "${KEYCHAIN}")
  fi
}

unlock_keychain_if_configured() {
  if [[ -z "${KEYCHAIN}" || -z "${BOSS_CODESIGN_KEYCHAIN_PASSWORD:-}" ]]; then
    return 0
  fi
  # Output is discarded so a failure cannot echo the password back.
  if ! security unlock-keychain -p "${BOSS_CODESIGN_KEYCHAIN_PASSWORD}" "${KEYCHAIN}" >/dev/null 2>&1; then
    die_identity "could not unlock ${KEYCHAIN} with BOSS_CODESIGN_KEYCHAIN_PASSWORD."
  fi
}

# Resolve BOSS_DEVELOPER_ID_APPLICATION to exactly one valid identity and set
# IDENTITY_HASH / IDENTITY_NAME. Everything is signed by hash afterwards, so
# two certificates with the same name can never be confused.
resolve_identity() {
  require_tools codesign security
  load_identity_settings
  unlock_keychain_if_configured

  local listing rc=0
  listing="$(security find-identity -v -p codesigning ${KEYCHAIN:+"${KEYCHAIN}"} 2>&1)" || rc=$?
  if [[ "${rc}" -ne 0 ]]; then
    die_identity "'security find-identity' failed (exit ${rc}); the keychain could not be read."
  fi

  local line_re='^[[:space:]]*[0-9]+\)[[:space:]]+([0-9A-Fa-f]{40})[[:space:]]+"(.*)"'
  local hash_re='^[0-9A-Fa-f]{40}$'
  local wanted_hash=""
  if [[ "${IDENTITY}" =~ ${hash_re} ]]; then
    wanted_hash="$(printf '%s' "${IDENTITY}" | tr 'a-f' 'A-F')"
  fi

  local line hash name seen=" " matches=0 visible=0
  IDENTITY_HASH=""
  IDENTITY_NAME=""
  while IFS= read -r line; do
    [[ "${line}" =~ ${line_re} ]] || continue
    hash="$(printf '%s' "${BASH_REMATCH[1]}" | tr 'a-f' 'A-F')"
    name="${BASH_REMATCH[2]}"
    visible=$((visible + 1))
    if [[ -n "${wanted_hash}" ]]; then
      [[ "${hash}" == "${wanted_hash}" ]] || continue
    else
      [[ "${name}" == "${IDENTITY}" ]] || continue
    fi
    # The same certificate can be listed once per keychain it sits in.
    if [[ "${seen}" == *" ${hash} "* ]]; then
      continue
    fi
    seen="${seen}${hash} "
    matches=$((matches + 1))
    IDENTITY_HASH="${hash}"
    IDENTITY_NAME="${name}"
  done < <(printf '%s\n' "${listing}")

  local where="the keychain search list"
  if [[ -n "${KEYCHAIN}" ]]; then
    where="${KEYCHAIN}"
  fi
  if [[ "${matches}" -eq 0 ]]; then
    die_identity "BOSS_DEVELOPER_ID_APPLICATION is '${IDENTITY}', but no valid code-signing identity in ${where} matches it (${visible} valid identities are visible to this user)."
  fi
  if [[ "${matches}" -gt 1 ]]; then
    die_identity "BOSS_DEVELOPER_ID_APPLICATION is '${IDENTITY}', which matches ${matches} different certificates in ${where}. Set it to the SHA-1 hash of the one to use, or remove the superseded certificate."
  fi
  if [[ "${IDENTITY_NAME}" != "${DEVELOPER_ID_PREFIX}"* ]]; then
    die_identity "the configured identity is a '${IDENTITY_NAME%%:*}' certificate. Only a 'Developer ID Application' certificate can sign an app distributed outside the App Store."
  fi
  if [[ "${IDENTITY_NAME}" != *"(${TEAM})" ]]; then
    die_identity "the configured identity does not belong to team ${TEAM} (BOSS_DEVELOPER_TEAM_ID). Signing with another team would change the designated requirement and reset every privacy grant."
  fi
}

# Make one throwaway signature to prove the private key can be used without
# a person present. A key that still needs "Always Allow" would otherwise
# stall the release on a dialog.
probe_private_key() {
  make_work
  local probe="${WORK}/signing-probe"
  local probe_log="${WORK}/signing-probe.log"
  local deadline="${BOSS_CODESIGN_PROBE_TIMEOUT_SECONDS:-60}"
  printf 'boss signing probe\n' >"${probe}"

  local rc=0
  run_with_deadline "${deadline}" codesign --force --timestamp=none \
    ${KEYCHAIN_ARGS[@]+"${KEYCHAIN_ARGS[@]}"} -s "${IDENTITY_HASH}" "${probe}" \
    >"${probe_log}" 2>&1 || rc=$?
  if [[ "${rc}" -eq 124 ]]; then
    die_identity "the certificate is installed, but a trial signature did not finish within ${deadline}s. codesign is most likely waiting on a keychain authorization prompt; authorize codesign for the private key (see ${SIGNING_DOC})."
  fi
  if [[ "${rc}" -ne 0 ]]; then
    printf '%s\n' "$(cat "${probe_log}")" >&2
    die_identity "the certificate is installed, but a trial signature failed (codesign exit ${rc}). The private key is missing, locked, or not authorized for codesign."
  fi

  local info signed_team
  info="$(codesign -d --verbose=4 "${probe}" 2>&1)" ||
    die_identity "the trial signature could not be read back."
  signed_team="$(signature_field "${info}" TeamIdentifier)"
  if [[ "${signed_team}" != "${TEAM}" ]]; then
    die_identity "a trial signature reports team '${signed_team}', not ${TEAM} (BOSS_DEVELOPER_TEAM_ID)."
  fi
}

# ── notary credentials ───────────────────────────────────────────────────────

load_notary_settings() {
  require_tools xcrun spctl ditto
  if [[ -n "${AC_KEYCHAIN_PROFILE:-}" ]]; then
    NOTARY_MODE="profile"
    return 0
  fi
  local missing="" name
  for name in APP_STORE_CONNECT_KEY_ID APP_STORE_CONNECT_ISSUER_ID APP_STORE_CONNECT_PRIVATE_KEY; do
    if [[ -z "${!name:-}" ]]; then
      missing="${missing} ${name}"
    fi
  done
  if [[ -n "${missing}" ]]; then
    die "No usable notary credentials (missing:${missing}). Set AC_KEYCHAIN_PROFILE, or all of APP_STORE_CONNECT_KEY_ID, APP_STORE_CONNECT_ISSUER_ID and APP_STORE_CONNECT_PRIVATE_KEY. An unnotarized build is never published. See ${SIGNING_DOC}."
  fi
  local key_id_re='^[A-Za-z0-9]+$'
  if [[ ! "${APP_STORE_CONNECT_KEY_ID}" =~ ${key_id_re} ]]; then
    die "APP_STORE_CONNECT_KEY_ID must be letters and digits only."
  fi
  NOTARY_MODE="api-key"
}

# Fill NOTARY_ARGS. For an API key the .p8 is written to a private file that
# the EXIT trap removes; its content is never echoed and never on a command
# line.
prepare_notary_args() {
  make_work
  if [[ "${NOTARY_MODE}" == "profile" ]]; then
    NOTARY_ARGS=(--keychain-profile "${AC_KEYCHAIN_PROFILE}")
    return 0
  fi
  local material="${APP_STORE_CONNECT_PRIVATE_KEY}"
  local newline=$'\n' carriage=$'\r'
  # A secret store may hold the PEM with literal "\n" in place of newlines.
  material="${material//\\n/${newline}}"
  material="${material//${carriage}/}"
  if [[ "${material}" != *"PRIVATE KEY"* ]]; then
    die "APP_STORE_CONNECT_PRIVATE_KEY does not look like a .p8 private key (no PEM header)."
  fi
  local key_dir="${WORK}/notary-key"
  local key_file="${key_dir}/AuthKey_${APP_STORE_CONNECT_KEY_ID}.p8"
  (
    umask 077
    mkdir -p "${key_dir}"
    printf '%s\n' "${material}" >"${key_file}"
  )
  NOTARY_ARGS=(--key "${key_file}" --key-id "${APP_STORE_CONNECT_KEY_ID}" --issuer "${APP_STORE_CONNECT_ISSUER_ID}")
}

# Ask the notary service for the submission history: the cheapest call that
# fails when the credentials are wrong.
probe_notary_credentials() {
  local err="${WORK}/notary-probe.err"
  if ! xcrun notarytool history "${NOTARY_ARGS[@]}" >/dev/null 2>"${err}"; then
    printf '%s\n' "$(cat "${err}")" >&2
    die "Apple's notary service rejected the configured credentials (or could not be reached). An unnotarized build is never published. See ${SIGNING_DOC}."
  fi
}

# ── the app bundle ───────────────────────────────────────────────────────────

inspect_app() {
  local app="$1"
  require_tools plutil od find sort
  [[ -d "${app}" ]] || die "not an app bundle directory: ${app}"
  local plist="${app}/Contents/Info.plist"
  [[ -f "${plist}" ]] || die "missing ${plist}"

  local bundle_id
  bundle_id="$(plutil -extract CFBundleIdentifier raw -o - "${plist}")" ||
    die "could not read CFBundleIdentifier from ${plist}"
  if [[ "${bundle_id}" != "${BUNDLE_ID}" ]]; then
    die "${app} has bundle identifier '${bundle_id}', expected '${BUNDLE_ID}'. The designated requirement embeds the bundle identifier, so a different one resets every privacy grant; change BUNDLE_ID in this script only on purpose."
  fi
  APP_EXECUTABLE="$(plutil -extract CFBundleExecutable raw -o - "${plist}")" ||
    die "could not read CFBundleExecutable from ${plist}"
  [[ -f "${app}/Contents/MacOS/${APP_EXECUTABLE}" ]] ||
    die "main executable missing: ${app}/Contents/MacOS/${APP_EXECUTABLE}"
}

is_macho() {
  local file="$1" magic
  [[ -r "${file}" ]] || die "cannot read ${file} to decide whether it needs a signature"
  magic="$(od -An -tx1 -N4 "${file}" 2>/dev/null | tr -d ' \n' || true)"
  case "${magic}" in
    cffaedfe | cefaedfe | feedfacf | feedface | cafebabe | cafebabf | bebafeca | bfbafeca)
      return 0
      ;;
  esac
  return 1
}

# Fill PLAN with one "identifier<TAB>relative path" entry per nested Mach-O,
# deepest first. The main executable is left out: signing the bundle signs
# it. Every other Mach-O must carry its own signature before the bundle is
# sealed, wherever it sits, so the list is found by content, not by name.
build_plan() {
  local app="$1"
  make_work
  local main_rel="Contents/MacOS/${APP_EXECUTABLE}"
  local listing="${WORK}/plan.unsorted"
  : >"${listing}"

  local file rel base depth slashes
  while IFS= read -r -d '' file; do
    rel="${file#"${app}"/}"
    [[ "${rel}" == "${main_rel}" ]] && continue
    is_macho "${file}" || continue
    case "${rel}" in
      *$'\t'* | *$'\n'*)
        die "refusing to sign a Mach-O whose path contains a tab or newline: ${rel}"
        ;;
    esac
    case "/${rel}" in
      *.framework/* | *.app/* | *.xpc/* | *.appex/* | *.bundle/* | *.plugin/* | *.kext/*)
        die "${rel} is a Mach-O inside a nested code bundle. Nested bundles must be signed as bundles, which this script does not do yet; extend it before shipping one."
        ;;
    esac
    base="${rel##*/}"
    slashes="${rel//[^\/]/}"
    depth="${#slashes}"
    printf '%s\t%s\t%s\n' "${depth}" "${BUNDLE_ID}.${base//[^A-Za-z0-9._-]/-}" "${rel}" >>"${listing}"
  done < <(find "${app}" -type f -print0)

  PLAN=()
  local identifier
  while IFS=$'\t' read -r depth identifier rel; do
    PLAN+=("${identifier}"$'\t'"${rel}")
  done < <(LC_ALL=C sort -t $'\t' -k1,1nr -k3,3 "${listing}")
}

# Check one signed object the way macOS will see it. A designated
# requirement of the Developer ID form depends only on the identifier and the
# team, so passing here is what makes it identical from build to build.
verify_signature() {
  local path="$1" expected_id="$2" label="$3"
  local info requirement
  info="$(codesign -d --verbose=4 "${path}" 2>&1)" ||
    die "${label}: codesign cannot display a signature."
  requirement="$(codesign -d -r- "${path}" 2>/dev/null)" ||
    die "${label}: codesign cannot display a designated requirement."
  requirement="${requirement#"# "}"
  requirement="${requirement#"designated => "}"

  local flags="" flags_re='flags=0x[0-9A-Fa-f]+\(([^)]*)\)'
  if [[ "${info}" =~ ${flags_re} ]]; then
    flags="${BASH_REMATCH[1]}"
  fi
  if [[ ",${flags}," == *",adhoc,"* || "${info}" == *"Signature=adhoc"* ]]; then
    die "${label}: is ad-hoc signed."
  fi
  if [[ ",${flags}," != *",runtime,"* ]]; then
    die "${label}: is not signed with the hardened runtime (flags: ${flags:-none})."
  fi
  if [[ "${info}" != *"Authority=${DEVELOPER_ID_PREFIX}"* ]]; then
    die "${label}: is not signed by a Developer ID Application certificate."
  fi
  if [[ -z "$(signature_field "${info}" Timestamp)" ]]; then
    die "${label}: has no secure timestamp, which notarization requires."
  fi
  local team identifier
  team="$(signature_field "${info}" TeamIdentifier)"
  identifier="$(signature_field "${info}" Identifier)"
  if [[ "${team}" != "${TEAM}" ]]; then
    die "${label}: signed by team '${team}', expected ${TEAM}."
  fi
  if [[ "${identifier}" != "${expected_id}" ]]; then
    die "${label}: signing identifier is '${identifier}', expected '${expected_id}'."
  fi

  # codesign quotes the identifier and the team only when it has to, so the
  # requirement is matched piece by piece with the quotes optional.
  local unquoted="${requirement//\"/}"
  if [[ "${unquoted}" == *cdhash* ]]; then
    die "${label}: designated requirement is a cdhash, which changes with every build: ${requirement}"
  fi
  local piece
  for piece in \
    "identifier ${expected_id} and " \
    "anchor apple generic" \
    "certificate leaf[field.1.2.840.113635.100.6.1.13]" \
    "certificate leaf[subject.OU] = ${TEAM}"; do
    if [[ "${unquoted} " != *"${piece}"* ]]; then
      die "${label}: designated requirement is not the stable Developer ID form (missing '${piece}'): ${requirement}"
    fi
  done
  log "  ${label}: flags=${flags} team=${team}"
  log "    designated => ${requirement}"
}

sign_app() {
  local app="$1"
  resolve_identity
  inspect_app "${app}"
  [[ -f "${APP_ENTITLEMENTS}" ]] || die "missing entitlements file: ${APP_ENTITLEMENTS}"
  build_plan "${app}"

  log "signing ${#PLAN[@]} nested Mach-O file(s), then the bundle, as team ${TEAM} (certificate SHA-1 ${IDENTITY_HASH})"
  local entry identifier rel
  for entry in ${PLAN[@]+"${PLAN[@]}"}; do
    identifier="${entry%%$'\t'*}"
    rel="${entry#*$'\t'}"
    codesign --force --options runtime --timestamp \
      --identifier "${identifier}" \
      ${KEYCHAIN_ARGS[@]+"${KEYCHAIN_ARGS[@]}"} -s "${IDENTITY_HASH}" "${app}/${rel}" ||
      die "codesign failed for ${rel}; the bundle was not sealed."
  done
  # Last: sealing the bundle signs the main executable and records the
  # signatures made above. Entitlements go on the app only.
  codesign --force --options runtime --timestamp \
    --entitlements "${APP_ENTITLEMENTS}" \
    ${KEYCHAIN_ARGS[@]+"${KEYCHAIN_ARGS[@]}"} -s "${IDENTITY_HASH}" "${app}" ||
    die "codesign failed for the app bundle."

  log "verifying signatures"
  for entry in ${PLAN[@]+"${PLAN[@]}"}; do
    identifier="${entry%%$'\t'*}"
    rel="${entry#*$'\t'}"
    verify_signature "${app}/${rel}" "${identifier}" "${rel}"
  done
  verify_signature "${app}" "${BUNDLE_ID}" "${app##*/}"
  codesign --verify --deep --strict --verbose=2 "${app}" ||
    die "codesign --verify --deep --strict rejected ${app}."
  log "signed and verified: ${app}"
}

assess_with_gatekeeper() {
  local app="$1" out rc=0
  out="$(spctl --assess --type execute -vv "${app}" 2>&1)" || rc=$?
  printf '%s\n' "${out}"
  if [[ "${rc}" -ne 0 ]]; then
    die "Gatekeeper rejected ${app} (spctl exit ${rc})."
  fi
  # With assessments switched off spctl accepts anything, so the source of
  # the verdict is checked too.
  if [[ "${out}" != *"source=Notarized Developer ID"* ]]; then
    die "spctl accepted ${app}, but not as a notarized Developer ID app. Gatekeeper assessment may be disabled on this host, which makes its verdict meaningless."
  fi
}

# zip_app <Boss.app> <zip>: the bundle and nothing else. Left to its defaults
# ditto also stores every extended attribute as an AppleDouble "._" entry, and
# macOS attaches com.apple.provenance to files a build agent writes. The zips
# published so far hold no such entries, a plain unzip would turn each one into
# a stray file inside the signed bundle, and nothing in the signature needs
# them: the Mach-O signatures are embedded, the bundle's seal and the stapled
# ticket are ordinary files.
zip_app() {
  ditto -c -k --norsrc --noextattr --noqtn --keepParent "$1" "$2"
}

# Submit one artifact (a zip, pkg or dmg) and wait for the verdict. Dies, after
# printing Apple's log, unless the submission is Accepted.
submit_to_notary() {
  local artifact="$1"
  log "submitting to Apple's notary service (waits up to ${BOSS_NOTARY_TIMEOUT:-30m})"
  local result rc=0
  result="$(xcrun notarytool submit "${artifact}" "${NOTARY_ARGS[@]}" \
    --wait --timeout "${BOSS_NOTARY_TIMEOUT:-30m}" --output-format json \
    2>"${WORK}/notary-submit.err")" || rc=$?
  local status="" submission=""
  local status_re='"status"[[:space:]]*:[[:space:]]*"([^"]*)"'
  local id_re='"id"[[:space:]]*:[[:space:]]*"([^"]*)"'
  if [[ "${result}" =~ ${status_re} ]]; then
    status="${BASH_REMATCH[1]}"
  fi
  if [[ "${result}" =~ ${id_re} ]]; then
    submission="${BASH_REMATCH[1]}"
  fi
  log "notary submission ${submission:-<none>}: status ${status:-<none>} (notarytool exit ${rc})"
  if [[ "${rc}" -ne 0 || "${status}" != "Accepted" ]]; then
    printf '%s\n' "$(cat "${WORK}/notary-submit.err")" >&2
    if [[ -n "${submission}" ]]; then
      xcrun notarytool log "${submission}" "${NOTARY_ARGS[@]}" >&2 || true
    fi
    die "notarization did not succeed (notarytool exit ${rc}, status '${status:-unknown}'). Nothing was stapled."
  fi
}

notarize_app() {
  local app="$1" out_zip="$2"
  load_notary_settings
  prepare_notary_args
  [[ -d "${app}" ]] || die "not an app bundle directory: ${app}"

  local submit_dir="${WORK}/notary-submit"
  mkdir -p "${submit_dir}"
  local submit_zip="${submit_dir}/${app##*/}.zip"
  zip_app "${app}" "${submit_zip}"

  submit_to_notary "${submit_zip}"

  xcrun stapler staple "${app}" || die "could not staple the notarization ticket to ${app}."

  # The zip is built and judged in the scratch directory and only moved to
  # <out.zip> once it has passed, so a caller can never pick up a zip that
  # failed a check.
  local final_dir="${WORK}/final"
  rm -rf "${final_dir}"
  mkdir -p "${final_dir}"
  local final_zip="${final_dir}/${app##*/}.zip"
  zip_app "${app}" "${final_zip}"

  # Judge the artifact people download, not the tree it was made from:
  # extract the zip the way the in-app updater does and check that copy.
  local check_dir="${WORK}/artifact-check"
  rm -rf "${check_dir}"
  mkdir -p "${check_dir}"
  ditto -x -k "${final_zip}" "${check_dir}"
  local shipped="${check_dir}/${app##*/}"
  [[ -d "${shipped}" ]] || die "the release zip does not hold ${app##*/} at its top level."
  codesign --verify --deep --strict --verbose=2 "${shipped}" ||
    die "codesign --verify --deep --strict rejected the app extracted from the release zip."
  xcrun stapler validate "${shipped}" ||
    die "the app extracted from the release zip has no valid stapled notarization ticket."
  assess_with_gatekeeper "${shipped}"

  mkdir -p "$(dirname "${out_zip}")"
  mv -f "${final_zip}" "${out_zip}"
  log "notarized, stapled and accepted by Gatekeeper: ${out_zip}"
}

# ── subcommands ──────────────────────────────────────────────────────────────

cmd_preflight() {
  local want_notary=false
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --notary) want_notary=true ;;
      *) usage ;;
    esac
    shift
  done
  resolve_identity
  [[ -f "${APP_ENTITLEMENTS}" ]] || die "missing entitlements file: ${APP_ENTITLEMENTS}"
  probe_private_key
  log "signing identity ok: Developer ID Application, team ${TEAM}, certificate SHA-1 ${IDENTITY_HASH}"
  if "${want_notary}"; then
    load_notary_settings
    prepare_notary_args
    probe_notary_credentials
    log "notary credentials ok (${NOTARY_MODE})"
  fi
}

cmd_plan() {
  [[ $# -eq 1 ]] || usage
  local app="${1%/}"
  inspect_app "${app}"
  build_plan "${app}"
  local entry
  for entry in ${PLAN[@]+"${PLAN[@]}"}; do
    printf 'nested\t%s\n' "${entry}"
  done
  printf 'bundle\t%s\t.\n' "${BUNDLE_ID}"
}

cmd_sign() {
  [[ $# -eq 1 ]] || usage
  sign_app "${1%/}"
}

cmd_notarize() {
  [[ $# -eq 2 ]] || usage
  notarize_app "${1%/}" "$2"
}

# Notarize and staple a signed installer .pkg (or dmg). release.sh uses this so
# the .pkg and the zip share one credential loader.
cmd_notarize_file() {
  [[ $# -eq 1 ]] || usage
  local artifact="$1"
  [[ -f "${artifact}" ]] || die "no such file: ${artifact}"
  load_notary_settings
  prepare_notary_args
  submit_to_notary "${artifact}"
  xcrun stapler staple "${artifact}" || die "could not staple the notarization ticket to ${artifact}."
  xcrun stapler validate "${artifact}" || die "${artifact} has no valid stapled notarization ticket."
  log "notarized and stapled: ${artifact}"
}

cmd_release_zip() {
  [[ $# -eq 2 ]] || usage
  local in_zip="$1" out_zip="$2"
  [[ -f "${in_zip}" ]] || die "no such zip: ${in_zip}"
  # Fail on missing configuration before any work is done.
  resolve_identity
  load_notary_settings
  make_work
  local stage="${WORK}/stage"
  mkdir -p "${stage}"
  ditto -x -k "${in_zip}" "${stage}"
  local app="${stage}/Boss.app"
  [[ -d "${app}" ]] || die "${in_zip} does not hold Boss.app at its top level."
  sign_app "${app}"
  notarize_app "${app}" "${out_zip}"
}

main() {
  [[ $# -ge 1 ]] || usage
  local command="$1"
  shift
  case "${command}" in
    preflight) cmd_preflight "$@" ;;
    plan) cmd_plan "$@" ;;
    sign) cmd_sign "$@" ;;
    notarize) cmd_notarize "$@" ;;
    notarize-file) cmd_notarize_file "$@" ;;
    release-zip) cmd_release_zip "$@" ;;
    *) usage ;;
  esac
}

main "$@"
