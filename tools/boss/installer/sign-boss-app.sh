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
#   sign-boss-app.sh sign-tool|verify-tool <Mach-O> <identifier>
#       Sign or verify a standalone tool using the same Developer ID policy.
#       Verification needs only BOSS_DEVELOPER_TEAM_ID, never a private key.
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
# Where the identity (certificate and private key) comes from, one of:
#   BOSS_DEVELOPER_ID_P12_BASE64     The identity as a base64-encoded,
#   BOSS_DEVELOPER_ID_P12_PASSWORD   password-protected .p12, and its password.
#                                    Imported into a throwaway keychain that
#                                    exists only while this script runs, so
#                                    nothing has to be installed on the Mac.
#                                    This is what the release pipeline uses:
#                                    any Mac in the pool can sign.
#   BOSS_CODESIGN_KEYCHAIN           A keychain file on this Mac that already
#   BOSS_CODESIGN_KEYCHAIN_PASSWORD  holds the identity, and optionally the
#                                    password that unlocks it. For hand runs.
#   (neither)                        The identity is looked up in this user's
#                                    keychain search list. For hand runs.
#
# Optional environment:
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
# This script handles a signing identity, keychain passwords and a notary
# private key: never trace it, even when the caller runs under `bash -x`.
set +x

readonly BUNDLE_ID="dev.spinyfin.bossmacapp"
readonly SIGNING_DOC="tools/boss/docs/boss-app-signing.md"
readonly LOG_PREFIX="sign-boss-app"
readonly SIGNING_PRODUCT="Boss.app"
readonly IDENTITY_SETTING="BOSS_DEVELOPER_ID_APPLICATION"
readonly TEAM_SETTING="BOSS_DEVELOPER_TEAM_ID"
readonly KEYCHAIN_SETTING="BOSS_CODESIGN_KEYCHAIN"
readonly KEYCHAIN_PASSWORD_SETTING="BOSS_CODESIGN_KEYCHAIN_PASSWORD"
readonly P12_SETTING="BOSS_DEVELOPER_ID_P12_BASE64"
readonly P12_PASSWORD_SETTING="BOSS_DEVELOPER_ID_P12_PASSWORD"
readonly PROBE_TIMEOUT_SETTING="BOSS_CODESIGN_PROBE_TIMEOUT_SECONDS"
readonly IDENTITY_NAME_PREFIX="Developer ID Application: "
readonly IDENTITY_FAILURE_HELP=(
  "Boss is signed with a Developer ID Application certificate so macOS"
  "privacy grants (Developer Tools and others) survive updates. There is no"
  "ad-hoc or unsigned fallback, so nothing was signed and this run stops here."
  "Provide the identity as ${P12_SETTING} with ${P12_PASSWORD_SETTING}"
  "(or, for a hand run, install it where this user can use it), and set"
  "${IDENTITY_SETTING} and ${TEAM_SETTING}. See ${SIGNING_DOC}."
)
readonly WRONG_CERTIFICATE_NOTE="Only a 'Developer ID Application' certificate can sign an app distributed outside the App Store."
readonly WRONG_TEAM_NOTE="Signing with another team would change the designated requirement and reset every privacy grant."
# The throwaway keychain an imported identity lives in: this file name inside
# the scratch directory. The pair is how a search-list entry is recognised as
# this script's own.
readonly SCRATCH_PREFIX="boss-sign."
readonly IMPORT_KEYCHAIN_NAME="boss-signing.keychain-db"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
readonly SCRIPT_DIR
readonly APP_ENTITLEMENTS="${SCRIPT_DIR}/entitlements/app.entitlements"
readonly ADAPTER_ENTITLEMENTS="${SCRIPT_DIR}/entitlements/adapter.entitlements"
readonly CODEX_CLI_ENTITLEMENTS="${SCRIPT_DIR}/entitlements/codex-cli.entitlements"
# Apple's published Developer ID intermediate certificates
# (https://www.apple.com/certificateauthority/), checked into the repository and
# verified by SHA-256 fingerprint before use so a Mac in the release pool does
# not need any Developer ID intermediate pre-installed.
readonly CERTS_DIR="${SCRIPT_DIR}/certs"
readonly APPLE_INTERMEDIATE_CN="Developer ID Certification Authority"
# "<issuer OU>|<SHA-256>|<name>|<.cer path>": G2, then G1.
readonly APPLE_INTERMEDIATES=(
  "G2|f16cd3c54c7f83cea4bf1a3e6a0819c8aaa8e4a1528fd144715f350643d2df3a|Developer ID - G2|${CERTS_DIR}/DeveloperIDG2CA.cer"
  "Apple Certification Authority|7afc9d01a62f03a2de9637936d4afe68090d2de18d03f29c88cfb0b1ba63587f|Developer ID - G1|${CERTS_DIR}/DeveloperIDCA.cer"
)
# The commit identity CI verification builds compile into the engine binaries
# instead of the real sha (PLACEHOLDER_BUILD_GIT_SHA in pkg.bzl;
# sign_boss_app_test reads it from the generated file, so this cannot drift).
readonly PLACEHOLDER_BUILD_IDENTITY="ci-placeholder-build-identity"

