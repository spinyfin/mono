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
readonly DEVELOPER_ID_PREFIX="Developer ID Application: "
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
readonly DEVELOPER_ID_CA_CN="Developer ID Certification Authority"
readonly DEVELOPER_ID_G1_CER="${CERTS_DIR}/DeveloperIDCA.cer"
readonly DEVELOPER_ID_G1_SHA256="7afc9d01a62f03a2de9637936d4afe68090d2de18d03f29c88cfb0b1ba63587f"
readonly DEVELOPER_ID_G2_CER="${CERTS_DIR}/DeveloperIDG2CA.cer"
readonly DEVELOPER_ID_G2_SHA256="f16cd3c54c7f83cea4bf1a3e6a0819c8aaa8e4a1528fd144715f350643d2df3a"
# The commit identity CI verification builds compile into the engine binaries
# instead of the real sha (PLACEHOLDER_BUILD_GIT_SHA in pkg.bzl;
# sign_boss_app_test reads it from the generated file, so this cannot drift).
readonly PLACEHOLDER_BUILD_IDENTITY="ci-placeholder-build-identity"

WORK=""
IDENTITY=""
IDENTITY_HASH=""
IDENTITY_NAME=""
TEAM=""
KEYCHAIN=""
KEYCHAIN_ARGS=()
IMPORTED_KEYCHAIN=""
SEARCH_LIST_EDITED=false
UNMATCHED_INTERMEDIATE_ISSUER=""
CERT_SHA1=""
CERT_SHA256=""
CERT_SUBJECT_CN=""
CERT_ISSUER_CN=""
CERT_ISSUER_OU=""
CERT_ISSUER_O=""
CERT_ISSUER_C=""
CERT_ISSUER_DISPLAY=""
CERT_NOT_BEFORE=""
CERT_NOT_AFTER=""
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
    "ERROR: [sign-boss-app] Provide the identity as BOSS_DEVELOPER_ID_P12_BASE64 with BOSS_DEVELOPER_ID_P12_PASSWORD" \
    "ERROR: [sign-boss-app] (or, for a hand run, install it where this user can use it), and set" \
    "ERROR: [sign-boss-app] BOSS_DEVELOPER_ID_APPLICATION and BOSS_DEVELOPER_TEAM_ID. See ${SIGNING_DOC}." >&2
  exit 1
}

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

cleanup() {
  # The imported identity goes first, so it is gone even if removing the
  # scratch tree fails.
  remove_imported_keychain
  if [[ -n "${WORK}" && -d "${WORK}" ]]; then
    rm -rf -- "${WORK}"
  fi
}
trap cleanup EXIT
# bash skips the EXIT handler when a signal kills it, and a cancelled Buildkite
# job is a SIGTERM. Turn the signals into an exit so the handler still runs.
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

