#!/bin/bash
# Sourced by a signer (sign-boss-app.sh): the scratch directory and its cleanup,
# the temporary keychain an imported .p12 lives in, the Apple intermediate
# certificate, and finding and proving the signing identity.
#
# The signer sets these before sourcing this file:
#   LOG_PREFIX                 prefix of log and error lines, without brackets
#   SIGNING_PRODUCT            product name used in missing-tool errors
#   SIGNING_DOC                the document error messages point to
#   IDENTITY_SETTING           name of the setting holding the identity
#   TEAM_SETTING               ... the 10-character Apple team id
#   KEYCHAIN_SETTING           ... a keychain that already holds the identity
#   KEYCHAIN_PASSWORD_SETTING  ... that keychain's password
#   P12_SETTING                ... a base64 .p12 to import for this run
#   P12_PASSWORD_SETTING       ... the .p12's password
#   PROBE_TIMEOUT_SETTING      ... seconds the trial signature may take
#   IDENTITY_NAME_PREFIX       "<certificate type>: ", as certificate names start
#   IDENTITY_FAILURE_HELP      array of lines printed after an identity failure
#   WRONG_CERTIFICATE_NOTE     why another certificate type is refused
#   WRONG_TEAM_NOTE            why another team is refused
#   SCRATCH_PREFIX             start of the scratch directory's name
#   IMPORT_KEYCHAIN_NAME       file name of the temporary keychain
#   APPLE_INTERMEDIATE_CN      common name of the issuing Apple intermediate
#   APPLE_INTERMEDIATES        array of "<issuer OU>|<SHA-256>|<name>|<.cer path>"
#
# The signer has already run `set -euo pipefail` and `set +x`: this code handles
# a signing identity and keychain passwords and must never be traced. Sourcing
# it sets the EXIT, HUP, INT and TERM traps. Written for the macOS /bin/bash
# (3.2) and free of here-documents.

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

log() { printf '%s\n' "[${LOG_PREFIX}] $*"; }

die() {
  printf '%s\n' "ERROR: [${LOG_PREFIX}] $*" >&2
  exit 1
}

# The failure every caller must be able to recognise: no usable signing
# identity. States what is missing, then the caller's IDENTITY_FAILURE_HELP:
# that nothing was signed, and where the fix is documented.
die_identity() {
  printf '%s\n' "ERROR: [${LOG_PREFIX}] No usable ${IDENTITY_NAME_PREFIX%: } signing identity: $*" >&2
  local line
  for line in "${IDENTITY_FAILURE_HELP[@]}"; do
    printf '%s\n' "ERROR: [${LOG_PREFIX}] ${line}" >&2
  done
  exit 1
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
      die "required tool '${tool}' is not on PATH; signing ${SIGNING_PRODUCT} needs the macOS command line tools"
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
  IDENTITY="${!IDENTITY_SETTING:-}"
  TEAM="${!TEAM_SETTING:-}"
  KEYCHAIN="${!KEYCHAIN_SETTING:-}"

  if [[ -z "${IDENTITY}" ]]; then
    die_identity "${IDENTITY_SETTING} is not set."
  fi
  if [[ "${IDENTITY}" == "-" ]]; then
    die_identity "${IDENTITY_SETTING} is '-', which asks for an ad-hoc signature. Ad-hoc signing is refused."
  fi
  if [[ -z "${TEAM}" ]]; then
    die_identity "${TEAM_SETTING} is not set. It names the Apple team the identity must belong to."
  fi
  local team_re='^[A-Z0-9]{10}$'
  if [[ ! "${TEAM}" =~ ${team_re} ]]; then
    die "${TEAM_SETTING} must be a 10-character Apple team id (letters and digits), got '${TEAM}'."
  fi

  if [[ -n "${!KEYCHAIN_PASSWORD_SETTING:-}" && -z "${KEYCHAIN}" ]]; then
    die "${KEYCHAIN_PASSWORD_SETTING} is set but ${KEYCHAIN_SETTING} is not; name the keychain it unlocks."
  fi
  local p12="${!P12_SETTING:-}" p12_password="${!P12_PASSWORD_SETTING:-}"
  if [[ -n "${p12}" && -z "${p12_password}" ]]; then
    die_identity "${P12_SETTING} is set but ${P12_PASSWORD_SETTING} is not. The .p12 must be password-protected and both are needed to import it."
  fi
  if [[ -z "${p12}" && -n "${p12_password}" ]]; then
    die_identity "${P12_PASSWORD_SETTING} is set but ${P12_SETTING} is not, so there is no identity to import."
  fi
  if [[ -n "${p12}" && -n "${KEYCHAIN}" ]]; then
    die "${P12_SETTING} and ${KEYCHAIN_SETTING} are both set. Set one: the .p12 to import the identity for this run, or the keychain that already holds it."
  fi
  KEYCHAIN_ARGS=()
  if [[ -n "${KEYCHAIN}" ]]; then
    if [[ ! -f "${KEYCHAIN}" ]]; then
      die_identity "${KEYCHAIN_SETTING} names a keychain that does not exist: ${KEYCHAIN}"
    fi
    KEYCHAIN_ARGS=(--keychain "${KEYCHAIN}")
  fi
}

