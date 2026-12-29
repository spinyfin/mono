#!/bin/bash
#
# Stand-ins for the Apple and system command line tools sign-boss-app.sh drives:
# codesign, security, xcrun (notarytool, stapler), spctl, ditto, plutil, base64
# and openssl.
#
# A test copies this one file into a directory on PATH once per tool name; it
# behaves as the tool it was invoked as. The real tools are not available in
# the hermetic test sandbox, and no test may touch a real keychain or Apple's
# notary service.
#
# Every invocation is appended to ${FAKE_STATE}/log as one line of
# space-separated arguments. Signatures are recorded as files beside the
# thing that was signed (and inside a signed bundle), so they follow a copy
# the way a real signature does.
#
# Keychains and intermediate certificates. ${FAKE_STATE}/identities (and
# optional ${FAKE_STATE}/records for invalid/certificate-only entries) is what
# `security find-identity` lists for the user's own keychains. ${FAKE_STATE}/search-list
# is the user keychain search list, one path per line. A keychain made with
# `security create-keychain` is a text file at the path it was given, holding
# its password, whether it is unlocked, the certificates/identities imported
# into it, and who may use their keys. Like macOS SecTrust, a Developer ID
# Application leaf identity is only valid when its issuing Developer ID
# intermediate certificate (G1 or G2) is either pre-installed on the host
# (${FAKE_STATE}/host-intermediates) or present in a keychain currently on
# ${FAKE_STATE}/search-list; both `security find-identity -v` and `codesign`
# enforce this.
#
# Knobs (environment):
#   FAKE_FIND_IDENTITY_RC      exit code of `security find-identity`
#   FAKE_UNLOCK_RC             exit code of `security unlock-keychain` for a
#                              keychain this tool did not create
#   FAKE_CREATE_KEYCHAIN_RC    exit code of `security create-keychain`
#   FAKE_PARTITION_LIST_RC     exit code of `security set-key-partition-list`
#   FAKE_ADD_CERTIFICATES_RC   exit code of `security add-certificates`
#   FAKE_LIST_KEYCHAINS_RC     exit code of `security list-keychains`
#   FAKE_IGNORE_LIST_KEYCHAINS_SET non-empty: `list-keychains -s` exits 0
#                              without updating the search list
#   FAKE_PRIVATE_VAR           non-empty: the search list reports every path
#                              under /private, as macOS does for /var
#   FAKE_CODESIGN_HANG         non-empty: signing never returns
#   FAKE_CODESIGN_FAIL_MATCH   signing fails for targets ending in this
#   FAKE_CODESIGN_VERIFY_RC    exit code of `codesign --verify`
#   FAKE_KNOB_MATCH            limit the FAKE_DISPLAY_* and FAKE_REQUIREMENT_*
#                              knobs to targets ending in this (default: all)
#   FAKE_DISPLAY_TEAM          team reported for a signature
#   FAKE_DISPLAY_FLAGS         code directory flags reported, e.g. 0x0(none)
#   FAKE_DISPLAY_NO_TIMESTAMP  non-empty: report no secure timestamp
#   FAKE_OMIT_INTERMEDIATE_AUTHORITY non-empty: omit intermediate Authority line
#   FAKE_REQUIREMENT_TEXT      designated requirement reported
#   FAKE_NOTARY_HISTORY_RC     exit code of `notarytool history`
#   FAKE_NOTARY_STATUS         status `notarytool submit` reports
#   FAKE_NOTARY_SUBMIT_RC      exit code of `notarytool submit`
#   FAKE_STAPLE_RC             exit code of `stapler staple`
#   FAKE_SPCTL                 "rejected" or "override" (assessments disabled)
#
# No here-documents: the sandbox denies the temp files bash 3.2 backs them
# with.

set -euo pipefail

readonly G1_SHA256="7afc9d01a62f03a2de9637936d4afe68090d2de18d03f29c88cfb0b1ba63587f"
readonly G2_SHA256="f16cd3c54c7f83cea4bf1a3e6a0819c8aaa8e4a1528fd144715f350643d2df3a"

tool="$(basename "$0")"
state="${FAKE_STATE:?FAKE_STATE must name a directory}"

{
  printf '%s' "${tool}"
  for arg in "$@"; do
    printf ' %s' "${arg}"
  done
  printf '\n'
} >>"${state}/log"

read_plist_key() {
  python3 -c '
import plistlib, sys
with open(sys.argv[2], "rb") as handle:
    value = plistlib.load(handle)
for key in sys.argv[1].split("."):
    value = value[int(key)] if isinstance(value, list) else value[key]
sys.stdout.write(str(value) + "\n")
' "$1" "$2"
}

# Where the signature of <target> is recorded.
signature_file() {
  local target="$1"
  if [[ -d "${target}" ]]; then
    printf '%s' "${target}/Contents/_CodeSignature/fakesig"
  else
    printf '%s' "${target}.fakesig"
  fi
}

signature_value() {
  local file="$1" key="$2" line
  while IFS= read -r line; do
    if [[ "${line}" == "${key}="* ]]; then
      printf '%s' "${line#"${key}="}"
      return 0
    fi
  done <"${file}"
  return 0
}

# A digest over the signature of every file inside a bundle (the bundle's own
# record is named differently, so it is not part of it). Recorded when the
# bundle is sealed and compared on verify, so signing something after the
# bundle (the wrong order) is caught the way a real seal catches it.
nested_seal() {
  local bundle="$1" file
  while IFS= read -r file; do
    printf '%s\n' "${file#"${bundle}"/}"
    cat "${file}"
  done < <(find "${bundle}" -type f -name '*.fakesig' | LC_ALL=C sort) | shasum | cut -d' ' -f1
}

knob_applies() {
  local target="$1"
  [[ "${target}" == *"${FAKE_KNOB_MATCH:-}" ]]
}