# A private scratch directory, removed on exit. Holds the trial-signature
# file, the notary key file, an imported identity's keychain and the staging
# tree; nothing in it outlives the process.
make_work() {
  if [[ -z "${WORK}" ]]; then
    WORK="$(mktemp -d "${TMPDIR:-/tmp}/${SCRATCH_PREFIX}XXXXXX")"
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
  local p12="${BOSS_DEVELOPER_ID_P12_BASE64:-}" p12_password="${BOSS_DEVELOPER_ID_P12_PASSWORD:-}"
  if [[ -n "${p12}" && -z "${p12_password}" ]]; then
    die_identity "BOSS_DEVELOPER_ID_P12_BASE64 is set but BOSS_DEVELOPER_ID_P12_PASSWORD is not. The .p12 must be password-protected and both are needed to import it."
  fi
  if [[ -z "${p12}" && -n "${p12_password}" ]]; then
    die_identity "BOSS_DEVELOPER_ID_P12_PASSWORD is set but BOSS_DEVELOPER_ID_P12_BASE64 is not, so there is no identity to import."
  fi
  if [[ -n "${p12}" && -n "${KEYCHAIN}" ]]; then
    die "BOSS_DEVELOPER_ID_P12_BASE64 and BOSS_CODESIGN_KEYCHAIN are both set. Set one: the .p12 to import the identity for this run, or the keychain that already holds it."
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

# ── an identity imported for this run ────────────────────────────────────────
#
# The release pipeline runs on a pool of Macs, so it cannot rely on a
# certificate installed on one of them. It hands the identity over as a
# password-protected .p12 (BOSS_DEVELOPER_ID_P12_BASE64 and
# BOSS_DEVELOPER_ID_P12_PASSWORD); the functions below import it into a keychain
# that lives in the scratch directory and is deleted when this script exits,
# however it exits.

# Print the user keychain search list, one path per line.
read_search_list() {
  local listing line
  listing="$(security list-keychains -d user 2>/dev/null)" || return 1
  while IFS= read -r line; do
    line="${line#"${line%%[![:space:]]*}"}"
    line="${line%"${line##*[![:space:]]}"}"
    line="${line#\"}"
    line="${line%\"}"
    if [[ -n "${line}" ]]; then
      printf '%s\n' "${line}"
    fi
  done < <(printf '%s\n' "${listing}")
}

# write_search_list <keychain to put first, or "">: rewrite the user search
# list from what it holds now, leaving out this run's keychain and any
# keychain of an earlier run of this script whose file is gone (a run that was
# killed outright cannot clean up after itself). Entries are compared by their
# last two path components because macOS reports /var as /private/var.
write_search_list() {
  local first="$1" listing entry
  listing="$(read_search_list)" || return 1
  local kept=()
  while IFS= read -r entry; do
    [[ -n "${entry}" ]] || continue
    if [[ "${entry}" == */"${WORK##*/}/${IMPORT_KEYCHAIN_NAME}" ]]; then
      continue
    fi
    if [[ "${entry}" == */"${SCRATCH_PREFIX}"*/"${IMPORT_KEYCHAIN_NAME}" && ! -e "${entry}" ]]; then
      continue
    fi
    kept+=("${entry}")
  done < <(printf '%s\n' "${listing}")
  # A list that reads back with no keychain of the user's own is never
  # rewritten: something is wrong with the listing, and writing it out would
  # drop the login keychain from the search list.
  if [[ "${#kept[@]}" -eq 0 ]]; then
    return 1
  fi
  if [[ -n "${first}" ]]; then
    security list-keychains -d user -s "${first}" "${kept[@]}" >/dev/null 2>&1 || return 1
    local after_listing found_first=false
    after_listing="$(read_search_list)" || return 1
    while IFS= read -r entry; do
      if [[ "${entry}" == */"${WORK##*/}/${IMPORT_KEYCHAIN_NAME}" ]]; then
        found_first=true
        break
      fi
    done < <(printf '%s\n' "${after_listing}")
    "${found_first}" || return 1
  else
    security list-keychains -d user -s "${kept[@]}" >/dev/null 2>&1
  fi
}

# Undo import_identity. Runs from the EXIT handler, so it must not fail the
# script and must cope with an import that stopped half way.
remove_imported_keychain() {
  if [[ -z "${IMPORTED_KEYCHAIN}" ]]; then
    return 0
  fi
  if "${SEARCH_LIST_EDITED}"; then
    write_search_list "" ||
      printf '%s\n' "WARNING: [sign-boss-app] could not take the temporary signing keychain off the keychain search list; check 'security list-keychains -d user' on this Mac." >&2
    SEARCH_LIST_EDITED=false
  fi
  if [[ -e "${IMPORTED_KEYCHAIN}" ]]; then
    security delete-keychain "${IMPORTED_KEYCHAIN}" >/dev/null 2>&1 || true
    rm -f -- "${IMPORTED_KEYCHAIN}"
  fi
  rm -f -- "${WORK}/identity.p12"
  IMPORTED_KEYCHAIN=""
}

# Split a PEM certificate bundle into <dest_dir>/cert-1.pem, cert-2.pem, ...
# and print how many certificates were written.
split_pem_bundle() {
  local bundle="$1" dest_dir="$2"
  rm -rf -- "${dest_dir}"
  mkdir -p "${dest_dir}"
  if [[ ! -s "${bundle}" ]]; then
    printf '0'
    return 0
  fi
  local line count=0 in_cert=false current=""
  while IFS= read -r line || [[ -n "${line}" ]]; do
    line="${line%$'\r'}"
    if [[ "${line}" == "-----BEGIN CERTIFICATE-----" ]]; then
      count=$((count + 1))
      current="${dest_dir}/cert-${count}.pem"
      : >"${current}"
      in_cert=true
    fi
    if "${in_cert}"; then
      printf '%s\n' "${line}" >>"${current}"
    fi
    if [[ "${line}" == "-----END CERTIFICATE-----" ]]; then
      in_cert=false
      current=""
    fi
  done <"${bundle}"
  printf '%s' "${count}"
}

# Read public X.509 metadata from <cert.pem> into CERT_* globals. Handles both
# LibreSSL (/usr/bin/openssl) and OpenSSL output spellings.
parse_cert_pem() {
  local cert_file="$1"
  CERT_SHA1=""
  CERT_SHA256=""
  CERT_SUBJECT_CN=""
  CERT_ISSUER_CN=""
  CERT_ISSUER_OU=""
  CERT_ISSUER_O=""
  CERT_ISSUER_C=""
  CERT_ISSUER_DISPLAY=""
  CERT_NOT_BEFORE=""
  CERT_NOT_AFTER=""
  command -v openssl >/dev/null 2>&1 || return 1

  local meta fp256
  meta="$(openssl x509 -in "${cert_file}" -noout -fingerprint -sha1 -subject -issuer -dates -nameopt sep_multiline,utf8 2>/dev/null)" || return 1
  fp256="$(openssl x509 -in "${cert_file}" -noout -fingerprint -sha256 2>/dev/null)" || return 1

  local line section="" attr
  while IFS= read -r line; do
    line="${line%$'\r'}"
    case "${line}" in
      "SHA1 Fingerprint="* | "sha1 Fingerprint="*)
        section=""
        attr="${line#*=}"
        attr="${attr//:/}"
        CERT_SHA1="$(printf '%s' "${attr}" | tr 'a-f' 'A-F')"
        ;;
      subject=*)
        section="subject"
        ;;
      issuer=*)
        section="issuer"
        ;;
      notBefore=*)
        section=""
        CERT_NOT_BEFORE="${line#notBefore=}"
        ;;
      notAfter=*)
        section=""
        CERT_NOT_AFTER="${line#notAfter=}"
        ;;
      "    "*)
        attr="${line#    }"
        if [[ "${section}" == "subject" && "${attr}" == CN=* ]]; then
          CERT_SUBJECT_CN="${attr#CN=}"
        elif [[ "${section}" == "issuer" ]]; then
          case "${attr}" in
            CN=*) CERT_ISSUER_CN="${attr#CN=}" ;;
            OU=*) CERT_ISSUER_OU="${attr#OU=}" ;;
            O=*) CERT_ISSUER_O="${attr#O=}" ;;
            C=*) CERT_ISSUER_C="${attr#C=}" ;;
          esac
        fi
        ;;
    esac
  done < <(printf '%s\n' "${meta}")

  fp256="${fp256%$'\r'}"
  fp256="${fp256#*=}"
  fp256="${fp256//:/}"
  CERT_SHA256="$(printf '%s' "${fp256}" | tr 'A-F' 'a-f')"

  local parts=()
  [[ -n "${CERT_ISSUER_CN}" ]] && parts+=("CN=${CERT_ISSUER_CN}")
  [[ -n "${CERT_ISSUER_OU}" ]] && parts+=("OU=${CERT_ISSUER_OU}")
  [[ -n "${CERT_ISSUER_O}" ]] && parts+=("O=${CERT_ISSUER_O}")
  [[ -n "${CERT_ISSUER_C}" ]] && parts+=("C=${CERT_ISSUER_C}")
  if [[ "${#parts[@]}" -gt 0 ]]; then
    local idx
    CERT_ISSUER_DISPLAY="${parts[0]}"
    for ((idx = 1; idx < ${#parts[@]}; idx++)); do
      CERT_ISSUER_DISPLAY="${CERT_ISSUER_DISPLAY}, ${parts[idx]}"
    done
  fi
  [[ -n "${CERT_SHA1}" ]]
}

cert_matches_identity() {
  local wanted_hash="" hash_re='^[0-9A-Fa-f]{40}$'
  if [[ "${IDENTITY}" =~ ${hash_re} ]]; then
    wanted_hash="$(printf '%s' "${IDENTITY}" | tr 'a-f' 'A-F')"
    [[ "${CERT_SHA1}" == "${wanted_hash}" ]]
  else
    [[ "${CERT_SUBJECT_CN}" == "${IDENTITY}" ]]
  fi
}

verify_intermediate_cer() {
  local cer_file="$1" expected_sha256="$2" label="$3"
  if [[ ! -f "${cer_file}" ]]; then
    die "missing checked-in Apple ${label} intermediate certificate: ${cer_file}"
  fi
  local actual_sha256=""
  actual_sha256="$(shasum -a 256 "${cer_file}" 2>/dev/null | awk '{ print tolower($1) }')" || true
  if [[ "${actual_sha256}" != "${expected_sha256}" ]]; then
    die "SHA-256 fingerprint mismatch for checked-in Apple ${label} intermediate certificate (${cer_file}): got '${actual_sha256:-unreadable}', expected '${expected_sha256}'."
  fi
}

# Supply the Apple Developer ID intermediate certificate that issued the
# imported signing certificate inside the per-job temporary keychain, verified
# by SHA-256 fingerprint against Apple's published certificate. Macs ship G1 in
# SystemRootCertificates.keychain but only have G2 if Xcode or a user installed
# it; putting the matching intermediate in the temporary keychain lets both
# `security find-identity` and `codesign` build the chain on every Mac.
supply_apple_intermediate() {
  local keychain="$1"
  UNMATCHED_INTERMEDIATE_ISSUER=""
  local pem_bundle="${WORK}/imported-certs.pem"
  local cert_dir="${WORK}/imported-certs"
  if ! security find-certificate -a -p "${keychain}" >"${pem_bundle}" 2>/dev/null; then
    return 0
  fi
  local count
  count="$(split_pem_bundle "${pem_bundle}" "${cert_dir}")"
  if [[ "${count}" -eq 0 ]]; then
    return 0
  fi

  local i present_sha256=" "
  for ((i = 1; i <= count; i++)); do
    if parse_cert_pem "${cert_dir}/cert-${i}.pem" && [[ -n "${CERT_SHA256}" ]]; then
      present_sha256="${present_sha256}${CERT_SHA256} "
    fi
  done

  local cer_file="" expected_sha256="" gen_label=""
  for ((i = 1; i <= count; i++)); do
    parse_cert_pem "${cert_dir}/cert-${i}.pem" || continue
    cert_matches_identity || continue
    cer_file=""
    expected_sha256=""
    gen_label=""
    if [[ "${CERT_ISSUER_C}" == "US" && "${CERT_ISSUER_O}" == "Apple Inc." && "${CERT_ISSUER_CN}" == "${DEVELOPER_ID_CA_CN}" ]]; then
      case "${CERT_ISSUER_OU}" in
        "G2")
          cer_file="${DEVELOPER_ID_G2_CER}"
          expected_sha256="${DEVELOPER_ID_G2_SHA256}"
          gen_label="Developer ID - G2"
          ;;
        "Apple Certification Authority")
          cer_file="${DEVELOPER_ID_G1_CER}"
          expected_sha256="${DEVELOPER_ID_G1_SHA256}"
          gen_label="Developer ID - G1"
          ;;
        *)
          UNMATCHED_INTERMEDIATE_ISSUER="${CERT_ISSUER_DISPLAY}"
          continue
          ;;
      esac
    else
      continue
    fi

    verify_intermediate_cer "${cer_file}" "${expected_sha256}" "${gen_label}"
    if [[ "${present_sha256}" == *" ${expected_sha256} "* ]]; then
      continue
    fi
    if ! security add-certificates -k "${keychain}" "${cer_file}" >/dev/null 2>&1; then
      die_identity "could not add Apple's ${gen_label} intermediate certificate to the temporary keychain."
    fi
    present_sha256="${present_sha256}${expected_sha256} "
    log "supplied Apple's ${gen_label} intermediate certificate in the temporary keychain"
  done
}