# Scratch cleanup, the temporary keychain and the identity checks. It reads the
# settings above.
source "${SCRIPT_DIR}/signing-keychain.sh"

NOTARY_MODE=""
NOTARY_ARGS=()
APP_EXECUTABLE=""
PLAN=()

usage() {
  printf '%s\n' \
    "usage: sign-boss-app.sh preflight [--notary]" \
    "       sign-boss-app.sh plan <Boss.app>" \
    "       sign-boss-app.sh sign <Boss.app>" \
    "       sign-boss-app.sh sign-tool|verify-tool <Mach-O> <identifier>" \
    "       sign-boss-app.sh notarize <Boss.app> <out.zip>" \
    "       sign-boss-app.sh notarize-file <signed.pkg|dmg>" \
    "       sign-boss-app.sh release-zip <in.zip> <out.zip>" >&2
  exit 2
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

# A verification build's engine reports a fake commit and must never ship: a
# user would run it, and nothing could tell which commit it came from. Stop
# before anything is signed when a bundled binary carries the placeholder.
refuse_placeholder_identity() {
  local app="$1"
  local bin_dir="${app}/Contents/Resources/bin" file rc
  [[ -d "${bin_dir}" ]] || return 0
  while IFS= read -r -d '' file; do
    rc=0
    LC_ALL=C grep -qaF -- "${PLACEHOLDER_BUILD_IDENTITY}" "${file}" || rc=$?
    case "${rc}" in
      0)
        die "${file#"${app}"/} carries the CI placeholder build identity '${PLACEHOLDER_BUILD_IDENTITY}', so it was built for CI verification, not release. Nothing was signed. Build with --config=release, and do not pass --//tools/boss/installer:placeholder_build_identity."
        ;;
      1) ;;
      *) die "could not scan ${file#"${app}"/} for the CI placeholder build identity (grep exit ${rc}); refusing to sign what was not checked." ;;
    esac
  done < <(find "${bin_dir}" -type f -print0)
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
  if [[ "${info}" != *"Authority=${IDENTITY_NAME_PREFIX}"* ]]; then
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
  refuse_placeholder_identity "${app}"
  [[ -f "${APP_ENTITLEMENTS}" ]] || die "missing entitlements file: ${APP_ENTITLEMENTS}"
  [[ -f "${ADAPTER_ENTITLEMENTS}" ]] || die "missing entitlements file: ${ADAPTER_ENTITLEMENTS}"
  [[ -f "${CODEX_CLI_ENTITLEMENTS}" ]] || die "missing entitlements file: ${CODEX_CLI_ENTITLEMENTS}"
  build_plan "${app}"

  log "signing ${#PLAN[@]} nested Mach-O file(s), then the bundle, as team ${TEAM} (certificate SHA-1 ${IDENTITY_HASH})"
  local entry identifier rel
  local entitlement_args=()
  for entry in ${PLAN[@]+"${PLAN[@]}"}; do
    identifier="${entry%%$'\t'*}"
    rel="${entry#*$'\t'}"
    entitlement_args=()
    if [[ "${rel}" == Contents/Resources/bin/*-agent-acp || \
            "${rel}" == Contents/Resources/bin/opencode ]]; then
      entitlement_args=(--entitlements "${ADAPTER_ENTITLEMENTS}")
    elif [[ "${rel}" == Contents/Resources/bin/codex-cli || \
            "${rel}" == Contents/Resources/bin/codex-code-mode-host ]]; then
      entitlement_args=(--entitlements "${CODEX_CLI_ENTITLEMENTS}")
    fi
    codesign --force --options runtime --timestamp \
      --identifier "${identifier}" \
      ${entitlement_args[@]+"${entitlement_args[@]}"} \
      ${KEYCHAIN_ARGS[@]+"${KEYCHAIN_ARGS[@]}"} -s "${IDENTITY_HASH}" "${app}/${rel}" ||
      die "codesign failed for ${rel}; the bundle was not sealed."
  done
  # Last: sealing the bundle signs the main executable and records the
  # signatures made above. The app has its own (empty) entitlement list.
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
    sign-tool | verify-tool)
      source "${SCRIPT_DIR}/sign-standalone-tool.sh"
      cmd_tool "${command}" "$@"
      ;;
    notarize) cmd_notarize "$@" ;;
    notarize-file) cmd_notarize_file "$@" ;;
    release-zip) cmd_release_zip "$@" ;;
    *) usage ;;
  esac
}

main "$@"