# Resolve a search-list path that may carry a simulated /private prefix on a
# non-macOS test runner.
resolve_keychain_path() {
  local candidate="$1"
  if [[ ! -f "${candidate}" && "${candidate}" == /private/* && -f "${candidate#/private}" ]]; then
    printf '%s' "${candidate#/private}"
    return 0
  fi
  printf '%s' "${candidate}"
}

# Whether <path> is a keychain `security create-keychain` made.
created_keychain() {
  local resolved
  resolved="$(resolve_keychain_path "${1:-}")"
  [[ -n "${resolved}" && -f "${resolved}" && -f "${state}/created-keychains" ]] &&
    grep -qxF -- "${resolved}" "${state}/created-keychains"
}

keychain_has() {
  grep -qxF -- "$2" "$1"
}

keychain_password_is() {
  keychain_has "$1" "password $2"
}

on_search_list() {
  [[ -f "${state}/search-list" ]] || return 1
  grep -qxF -- "$1" "${state}/search-list" || grep -qxF -- "/private$1" "${state}/search-list"
}

# Unpack a `record<TAB>key=val...` line into REC_* globals.
REC_SHA1=""
REC_SHA256=""
REC_CN=""
REC_OU=""
REC_O=""
REC_C=""
REC_ISSUER_TAG=""
REC_ISSUER_CN=""
REC_ISSUER_OU=""
REC_ISSUER_O=""
REC_ISSUER_C=""
REC_NOT_BEFORE=""
REC_NOT_AFTER=""
REC_STATUS=""
REC_HAS_KEY=""
REC_CA_GEN=""

load_record_line() {
  local rest="${1#record	}" field
  REC_SHA1=""
  REC_SHA256=""
  REC_CN=""
  REC_OU=""
  REC_O=""
  REC_C=""
  REC_ISSUER_TAG=""
  REC_ISSUER_CN=""
  REC_ISSUER_OU=""
  REC_ISSUER_O=""
  REC_ISSUER_C=""
  REC_NOT_BEFORE=""
  REC_NOT_AFTER=""
  REC_STATUS="valid"
  REC_HAS_KEY="yes"
  REC_CA_GEN=""
  while [[ -n "${rest}" ]]; do
    if [[ "${rest}" == *$'\t'* ]]; then
      field="${rest%%$'\t'*}"
      rest="${rest#*$'\t'}"
    else
      field="${rest}"
      rest=""
    fi
    case "${field}" in
      sha1=*) REC_SHA1="${field#sha1=}" ;;
      sha256=*) REC_SHA256="${field#sha256=}" ;;
      cn=*) REC_CN="${field#cn=}" ;;
      ou=*) REC_OU="${field#ou=}" ;;
      o=*) REC_O="${field#o=}" ;;
      c=*) REC_C="${field#c=}" ;;
      issuer_tag=*) REC_ISSUER_TAG="${field#issuer_tag=}" ;;
      issuer_cn=*) REC_ISSUER_CN="${field#issuer_cn=}" ;;
      issuer_ou=*) REC_ISSUER_OU="${field#issuer_ou=}" ;;
      issuer_o=*) REC_ISSUER_O="${field#issuer_o=}" ;;
      issuer_c=*) REC_ISSUER_C="${field#issuer_c=}" ;;
      not_before=*) REC_NOT_BEFORE="${field#not_before=}" ;;
      not_after=*) REC_NOT_AFTER="${field#not_after=}" ;;
      status=*) REC_STATUS="${field#status=}" ;;
      has_key=*) REC_HAS_KEY="${field#has_key=}" ;;
      ca_gen=*) REC_CA_GEN="${field#ca_gen=}" ;;
    esac
  done
}

# Build one `record<TAB>...` line from an entry spec:
#   intermediate g1|g2
#   [cert-only ]<40-hex> <name>[<TAB>issuer=...<TAB>status=...<TAB>not_before=...<TAB>not_after=...]
format_record_spec() {
  local spec="$1"
  if [[ "${spec}" == "intermediate g1" ]]; then
    printf 'record\tsha1=3B166C3B7DC4B751C9FE2AFAB9135641E388E186\tsha256=%s\tcn=Developer ID Certification Authority\tou=Apple Certification Authority\to=Apple Inc.\tc=US\tissuer_tag=apple_root\tissuer_cn=Apple Root CA\tissuer_ou=Apple Certification Authority\tissuer_o=Apple Inc.\tissuer_c=US\tnot_before=Feb  1 22:12:15 2012 GMT\tnot_after=Feb  1 22:12:15 2027 GMT\tstatus=valid\thas_key=no\tca_gen=g1\n' "${G1_SHA256}"
    return 0
  fi
  if [[ "${spec}" == "intermediate g2" ]]; then
    printf 'record\tsha1=5B45F61068B29FCC8FFFF1A7E99B78DA9E9C4635\tsha256=%s\tcn=Developer ID Certification Authority\tou=G2\to=Apple Inc.\tc=US\tissuer_tag=apple_root\tissuer_cn=Apple Root CA\tissuer_ou=Apple Certification Authority\tissuer_o=Apple Inc.\tissuer_c=US\tnot_before=Sep 22 18:55:10 2021 GMT\tnot_after=Sep 17 00:00:00 2031 GMT\tstatus=valid\thas_key=no\tca_gen=g2\n' "${G2_SHA256}"
    return 0
  fi

  local head opts=""
  if [[ "${spec}" == *$'\t'* ]]; then
    head="${spec%%$'\t'*}"
    opts="${spec#*$'\t'}"
  else
    head="${spec}"
  fi

  local has_key="yes"
  if [[ "${head}" == "cert-only "* ]]; then
    has_key="no"
    head="${head#cert-only }"
  fi
  local sha1="${head%% *}"
  local cn="${head#* }"
  sha1="$(printf '%s' "${sha1}" | tr 'a-f' 'A-F')"
  local sha256
  sha256="$(printf '%s000000000000000000000000' "${sha1}" | tr 'A-F' 'a-f')"

  local ou="Example"
  if [[ "${cn}" == *"("*")" ]]; then
    ou="${cn##*(}"
    ou="${ou%)}"
  fi

  local issuer_tag="wwdr"
  if [[ "${cn}" == "Developer ID Application: "* ]]; then
    issuer_tag="g2"
  fi
  local status="valid"
  local not_before="Dec  2 04:44:49 2026 GMT"
  local not_after="Jan  1 04:44:48 2028 GMT"
  local not_after_set=false

  local field
  while [[ -n "${opts}" ]]; do
    if [[ "${opts}" == *$'\t'* ]]; then
      field="${opts%%$'\t'*}"
      opts="${opts#*$'\t'}"
    else
      field="${opts}"
      opts=""
    fi
    case "${field}" in
      issuer=*) issuer_tag="${field#issuer=}" ;;
      status=*) status="${field#status=}" ;;
      not_before=*) not_before="${field#not_before=}" ;;
      not_after=*)
        not_after="${field#not_after=}"
        not_after_set=true
        ;;
    esac
  done
  if [[ "${status}" == "expired" ]] && ! "${not_after_set}"; then
    not_after="Jan  1 00:00:00 2025 GMT"
  fi

  local issuer_cn="" issuer_ou="" issuer_o="" issuer_c="US"
  case "${issuer_tag}" in
    g2)
      issuer_cn="Developer ID Certification Authority"
      issuer_ou="G2"
      issuer_o="Apple Inc."
      ;;
    g1)
      issuer_cn="Developer ID Certification Authority"
      issuer_ou="Apple Certification Authority"
      issuer_o="Apple Inc."
      ;;
    g3)
      issuer_cn="Developer ID Certification Authority"
      issuer_ou="G3"
      issuer_o="Apple Inc."
      ;;
    custom)
      issuer_cn="Custom Unrecognized CA"
      issuer_ou="Testing"
      issuer_o="Example Org"
      ;;
    wwdr3 | wwdr6)
      issuer_cn="Apple Worldwide Developer Relations Certification Authority"
      issuer_ou="G${issuer_tag#wwdr}"
      issuer_o="Apple Inc."
      ;;
    *)
      issuer_cn="Apple Worldwide Developer Relations Certification Authority"
      issuer_ou="G3"
      issuer_o="Apple Inc."
      ;;
  esac

  printf 'record\tsha1=%s\tsha256=%s\tcn=%s\tou=%s\to=Example Org\tc=US\tissuer_tag=%s\tissuer_cn=%s\tissuer_ou=%s\tissuer_o=%s\tissuer_c=%s\tnot_before=%s\tnot_after=%s\tstatus=%s\thas_key=%s\tca_gen=\n' \
    "${sha1}" "${sha256}" "${cn}" "${ou}" "${issuer_tag}" \
    "${issuer_cn}" "${issuer_ou}" "${issuer_o}" "${issuer_c}" \
    "${not_before}" "${not_after}" "${status}" "${has_key}"
}

# Whether an intermediate generation (g1, g2, ...) is available to SecTrust via
# pre-installed host intermediates or a keychain currently on the user search
# list.
intermediate_available() {
  local gen="$1"
  case "${gen}" in
    wwdr | apple_root | "") return 0 ;;
  esac
  if [[ -f "${state}/host-intermediates" ]] && grep -qxF -- "${gen}" "${state}/host-intermediates"; then
    return 0
  fi
  if [[ -f "${state}/search-list" ]]; then
    local entry resolved
    while IFS= read -r entry; do
      resolved="$(resolve_keychain_path "${entry}")"
      if [[ -f "${resolved}" ]] && grep -qF -- $'\tca_gen='"${gen}" "${resolved}"; then
        return 0
      fi
    done <"${state}/search-list"
  fi
  return 1
}

EVAL_IS_IDENTITY="no"
EVAL_VALID="no"
EVAL_CSSM=""
EVAL_VERIFY_TAG=""

evaluate_current_record() {
  if [[ "${REC_HAS_KEY}" != "yes" || -n "${REC_CA_GEN}" || "${REC_STATUS}" == "wrong_eku" ]]; then
    EVAL_IS_IDENTITY="no"
  else
    EVAL_IS_IDENTITY="yes"
  fi

  case "${REC_STATUS}" in
    revoked)
      EVAL_VALID="no"
      EVAL_CSSM="CSSMERR_TP_CERT_REVOKED"
      EVAL_VERIFY_TAG="[Revocation]"
      return 0
      ;;
    not_valid_yet)
      EVAL_VALID="no"
      EVAL_CSSM="CSSMERR_TP_CERT_NOT_VALID_YET"
      EVAL_VERIFY_TAG="[TemporalValidity]"
      return 0
      ;;
    expired)
      EVAL_VALID="no"
      EVAL_CSSM="CSSMERR_TP_CERT_EXPIRED"
      EVAL_VERIFY_TAG="[TemporalValidity]"
      return 0
      ;;
    wrong_eku)
      EVAL_VALID="no"
      EVAL_CSSM="CSSMERR_TP_NOT_TRUSTED"
      EVAL_VERIFY_TAG="[ExtendedKeyUsage]"
      return 0
      ;;
    untrusted_root)
      EVAL_VALID="no"
      EVAL_CSSM="CSSMERR_TP_INVALID_ANCHOR_CERT"
      EVAL_VERIFY_TAG="[AnchorTrusted]"
      return 0
      ;;
  esac

  if ! intermediate_available "${REC_ISSUER_TAG}"; then
    EVAL_VALID="no"
    EVAL_CSSM="CSSMERR_TP_NOT_TRUSTED"
    EVAL_VERIFY_TAG="[MissingIntermediate]"
    return 0
  fi

  EVAL_VALID="yes"
  EVAL_CSSM=""
  EVAL_VERIFY_TAG=""
}

# Print `security find-identity [-v] -p codesigning` output from a file holding
# `record<TAB>...` lines.
print_records_identities() {
  local records_file="$1" valid_only="$2" line
  local all_count=0 valid_count=0
  local all_lines=() valid_lines=()
  if [[ -f "${records_file}" ]]; then
    while IFS= read -r line; do
      [[ "${line}" == $'record\t'* ]] || continue
      load_record_line "${line}"
      evaluate_current_record
      [[ "${EVAL_IS_IDENTITY}" == "yes" ]] || continue
      all_count=$((all_count + 1))
      if [[ "${EVAL_VALID}" == "yes" ]]; then
        valid_count=$((valid_count + 1))
        all_lines+=("  ${all_count}) ${REC_SHA1} \"${REC_CN}\"")
        valid_lines+=("  ${valid_count}) ${REC_SHA1} \"${REC_CN}\"")
      else
        all_lines+=("  ${all_count}) ${REC_SHA1} \"${REC_CN}\" (${EVAL_CSSM})")
      fi
    done <"${records_file}"
  fi

  if [[ "${valid_only}" == "true" ]]; then
    for line in ${valid_lines[@]+"${valid_lines[@]}"}; do
      printf '%s\n' "${line}"
    done
    printf '     %d valid identities found\n' "${valid_count}"
  else
    printf 'Policy: Code Signing\n  Matching identities\n'
    for line in ${all_lines[@]+"${all_lines[@]}"}; do
      printf '%s\n' "${line}"
    done
    printf '     %d identities found\n\n  Valid identities only\n' "${all_count}"
    for line in ${valid_lines[@]+"${valid_lines[@]}"}; do
      printf '%s\n' "${line}"
    done
    printf '     %d valid identities found\n' "${valid_count}"
  fi
}

# Print PEM blocks for every certificate record in <records_file>.
print_records_pem() {
  local records_file="$1" line
  [[ -f "${records_file}" ]] || return 0
  while IFS= read -r line; do
    [[ "${line}" == $'record\t'* ]] || continue
    load_record_line "${line}"
    printf '%s\n' \
      "-----BEGIN CERTIFICATE-----" \
      "sha1=${REC_SHA1}" \
      "sha256=${REC_SHA256}" \
      "cn=${REC_CN}" \
      "ou=${REC_OU}" \
      "o=${REC_O}" \
      "c=${REC_C}" \
      "issuer_tag=${REC_ISSUER_TAG}" \
      "issuer_cn=${REC_ISSUER_CN}" \
      "issuer_ou=${REC_ISSUER_OU}" \
      "issuer_o=${REC_ISSUER_O}" \
      "issuer_c=${REC_ISSUER_C}" \
      "not_before=${REC_NOT_BEFORE}" \
      "not_after=${REC_NOT_AFTER}" \
      "status=${REC_STATUS}" \
      "-----END CERTIFICATE-----"
  done <"${records_file}"
}

colon_hex() {
  local hex="$1" out="" i=0
  while [[ "${i}" -lt "${#hex}" ]]; do
    if [[ -n "${out}" ]]; then
      out="${out}:${hex:i:2}"
    else
      out="${hex:i:2}"
    fi
    i=$((i + 2))
  done
  printf '%s' "${out}"
}

load_pem_file() {
  local pem_file="$1" line
  REC_SHA1=""
  REC_SHA256=""
  REC_CN=""
  REC_OU=""
  REC_O=""
  REC_C=""
  REC_ISSUER_TAG=""
  REC_ISSUER_CN=""
  REC_ISSUER_OU=""
  REC_ISSUER_O=""
  REC_ISSUER_C=""
  REC_NOT_BEFORE=""
  REC_NOT_AFTER=""
  REC_STATUS="valid"
  REC_HAS_KEY="yes"
  REC_CA_GEN=""
  while IFS= read -r line; do
    case "${line}" in
      sha1=*) REC_SHA1="${line#sha1=}" ;;
      sha256=*) REC_SHA256="${line#sha256=}" ;;
      cn=*) REC_CN="${line#cn=}" ;;
      ou=*) REC_OU="${line#ou=}" ;;
      o=*) REC_O="${line#o=}" ;;
      c=*) REC_C="${line#c=}" ;;
      issuer_tag=*) REC_ISSUER_TAG="${line#issuer_tag=}" ;;
      issuer_cn=*) REC_ISSUER_CN="${line#issuer_cn=}" ;;
      issuer_ou=*) REC_ISSUER_OU="${line#issuer_ou=}" ;;
      issuer_o=*) REC_ISSUER_O="${line#issuer_o=}" ;;
      issuer_c=*) REC_ISSUER_C="${line#issuer_c=}" ;;
      not_before=*) REC_NOT_BEFORE="${line#not_before=}" ;;
      not_after=*) REC_NOT_AFTER="${line#not_after=}" ;;
      status=*) REC_STATUS="${line#status=}" ;;
    esac
  done <"${pem_file}"
  [[ -n "${REC_SHA1}" ]]
}

fake_codesign() {
  local mode="" identity="" identifier="" options="" timestamp="absent" entitlements="" target="" keychain=""
  while [[ $# -gt 0 ]]; do
    case "$1" in
      -s | --sign)
        mode="sign"
        identity="$2"
        shift
        ;;
      --requirements | -R)
        [[ "${2:-}" == =* ]] || {
          echo "fake codesign: requirement source must start with =" >&2
          exit 2
        }
        shift
        ;;
      --identifier)
        identifier="$2"
        shift
        ;;
      --options)
        options="$2"
        shift
        ;;
      --entitlements)
        entitlements="$2"
        shift
        ;;
      --keychain)
        keychain="$2"
        shift
        ;;
      --timestamp) timestamp="secure" ;;
      --timestamp=none) timestamp="none" ;;
      --verify) mode="verify" ;;
      -d) [[ -n "${mode}" ]] || mode="display" ;;
      -r-) mode="requirement" ;;
      -*) ;;
      *) target="$1" ;;
    esac
    shift
  done
  [[ -n "${target}" ]] || {
    echo "fake codesign: no target" >&2
    exit 2
  }
  local sig
  sig="$(signature_file "${target}")"

  case "${mode}" in
    sign)
      if [[ -n "${FAKE_CODESIGN_HANG:-}" ]]; then
        exec sleep 30
      fi
      if [[ -n "${FAKE_CODESIGN_FAIL_MATCH:-}" && "${target}" == *"${FAKE_CODESIGN_FAIL_MATCH}" ]]; then
        echo "${target}: errSecInternalComponent" >&2
        exit 1
      fi
      local name="" line identities="${state}/identities"
      if created_keychain "${keychain}"; then
        local resolved_kc
        resolved_kc="$(resolve_keychain_path "${keychain}")"
        # A key in a keychain that is locked, off the search list, or not
        # authorized for codesign cannot be used by an unattended job.
        if ! keychain_has "${resolved_kc}" "unlocked" ||
          ! keychain_has "${resolved_kc}" "trusted-app /usr/bin/codesign" ||
          ! grep -q '^partition .*codesign:' "${resolved_kc}" ||
          ! on_search_list "${resolved_kc}"; then
          echo "${target}: errSecInternalComponent" >&2
          exit 1
        fi
        identities="${state}/keychain-identities.$$"
        print_records_identities "${resolved_kc}" true >"${identities}"
      elif [[ -f "${state}/records" ]]; then
        identities="${state}/keychain-identities.$$"
        print_records_identities "${state}/records" true >"${identities}"
      fi
      if [[ "${identity}" != "-" ]]; then
        while IFS= read -r line; do
          if [[ "${line}" == *" ${identity} \""* || "${line}" == *"\"${identity}\""* ]]; then
            name="${line#*\"}"
            name="${name%\"*}"
            break
          fi
        done <"${identities}"
        if [[ "${identities}" != "${state}/identities" ]]; then
          rm -f "${identities}"
        fi
        if [[ -z "${name}" ]]; then
          echo "${identity}: no identity found" >&2
          exit 1
        fi
      fi
      if [[ -z "${identifier}" ]]; then
        if [[ -d "${target}" ]]; then
          local info_plist="${target}/Contents/Info.plist"
          [[ -f "${info_plist}" ]] || info_plist="${target}/Info.plist"
          identifier="$(read_plist_key CFBundleIdentifier "${info_plist}")"
        else
          identifier="$(basename "${target}")"
        fi
      fi
      local team="${name##*(}"
      team="${team%)}"
      local runtime="no"
      if [[ "${options}" == *runtime* ]]; then
        runtime="yes"
      fi
      mkdir -p "$(dirname "${sig}")"
      local seal=""
      if [[ -d "${target}" ]]; then
        seal="$(nested_seal "${target}")"
      fi
      printf '%s\n' \
        "identity=${identity}" \
        "name=${name}" \
        "team=${team}" \
        "identifier=${identifier}" \
        "runtime=${runtime}" \
        "timestamp=${timestamp}" \
        "entitlements=${entitlements}" \
        "seal=${seal}" >"${sig}"
      ;;
    display | requirement)
      if [[ "${entitlements}" == ':-' ]]; then
        cat "$(signature_value "${sig}" entitlements)"
        return 0
      fi
      local signed_identity="-" signed_name="" team="" id runtime="no" stamp="absent"
      id="$(basename "${target}")"
      if [[ -f "${sig}" ]]; then
        signed_identity="$(signature_value "${sig}" identity)"
        signed_name="$(signature_value "${sig}" name)"
        team="$(signature_value "${sig}" team)"
        id="$(signature_value "${sig}" identifier)"
        runtime="$(signature_value "${sig}" runtime)"
        stamp="$(signature_value "${sig}" timestamp)"
      fi
      local flags
      case "${signed_identity}/${runtime}" in
        -/yes) flags="0x10002(adhoc,runtime)" ;;
        -/*) flags="0x2(adhoc)" ;;
        */yes) flags="0x10000(runtime)" ;;
        *) flags="0x0(none)" ;;
      esac
      local requirement
      if [[ "${signed_identity}" == "-" ]]; then
        requirement="# designated => cdhash H\"0123456789abcdef0123456789abcdef01234567\""
      else
        local shown_team="${team}"
        # codesign quotes a value only when it has to, e.g. a leading digit.
        if [[ "${team}" == [0-9]* ]]; then
          shown_team="\"${team}\""
        fi
        requirement="designated => identifier \"${id}\" and anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] /* exists */ and certificate leaf[field.1.2.840.113635.100.6.1.13] /* exists */ and certificate leaf[subject.OU] = ${shown_team}"
      fi
      if knob_applies "${target}"; then
        team="${FAKE_DISPLAY_TEAM:-${team}}"
        flags="${FAKE_DISPLAY_FLAGS:-${flags}}"
        if [[ -n "${FAKE_DISPLAY_NO_TIMESTAMP:-}" ]]; then
          stamp="absent"
        fi
        if [[ -n "${FAKE_REQUIREMENT_TEXT:-}" ]]; then
          requirement="designated => ${FAKE_REQUIREMENT_TEXT}"
        fi
      fi
      if [[ "${mode}" == "requirement" ]]; then
        echo "Executable=${target}" >&2
        printf '%s\n' "${requirement}"
        exit 0
      fi
      {
        echo "Executable=${target}"
        echo "Identifier=${id}"
        echo "CodeDirectory v=20500 size=1024 flags=${flags} hashes=21+7 location=embedded"
        if [[ "${signed_identity}" == "-" ]]; then
          echo "Signature=adhoc"
          echo "TeamIdentifier=not set"
        else
          echo "Authority=${signed_name}"
          if [[ -z "${FAKE_OMIT_INTERMEDIATE_AUTHORITY:-}" ]]; then
            if [[ "${signed_name}" == "Apple Distribution: "* ]]; then
              echo "Authority=Apple Worldwide Developer Relations Certification Authority"
            else
              echo "Authority=Developer ID Certification Authority"
            fi
          fi
          echo "Authority=Apple Root CA"
          if [[ "${stamp}" == "secure" ]]; then
            echo "Timestamp=1 Dec 2026 at 09:00:00"
          else
            echo "Signed Time=1 Dec 2026 at 09:00:00"
          fi
          echo "TeamIdentifier=${team}"
        fi
      } >&2
      ;;
    verify)
      if [[ ! -f "${sig}" ]]; then
        echo "${target}: code object is not signed at all" >&2
        exit 1
      fi
      if [[ -d "${target}" ]]; then
        local sealed now
        sealed="$(signature_value "${sig}" seal)"
        now="$(nested_seal "${target}")"
        if [[ "${sealed}" != "${now}" ]]; then
          echo "${target}: a sealed resource is missing or invalid" >&2
          exit 1
        fi
      fi
      if [[ "${FAKE_CODESIGN_VERIFY_RC:-0}" -ne 0 ]]; then
        echo "${target}: invalid signature (code or signature have been modified)" >&2
        exit "${FAKE_CODESIGN_VERIFY_RC}"
      fi
      echo "${target}: valid on disk" >&2
      echo "${target}: satisfies its Designated Requirement" >&2
      ;;
    *)
      echo "fake codesign: unsupported invocation" >&2
      exit 2
      ;;
  esac
}