# Import the .p12 into a throwaway keychain and point KEYCHAIN at it. The
# .p12, its password and the keychain password are never echoed: the output of
# every command that is given one is discarded or checked before it is shown.
import_identity() {
  if [[ -z "${BOSS_DEVELOPER_ID_P12_BASE64:-}" ]]; then
    return 0
  fi
  if [[ -n "${IMPORTED_KEYCHAIN}" ]]; then
    KEYCHAIN="${IMPORTED_KEYCHAIN}"
    KEYCHAIN_ARGS=(--keychain "${KEYCHAIN}")
    return 0
  fi
  require_tools base64 od tr openssl shasum awk
  make_work

  # A secret store may hold the base64 text wrapped, or with literal "\n".
  local material="${BOSS_DEVELOPER_ID_P12_BASE64}"
  material="${material//\\n/}"
  material="${material//[[:space:]]/}"
  local base64_re='^[A-Za-z0-9+/]+={0,2}$'
  if [[ ! "${material}" =~ ${base64_re} ]]; then
    die_identity "BOSS_DEVELOPER_ID_P12_BASE64 is not base64 text. It must be the base64 encoding of the exported .p12 file."
  fi

  local keychain="${WORK}/${IMPORT_KEYCHAIN_NAME}"
  local p12_file="${WORK}/identity.p12"
  local keychain_password
  keychain_password="$(od -An -N24 -tx1 /dev/urandom | tr -d ' \n')"
  if [[ "${#keychain_password}" -ne 48 ]]; then
    die "could not generate a random password for the temporary signing keychain."
  fi

  # Set before anything is created, so the EXIT handler removes whatever the
  # steps below get as far as creating.
  IMPORTED_KEYCHAIN="${keychain}"

  local decoded=true
  (
    umask 077
    printf '%s' "${material}" | base64 --decode >"${p12_file}" 2>/dev/null
  ) || decoded=false
  if ! "${decoded}" || [[ ! -s "${p12_file}" ]]; then
    die_identity "BOSS_DEVELOPER_ID_P12_BASE64 could not be decoded as base64."
  fi

  if ! security create-keychain -p "${keychain_password}" "${keychain}" >/dev/null 2>&1; then
    die_identity "could not create a temporary keychain to import the identity into."
  fi
  # No -l, -u or -t: the keychain does not lock on sleep or after a timeout, so
  # a long notarization wait cannot lock the key away from codesign.
  if ! security set-keychain-settings "${keychain}" >/dev/null 2>&1 ||
    ! security unlock-keychain -p "${keychain_password}" "${keychain}" >/dev/null 2>&1; then
    die_identity "could not unlock the temporary keychain the identity is imported into."
  fi

  # -T limits the private key to codesign; nothing else on this Mac may use
  # it without a prompt, and nobody is there to answer one.
  local import_err="${WORK}/import.err" import_rc=0
  security import "${p12_file}" -k "${keychain}" -f pkcs12 \
    -P "${BOSS_DEVELOPER_ID_P12_PASSWORD}" -T /usr/bin/codesign \
    >/dev/null 2>"${import_err}" || import_rc=$?
  rm -f -- "${p12_file}"
  if [[ "${import_rc}" -ne 0 ]]; then
    local reason
    reason="$(cat "${import_err}")"
    if [[ "${reason}" != *"${BOSS_DEVELOPER_ID_P12_PASSWORD}"* && "${reason}" != *"${keychain_password}"* ]]; then
      printf '%s\n' "${reason}" >&2
    fi
    die_identity "the .p12 in BOSS_DEVELOPER_ID_P12_BASE64 could not be imported (security import exit ${import_rc}). The file is not a .p12 that macOS can read, or BOSS_DEVELOPER_ID_P12_PASSWORD is not its password."
  fi

  # Without this, the first signature stops on a dialog asking whether
  # codesign may use the key.
  if ! security set-key-partition-list -S apple-tool:,apple:,codesign: -s \
    -k "${keychain_password}" "${keychain}" >/dev/null 2>&1; then
    die_identity "the identity was imported, but codesign could not be authorized to use its private key (security set-key-partition-list failed). Does the .p12 hold the private key as well as the certificate?"
  fi

  supply_apple_intermediate "${keychain}"

  # codesign and SecTrust find identities and intermediate certificates only in
  # keychains on the user search list. The entry is taken off again on exit.
  SEARCH_LIST_EDITED=true
  if ! write_search_list "${keychain}"; then
    die_identity "could not add the temporary keychain to this user's keychain search list ('security list-keychains -d user' failed or listed nothing)."
  fi

  KEYCHAIN="${keychain}"
  KEYCHAIN_ARGS=(--keychain "${KEYCHAIN}")
  log "imported the signing identity into a temporary keychain for this run"
}

