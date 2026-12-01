#!/bin/bash
#
# Stand-ins for the Apple command line tools sign-boss-app.sh drives:
# codesign, security, xcrun (notarytool, stapler), spctl, ditto and plutil.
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
# Knobs (environment):
#   FAKE_FIND_IDENTITY_RC      exit code of `security find-identity`
#   FAKE_UNLOCK_RC             exit code of `security unlock-keychain`
#   FAKE_CODESIGN_HANG         non-empty: signing never returns
#   FAKE_CODESIGN_FAIL_MATCH   signing fails for targets ending in this
#   FAKE_CODESIGN_VERIFY_RC    exit code of `codesign --verify`
#   FAKE_KNOB_MATCH            limit the FAKE_DISPLAY_* and FAKE_REQUIREMENT_*
#                              knobs to targets ending in this (default: all)
#   FAKE_DISPLAY_TEAM          team reported for a signature
#   FAKE_DISPLAY_FLAGS         code directory flags reported, e.g. 0x0(none)
#   FAKE_DISPLAY_NO_TIMESTAMP  non-empty: report no secure timestamp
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
    value = plistlib.load(handle)[sys.argv[1]]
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

fake_codesign() {
  local mode="" identity="" identifier="" options="" timestamp="absent" entitlements="" target=""
  while [[ $# -gt 0 ]]; do
    case "$1" in
      -s)
        mode="sign"
        identity="$2"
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
      --keychain) shift ;;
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
      local name="" line
      if [[ "${identity}" != "-" ]]; then
        while IFS= read -r line; do
          if [[ "${line}" == *" ${identity} \""* || "${line}" == *"\"${identity}\""* ]]; then
            name="${line#*\"}"
            name="${name%\"*}"
            break
          fi
        done <"${state}/identities"
        if [[ -z "${name}" ]]; then
          echo "${identity}: no identity found" >&2
          exit 1
        fi
      fi
      if [[ -z "${identifier}" ]]; then
        if [[ -d "${target}" ]]; then
          identifier="$(read_plist_key CFBundleIdentifier "${target}/Contents/Info.plist")"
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
          echo "Authority=Developer ID Certification Authority"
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

fake_security() {
  case "${1:-}" in
    find-identity)
      cat "${state}/identities"
      exit "${FAKE_FIND_IDENTITY_RC:-0}"
      ;;
    unlock-keychain)
      exit "${FAKE_UNLOCK_RC:-0}"
      ;;
    *)
      echo "fake security: unsupported invocation" >&2
      exit 2
      ;;
  esac
}

fake_xcrun() {
  local family="${1:-}" action="${2:-}"
  shift 2 || true
  case "${family} ${action}" in
    "notarytool history" | "notarytool submit" | "notarytool log")
      # Record what the caller handed over as the API key, so a test can
      # check its content and that it was private, without it ever being on
      # a command line.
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

case "${tool}" in
  codesign) fake_codesign "$@" ;;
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