# Print the search list the way `security list-keychains` does.
print_search_list() {
  local line
  [[ -f "${state}/search-list" ]] || return 0
  while IFS= read -r line; do
    printf '    "%s"\n' "${line}"
  done <"${state}/search-list"
}

fake_security() {
  local action="${1:-}"
  shift || true
  local last=""
  if [[ $# -gt 0 ]]; then
    last="${!#}"
  fi
  case "${action}" in
    cms)
      cat "${last}"
      ;;
    find-identity)
      local valid_only=false target_kc=""
      while [[ $# -gt 0 ]]; do
        case "$1" in
          -v) valid_only=true ;;
          -p) shift ;;
          -*) ;;
          *) target_kc="$1" ;;
        esac
        shift
      done
      if [[ "${FAKE_FIND_IDENTITY_RC:-0}" -ne 0 ]]; then
        exit "${FAKE_FIND_IDENTITY_RC}"
      fi
      if created_keychain "${target_kc}"; then
        print_records_identities "$(resolve_keychain_path "${target_kc}")" "${valid_only}"
      elif [[ -f "${state}/records" ]]; then
        print_records_identities "${state}/records" "${valid_only}"
      elif "${valid_only}"; then
        cat "${state}/identities"
      else
        printf 'Policy: Code Signing\n  Matching identities\n'
        if [[ -f "${state}/identities" ]]; then
          sed 's/ valid identities found$/ identities found/' "${state}/identities"
          printf '\n  Valid identities only\n'
          cat "${state}/identities"
        else
          printf '     0 identities found\n\n  Valid identities only\n     0 valid identities found\n'
        fi
      fi
      exit 0
      ;;
    find-certificate)
      local target_kc=""
      while [[ $# -gt 0 ]]; do
        case "$1" in
          -a | -p) ;;
          -c) shift ;;
          -*) ;;
          *) target_kc="$1" ;;
        esac
        shift
      done
      if created_keychain "${target_kc}"; then
        print_records_pem "$(resolve_keychain_path "${target_kc}")"
      elif [[ -f "${state}/records" ]]; then
        print_records_pem "${state}/records"
      fi
      exit 0
      ;;
    add-certificates)
      if [[ "${FAKE_ADD_CERTIFICATES_RC:-0}" -ne 0 ]]; then
        exit "${FAKE_ADD_CERTIFICATES_RC}"
      fi
      local keychain="" certs=()
      while [[ $# -gt 0 ]]; do
        case "$1" in
          -k)
            keychain="$2"
            shift
            ;;
          -*)
            echo "fake security: unsupported add-certificates option $1" >&2
            exit 2
            ;;
          *) certs+=("$1") ;;
        esac
        shift
      done
      if ! created_keychain "${keychain}" || [[ "${#certs[@]}" -eq 0 ]]; then
        echo "fake security: add-certificates needs -k <created keychain> and at least one cert" >&2
        exit 2
      fi
      local resolved_kc cer actual_sha256
      resolved_kc="$(resolve_keychain_path "${keychain}")"
      for cer in "${certs[@]}"; do
        [[ -f "${cer}" ]] || {
          echo "security: ${cer}: No such file or directory" >&2
          exit 1
        }
        actual_sha256="$(shasum -a 256 "${cer}" | cut -d' ' -f1 | tr 'A-F' 'a-f')"
        if grep -qF -- $'\tsha256='"${actual_sha256}"$'\t' "${resolved_kc}"; then
          echo "security: ${cer}: already in ${resolved_kc}" >&2
          exit 1
        fi
        case "${actual_sha256}" in
          dcf21878c77f4198e4b4614f03d696d89c66c66008d4244e1b99161aac91601f | bdd4ed6e74691f0c2bfd01be0296197af1379e0418e2d300efa9c3bef642ca30)
            local generation=wwdr3
            [[ ${cer} != *G6.cer ]] || generation=wwdr6
            printf 'record\tsha1=%s\tsha256=%s\tcn=Apple Worldwide Developer Relations Certification Authority\tou=%s\tissuer_tag=apple_root\tstatus=valid\thas_key=no\tca_gen=%s\n' "${actual_sha256:0:40}" "${actual_sha256}" "${generation#wwdr}" "${generation}" >>"${resolved_kc}"
            ;;
          "${G2_SHA256}") format_record_spec "intermediate g2" >>"${resolved_kc}" ;;
          "${G1_SHA256}") format_record_spec "intermediate g1" >>"${resolved_kc}" ;;
          *)
            echo "fake security: unrecognized intermediate certificate ${cer} (${actual_sha256})" >&2
            exit 1
            ;;
        esac
      done
      exit 0
      ;;
    verify-cert)
      local cert_file=""
      while [[ $# -gt 0 ]]; do
        case "$1" in
          -c)
            cert_file="$2"
            shift
            ;;
          -p | -k | -d | -R) shift ;;
          -L | -v | -q | -N) ;;
          *)
            echo "fake security: unsupported verify-cert option $1" >&2
            exit 2
            ;;
        esac
        shift
      done
      [[ -f "${cert_file}" ]] || exit 2
      load_pem_file "${cert_file}" || exit 2
      evaluate_current_record
      if [[ "${EVAL_VALID}" == "yes" ]]; then
        echo "...certificate verification successful."
        exit 0
      fi
      echo "Certificate errors"
      echo " 0: ${REC_CN}"
      echo "    Verification failed ${EVAL_VERIFY_TAG}"
      echo "Cert Verify Result: ${EVAL_CSSM}" >&2
      exit 1
      ;;
    unlock-keychain)
      if created_keychain "${last}"; then
        local resolved_kc
        resolved_kc="$(resolve_keychain_path "${last}")"
        if [[ "${1:-}" != "-p" ]] || ! keychain_password_is "${resolved_kc}" "${2:-}"; then
          echo "security: SecKeychainUnlock ${last}: The user name or passphrase you entered is not correct." >&2
          exit 51
        fi
        echo "unlocked" >>"${resolved_kc}"
        exit 0
      fi
      exit "${FAKE_UNLOCK_RC:-0}"
      ;;
    create-keychain)
      if [[ "${FAKE_CREATE_KEYCHAIN_RC:-0}" -ne 0 ]]; then
        echo "security: SecKeychainCreate ${last}: UNIX[Permission denied]" >&2
        exit "${FAKE_CREATE_KEYCHAIN_RC}"
      fi
      if [[ "${1:-}" != "-p" || -z "${2:-}" || -e "${last}" ]]; then
        echo "fake security: create-keychain needs -p <password> and a new path" >&2
        exit 2
      fi
      printf '%s\n' "password $2" >"${last}"
      printf '%s\n' "${last}" >>"${state}/created-keychains"
      ;;
    set-keychain-settings)
      created_keychain "${last}" || exit 50
      local resolved_kc settings="" arg
      resolved_kc="$(resolve_keychain_path "${last}")"
      for arg in "$@"; do
        if [[ "${arg}" != "${last}" ]]; then
          settings="${settings} ${arg}"
        fi
      done
      printf '%s\n' "settings${settings}" >>"${resolved_kc}"
      ;;
    import)
      local p12="${1:-}" keychain="" password="" trusted="" format=""
      shift || true
      while [[ $# -gt 0 ]]; do
        case "$1" in
          -k)
            keychain="$2"
            shift
            ;;
          -P)
            password="$2"
            shift
            ;;
          -T)
            trusted="$2"
            shift
            ;;
          -f)
            format="$2"
            shift
            ;;
          *)
            echo "fake security: unsupported import option $1" >&2
            exit 2
            ;;
        esac
        shift
      done
      if ! created_keychain "${keychain}" || [[ ! -f "${p12}" ]]; then
        echo "fake security: import needs a .p12 file and -k <created keychain>" >&2
        exit 2
      fi
      local resolved_kc
      resolved_kc="$(resolve_keychain_path "${keychain}")"
      # Record how the .p12 was held on disk, so a test can check it was
      # private and did not outlive the run.
      printf '%s\n' "${p12}" >"${state}/seen-p12-path"
      if [[ -n "$(find "${p12}" -maxdepth 0 -type f -perm 600)" &&
        -n "$(find "$(dirname "${p12}")" -maxdepth 0 -type d -perm 700)" ]]; then
        echo "private" >"${state}/seen-p12-mode"
      else
        echo "exposed" >"${state}/seen-p12-mode"
      fi
      local header=""
      IFS= read -r header <"${p12}" || true
      if [[ "${format}" != "pkcs12" || "${header}" != "fake-p12 "* ]]; then
        echo "security: SecKeychainItemImport: Unknown format in import." >&2
        exit 1
      fi
      if [[ "${header}" != "fake-p12 ${password}" ]]; then
        echo "security: SecKeychainItemImport: MAC verification failed during PKCS12 import (wrong password?)" >&2
        exit 1
      fi
      local line imported=0
      while IFS= read -r line; do
        if [[ "${line}" != "fake-p12 "* && -n "${line}" ]]; then
          format_record_spec "${line}" >>"${resolved_kc}"
          imported=$((imported + 1))
        fi
      done <"${p12}"
      if [[ -n "${trusted}" ]]; then
        printf '%s\n' "trusted-app ${trusted}" >>"${resolved_kc}"
      fi
      echo "${imported} item(s) imported."
      ;;
    set-key-partition-list)
      if [[ "${FAKE_PARTITION_LIST_RC:-0}" -ne 0 ]]; then
        echo "security: SecItemCopyMatching: The specified item could not be found in the keychain." >&2
        exit "${FAKE_PARTITION_LIST_RC}"
      fi
      local partitions="" password=""
      while [[ $# -gt 1 ]]; do
        case "$1" in
          -S)
            partitions="$2"
            shift
            ;;
          -k)
            password="$2"
            shift
            ;;
          -s) ;;
          *)
            echo "fake security: unsupported set-key-partition-list option $1" >&2
            exit 2
            ;;
        esac
        shift
      done
      local resolved_kc
      resolved_kc="$(resolve_keychain_path "${last}")"
      if ! created_keychain "${resolved_kc}" || ! keychain_password_is "${resolved_kc}" "${password}"; then
        echo "security: SecKeychainItemSetAccessWithPassword: The user name or passphrase you entered is not correct." >&2
        exit 1
      fi
      printf '%s\n' "partition ${partitions}" >>"${resolved_kc}"
      echo "keychain: \"${last}\""
      ;;
    list-keychains)
      if [[ "${FAKE_LIST_KEYCHAINS_RC:-0}" -ne 0 ]]; then
        exit "${FAKE_LIST_KEYCHAINS_RC}"
      fi
      if [[ "${1:-} ${2:-}" != "-d user" ]]; then
        echo "fake security: list-keychains is only supported with -d user" >&2
        exit 2
      fi
      shift 2
      if [[ $# -eq 0 ]]; then
        print_search_list
        exit 0
      fi
      if [[ "$1" != "-s" ]]; then
        echo "fake security: unsupported list-keychains option $1" >&2
        exit 2
      fi
      shift
      if [[ -n "${FAKE_IGNORE_LIST_KEYCHAINS_SET:-}" ]]; then
        exit 0
      fi
      : >"${state}/search-list.new"
      local entry
      for entry in "$@"; do
        if [[ -n "${FAKE_PRIVATE_VAR:-}" && "${entry}" != /private/* ]]; then
          entry="/private${entry}"
        fi
        printf '%s\n' "${entry}" >>"${state}/search-list.new"
      done
      mv -f "${state}/search-list.new" "${state}/search-list"
      ;;
    delete-keychain)
      local resolved_kc
      resolved_kc="$(resolve_keychain_path "${last}")"
      created_keychain "${resolved_kc}" || exit 50
      rm -f "${resolved_kc}"
      printf '%s\n' "${resolved_kc}" >>"${state}/deleted-keychains"
      if [[ -f "${state}/search-list" ]]; then
        grep -vxF -e "${resolved_kc}" -e "/private${resolved_kc}" "${state}/search-list" >"${state}/search-list.new" || true
        mv -f "${state}/search-list.new" "${state}/search-list"
      fi
      ;;
    *)
      echo "fake security: unsupported invocation" >&2
      exit 2
      ;;
  esac
}

fake_openssl() {
  if [[ "${1:-}" != "x509" ]]; then
    echo "fake openssl: unsupported subcommand ${1:-}" >&2
    exit 2
  fi
  shift
  local in_file="" want_fp=false digest="sha1" want_subj=false want_issuer=false want_dates=false checkend=""
  while [[ $# -gt 0 ]]; do
    case "$1" in
      -in)
        in_file="$2"
        shift
        ;;
      -noout) ;;
      -fingerprint) want_fp=true ;;
      -sha1) digest="sha1" ;;
      -sha256) digest="sha256" ;;
      -subject) want_subj=true ;;
      -issuer) want_issuer=true ;;
      -dates) want_dates=true ;;
      -nameopt) shift ;;
      -checkend)
        checkend="$2"
        shift
        ;;
      *)
        echo "fake openssl: unsupported x509 option $1" >&2
        exit 2
        ;;
    esac
    shift
  done
  [[ -f "${in_file}" ]] || exit 1
  load_pem_file "${in_file}" || exit 1
  if [[ -n "${checkend}" ]]; then
    if [[ "${REC_STATUS}" == "expired" ]]; then
      exit 1
    fi
    exit 0
  fi
  if "${want_fp}"; then
    if [[ "${digest}" == "sha256" ]]; then
      printf 'SHA256 Fingerprint=%s\n' "$(colon_hex "$(printf '%s' "${REC_SHA256}" | tr 'a-f' 'A-F')")"
    else
      printf 'SHA1 Fingerprint=%s\n' "$(colon_hex "${REC_SHA1}")"
    fi
  fi
  if "${want_subj}"; then
    printf 'subject= \n    C=%s\n    O=%s\n    OU=%s\n    CN=%s\n' \
      "${REC_C}" "${REC_O}" "${REC_OU}" "${REC_CN}"
  fi
  if "${want_issuer}"; then
    printf 'issuer= \n    C=%s\n    O=%s\n    OU=%s\n    CN=%s\n' \
      "${REC_ISSUER_C}" "${REC_ISSUER_O}" "${REC_ISSUER_OU}" "${REC_ISSUER_CN}"
  fi
  if "${want_dates}"; then
    printf 'notBefore=%s\nnotAfter=%s\n' "${REC_NOT_BEFORE}" "${REC_NOT_AFTER}"
  fi
}

fake_xcrun() {
  local family="${1:-}" action="${2:-}"
  shift 2 || true
  case "${family} ${action}" in
    "notarytool history" | "notarytool submit" | "notarytool log")
      local previous="" arg
      for arg in "$@"; do
        if [[ "${previous}" == "--key" && -f "${arg}" ]]; then
          cp "${arg}" "${state}/seen-notary-key"
          printf '%s\n' "${arg}" >"${state}/seen-notary-key-path"
          if [[ -n "$(find "${arg}" -maxdepth 0 -type f -perm 600)" &&
            -n "$(find "$(dirname "${arg}")" -maxdepth 0 -type d -perm 700)" ]]; then
            echo "private" >"${state}/seen-notary-key-mode"
          else
            echo "exposed" >"${state}/seen-notary-key-mode"
          fi
        fi
        previous="${arg}"
      done
      case "${action}" in
        history)
          if [[ "${FAKE_NOTARY_HISTORY_RC:-0}" -ne 0 ]]; then
            echo "Error: HTTP status code: 401. Invalid credentials." >&2
            exit "${FAKE_NOTARY_HISTORY_RC}"
          fi
          echo "No submission history."
          ;;
        submit)
          echo "Conducting pre-submission checks and initiating connection to the Apple notary service..." >&2
          printf '{"id":"2efe2717-52ef-43a5-96dc-0797e4ca1041","message":"Processing complete","status":"%s"}\n' \
            "${FAKE_NOTARY_STATUS:-Accepted}"
          exit "${FAKE_NOTARY_SUBMIT_RC:-0}"
          ;;
        log)
          echo '{"issues":[{"severity":"error","message":"fake notary issue: The signature of the binary is invalid."}]}'
          ;;
      esac
      ;;
    "stapler staple")
      local app="${1:?}"
      if [[ "${FAKE_STAPLE_RC:-0}" -ne 0 ]]; then
        echo "CloudKit query for ${app} failed" >&2
        exit "${FAKE_STAPLE_RC}"
      fi
      if [[ -d "${app}" ]]; then
        : >"${app}/Contents/fake-notarization-ticket"
      else
        : >"${app}.fake-notarization-ticket"
      fi
      echo "The staple and validate action worked!"
      ;;
    "stapler validate")
      local app="${1:?}"
      if [[ ! -f "${app}/Contents/fake-notarization-ticket" && ! -f "${app}.fake-notarization-ticket" ]]; then
        echo "${app} does not have a ticket stapled to it." >&2
        exit 65
      fi
      echo "The validate action worked!"
      ;;
    *)
      echo "fake xcrun: unsupported invocation" >&2
      exit 2
      ;;
  esac
}

fake_spctl() {
  local app=""
  for arg in "$@"; do
    app="${arg}"
  done
  case "${FAKE_SPCTL:-}" in
    rejected)
      echo "${app}: rejected" >&2
      echo "source=Unnotarized Developer ID" >&2
      exit 3
      ;;
    override)
      echo "${app}: accepted" >&2
      echo "override=security disabled" >&2
      exit 0
      ;;
  esac
  local sig="${app}/Contents/_CodeSignature/fakesig"
  if [[ -f "${sig}" && -f "${app}/Contents/fake-notarization-ticket" ]]; then
    echo "${app}: accepted" >&2
    echo "source=Notarized Developer ID" >&2
    echo "origin=$(signature_value "${sig}" name)" >&2
    exit 0
  fi
  echo "${app}: rejected" >&2
  exit 3
}

# A fake zip is a text file naming a stashed copy of the tree, which is all
# the callers need: it survives being moved, and extracting it gives back
# what went in, signatures included.
fake_ditto() {
  case "${1:-} ${2:-}" in
    "-c -k")
      shift 2
      local source="" zip="" stash arg
      for arg in "$@"; do
        case "${arg}" in
          --keepParent | --norsrc | --noextattr | --noqtn) ;;
          -*)
            echo "fake ditto: unsupported option ${arg}" >&2
            exit 2
            ;;
          *)
            if [[ -z "${source}" ]]; then
              source="${arg}"
            else
              zip="${arg}"
            fi
            ;;
        esac
      done
      if [[ -z "${source}" || -z "${zip}" ]]; then
        echo "fake ditto: -c -k needs a source and a zip" >&2
        exit 2
      fi
      mkdir -p "${state}/zips"
      stash="$(mktemp -d "${state}/zips/zip.XXXXXX")"
      cp -R "${source}" "${stash}/"
      printf '%s\n' "${stash}" >"${zip}"
      ;;
    "-x -k")
      local zip="${3:?}" destination="${4:?}" stash
      stash="$(cat "${zip}")"
      mkdir -p "${destination}"
      cp -R "${stash}/." "${destination}/"
      ;;
    *)
      echo "fake ditto: unsupported invocation" >&2
      exit 2
      ;;
  esac
}

fake_plutil() {
  if [[ "${1:-}" == "-replace" ]]; then
    python3 -c '
import plistlib, sys
path, key, value = sys.argv[1:]
with open(path, "rb") as source:
    data = plistlib.load(source)
data[key] = value
with open(path, "wb") as output:
    plistlib.dump(data, output)
' "${5}" "${2}" "${4}"
    return 0
  fi
  if [[ "${1:-}" == "-extract" && "${3:-}" == "raw" ]]; then
    local key="$2" plist=""
    for arg in "$@"; do
      plist="${arg}"
    done
    read_plist_key "${key}" "${plist}"
    return 0
  fi
  echo "fake plutil: unsupported invocation" >&2
  exit 2
}

# base64 [--decode]: standard input to standard output, like the system tool.
fake_base64() {
  local mode="encode"
  case "${1:-}" in
    "") ;;
    --decode | -d | -D) mode="decode" ;;
    *)
      echo "fake base64: unsupported invocation" >&2
      exit 2
      ;;
  esac
  python3 -c '
import base64, binascii, sys
data = sys.stdin.buffer.read()
if sys.argv[1] == "encode":
    sys.stdout.buffer.write(base64.b64encode(data) + b"\n")
else:
    try:
        sys.stdout.buffer.write(base64.b64decode(data, validate=True))
    except (binascii.Error, ValueError):
        sys.exit(1)
' "${mode}"
}

case "${tool}" in
  base64) fake_base64 "$@" ;;
  codesign) fake_codesign "$@" ;;
  openssl) fake_openssl "$@" ;;
  security) fake_security "$@" ;;
  xcrun) fake_xcrun "$@" ;;
  spctl) fake_spctl "$@" ;;
  ditto) fake_ditto "$@" ;;
  plutil) fake_plutil "$@" ;;
  *)
    echo "fake_apple_tools.sh: invoked under an unknown name '${tool}'" >&2
    exit 2
    ;;
esac