unlock_keychain_if_configured() {
  if [[ -z "${KEYCHAIN}" || -z "${!KEYCHAIN_PASSWORD_SETTING:-}" ]]; then
    return 0
  fi
  # Output is discarded so a failure cannot echo the password back.
  if ! security unlock-keychain -p "${!KEYCHAIN_PASSWORD_SETTING}" "${KEYCHAIN}" >/dev/null 2>&1; then
    die_identity "could not unlock ${KEYCHAIN} with ${KEYCHAIN_PASSWORD_SETTING}."
  fi
}

# ── an identity imported for this run ────────────────────────────────────────
#
# Release pipelines run on a pool of Macs, so they cannot rely on a certificate
# installed on one of them. They hand the identity over as a password-protected
# .p12 (the P12_SETTING and P12_PASSWORD_SETTING settings); the functions below
# import it into a keychain that lives in the scratch directory and is deleted
# when this script exits, however it exits.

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
      printf '%s\n' "WARNING: [${LOG_PREFIX}] could not take the temporary signing keychain off the keychain search list; check 'security list-keychains -d user' on this Mac." >&2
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

# Supply the Apple intermediate certificate that issued the imported signing
# certificate inside the per-job temporary keychain, verified by SHA-256
# fingerprint against Apple's published certificate. A Mac has some of Apple's
# intermediates only if Xcode or a user installed them; putting the matching one
# in the temporary keychain lets both `security find-identity` and `codesign`
# build the chain on every Mac.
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
    if [[ "${CERT_ISSUER_C}" != "US" || "${CERT_ISSUER_O}" != "Apple Inc." || "${CERT_ISSUER_CN}" != "${APPLE_INTERMEDIATE_CN}" ]]; then
      continue
    fi
    local entry rest
    for entry in "${APPLE_INTERMEDIATES[@]}"; do
      [[ "${entry%%|*}" == "${CERT_ISSUER_OU}" ]] || continue
      rest="${entry#*|}"
      expected_sha256="${rest%%|*}"
      rest="${rest#*|}"
      gen_label="${rest%%|*}"
      cer_file="${rest#*|}"
      break
    done
    if [[ -z "${cer_file}" ]]; then
      UNMATCHED_INTERMEDIATE_ISSUER="${CERT_ISSUER_DISPLAY}"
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
  if [[ -z "${!P12_SETTING:-}" ]]; then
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
  local material="${!P12_SETTING}"
  material="${material//\\n/}"
  material="${material//[[:space:]]/}"
  local base64_re='^[A-Za-z0-9+/]+={0,2}$'
  if [[ ! "${material}" =~ ${base64_re} ]]; then
    die_identity "${P12_SETTING} is not base64 text. It must be the base64 encoding of the exported .p12 file."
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
    die_identity "${P12_SETTING} could not be decoded as base64."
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
    -P "${!P12_PASSWORD_SETTING}" -T /usr/bin/codesign \
    >/dev/null 2>"${import_err}" || import_rc=$?
  rm -f -- "${p12_file}"
  if [[ "${import_rc}" -ne 0 ]]; then
    local reason
    reason="$(cat "${import_err}")"
    if [[ "${reason}" != *"${!P12_PASSWORD_SETTING}"* && "${reason}" != *"${keychain_password}"* ]]; then
      printf '%s\n' "${reason}" >&2
    fi
    die_identity "the .p12 in ${P12_SETTING} could not be imported (security import exit ${import_rc}). The file is not a .p12 that macOS can read, or ${P12_PASSWORD_SETTING} is not its password."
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
  local prefix="${IDENTITY_SETTING} is '${IDENTITY}', but no valid code-signing identity in ${where} matches it (${count_clause})."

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
# Resolve the identity setting to exactly one valid identity and set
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
    where="the .p12 imported from ${P12_SETTING}"
  elif [[ -n "${KEYCHAIN}" ]]; then
    where="${KEYCHAIN}"
  fi
  if [[ "${matches}" -eq 0 ]]; then
    diagnose_identity_failure "${where}" "${visible}"
  fi
  if [[ "${matches}" -gt 1 ]]; then
    die_identity "${IDENTITY_SETTING} is '${IDENTITY}', which matches ${matches} different certificates in ${where}. Set it to the SHA-1 hash of the one to use, or remove the superseded certificate."
  fi
  if [[ "${IDENTITY_NAME}" != "${IDENTITY_NAME_PREFIX}"* ]]; then
    die_identity "the configured identity is a '${IDENTITY_NAME%%:*}' certificate. ${WRONG_CERTIFICATE_NOTE}"
  fi
  if [[ "${IDENTITY_NAME}" != *"(${TEAM})" ]]; then
    die_identity "the configured identity does not belong to team ${TEAM} (${TEAM_SETTING}). ${WRONG_TEAM_NOTE}"
  fi
}

# Make one throwaway signature to prove the private key can be used without
# a person present. A key that still needs "Always Allow" would otherwise
# stall the release on a dialog.
probe_private_key() {
  make_work
  local probe="${WORK}/signing-probe"
  local probe_log="${WORK}/signing-probe.log"
  local deadline="${!PROBE_TIMEOUT_SETTING:-60}"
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
    die_identity "a trial signature reports team '${signed_team}', not ${TEAM} (${TEAM_SETTING})."
  fi
  if [[ "${info}" != *"Authority=${APPLE_INTERMEDIATE_CN}"* ]]; then
    die_identity "a trial signature does not include Apple's '${APPLE_INTERMEDIATE_CN}' intermediate certificate in its authority chain."
  fi
}
