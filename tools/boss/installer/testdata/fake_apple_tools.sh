#!/bin/bash
#
# Stand-ins for the Apple command line tools sign-boss-app.sh drives:
# codesign, security, xcrun (notarytool, stapler), spctl, ditto and plutil.
# It also stands in for base64, which the signer takes from the system and the
# test sandbox does not provide; that one does the real encoding and decoding.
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
# Keychains. ${FAKE_STATE}/identities is what `security find-identity` lists
# for the user's own keychains: the identities installed on the machine.
# ${FAKE_STATE}/search-list is the user keychain search list, one path per
# line. A keychain made with `security create-keychain` is a text file at the
# path it was given, holding its password, whether it is unlocked, the
# identities imported into it and who may use their keys; codesign will only
# sign from one that is unlocked, on the search list, and whose key codesign
# is allowed to use without asking. A fake .p12 is a text file: a first line
# "fake-p12 <password>", then one "<sha-1> <name>" line per identity.
#
# Knobs (environment):
#   FAKE_FIND_IDENTITY_RC      exit code of `security find-identity`
#   FAKE_UNLOCK_RC             exit code of `security unlock-keychain` for a
#                              keychain this tool did not create
#   FAKE_CREATE_KEYCHAIN_RC    exit code of `security create-keychain`
#   FAKE_PARTITION_LIST_RC     exit code of `security set-key-partition-list`
#   FAKE_LIST_KEYCHAINS_RC     exit code of `security list-keychains`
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

# Whether <path> is a keychain `security create-keychain` made.
created_keychain() {
  [[ -n "$1" && -f "$1" && -f "${state}/created-keychains" ]] &&
    grep -qxF -- "$1" "${state}/created-keychains"
}

keychain_has() {
  grep -qxF -- "$2" "$1"
}

keychain_password_is() {
  keychain_has "$1" "password $2"
}

# The identities in a created keychain, in `security find-identity` form.
keychain_identities() {
  local keychain="$1" count=0 line
  while IFS= read -r line; do
    if [[ "${line}" == "identity "* ]]; then
      line="${line#identity }"
      count=$((count + 1))
      printf '  %d) %s "%s"\n' "${count}" "${line%% *}" "${line#* }"
    fi
  done <"${keychain}"
  printf '     %d valid identities found\n' "${count}"
}

on_search_list() {
  [[ -f "${state}/search-list" ]] || return 1
  grep -qxF -- "$1" "${state}/search-list" || grep -qxF -- "/private$1" "${state}/search-list"
}

fake_codesign() {
  local mode="" identity="" identifier="" options="" timestamp="absent" entitlements="" target="" keychain=""
  while [[ $# -gt 0 ]]; do
    case "$1" in
      -s)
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
        # A key in a keychain that is locked, off the search list, or not
        # authorized for codesign cannot be used by an unattended job.
        if ! keychain_has "${keychain}" "unlocked" ||
          ! keychain_has "${keychain}" "trusted-app /usr/bin/codesign" ||
          ! grep -q '^partition .*codesign:' "${keychain}" ||
          ! on_search_list "${keychain}"; then
          echo "${target}: errSecInternalComponent" >&2
          exit 1
        fi
        identities="${state}/keychain-identities.$$"
        keychain_identities "${keychain}" >"${identities}"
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
  # The keychain a subcommand works on is its last argument.
  local last=""
  if [[ $# -gt 0 ]]; then
    last="${!#}"
  fi
  case "${action}" in
    find-identity)
      if created_keychain "${last}"; then
        keychain_identities "${last}"
      else
        cat "${state}/identities"
      fi
      exit "${FAKE_FIND_IDENTITY_RC:-0}"
      ;;
    unlock-keychain)
      if created_keychain "${last}"; then
        if [[ "${1:-}" != "-p" ]] || ! keychain_password_is "${last}" "${2:-}"; then
          echo "security: SecKeychainUnlock ${last}: The user name or passphrase you entered is not correct." >&2
          exit 51
        fi
        echo "unlocked" >>"${last}"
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
      # Everything before the keychain: -l, -u or -t <seconds> would make it
      # lock by itself.
      local settings="" arg
      for arg in "$@"; do
        if [[ "${arg}" != "${last}" ]]; then
          settings="${settings} ${arg}"
        fi
      done
      printf '%s\n' "settings${settings}" >>"${last}"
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
          printf '%s\n' "identity ${line}" >>"${keychain}"
          imported=$((imported + 1))
        fi
      done <"${p12}"
      if [[ -n "${trusted}" ]]; then
        printf '%s\n' "trusted-app ${trusted}" >>"${keychain}"
      fi
      echo "${imported} identity imported."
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
      if ! created_keychain "${last}" || ! keychain_password_is "${last}" "${password}"; then
        echo "security: SecKeychainItemSetAccessWithPassword: The user name or passphrase you entered is not correct." >&2
        exit 1
      fi
      printf '%s\n' "partition ${partitions}" >>"${last}"
      # The real tool prints the key's attributes here.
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
      created_keychain "${last}" || exit 50
      rm -f "${last}"
      printf '%s\n' "${last}" >>"${state}/deleted-keychains"
      if [[ -f "${state}/search-list" ]]; then
        grep -vxF -e "${last}" -e "/private${last}" "${state}/search-list" >"${state}/search-list.new" || true
        mv -f "${state}/search-list.new" "${state}/search-list"
      fi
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