# Compare all code-signing identities (`security find-identity` without `-v`)
# against the valid ones (`-v`), and inspect the matching certificate when one
# is present so expired, not-yet-valid, revoked, missing-issuer and other trust
# failures are reported separately without printing any secret.
diagnose_identity_failure() {
  local where="$1" visible="$2"
  make_work

  local count_clause="${visible} valid identities are visible to this user"
  if [[ -n "${IMPORTED_KEYCHAIN}" ]]; then
    count_clause="it holds ${visible} valid identities"
  fi
  local prefix="BOSS_DEVELOPER_ID_APPLICATION is '${IDENTITY}', but no valid code-signing identity in ${where} matches it (${count_clause})."

  local all_listing all_rc=0
  all_listing="$(security find-identity -p codesigning ${KEYCHAIN:+"${KEYCHAIN}"} 2>&1)" || all_rc=$?
  if [[ "${all_rc}" -ne 0 ]]; then
    die_identity "${prefix}"
  fi

  local status_re='^[[:space:]]*[0-9]+\)[[:space:]]+([0-9A-Fa-f]{40})[[:space:]]+"(.*)"[[:space:]]+\(([^()]+)\)[[:space:]]*$'
  local plain_re='^[[:space:]]*[0-9]+\)[[:space:]]+([0-9A-Fa-f]{40})[[:space:]]+"(.*)"[[:space:]]*$'
  local hash_re='^[0-9A-Fa-f]{40}$'
  local wanted_hash=""
  if [[ "${IDENTITY}" =~ ${hash_re} ]]; then
    wanted_hash="$(printf '%s' "${IDENTITY}" | tr 'a-f' 'A-F')"
  fi

  local line hash name status seen_all=" " all_total=0 invalid_count=0
  local matched_hash="" matched_status=""
  while IFS= read -r line; do
    if [[ "${line}" == *"Valid identities only"* ]]; then
      break
    fi
    status=""
    if [[ "${line}" =~ ${status_re} ]]; then
      hash="$(printf '%s' "${BASH_REMATCH[1]}" | tr 'a-f' 'A-F')"
      name="${BASH_REMATCH[2]}"
      status="${BASH_REMATCH[3]}"
    elif [[ "${line}" =~ ${plain_re} ]]; then
      hash="$(printf '%s' "${BASH_REMATCH[1]}" | tr 'a-f' 'A-F')"
      name="${BASH_REMATCH[2]}"
    else
      continue
    fi
    if [[ "${seen_all}" != *" ${hash} "* ]]; then
      seen_all="${seen_all}${hash} "
      all_total=$((all_total + 1))
      if [[ -n "${status}" ]]; then
        invalid_count=$((invalid_count + 1))
      fi
    fi
    if [[ -z "${matched_hash}" ]]; then
      if [[ -n "${wanted_hash}" ]]; then
        if [[ "${hash}" == "${wanted_hash}" ]]; then
          matched_hash="${hash}"
          matched_status="${status}"
        fi
      elif [[ "${name}" == "${IDENTITY}" ]]; then
        matched_hash="${hash}"
        matched_status="${status}"
      fi
    fi
  done < <(printf '%s\n' "${all_listing}")

  local diag_pem="${WORK}/diag-certs.pem"
  local diag_dir="${WORK}/diag-certs"
  local cert_count=0 matched_cert_file=""
  if security find-certificate -a -p ${KEYCHAIN:+"${KEYCHAIN}"} >"${diag_pem}" 2>/dev/null; then
    cert_count="$(split_pem_bundle "${diag_pem}" "${diag_dir}")"
  fi

  local i
  if [[ -n "${matched_hash}" ]]; then
    for ((i = 1; i <= cert_count; i++)); do
      if parse_cert_pem "${diag_dir}/cert-${i}.pem" && [[ "${CERT_SHA1}" == "${matched_hash}" ]]; then
        matched_cert_file="${diag_dir}/cert-${i}.pem"
        break
      fi
    done
    if [[ -z "${matched_cert_file}" ]]; then
      CERT_SHA1=""
      CERT_ISSUER_DISPLAY=""
      CERT_NOT_BEFORE=""
      CERT_NOT_AFTER=""
    fi

    local verify_out=""
    if [[ -n "${matched_cert_file}" ]]; then
      verify_out="$(security verify-cert -c "${matched_cert_file}" -p codeSign ${KEYCHAIN:+-k "${KEYCHAIN}"} -L -v 2>&1 || true)"
    fi

    local summary_counts="(${all_total} total identities, ${visible} valid)"
    if [[ "${matched_status}" == *REVOKED* || "${matched_status}" == *SUSPENDED* ||
          "${verify_out}" == *CSSMERR_TP_CERT_REVOKED* || "${verify_out}" == *CSSMERR_TP_CERT_SUSPENDED* ||
          "${verify_out}" == *"[Revocation]"* || "${verify_out}" == *"certificate is revoked"* ]]; then
      die_identity "${prefix} The matching identity (SHA-1 ${matched_hash}) is present ${summary_counts}, but the certificate has been revoked."
    fi
    if [[ "${matched_status}" == *NOT_VALID_YET* || "${verify_out}" == *CSSMERR_TP_CERT_NOT_VALID_YET* ]]; then
      die_identity "${prefix} The matching identity (SHA-1 ${matched_hash}) is present ${summary_counts}, but the certificate is not valid yet${CERT_NOT_BEFORE:+ (notBefore=${CERT_NOT_BEFORE})}."
    fi
    local expired_by_clock=false
    if [[ -n "${matched_cert_file}" ]] && command -v openssl >/dev/null 2>&1; then
      if ! openssl x509 -in "${matched_cert_file}" -noout -checkend 0 >/dev/null 2>&1; then
        expired_by_clock=true
      fi
    fi
    if [[ "${matched_status}" == *EXPIRED* || "${verify_out}" == *CSSMERR_TP_CERT_EXPIRED* ||
          "${verify_out}" == *"[TemporalValidity]"* ]] || "${expired_by_clock}"; then
      die_identity "${prefix} The matching identity (SHA-1 ${matched_hash}) is present ${summary_counts}, but the certificate has expired${CERT_NOT_AFTER:+ (notAfter=${CERT_NOT_AFTER})}."
    fi
    if [[ "${verify_out}" == *"[MissingIntermediate]"* || "${verify_out}" == *"errSecCreateChainFailed"* ||
          "${verify_out}" == *"Unable to find next certificate in the chain"* ||
          "${verify_out}" == *"Unable to build chain to root"* ||
          ( -z "${verify_out}" && -n "${UNMATCHED_INTERMEDIATE_ISSUER}" ) ]]; then
      local issuer_note=""
      if [[ -n "${CERT_ISSUER_DISPLAY}" ]]; then
        issuer_note=" (${CERT_ISSUER_DISPLAY})"
      elif [[ -n "${UNMATCHED_INTERMEDIATE_ISSUER}" ]]; then
        issuer_note=" (${UNMATCHED_INTERMEDIATE_ISSUER})"
      fi
      if [[ -n "${UNMATCHED_INTERMEDIATE_ISSUER}" ]]; then
        die_identity "${prefix} The matching identity (SHA-1 ${matched_hash}) is present ${summary_counts}, but its issuer${issuer_note} is missing: macOS cannot build the certificate chain and no checked-in Apple intermediate matches that issuer."
      fi
      die_identity "${prefix} The matching identity (SHA-1 ${matched_hash}) is present ${summary_counts}, but its issuer${issuer_note} is missing: macOS cannot build the certificate chain to the issuing intermediate certificate."
    fi
    die_identity "${prefix} The matching identity (SHA-1 ${matched_hash}) is present ${summary_counts}, but macOS does not trust its certificate chain for code signing${matched_status:+ (${matched_status})}."
  fi

  if [[ -n "${KEYCHAIN}" ]]; then
    for ((i = 1; i <= cert_count; i++)); do
      if parse_cert_pem "${diag_dir}/cert-${i}.pem" && cert_matches_identity; then
        matched_cert_file="${diag_dir}/cert-${i}.pem"
        break
      fi
    done
    if [[ -n "${matched_cert_file}" ]]; then
      local cert_verify=""
      cert_verify="$(security verify-cert -c "${matched_cert_file}" -p codeSign -k "${KEYCHAIN}" -L -v 2>&1 || true)"
      if [[ "${cert_verify}" == *"[ExtendedKeyUsage]"* ]]; then
        die_identity "${prefix} A certificate matching '${IDENTITY}' (SHA-1 ${CERT_SHA1}) is present, but its Extended Key Usage does not permit code signing (${all_total} total code-signing identities, ${visible} valid)."
      fi
      die_identity "${prefix} A certificate matching '${IDENTITY}' (SHA-1 ${CERT_SHA1}) is present without a paired private key usable for code signing (${all_total} total code-signing identities, ${visible} valid)."
    fi
  fi

  if [[ "${all_total}" -eq 0 ]]; then
    die_identity "${prefix} No code-signing identities (valid or invalid) were found in ${where}."
  fi
  die_identity "${prefix} Found ${all_total} code-signing identities total (${visible} valid, ${invalid_count} invalid), none matching '${IDENTITY}'."
}
# Resolve BOSS_DEVELOPER_ID_APPLICATION to exactly one valid identity and set
# IDENTITY_HASH / IDENTITY_NAME. Everything is signed by hash afterwards, so
# two certificates with the same name can never be confused.
resolve_identity() {
  require_tools codesign security
  UNMATCHED_INTERMEDIATE_ISSUER=""
  load_identity_settings
  unlock_keychain_if_configured
  import_identity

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
  if [[ -n "${IMPORTED_KEYCHAIN}" ]]; then
    where="the .p12 imported from BOSS_DEVELOPER_ID_P12_BASE64"
  elif [[ -n "${KEYCHAIN}" ]]; then
    where="${KEYCHAIN}"
  fi
  if [[ "${matches}" -eq 0 ]]; then
    diagnose_identity_failure "${where}" "${visible}"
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
  if [[ "${info}" != *"Authority=${DEVELOPER_ID_CA_CN}"* ]]; then
    die_identity "a trial signature does not include Apple's '${DEVELOPER_ID_CA_CN}' intermediate certificate in its authority chain."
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
