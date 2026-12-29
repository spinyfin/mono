#!/bin/bash
#
# Tests sign-boss-app.sh against stand-ins for the Apple tools
# (testdata/fake_apple_tools.sh), so no real keychain, certificate or notary
# service is involved.
#
# What is pinned here:
#   - a missing, ad-hoc, wrong-type, wrong-team, ambiguous or unusable signing
#     identity stops the run with a message naming the identity setting, and
#     nothing is signed: there is no ad-hoc or unsigned fallback;
#   - every Mach-O in the bundle is signed inside-out with the hardened runtime
#     and a secure timestamp by the one identity, and the bundle last;
#   - a signature that is not the stable Developer ID form is rejected;
#   - a release zip only appears once it is notarized, stapled and accepted by
#     Gatekeeper;
#   - an identity handed over as a .p12 is imported into a throwaway keychain
#     that only codesign may use, signs with no certificate installed on the
#     machine, and leaves no keychain, search-list entry or .p12 behind,
#     whether the run succeeds, fails or is cancelled;
#   - a missing or unreadable .p12, or a wrong password, stops the run before
#     anything is signed;
#   - the notary key, the .p12 and the passwords never reach the output.
#
# No here-documents: the sandbox denies the temp files bash 3.2 backs them
# with.

set -euo pipefail

workspace="${TEST_SRCDIR:?}/${TEST_WORKSPACE:?}"
installer="${workspace}/tools/boss/installer"
signer="${installer}/sign-boss-app.sh"
fake_tools="${installer}/testdata/fake_apple_tools.sh"
entitlements="${installer}/entitlements/app.entitlements"
root="${TEST_TMPDIR:?}/sign-boss-app"

# The identity a CI verification build compiles into the engine binaries, read
# from the file the build generates so the test cannot drift from the signer's
# copy of it.
placeholder_rs="${workspace}/${PLACEHOLDER_PROVENANCE_RS:?}"
if [[ ! -f "${placeholder_rs}" ]]; then
  echo "FAIL: missing test input ${placeholder_rs}" >&2
  exit 1
fi
placeholder_identity="$(sed -n 's/^pub const GIT_SHA: &str = "\(.*\)";$/\1/p' "${placeholder_rs}")"
if [[ -z "${placeholder_identity}" ]]; then
  echo "FAIL: no GIT_SHA in ${placeholder_rs}" >&2
  exit 1
fi

g1_cer="${installer}/certs/DeveloperIDCA.cer"
g2_cer="${installer}/certs/DeveloperIDG2CA.cer"

for required in "${signer}" "${fake_tools}" "${entitlements}" "${g1_cer}" "${g2_cer}"; do
  if [[ ! -f "${required}" ]]; then
    echo "FAIL: missing test input ${required}" >&2
    exit 1
  fi
done

# Verify the checked-in Apple Developer ID intermediate certificates are valid
# DER X.509 CA certificates issued by Apple Root CA and carrying Apple's
# Developer ID CA marker extension (1.2.840.113635.100.6.2.6).
python3 -c '
import sys

dev_id_ca_oid = b"\x06\x0a\x2a\x86\x48\x86\xf7\x63\x64\x06\x02\x06"
for path, ou in ((sys.argv[1], b"Apple Certification Authority"), (sys.argv[2], b"G2")):
    data = open(path, "rb").read()
    assert len(data) > 512 and data[0] == 0x30, f"{path}: not an ASN.1 DER sequence"
    assert b"Developer ID Certification Authority" in data, f"{path}: missing Developer ID CA subject"
    assert b"Apple Root CA" in data, f"{path}: missing Apple Root CA issuer"
    assert ou in data, f"{path}: missing expected OU {ou!r}"
    assert dev_id_ca_oid in data, f"{path}: missing Apple Developer ID CA OID 1.2.840.113635.100.6.2.6"
' "${g1_cer}" "${g2_cer}"

mkdir -p "${root}/bin"
for tool in codesign security xcrun spctl ditto plutil base64 openssl; do
  cp "${fake_tools}" "${root}/bin/${tool}"
  chmod +x "${root}/bin/${tool}"
done
export PATH="${root}/bin:${PATH}"

readonly BUNDLE_ID="dev.spinyfin.bossmacapp"
readonly TEAM_ID="ABCDE12345"
readonly GOOD_NAME="Developer ID Application: Example Org (${TEAM_ID})"
readonly GOOD_HASH="1A2B3C4D5E6F7A8B9C0D1A2B3C4D5E6F7A8B9C0D"
readonly OTHER_HASH="2222222222222222222222222222222222222222"
readonly KEY_BODY="NOT-A-REAL-KEY-BODY"
readonly KEYCHAIN_PASSWORD="not-a-real-keychain-password"
readonly P12_PASSWORD="not-a-real-p12-password"
# The file name the signer gives the keychain it imports an identity into.
readonly IMPORT_KEYCHAIN="boss-signing.keychain-db"
# Assembled from pieces so this file holds nothing shaped like a key.
readonly PEM_LABEL="PRIVATE KEY"
readonly PEM_FIRST="-----BEGIN ${PEM_LABEL}-----"
readonly PEM_LAST="-----END ${PEM_LABEL}-----"
# The form a secret store hands over: one line, "\n" where the newlines go.
readonly KEY_ONE_LINE="${PEM_FIRST}\\n${KEY_BODY}\\n${PEM_LAST}"

failures=0
case_count=0
case_name=""
case_dir=""
out=""
rc=0

fail() {
  failures=$((failures + 1))
  echo "FAIL [${case_name}]: $*" >&2
  if [[ -f "${out}" ]]; then
    echo "  ---- signer output ----" >&2
    sed 's/^/  | /' "${out}" >&2
  fi
  return 0
}

# set_identities "<hash> <name>"...: what the fake keychain holds.
set_identities() {
  local count=0 entry
  : >"${FAKE_STATE}/identities"
  for entry in "$@"; do
    count=$((count + 1))
    printf '  %d) %s "%s"\n' "${count}" "${entry%% *}" "${entry#* }" >>"${FAKE_STATE}/identities"
  done
  printf '     %d valid identities found\n' "${count}" >>"${FAKE_STATE}/identities"
}

# fake_p12 <password> "<hash> <name>"...: the base64 text of a stand-in .p12
# holding those identities, as it would sit in a secret store.
fake_p12() {
  local password="$1"
  shift
  {
    printf 'fake-p12 %s\n' "${password}"
    if [[ $# -gt 0 ]]; then
      printf '%s\n' "$@"
    fi
  } | base64 | tr -d '\n'
}

# Hand the signer the identity as a .p12, as the release pipeline does, on a
# machine with no certificate installed.
use_p12() {
  set_identities
  P12_BLOB="$(fake_p12 "${P12_PASSWORD}" "${GOOD_HASH} ${GOOD_NAME}")"
  export BOSS_DEVELOPER_ID_P12_BASE64="${P12_BLOB}"
  export BOSS_DEVELOPER_ID_P12_PASSWORD="${P12_PASSWORD}"
}

# Start a case from a fully working configuration; each case then breaks
# exactly the one thing it is about.
begin() {
  case_count=$((case_count + 1))
  case_name="$1"
  case_dir="${root}/case-${case_count}"
  mkdir -p "${case_dir}/state" "${case_dir}/tmp"
  : >"${case_dir}/state/log"
  out="${case_dir}/out"
  rc=0
  unset FAKE_FIND_IDENTITY_RC FAKE_UNLOCK_RC FAKE_CODESIGN_HANG FAKE_CODESIGN_FAIL_MATCH
  unset FAKE_CODESIGN_VERIFY_RC FAKE_KNOB_MATCH FAKE_DISPLAY_TEAM FAKE_DISPLAY_FLAGS
  unset FAKE_DISPLAY_NO_TIMESTAMP FAKE_REQUIREMENT_TEXT FAKE_NOTARY_HISTORY_RC
  unset FAKE_NOTARY_STATUS FAKE_NOTARY_SUBMIT_RC FAKE_STAPLE_RC FAKE_SPCTL
  unset BOSS_CODESIGN_KEYCHAIN BOSS_CODESIGN_KEYCHAIN_PASSWORD BOSS_NOTARY_TIMEOUT
  unset AC_KEYCHAIN_PROFILE
  unset BOSS_DEVELOPER_ID_P12_BASE64 BOSS_DEVELOPER_ID_P12_PASSWORD
  unset FAKE_CREATE_KEYCHAIN_RC FAKE_PARTITION_LIST_RC FAKE_LIST_KEYCHAINS_RC FAKE_PRIVATE_VAR
  unset FAKE_ADD_CERTIFICATES_RC FAKE_IGNORE_LIST_KEYCHAINS_SET FAKE_OMIT_INTERMEDIATE_AUTHORITY
  P12_BLOB=""
  # The user's own keychain search list, which every run must leave as it was.
  printf '%s\n' "${case_dir}/login.keychain-db" >"${case_dir}/state/search-list"
  cp "${case_dir}/state/search-list" "${case_dir}/search-list.before"
  export FAKE_STATE="${case_dir}/state"
  export TMPDIR="${case_dir}/tmp"
  export BOSS_DEVELOPER_ID_APPLICATION="${GOOD_NAME}"
  export BOSS_DEVELOPER_TEAM_ID="${TEAM_ID}"
  export BOSS_CODESIGN_PROBE_TIMEOUT_SECONDS=30
  export APP_STORE_CONNECT_KEY_ID="KEYID12345"
  export APP_STORE_CONNECT_ISSUER_ID="00000000-1111-2222-3333-444444444444"
  export APP_STORE_CONNECT_PRIVATE_KEY="${KEY_ONE_LINE}"
  set_identities \
    "${GOOD_HASH} ${GOOD_NAME}" \
    "${OTHER_HASH} Apple Distribution: Example Org (${TEAM_ID})"
}

# Run the signer, then check what must hold for every run whatever it did.
run_signer() {
  rc=0
  bash "${signer}" "$@" >"${out}" 2>&1 || rc=$?
  check_after_run
}

check_after_run() {
  if grep -qF -- "${P12_PASSWORD}" "${out}"; then
    fail "the .p12 password reached the output"
  fi
  if [[ -n "${P12_BLOB}" ]]; then
    if grep -qF -- "${P12_BLOB}" "${out}"; then
      fail "the .p12 reached the output"
    fi
    if grep -qF -- "${P12_BLOB}" "${FAKE_STATE}/log"; then
      fail "the .p12 was put on a command line"
    fi
  fi
  # An imported identity is gone again: its keychain, the keychain's place on
  # the search list, and the decoded .p12.
  local keychain keychain_password
  if [[ -f "${FAKE_STATE}/created-keychains" ]]; then
    while IFS= read -r keychain; do
      if [[ -e "${keychain}" ]]; then
        fail "the temporary keychain was left behind: ${keychain}"
      fi
      if ! grep -qxF -- "${keychain}" "${FAKE_STATE}/deleted-keychains" 2>/dev/null; then
        fail "the temporary keychain was not deleted with 'security delete-keychain'"
      fi
    done <"${FAKE_STATE}/created-keychains"
    # Its password is a fresh random one each run, never one of the settings.
    keychain_password="$(awk '$1 == "security" && $2 == "create-keychain" { print $4; exit }' "${FAKE_STATE}/log")"
    if [[ ! "${keychain_password}" =~ ^[0-9a-f]{48}$ ]]; then
      fail "the temporary keychain's password is not 24 random bytes"
    elif grep -qF -- "${keychain_password}" "${out}"; then
      fail "the temporary keychain's password reached the output"
    fi
  fi
  if [[ "$(cat "${FAKE_STATE}/search-list")" != "$(cat "${case_dir}/search-list.before")" ]]; then
    fail "the keychain search list was not put back: $(tr '\n' ' ' <"${FAKE_STATE}/search-list")"
  fi
  if [[ -f "${FAKE_STATE}/seen-p12-path" && -e "$(cat "${FAKE_STATE}/seen-p12-path")" ]]; then
    fail "the decoded .p12 was left on disk"
  fi
  if grep -qF -- "${KEY_BODY}" "${out}"; then
    fail "the notary private key reached the output"
  fi
  if grep -qF -- "${KEYCHAIN_PASSWORD}" "${out}"; then
    fail "the keychain password reached the output"
  fi
  if grep -qF -- "${KEY_BODY}" "${FAKE_STATE}/log"; then
    fail "the notary private key was put on a command line"
  fi
  if grep -qE '^codesign .* -s - ' "${FAKE_STATE}/log"; then
    fail "an ad-hoc signature was requested"
  fi
  if [[ -n "$(find "${TMPDIR}" -mindepth 1 -maxdepth 1)" ]]; then
    fail "scratch files were left behind in TMPDIR"
  fi
}

expect_rc() {
  if [[ "${rc}" -ne "$1" ]]; then
    fail "exit code ${rc}, expected $1"
  fi
}

expect_out() {
  grep -qF -- "$1" "${out}" || fail "output lacks: $1"
}

refute_out() {
  if grep -qF -- "$1" "${out}"; then
    fail "output unexpectedly has: $1"
  fi
}

expect_log() {
  grep -qF -- "$1" "${FAKE_STATE}/log" || fail "no tool was run with: $1"
}

refute_log() {
  if grep -qF -- "$1" "${FAKE_STATE}/log"; then
    fail "a tool was unexpectedly run with: $1"
  fi
}

# refute_tool <name>: that tool was never run, with any arguments.
refute_tool() {
  if grep -q "^$1 " "${FAKE_STATE}/log"; then
    fail "$1 was run"
  fi
}

# The number of tool invocations whose command line contains <text>.
log_count() {
  awk -v needle="$1" 'index($0, needle) { n++ } END { print n + 0 }' "${FAKE_STATE}/log"
}

# expect_order <text>...: the first invocation containing each text comes
# after the first invocation containing the one before it.
expect_order() {
  local previous=0 needle line
  for needle in "$@"; do
    line="$(awk -v needle="${needle}" 'index($0, needle) { print NR; exit }' "${FAKE_STATE}/log")"
    if [[ -z "${line}" ]]; then
      fail "no tool was run with: ${needle}"
      return 0
    fi
    if [[ "${line}" -le "${previous}" ]]; then
      fail "out of order: '${needle}' ran at step ${line}, not after step ${previous}"
      return 0
    fi
    previous="${line}"
  done
}

# The identity failure every caller relies on: loud, names the setting, says
# there is no fallback, and nothing that ships was signed.
expect_identity_failure() {
  expect_rc 1
  expect_out "ERROR: [sign-boss-app] No usable Developer ID Application signing identity: $1"
  expect_out "ad-hoc or unsigned fallback, so nothing was signed"
  expect_out "BOSS_DEVELOPER_ID_APPLICATION and BOSS_DEVELOPER_TEAM_ID"
  expect_out "tools/boss/docs/boss-app-signing.md"
  refute_log "--options runtime"
  refute_log "notarytool submit"
}

macho() {
  mkdir -p "$(dirname "$1")"
  printf '\xcf\xfa\xed\xfe%s\n' "$2" >"$1"
  chmod +x "$1"
}

# make_app <parent dir> [content flavour] [bundle id]: a Boss.app shaped like
# the real one, with stand-in Mach-O files (only the magic number matters).
make_app() {
  local app="$1/Boss.app" flavour="${2:-one}" bundle_id="${3:-${BUNDLE_ID}}"
  mkdir -p "${app}/Contents/MacOS" "${app}/Contents/Resources/bin"
  printf '%s\n' \
    '<?xml version="1.0" encoding="UTF-8"?>' \
    '<plist version="1.0"><dict>' \
    '<key>CFBundleIdentifier</key>' \
    "<string>${bundle_id}</string>" \
    '<key>CFBundleExecutable</key>' \
    '<string>Boss</string>' \
    '</dict></plist>' >"${app}/Contents/Info.plist"
  macho "${app}/Contents/MacOS/Boss" "main ${flavour}"
  macho "${app}/Contents/Resources/bin/engine" "engine ${flavour}"
  macho "${app}/Contents/Resources/bin/boss" "boss ${flavour}"
  macho "${app}/Contents/Resources/bin/bossctl" "bossctl ${flavour}"
  macho "${app}/Contents/Resources/bin/cube" "cube ${flavour}"
  macho "${app}/Contents/Resources/bin/libexec/helper tool" "helper ${flavour}"
  # A universal binary starts with a different magic number.
  printf '\xca\xfe\xba\xbe%s\n' "universal ${flavour}" >"${app}/Contents/Resources/universal-tool"
  printf '%s\n' '#!/bin/sh' 'echo wrapper' >"${app}/Contents/Resources/bin/wrapper.sh"
  printf '%s\n' "notes ${flavour}" >"${app}/Contents/Resources/notes.txt"
}

# make_zip <parent dir holding Boss.app> <zip>: uses the same stand-in ditto
# the signer will read it back with.
make_zip() {
  ditto -c -k --keepParent "$1/Boss.app" "$2"
}

expect_no_zip() {
  if [[ -e "$1" ]]; then
    fail "a release zip was written although the run failed: $1"
  fi
}

readonly STABLE_APP_REQUIREMENT="designated => identifier \"${BUNDLE_ID}\" and anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] /* exists */ and certificate leaf[field.1.2.840.113635.100.6.1.13] /* exists */ and certificate leaf[subject.OU] = ${TEAM_ID}"

# ── usage ────────────────────────────────────────────────────────────────────

begin "no subcommand is a usage error"
run_signer
expect_rc 2
expect_out "usage: sign-boss-app.sh preflight"

begin "an unknown subcommand is a usage error"
run_signer adhoc
expect_rc 2

begin "an unknown preflight flag is a usage error"
run_signer preflight --skip
expect_rc 2

# ── the signing identity must be present and right ───────────────────────────

begin "identity setting unset"
unset BOSS_DEVELOPER_ID_APPLICATION
run_signer preflight
expect_identity_failure "BOSS_DEVELOPER_ID_APPLICATION is not set."

begin "identity setting empty"
export BOSS_DEVELOPER_ID_APPLICATION=""
run_signer preflight
expect_identity_failure "BOSS_DEVELOPER_ID_APPLICATION is not set."

begin "identity setting asks for ad-hoc"
export BOSS_DEVELOPER_ID_APPLICATION="-"
run_signer preflight
expect_identity_failure "BOSS_DEVELOPER_ID_APPLICATION is '-'"
expect_out "Ad-hoc signing is refused."
refute_tool codesign

begin "team setting unset"
unset BOSS_DEVELOPER_TEAM_ID
run_signer preflight
expect_identity_failure "BOSS_DEVELOPER_TEAM_ID is not set."

begin "team setting malformed"
export BOSS_DEVELOPER_TEAM_ID="example-team"
run_signer preflight
expect_rc 1
expect_out "BOSS_DEVELOPER_TEAM_ID must be a 10-character Apple team id"
refute_tool codesign

begin "certificate not installed"
set_identities "${OTHER_HASH} Apple Distribution: Example Org (${TEAM_ID})"
run_signer preflight
expect_identity_failure "BOSS_DEVELOPER_ID_APPLICATION is '${GOOD_NAME}', but no valid code-signing identity in the keychain search list matches it (1 valid identities are visible to this user)."
refute_tool codesign

begin "keychain holds no identities at all"
set_identities
run_signer preflight
expect_identity_failure "BOSS_DEVELOPER_ID_APPLICATION is '${GOOD_NAME}', but no valid code-signing identity"
expect_out "(0 valid identities are visible to this user)"

begin "keychain cannot be listed"
export FAKE_FIND_IDENTITY_RC=1
run_signer preflight
expect_identity_failure "'security find-identity' failed (exit 1)"

begin "certificate is not a Developer ID Application certificate"
export BOSS_DEVELOPER_ID_APPLICATION="Apple Distribution: Example Org (${TEAM_ID})"
run_signer preflight
expect_identity_failure "the configured identity is a 'Apple Distribution' certificate. Only a 'Developer ID Application' certificate"
refute_tool codesign

begin "non-Developer-ID certificate selected by hash"
export BOSS_DEVELOPER_ID_APPLICATION="${OTHER_HASH}"
run_signer preflight
expect_identity_failure "the configured identity is a 'Apple Distribution' certificate."
refute_tool codesign

begin "certificate belongs to another team"
other_team_name="Developer ID Application: Someone Else (ZZZZZ99999)"
set_identities "${GOOD_HASH} ${other_team_name}"
export BOSS_DEVELOPER_ID_APPLICATION="${other_team_name}"
run_signer preflight
expect_identity_failure "the configured identity does not belong to team ${TEAM_ID} (BOSS_DEVELOPER_TEAM_ID)."
refute_tool codesign

begin "name matches two different certificates"
set_identities "${GOOD_HASH} ${GOOD_NAME}" "${OTHER_HASH} ${GOOD_NAME}"
run_signer preflight
expect_identity_failure "BOSS_DEVELOPER_ID_APPLICATION is '${GOOD_NAME}', which matches 2 different certificates"
expect_out "Set it to the SHA-1 hash of the one to use"
refute_tool codesign

begin "hash picks one of two certificates with the same name"
set_identities "${GOOD_HASH} ${GOOD_NAME}" "${OTHER_HASH} ${GOOD_NAME}"
export BOSS_DEVELOPER_ID_APPLICATION="${OTHER_HASH}"
run_signer preflight
expect_rc 0
expect_out "signing identity ok: Developer ID Application, team ${TEAM_ID}, certificate SHA-1 ${OTHER_HASH}"
expect_log "-s ${OTHER_HASH} "
refute_log "-s ${GOOD_HASH} "

begin "one certificate listed once per keychain is not ambiguous"
set_identities "${GOOD_HASH} ${GOOD_NAME}" "${GOOD_HASH} ${GOOD_NAME}"
run_signer preflight
expect_rc 0

begin "hash is matched whatever its letter case"
export BOSS_DEVELOPER_ID_APPLICATION="1a2b3c4d5e6f7a8b9c0d1a2b3c4d5e6f7a8b9c0d"
run_signer preflight
expect_rc 0
expect_log "-s ${GOOD_HASH} "

begin "private key cannot be used: trial signature fails"
export FAKE_CODESIGN_FAIL_MATCH="/signing-probe"
run_signer preflight
expect_identity_failure "the certificate is installed, but a trial signature failed (codesign exit 1)."
expect_out "errSecInternalComponent"

begin "private key needs a person: trial signature never returns"
export FAKE_CODESIGN_HANG=1
export BOSS_CODESIGN_PROBE_TIMEOUT_SECONDS=1
run_signer preflight
expect_identity_failure "the certificate is installed, but a trial signature did not finish within 1s."
expect_out "keychain authorization prompt"

begin "trial signature reports another team"
export FAKE_DISPLAY_TEAM="ZZZZZ99999"
run_signer preflight
expect_identity_failure "a trial signature reports team 'ZZZZZ99999', not ${TEAM_ID}"

begin "preflight succeeds with a usable identity"
run_signer preflight
expect_rc 0
expect_out "signing identity ok: Developer ID Application, team ${TEAM_ID}, certificate SHA-1 ${GOOD_HASH}"
expect_log "security find-identity -v -p codesigning"
expect_log "codesign --force --timestamp=none -s ${GOOD_HASH} "
# Preflight alone does not contact the notary service.
refute_log "notarytool"

# ── an explicit keychain ─────────────────────────────────────────────────────

begin "explicit keychain is unlocked and used"
keychain="${case_dir}/release.keychain-db"
: >"${keychain}"
export BOSS_CODESIGN_KEYCHAIN="${keychain}"
export BOSS_CODESIGN_KEYCHAIN_PASSWORD="${KEYCHAIN_PASSWORD}"
run_signer preflight
expect_rc 0
expect_order \
  "security unlock-keychain -p ${KEYCHAIN_PASSWORD} ${keychain}" \
  "security find-identity -v -p codesigning ${keychain}" \
  "codesign --force --timestamp=none --keychain ${keychain} -s ${GOOD_HASH} "

begin "explicit keychain without a password is used as it is"
keychain="${case_dir}/release.keychain-db"
: >"${keychain}"
export BOSS_CODESIGN_KEYCHAIN="${keychain}"
run_signer preflight
expect_rc 0
refute_log "unlock-keychain"
expect_log "security find-identity -v -p codesigning ${keychain}"

begin "explicit keychain cannot be unlocked"
keychain="${case_dir}/release.keychain-db"
: >"${keychain}"
export BOSS_CODESIGN_KEYCHAIN="${keychain}"
export BOSS_CODESIGN_KEYCHAIN_PASSWORD="${KEYCHAIN_PASSWORD}"
export FAKE_UNLOCK_RC=51
run_signer preflight
expect_identity_failure "could not unlock ${keychain} with BOSS_CODESIGN_KEYCHAIN_PASSWORD."
refute_tool codesign

begin "explicit keychain does not exist"
export BOSS_CODESIGN_KEYCHAIN="${case_dir}/absent.keychain-db"
run_signer preflight
expect_identity_failure "BOSS_CODESIGN_KEYCHAIN names a keychain that does not exist"

begin "keychain password without a keychain"
export BOSS_CODESIGN_KEYCHAIN_PASSWORD="${KEYCHAIN_PASSWORD}"
run_signer preflight
expect_rc 1
expect_out "BOSS_CODESIGN_KEYCHAIN_PASSWORD is set but BOSS_CODESIGN_KEYCHAIN is not"
refute_tool codesign

# ── an identity imported for this run ────────────────────────────────────────
#
# What the release pipeline does: no certificate is installed on the machine
# (use_p12 empties the installed identities), so a signature can only come
# from the imported .p12.

begin "imported identity: preflight signs with nothing installed on the machine"
use_p12
run_signer preflight
expect_rc 0
expect_out "imported the signing identity into a temporary keychain for this run"
expect_out "signing identity ok: Developer ID Application, team ${TEAM_ID}, certificate SHA-1 ${GOOD_HASH}"
expect_order \
  "security create-keychain -p " \
  "security set-keychain-settings " \
  "security unlock-keychain -p " \
  "security import " \
  "security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k " \
  "security find-certificate -a -p ${TMPDIR}/" \
  "security add-certificates -k ${TMPDIR}/" \
  "security list-keychains -d user -s " \
  "security find-identity -v -p codesigning ${TMPDIR}/" \
  "codesign --force --timestamp=none --keychain ${TMPDIR}/" \
  "security delete-keychain "
expect_out "supplied Apple's Developer ID - G2 intermediate certificate in the temporary keychain"
expect_log "DeveloperIDG2CA.cer"
refute_log "DeveloperIDCA.cer"
# The key is usable by codesign alone, and the keychain never locks itself.
expect_log "/identity.p12 -k ${TMPDIR}/"
expect_log "/${IMPORT_KEYCHAIN} -f pkcs12 -P ${P12_PASSWORD} -T /usr/bin/codesign"
if [[ "$(log_count "-T ")" -ne 1 ]]; then
  fail "the imported key must be usable by exactly one program"
fi
if grep -E '^security set-keychain-settings ' "${FAKE_STATE}/log" | grep -qE ' -[lut]( |$)'; then
  fail "the temporary keychain was given a lock timeout"
fi
# While it was on disk the .p12 was readable by this user alone.
if [[ "$(cat "${FAKE_STATE}/seen-p12-mode" 2>/dev/null)" != "private" ]]; then
  fail "the decoded .p12 was not private to this user"
fi
# The temporary keychain went in front of the user's own, which stayed listed.
if ! grep -qE "^security list-keychains -d user -s ${TMPDIR}/[^ ]+/${IMPORT_KEYCHAIN} ${case_dir}/login.keychain-db\$" "${FAKE_STATE}/log"; then
  fail "the search list was not extended with the temporary keychain first"
fi

begin "imported identity: an installed certificate of the same name is not used"
use_p12
set_identities "${OTHER_HASH} ${GOOD_NAME}"
run_signer preflight
expect_rc 0
expect_out "certificate SHA-1 ${GOOD_HASH}"
refute_log "-s ${OTHER_HASH} "

begin "imported identity: base64 wrapped the way a secret store may hold it"
use_p12
wrapped="${P12_BLOB:0:20}\\n${P12_BLOB:20:20}
${P12_BLOB:40}
"
export BOSS_DEVELOPER_ID_P12_BASE64="${wrapped}"
run_signer preflight
expect_rc 0
expect_out "certificate SHA-1 ${GOOD_HASH}"

begin "imported identity: the search list is restored when macOS reports /private paths"
use_p12
export FAKE_PRIVATE_VAR=1
printf '%s\n' "/private${case_dir}/login.keychain-db" >"${FAKE_STATE}/search-list"
cp "${FAKE_STATE}/search-list" "${case_dir}/search-list.before"
run_signer preflight
expect_rc 0

begin "imported identity: an entry left by a run that was killed is cleared"
use_p12
printf '%s\n' "${case_dir}/gone/boss-sign.AbCdEf/${IMPORT_KEYCHAIN}" "${case_dir}/login.keychain-db" >"${FAKE_STATE}/search-list"
run_signer preflight
expect_rc 0

begin "imported identity: release-zip signs, notarizes and cleans up"
use_p12
make_app "${case_dir}/build"
make_zip "${case_dir}/build" "${case_dir}/Boss.zip"
run_signer release-zip "${case_dir}/Boss.zip" "${case_dir}/signed/Boss.zip"
expect_rc 0
expect_out "notarized, stapled and accepted by Gatekeeper: ${case_dir}/signed/Boss.zip"
expect_order \
  "security import " \
  "/${IMPORT_KEYCHAIN} -s ${GOOD_HASH} " \
  "xcrun notarytool submit" \
  "spctl --assess --type execute -vv" \
  "security delete-keychain "
# One import serves the whole run.
if [[ "$(log_count "security create-keychain ")" -ne 1 || "$(log_count "security import ")" -ne 1 ]]; then
  fail "the identity must be imported exactly once per run"
fi
# Every signature that ships came from the imported keychain.
if grep -E '^codesign .*--options runtime' "${FAKE_STATE}/log" | grep -qvF -- "--keychain ${TMPDIR}/"; then
  fail "a signature was made without naming the temporary keychain"
fi
if [[ ! -f "${case_dir}/signed/Boss.zip" ]]; then
  fail "no release zip was written"
else
  mkdir -p "${case_dir}/shipped"
  ditto -x -k "${case_dir}/signed/Boss.zip" "${case_dir}/shipped"
  if ! grep -qxF "identity=${GOOD_HASH}" "${case_dir}/shipped/Boss.app/Contents/_CodeSignature/fakesig"; then
    fail "the app in the release zip is not signed by the imported identity"
  fi
fi

begin "imported identity: cleaned up when notarization fails"
use_p12
make_app "${case_dir}/build"
make_zip "${case_dir}/build" "${case_dir}/Boss.zip"
export FAKE_NOTARY_STATUS="Invalid"
run_signer release-zip "${case_dir}/Boss.zip" "${case_dir}/signed/Boss.zip"
expect_rc 1
expect_out "notarization did not succeed"
expect_log "security delete-keychain "
expect_no_zip "${case_dir}/signed/Boss.zip"

begin "imported identity: cleaned up when a signature fails"
use_p12
make_app "${case_dir}"
export FAKE_CODESIGN_FAIL_MATCH="/Resources/bin/engine"
run_signer sign "${case_dir}/Boss.app"
expect_rc 1
expect_log "security delete-keychain "

begin "imported identity: cleaned up when the job is cancelled"
use_p12
export FAKE_CODESIGN_HANG=1
export BOSS_CODESIGN_PROBE_TIMEOUT_SECONDS=5
bash "${signer}" preflight >"${out}" 2>&1 &
signer_pid=$!
waited=0
until grep -q '/signing-probe$' "${FAKE_STATE}/log" || [[ "${waited}" -ge 300 ]]; do
  sleep 0.1
  waited=$((waited + 1))
done
kill -TERM "${signer_pid}"
rc=0
wait "${signer_pid}" || rc=$?
check_after_run
expect_rc 143
expect_log "security import "
expect_log "security delete-keychain "

begin "imported identity: .p12 without its password"
use_p12
unset BOSS_DEVELOPER_ID_P12_PASSWORD
run_signer preflight
expect_identity_failure "BOSS_DEVELOPER_ID_P12_BASE64 is set but BOSS_DEVELOPER_ID_P12_PASSWORD is not."
refute_tool security
refute_tool codesign

begin "imported identity: password without the .p12"
use_p12
unset BOSS_DEVELOPER_ID_P12_BASE64
run_signer preflight
expect_identity_failure "BOSS_DEVELOPER_ID_P12_PASSWORD is set but BOSS_DEVELOPER_ID_P12_BASE64 is not, so there is no identity to import."
refute_tool security
refute_tool codesign

begin "imported identity: .p12 setting is not base64"
use_p12
P12_BLOB="this is not base64 at all!"
export BOSS_DEVELOPER_ID_P12_BASE64="${P12_BLOB}"
run_signer preflight
expect_identity_failure "BOSS_DEVELOPER_ID_P12_BASE64 is not base64 text."
refute_tool security
refute_tool codesign

begin "imported identity: the secret holds something that is not a .p12"
use_p12
P12_BLOB="$(printf 'just some text\n' | base64 | tr -d '\n')"
export BOSS_DEVELOPER_ID_P12_BASE64="${P12_BLOB}"
run_signer preflight
expect_identity_failure "the .p12 in BOSS_DEVELOPER_ID_P12_BASE64 could not be imported (security import exit 1)."
expect_out "Unknown format in import."
refute_tool codesign

begin "imported identity: wrong .p12 password"
use_p12
P12_BLOB="$(fake_p12 "some-other-password" "${GOOD_HASH} ${GOOD_NAME}")"
export BOSS_DEVELOPER_ID_P12_BASE64="${P12_BLOB}"
run_signer preflight
expect_identity_failure "the .p12 in BOSS_DEVELOPER_ID_P12_BASE64 could not be imported (security import exit 1)."
expect_out "BOSS_DEVELOPER_ID_P12_PASSWORD is not its password"
expect_out "MAC verification failed during PKCS12 import (wrong password?)"
refute_tool codesign

begin "imported identity: wrong password, release-zip signs nothing and writes no zip"
use_p12
P12_BLOB="$(fake_p12 "some-other-password" "${GOOD_HASH} ${GOOD_NAME}")"
export BOSS_DEVELOPER_ID_P12_BASE64="${P12_BLOB}"
make_app "${case_dir}/build"
make_zip "${case_dir}/build" "${case_dir}/Boss.zip"
run_signer release-zip "${case_dir}/Boss.zip" "${case_dir}/signed/Boss.zip"
expect_identity_failure "the .p12 in BOSS_DEVELOPER_ID_P12_BASE64 could not be imported"
refute_tool codesign
expect_no_zip "${case_dir}/signed/Boss.zip"

begin "imported identity: the .p12 holds a different certificate"
use_p12
P12_BLOB="$(fake_p12 "${P12_PASSWORD}" "${OTHER_HASH} Apple Distribution: Example Org (${TEAM_ID})")"
export BOSS_DEVELOPER_ID_P12_BASE64="${P12_BLOB}"
run_signer preflight
expect_identity_failure "BOSS_DEVELOPER_ID_APPLICATION is '${GOOD_NAME}', but no valid code-signing identity in the .p12 imported from BOSS_DEVELOPER_ID_P12_BASE64 matches it (it holds 1 valid identities)."
refute_tool codesign

begin "imported identity: the .p12 holds a certificate without its private key"
use_p12
export FAKE_PARTITION_LIST_RC=1
run_signer preflight
expect_identity_failure "the identity was imported, but codesign could not be authorized to use its private key"
refute_tool codesign

begin "imported identity: the temporary keychain cannot be created"
use_p12
export FAKE_CREATE_KEYCHAIN_RC=1
run_signer preflight
expect_identity_failure "could not create a temporary keychain to import the identity into."
refute_log "security import "
refute_tool codesign

begin "imported identity: the search list cannot be read"
use_p12
export FAKE_LIST_KEYCHAINS_RC=1
run_signer preflight
expect_identity_failure "could not add the temporary keychain to this user's keychain search list"
refute_tool codesign

begin "imported identity: a .p12 together with an installed keychain is refused"
use_p12
keychain="${case_dir}/release.keychain-db"
: >"${keychain}"
export BOSS_CODESIGN_KEYCHAIN="${keychain}"
run_signer preflight
expect_rc 1
expect_out "BOSS_DEVELOPER_ID_P12_BASE64 and BOSS_CODESIGN_KEYCHAIN are both set."
refute_tool security
refute_tool codesign

# ── Apple intermediate certificate selection & verification ──────────────────

begin "imported identity: G1-issued certificate picks DeveloperIDCA.cer and signs without host intermediate"
use_p12
P12_BLOB="$(fake_p12 "${P12_PASSWORD}" "${GOOD_HASH} ${GOOD_NAME}"$'\t'"issuer=g1")"
export BOSS_DEVELOPER_ID_P12_BASE64="${P12_BLOB}"
make_app "${case_dir}"
run_signer sign "${case_dir}/Boss.app"
expect_rc 0
expect_out "supplied Apple's Developer ID - G1 intermediate certificate in the temporary keychain"
expect_out "signed and verified: ${case_dir}/Boss.app"
expect_log "DeveloperIDCA.cer"
refute_log "DeveloperIDG2CA.cer"

begin "imported identity: certificate selected by SHA-1 hash picks the matching generation"
use_p12
P12_BLOB="$(fake_p12 "${P12_PASSWORD}" \
  "${GOOD_HASH} ${GOOD_NAME}" \
  "${OTHER_HASH} ${GOOD_NAME}"$'\t'"issuer=g1")"
export BOSS_DEVELOPER_ID_P12_BASE64="${P12_BLOB}"
export BOSS_DEVELOPER_ID_APPLICATION="${OTHER_HASH}"
run_signer preflight
expect_rc 0
expect_out "supplied Apple's Developer ID - G1 intermediate certificate in the temporary keychain"
expect_out "certificate SHA-1 ${OTHER_HASH}"
expect_log "DeveloperIDCA.cer"
refute_log "DeveloperIDG2CA.cer"

begin "imported identity: .p12 that already bundles the intermediate does not re-add or fail"
use_p12
P12_BLOB="$(fake_p12 "${P12_PASSWORD}" \
  "${GOOD_HASH} ${GOOD_NAME}" \
  "intermediate g2")"
export BOSS_DEVELOPER_ID_P12_BASE64="${P12_BLOB}"
run_signer preflight
expect_rc 0
expect_out "signing identity ok: Developer ID Application, team ${TEAM_ID}, certificate SHA-1 ${GOOD_HASH}"
refute_log "security add-certificates"

begin "imported identity: tampered checked-in intermediate is refused by SHA-256 fingerprint"
use_p12
tampered_dir="${case_dir}/tampered-signer"
mkdir -p "${tampered_dir}/certs" "${tampered_dir}/entitlements"
cp "${signer}" "${tampered_dir}/sign-boss-app.sh"
cp "${installer}/signing-keychain.sh" "${tampered_dir}/"
cp "${installer}/entitlements/"*.entitlements "${tampered_dir}/entitlements/"
cp "${g1_cer}" "${tampered_dir}/certs/DeveloperIDCA.cer"
printf 'tampered-bytes' >"${tampered_dir}/certs/DeveloperIDG2CA.cer"
rc=0
bash "${tampered_dir}/sign-boss-app.sh" preflight >"${out}" 2>&1 || rc=$?
check_after_run
expect_rc 1
expect_out "SHA-256 fingerprint mismatch for checked-in Apple Developer ID - G2 intermediate certificate"
refute_log "security add-certificates"
refute_tool codesign

begin "imported identity: missing checked-in intermediate file fails loudly and cleans up"
use_p12
missing_dir="${case_dir}/missing-cert-signer"
mkdir -p "${missing_dir}/certs" "${missing_dir}/entitlements"
cp "${signer}" "${missing_dir}/sign-boss-app.sh"
cp "${installer}/signing-keychain.sh" "${missing_dir}/"
cp "${installer}/entitlements/"*.entitlements "${missing_dir}/entitlements/"
rc=0
bash "${missing_dir}/sign-boss-app.sh" preflight >"${out}" 2>&1 || rc=$?
check_after_run
expect_rc 1
expect_out "missing checked-in Apple Developer ID - G2 intermediate certificate"
refute_log "security add-certificates"
refute_tool codesign

begin "imported identity: failure adding intermediate to temporary keychain stops and cleans up"
use_p12
export FAKE_ADD_CERTIFICATES_RC=1
run_signer preflight
expect_identity_failure "could not add Apple's Developer ID - G2 intermediate certificate to the temporary keychain."
refute_tool codesign

begin "imported identity: silent list-keychains no-op is caught before lookup"
use_p12
export FAKE_IGNORE_LIST_KEYCHAINS_SET=1
run_signer preflight
expect_identity_failure "could not add the temporary keychain to this user's keychain search list"
refute_tool codesign

begin "preflight rejects a trial signature missing the Developer ID intermediate authority"
use_p12
export FAKE_OMIT_INTERMEDIATE_AUTHORITY=1
run_signer preflight
expect_identity_failure "a trial signature does not include Apple's 'Developer ID Certification Authority' intermediate certificate in its authority chain."

# ── distinct identity failure diagnostics ────────────────────────────────────

begin "diagnostic: expired certificate in .p12 is reported as expired"
use_p12
P12_BLOB="$(fake_p12 "${P12_PASSWORD}" \
  "${GOOD_HASH} ${GOOD_NAME}"$'\t'"status=expired"$'\t'"not_after=Jan  1 04:44:48 2025 GMT")"
export BOSS_DEVELOPER_ID_P12_BASE64="${P12_BLOB}"
run_signer preflight
expect_identity_failure "BOSS_DEVELOPER_ID_APPLICATION is '${GOOD_NAME}', but no valid code-signing identity in the .p12 imported from BOSS_DEVELOPER_ID_P12_BASE64 matches it (it holds 0 valid identities). The matching identity (SHA-1 ${GOOD_HASH}) is present (1 total identities, 0 valid), but the certificate has expired (notAfter=Jan  1 04:44:48 2025 GMT)."
refute_out "revoked"
refute_out "issuer"
refute_tool codesign

begin "diagnostic: not-yet-valid certificate in .p12 is reported as not valid yet"
use_p12
P12_BLOB="$(fake_p12 "${P12_PASSWORD}" \
  "${GOOD_HASH} ${GOOD_NAME}"$'\t'"status=not_valid_yet"$'\t'"not_before=Dec  2 04:44:49 2030 GMT")"
export BOSS_DEVELOPER_ID_P12_BASE64="${P12_BLOB}"
run_signer preflight
expect_identity_failure "BOSS_DEVELOPER_ID_APPLICATION is '${GOOD_NAME}', but no valid code-signing identity in the .p12 imported from BOSS_DEVELOPER_ID_P12_BASE64 matches it (it holds 0 valid identities)."
expect_out "The matching identity (SHA-1 ${GOOD_HASH}) is present (1 total identities, 0 valid), but the certificate is not valid yet (notBefore=Dec  2 04:44:49 2030 GMT)."
refute_out "revoked"
refute_tool codesign

begin "diagnostic: revoked certificate in .p12 is reported as revoked"
use_p12
P12_BLOB="$(fake_p12 "${P12_PASSWORD}" \
  "${GOOD_HASH} ${GOOD_NAME}"$'\t'"status=revoked")"
export BOSS_DEVELOPER_ID_P12_BASE64="${P12_BLOB}"
run_signer preflight
expect_identity_failure "BOSS_DEVELOPER_ID_APPLICATION is '${GOOD_NAME}', but no valid code-signing identity in the .p12 imported from BOSS_DEVELOPER_ID_P12_BASE64 matches it (it holds 0 valid identities)."
expect_out "The matching identity (SHA-1 ${GOOD_HASH}) is present (1 total identities, 0 valid), but the certificate has been revoked."
refute_out "expired"
refute_out "issuer"
refute_tool codesign

begin "diagnostic: unrecognized Apple Developer ID intermediate generation reports missing issuer"
use_p12
P12_BLOB="$(fake_p12 "${P12_PASSWORD}" \
  "${GOOD_HASH} ${GOOD_NAME}"$'\t'"issuer=g3")"
export BOSS_DEVELOPER_ID_P12_BASE64="${P12_BLOB}"
run_signer preflight
expect_identity_failure "BOSS_DEVELOPER_ID_APPLICATION is '${GOOD_NAME}', but no valid code-signing identity in the .p12 imported from BOSS_DEVELOPER_ID_P12_BASE64 matches it (it holds 0 valid identities)."
expect_out "The matching identity (SHA-1 ${GOOD_HASH}) is present (1 total identities, 0 valid), but its issuer (CN=Developer ID Certification Authority, OU=G3, O=Apple Inc., C=US) is missing: macOS cannot build the certificate chain and no checked-in Apple intermediate matches that issuer."
refute_out "expired"
refute_out "revoked"
refute_tool codesign

begin "diagnostic: missing intermediate on an installed keychain (hand run) reports missing issuer"
rm -f "${FAKE_STATE}/identities"
printf 'record\tsha1=%s\tsha256=1a2b3c4d5e6f7a8b9c0d1a2b3c4d5e6f7a8b9c0d000000000000000000000000\tcn=%s\tou=%s\to=Example Org\tc=US\tissuer_tag=g2\tissuer_cn=Developer ID Certification Authority\tissuer_ou=G2\tissuer_o=Apple Inc.\tissuer_c=US\tnot_before=Dec  2 04:44:49 2026 GMT\tnot_after=Jan  1 04:44:48 2028 GMT\tstatus=valid\thas_key=yes\tca_gen=\n' \
  "${GOOD_HASH}" "${GOOD_NAME}" "${TEAM_ID}" >"${FAKE_STATE}/records"
run_signer preflight
expect_identity_failure "BOSS_DEVELOPER_ID_APPLICATION is '${GOOD_NAME}', but no valid code-signing identity in the keychain search list matches it (0 valid identities are visible to this user). The matching identity (SHA-1 ${GOOD_HASH}) is present (1 total identities, 0 valid), but its issuer (CN=Developer ID Certification Authority, OU=G2, O=Apple Inc., C=US) is missing: macOS cannot build the certificate chain to the issuing intermediate certificate."
refute_out "expired"
refute_out "revoked"
refute_tool codesign

begin "diagnostic: untrusted root CA reports chain trust failure"
use_p12
P12_BLOB="$(fake_p12 "${P12_PASSWORD}" \
  "${GOOD_HASH} ${GOOD_NAME}"$'\t'"issuer=custom"$'\t'"status=untrusted_root")"
export BOSS_DEVELOPER_ID_P12_BASE64="${P12_BLOB}"
run_signer preflight
expect_identity_failure "BOSS_DEVELOPER_ID_APPLICATION is '${GOOD_NAME}', but no valid code-signing identity in the .p12 imported from BOSS_DEVELOPER_ID_P12_BASE64 matches it (it holds 0 valid identities)."
expect_out "The matching identity (SHA-1 ${GOOD_HASH}) is present (1 total identities, 0 valid), but macOS does not trust its certificate chain for code signing (CSSMERR_TP_INVALID_ANCHOR_CERT)."
refute_out "expired"
refute_out "revoked"
refute_tool codesign

begin "diagnostic: certificate with non-codesigning Extended Key Usage is reported specifically"
use_p12
P12_BLOB="$(fake_p12 "${P12_PASSWORD}" \
  "cert-only ${GOOD_HASH} ${GOOD_NAME}"$'\t'"status=wrong_eku")"
export BOSS_DEVELOPER_ID_P12_BASE64="${P12_BLOB}"
run_signer preflight
expect_identity_failure "BOSS_DEVELOPER_ID_APPLICATION is '${GOOD_NAME}', but no valid code-signing identity in the .p12 imported from BOSS_DEVELOPER_ID_P12_BASE64 matches it (it holds 0 valid identities)."
expect_out "A certificate matching '${GOOD_NAME}' (SHA-1 ${GOOD_HASH}) is present, but its Extended Key Usage does not permit code signing (0 total code-signing identities, 0 valid)."
refute_tool codesign

begin "diagnostic: certificate without paired private key is reported specifically"
use_p12
P12_BLOB="$(fake_p12 "${P12_PASSWORD}" \
  "cert-only ${GOOD_HASH} ${GOOD_NAME}")"
export BOSS_DEVELOPER_ID_P12_BASE64="${P12_BLOB}"
run_signer preflight
expect_identity_failure "BOSS_DEVELOPER_ID_APPLICATION is '${GOOD_NAME}', but no valid code-signing identity in the .p12 imported from BOSS_DEVELOPER_ID_P12_BASE64 matches it (it holds 0 valid identities)."
expect_out "A certificate matching '${GOOD_NAME}' (SHA-1 ${GOOD_HASH}) is present without a paired private key usable for code signing (0 total code-signing identities, 0 valid)."
refute_tool codesign

begin "diagnostic: expired and revoked certificates on an installed keychain (hand run) are distinguished"
rm -f "${FAKE_STATE}/identities"
printf 'record\tsha1=%s\tsha256=1a2b3c4d5e6f7a8b9c0d1a2b3c4d5e6f7a8b9c0d000000000000000000000000\tcn=%s\tou=%s\to=Example Org\tc=US\tissuer_tag=g2\tissuer_cn=Developer ID Certification Authority\tissuer_ou=G2\tissuer_o=Apple Inc.\tissuer_c=US\tnot_before=Dec  2 04:44:49 2023 GMT\tnot_after=Jan  1 04:44:48 2025 GMT\tstatus=expired\thas_key=yes\tca_gen=\n' \
  "${GOOD_HASH}" "${GOOD_NAME}" "${TEAM_ID}" >"${FAKE_STATE}/records"
run_signer preflight
expect_identity_failure "BOSS_DEVELOPER_ID_APPLICATION is '${GOOD_NAME}', but no valid code-signing identity in the keychain search list matches it (0 valid identities are visible to this user)."
expect_out "but the certificate has expired (notAfter=Jan  1 04:44:48 2025 GMT)."
refute_out "revoked"
refute_out "issuer"

begin "diagnostic: revoked certificate on an installed keychain (hand run) is reported as revoked"
rm -f "${FAKE_STATE}/identities"
printf 'record\tsha1=%s\tsha256=1a2b3c4d5e6f7a8b9c0d1a2b3c4d5e6f7a8b9c0d000000000000000000000000\tcn=%s\tou=%s\to=Example Org\tc=US\tissuer_tag=g2\tissuer_cn=Developer ID Certification Authority\tissuer_ou=G2\tissuer_o=Apple Inc.\tissuer_c=US\tnot_before=Dec  2 04:44:49 2026 GMT\tnot_after=Jan  1 04:44:48 2028 GMT\tstatus=revoked\thas_key=yes\tca_gen=\n' \
  "${GOOD_HASH}" "${GOOD_NAME}" "${TEAM_ID}" >"${FAKE_STATE}/records"
run_signer preflight
expect_identity_failure "BOSS_DEVELOPER_ID_APPLICATION is '${GOOD_NAME}', but no valid code-signing identity in the keychain search list matches it (0 valid identities are visible to this user)."
expect_out "but the certificate has been revoked."
refute_out "expired"
refute_out "issuer"

begin "imported identity: sign-tool also supplies intermediate and signs with nothing on host"
use_p12
macho "${case_dir}/standalone-bin" "standalone"
run_signer sign-tool "${case_dir}/standalone-bin" "dev.spinyfin.standalone"
expect_rc 0
expect_out "supplied Apple's Developer ID - G2 intermediate certificate in the temporary keychain"
expect_out "standalone tool verified: ${case_dir}/standalone-bin"

# ── notary credentials ───────────────────────────────────────────────────────

begin "no notary credentials"
unset APP_STORE_CONNECT_KEY_ID APP_STORE_CONNECT_ISSUER_ID APP_STORE_CONNECT_PRIVATE_KEY
run_signer preflight --notary
expect_rc 1
expect_out "No usable notary credentials (missing: APP_STORE_CONNECT_KEY_ID APP_STORE_CONNECT_ISSUER_ID APP_STORE_CONNECT_PRIVATE_KEY)."
expect_out "An unnotarized build is never published."
refute_log "notarytool"

begin "partial notary credentials name only what is missing"
unset APP_STORE_CONNECT_ISSUER_ID
run_signer preflight --notary
expect_rc 1
expect_out "No usable notary credentials (missing: APP_STORE_CONNECT_ISSUER_ID)."

begin "notary key is not a private key"
export APP_STORE_CONNECT_PRIVATE_KEY="some unrelated text"
run_signer preflight --notary
expect_rc 1
expect_out "APP_STORE_CONNECT_PRIVATE_KEY does not look like a .p8 private key"
refute_out "some unrelated text"
refute_log "notarytool"

begin "notary key id is not a plain id"
export APP_STORE_CONNECT_KEY_ID="../escape"
run_signer preflight --notary
expect_rc 1
expect_out "APP_STORE_CONNECT_KEY_ID must be letters and digits only."

begin "notary service rejects the credentials"
export FAKE_NOTARY_HISTORY_RC=69
run_signer preflight --notary
expect_rc 1
expect_out "Apple's notary service rejected the configured credentials"
expect_out "Invalid credentials"

check_key_file() {
  local label="$1" expected
  expected="$(printf '%s\n' "${PEM_FIRST}" "${KEY_BODY}" "${PEM_LAST}")"
  if [[ ! -f "${FAKE_STATE}/seen-notary-key" ]]; then
    fail "${label}: notarytool was not given a key file"
    return 0
  fi
  if [[ "$(cat "${FAKE_STATE}/seen-notary-key")" != "${expected}" ]]; then
    fail "${label}: the key file is not the key with real newlines"
  fi
  if [[ "$(cat "${FAKE_STATE}/seen-notary-key-mode")" != "private" ]]; then
    fail "${label}: the key file or its directory was readable by others"
  fi
  local path
  path="$(cat "${FAKE_STATE}/seen-notary-key-path")"
  if [[ "${path}" != */AuthKey_KEYID12345.p8 ]]; then
    fail "${label}: unexpected key file name ${path}"
  fi
  if [[ -e "${path}" ]]; then
    fail "${label}: the key file outlived the run"
  fi
}

begin "API key credentials: one-line key from a secret store"
run_signer preflight --notary
expect_rc 0
expect_out "notary credentials ok (api-key)"
expect_log "--key-id KEYID12345 --issuer 00000000-1111-2222-3333-444444444444"
check_key_file "one-line key"

begin "API key credentials: key with Windows line endings"
export APP_STORE_CONNECT_PRIVATE_KEY="${PEM_FIRST}"$'\r\n'"${KEY_BODY}"$'\r\n'"${PEM_LAST}"
run_signer preflight --notary
expect_rc 0
check_key_file "CRLF key"

begin "keychain profile credentials"
unset APP_STORE_CONNECT_KEY_ID APP_STORE_CONNECT_ISSUER_ID APP_STORE_CONNECT_PRIVATE_KEY
export AC_KEYCHAIN_PROFILE="boss-notary"
run_signer preflight --notary
expect_rc 0
expect_out "notary credentials ok (profile)"
expect_log "xcrun notarytool history --keychain-profile boss-notary"

# ── plan ─────────────────────────────────────────────────────────────────────

begin "plan lists every nested Mach-O deepest first and needs no identity"
unset BOSS_DEVELOPER_ID_APPLICATION BOSS_DEVELOPER_TEAM_ID
make_app "${case_dir}"
run_signer plan "${case_dir}/Boss.app"
expect_rc 0
expected_plan="$(printf '%s\t%s\t%s\n' \
  nested "${BUNDLE_ID}.helper-tool" "Contents/Resources/bin/libexec/helper tool" \
  nested "${BUNDLE_ID}.boss" "Contents/Resources/bin/boss" \
  nested "${BUNDLE_ID}.bossctl" "Contents/Resources/bin/bossctl" \
  nested "${BUNDLE_ID}.cube" "Contents/Resources/bin/cube" \
  nested "${BUNDLE_ID}.engine" "Contents/Resources/bin/engine" \
  nested "${BUNDLE_ID}.universal-tool" "Contents/Resources/universal-tool" \
  bundle "${BUNDLE_ID}" ".")"
if [[ "$(cat "${out}")" != "${expected_plan}" ]]; then
  fail "plan output differs from the expected inside-out order"
fi
refute_tool codesign

# ── sign ─────────────────────────────────────────────────────────────────────

begin "sign: every Mach-O inside-out, then the bundle"
make_app "${case_dir}"
app="${case_dir}/Boss.app"
run_signer sign "${app}"
expect_rc 0
common="codesign --force --options runtime --timestamp"
expect_order \
  "${common} --identifier ${BUNDLE_ID}.helper-tool -s ${GOOD_HASH} ${app}/Contents/Resources/bin/libexec/helper tool" \
  "${common} --identifier ${BUNDLE_ID}.boss -s ${GOOD_HASH} ${app}/Contents/Resources/bin/boss" \
  "${common} --identifier ${BUNDLE_ID}.bossctl -s ${GOOD_HASH} ${app}/Contents/Resources/bin/bossctl" \
  "${common} --identifier ${BUNDLE_ID}.cube -s ${GOOD_HASH} ${app}/Contents/Resources/bin/cube" \
  "${common} --identifier ${BUNDLE_ID}.engine -s ${GOOD_HASH} ${app}/Contents/Resources/bin/engine" \
  "${common} --identifier ${BUNDLE_ID}.universal-tool -s ${GOOD_HASH} ${app}/Contents/Resources/universal-tool" \
  "${common} --entitlements ${entitlements} -s ${GOOD_HASH} ${app}" \
  "codesign --verify --deep --strict --verbose=2 ${app}"
if [[ "$(log_count "--options runtime")" -ne 7 ]]; then
  fail "expected 7 signatures (6 nested Mach-O files and the bundle), saw $(log_count "--options runtime")"
fi
if [[ "$(log_count "--entitlements")" -ne 1 ]]; then
  fail "entitlements must be applied to the bundle only"
fi
if grep -qE '^codesign .* -s .*(/MacOS/Boss|wrapper\.sh|notes\.txt|Info\.plist)$' "${FAKE_STATE}/log"; then
  fail "something other than a nested Mach-O or the bundle was signed"
fi
expect_out "Boss.app: flags=runtime team=${TEAM_ID}"
expect_out "${STABLE_APP_REQUIREMENT}"
expect_out "designated => identifier \"${BUNDLE_ID}.engine\" and anchor apple generic"
expect_out "signed and verified: ${app}"
refute_log "notarytool"

begin "sign: only the Bun adapter gets JIT entitlements"
make_app "${case_dir}"
app="${case_dir}/Boss.app"
cp "${app}/Contents/Resources/bin/boss" "${app}/Contents/Resources/bin/claude-agent-acp"
run_signer sign "${app}"
expect_rc 0
expect_log "--identifier ${BUNDLE_ID}.claude-agent-acp --entitlements ${installer}/entitlements/adapter.entitlements -s ${GOOD_HASH} ${app}/Contents/Resources/bin/claude-agent-acp"
if [[ "$(log_count "--entitlements")" -ne 2 ]]; then
  fail "only the adapter and app may receive entitlements"
fi
expect_log "--identifier ${BUNDLE_ID}.engine -s ${GOOD_HASH} ${app}/Contents/Resources/bin/engine"

begin "sign: Bun adapters and opencode get JIT entitlements"
make_app "${case_dir}"
app="${case_dir}/Boss.app"
cp "${app}/Contents/Resources/bin/boss" "${app}/Contents/Resources/bin/claude-agent-acp"
cp "${app}/Contents/Resources/bin/boss" "${app}/Contents/Resources/bin/codex-agent-acp"
cp "${app}/Contents/Resources/bin/boss" "${app}/Contents/Resources/bin/opencode"
cp "${app}/Contents/Resources/bin/boss" "${app}/Contents/Resources/bin/codex-cli"
cp "${app}/Contents/Resources/bin/boss" "${app}/Contents/Resources/bin/codex-code-mode-host"
run_signer sign "${app}"
expect_rc 0
expect_log "--identifier ${BUNDLE_ID}.claude-agent-acp --entitlements ${installer}/entitlements/adapter.entitlements -s ${GOOD_HASH} ${app}/Contents/Resources/bin/claude-agent-acp"
expect_log "--identifier ${BUNDLE_ID}.codex-agent-acp --entitlements ${installer}/entitlements/adapter.entitlements -s ${GOOD_HASH} ${app}/Contents/Resources/bin/codex-agent-acp"
expect_log "--identifier ${BUNDLE_ID}.codex-cli --entitlements ${installer}/entitlements/codex-cli.entitlements -s ${GOOD_HASH} ${app}/Contents/Resources/bin/codex-cli"
expect_log "--identifier ${BUNDLE_ID}.codex-code-mode-host --entitlements ${installer}/entitlements/codex-cli.entitlements -s ${GOOD_HASH} ${app}/Contents/Resources/bin/codex-code-mode-host"
if grep -E 'codex-cli' "${FAKE_STATE}/log" | grep -q -- "adapter.entitlements"; then
  fail "codex-cli must not receive adapter JIT entitlements"
fi
expect_log "--identifier ${BUNDLE_ID}.opencode --entitlements ${installer}/entitlements/adapter.entitlements -s ${GOOD_HASH} ${app}/Contents/Resources/bin/opencode"
if [[ "$(log_count "--entitlements")" -ne 6 ]]; then
  fail "the two adapters, opencode, codex-cli, code-mode host, and app may receive entitlements"
fi

begin "sign: a team id that codesign has to quote is accepted"
digit_team="1ABCDE2345"
digit_name="Developer ID Application: Example Org (${digit_team})"
set_identities "${GOOD_HASH} ${digit_name}"
export BOSS_DEVELOPER_ID_APPLICATION="${digit_name}"
export BOSS_DEVELOPER_TEAM_ID="${digit_team}"
make_app "${case_dir}"
run_signer sign "${case_dir}/Boss.app"
expect_rc 0
expect_out "certificate leaf[subject.OU] = \"${digit_team}\""

begin "sign: two builds with different contents get the same designated requirements"
make_app "${case_dir}/first" "build one"
make_app "${case_dir}/second" "build two"
run_signer sign "${case_dir}/first/Boss.app"
expect_rc 0
first_requirements="$(grep -F "designated =>" "${out}" || true)"
run_signer sign "${case_dir}/second/Boss.app"
expect_rc 0
second_requirements="$(grep -F "designated =>" "${out}" || true)"
if [[ -z "${first_requirements}" || "${first_requirements}" != "${second_requirements}" ]]; then
  fail "the designated requirements of two builds differ"
fi
if [[ "${first_requirements}" == *cdhash* ]]; then
  fail "a designated requirement is tied to a build's own hash"
fi

begin "sign: no identity, nothing signed"
unset BOSS_DEVELOPER_ID_APPLICATION
make_app "${case_dir}"
run_signer sign "${case_dir}/Boss.app"
expect_identity_failure "BOSS_DEVELOPER_ID_APPLICATION is not set."
refute_tool codesign

begin "sign: a different bundle identifier is refused"
make_app "${case_dir}" one "dev.spinyfin.somethingelse"
run_signer sign "${case_dir}/Boss.app"
expect_rc 1
expect_out "has bundle identifier 'dev.spinyfin.somethingelse', expected '${BUNDLE_ID}'"
refute_log "--options runtime"

# A release must never ship an engine built for CI verification: it reports a
# fake commit. Whatever the binary, the refusal comes before anything is signed.
begin "sign: an engine carrying the CI placeholder build identity is refused"
make_app "${case_dir}"
macho "${case_dir}/Boss.app/Contents/Resources/bin/engine" "engine one ${placeholder_identity}"
run_signer sign "${case_dir}/Boss.app"
expect_rc 1
expect_out "Contents/Resources/bin/engine carries the CI placeholder build identity '${placeholder_identity}'"
expect_out "Nothing was signed."
refute_log "--options runtime"
refute_out "signed and verified"

begin "sign: the placeholder is refused in any bundled binary, not only the engine"
make_app "${case_dir}"
macho "${case_dir}/Boss.app/Contents/Resources/bin/libexec/helper tool" "helper ${placeholder_identity}"
run_signer sign "${case_dir}/Boss.app"
expect_rc 1
expect_out "carries the CI placeholder build identity"
refute_log "--options runtime"

begin "sign: a release zip holding a placeholder engine is never produced"
make_app "${case_dir}/build" "one ${placeholder_identity}"
make_zip "${case_dir}/build" "${case_dir}/Boss.zip"
run_signer release-zip "${case_dir}/Boss.zip" "${case_dir}/signed/Boss.zip"
expect_rc 1
expect_out "carries the CI placeholder build identity"
refute_log "--options runtime"
refute_log "notarytool submit"
expect_no_zip "${case_dir}/signed/Boss.zip"

begin "sign: a Mach-O inside a nested bundle is refused, not half-signed"
make_app "${case_dir}"
macho "${case_dir}/Boss.app/Contents/Frameworks/Extra.framework/Versions/A/Extra" "framework"
run_signer sign "${case_dir}/Boss.app"
expect_rc 1
expect_out "Contents/Frameworks/Extra.framework/Versions/A/Extra is a Mach-O inside a nested code bundle"
refute_log "--options runtime"

begin "sign: a failing nested signature stops before the bundle is sealed"
make_app "${case_dir}"
export FAKE_CODESIGN_FAIL_MATCH="/bin/engine"
run_signer sign "${case_dir}/Boss.app"
expect_rc 1
expect_out "codesign failed for Contents/Resources/bin/engine; the bundle was not sealed."
refute_log "--entitlements"

begin "sign: a failing bundle signature is fatal"
make_app "${case_dir}"
export FAKE_CODESIGN_FAIL_MATCH="/Boss.app"
run_signer sign "${case_dir}/Boss.app"
expect_rc 1
expect_out "codesign failed for the app bundle."
refute_out "signed and verified"

# Each of these makes one signed object report something other than a stable
# Developer ID signature; the signer must notice by reading the signature
# back, not trust that codesign did what it was asked.
check_rejected_signature() {
  local name="$1" match="$2" knob="$3" value="$4" message="$5"
  begin "sign: verification rejects ${name}"
  make_app "${case_dir}"
  export FAKE_KNOB_MATCH="${match}"
  export "${knob}=${value}"
  run_signer sign "${case_dir}/Boss.app"
  expect_rc 1
  expect_out "${message}"
  refute_out "signed and verified"
}

check_rejected_signature "a nested tool without the hardened runtime" \
  "/bin/engine" FAKE_DISPLAY_FLAGS "0x0(none)" \
  "Contents/Resources/bin/engine: is not signed with the hardened runtime (flags: none)."
check_rejected_signature "an ad-hoc nested tool" \
  "/bin/cube" FAKE_DISPLAY_FLAGS "0x10002(adhoc,runtime)" \
  "Contents/Resources/bin/cube: is ad-hoc signed."
check_rejected_signature "a linker-signed nested tool" \
  "/bin/boss" FAKE_DISPLAY_FLAGS "0x20002(adhoc,linker-signed)" \
  "Contents/Resources/bin/boss: is ad-hoc signed."
check_rejected_signature "a nested tool without a secure timestamp" \
  "/bin/bossctl" FAKE_DISPLAY_NO_TIMESTAMP "1" \
  "Contents/Resources/bin/bossctl: has no secure timestamp"
check_rejected_signature "a nested tool signed by another team" \
  "/bin/engine" FAKE_DISPLAY_TEAM "ZZZZZ99999" \
  "Contents/Resources/bin/engine: signed by team 'ZZZZZ99999', expected ${TEAM_ID}."
check_rejected_signature "an app whose designated requirement is a cdhash" \
  "/Boss.app" FAKE_REQUIREMENT_TEXT 'cdhash H"98805b097b873405a4e1816a10d89e08978ed2e3"' \
  "Boss.app: designated requirement is a cdhash, which changes with every build"
check_rejected_signature "an app whose designated requirement does not pin the team" \
  "/Boss.app" FAKE_REQUIREMENT_TEXT "identifier \"${BUNDLE_ID}\" and anchor apple generic" \
  "Boss.app: designated requirement is not the stable Developer ID form (missing 'certificate leaf[field.1.2.840.113635.100.6.1.13]')"
check_rejected_signature "an app whose designated requirement names another identifier" \
  "/Boss.app" FAKE_REQUIREMENT_TEXT "identifier \"dev.spinyfin.other\" and anchor apple generic and certificate leaf[field.1.2.840.113635.100.6.1.13] /* exists */ and certificate leaf[subject.OU] = ${TEAM_ID}" \
  "Boss.app: designated requirement is not the stable Developer ID form (missing 'identifier ${BUNDLE_ID} and ')"
check_rejected_signature "a bundle that fails deep strict verification" \
  "" FAKE_CODESIGN_VERIFY_RC "1" \
  "codesign --verify --deep --strict rejected"

# ── release-zip: sign, notarize, staple, assess ──────────────────────────────

begin "release-zip: signed, notarized, stapled and assessed"
make_app "${case_dir}/build"
make_zip "${case_dir}/build" "${case_dir}/Boss.zip"
unsigned_copy="$(cat "${case_dir}/Boss.zip")"
signed_zip="${case_dir}/signed/Boss.zip"
run_signer release-zip "${case_dir}/Boss.zip" "${signed_zip}"
expect_rc 0
expect_order \
  "ditto -x -k ${case_dir}/Boss.zip" \
  "--identifier ${BUNDLE_ID}.engine -s ${GOOD_HASH}" \
  "--entitlements ${entitlements} -s ${GOOD_HASH}" \
  "codesign --verify --deep --strict" \
  "xcrun notarytool submit" \
  "xcrun stapler staple" \
  "xcrun stapler validate" \
  "spctl --assess --type execute -vv"
expect_log "--key-id KEYID12345 --issuer 00000000-1111-2222-3333-444444444444 --wait --timeout 30m --output-format json"
# Both zips the signer builds (the notary submission and the one that ships)
# leave extended attributes out, so neither holds AppleDouble "._" entries.
if [[ "$(log_count "ditto -c -k --norsrc --noextattr --noqtn --keepParent ")" -ne 2 ]]; then
  fail "the signer must build exactly two zips, both without extended attributes"
fi
expect_out "notary submission 2efe2717-52ef-43a5-96dc-0797e4ca1041: status Accepted"
expect_out "source=Notarized Developer ID"
expect_out "notarized, stapled and accepted by Gatekeeper: ${signed_zip}"
if [[ ! -f "${signed_zip}" ]]; then
  fail "no release zip was written"
else
  mkdir -p "${case_dir}/shipped"
  ditto -x -k "${signed_zip}" "${case_dir}/shipped"
  shipped="${case_dir}/shipped/Boss.app"
  if ! grep -qxF "identity=${GOOD_HASH}" "${shipped}/Contents/_CodeSignature/fakesig"; then
    fail "the app in the release zip is not signed by the configured identity"
  fi
  if ! grep -qxF "runtime=yes" "${shipped}/Contents/Resources/bin/engine.fakesig"; then
    fail "the engine in the release zip is not signed with the hardened runtime"
  fi
  if [[ ! -f "${shipped}/Contents/fake-notarization-ticket" ]]; then
    fail "the app in the release zip has no stapled ticket"
  fi
fi
# The zip that came in is left as it was: signing happens on a private copy.
if [[ -e "${unsigned_copy}/Boss.app/Contents/_CodeSignature" ]]; then
  fail "the input zip's contents were signed in place"
fi

begin "release-zip: the notary timeout is configurable"
make_app "${case_dir}/build"
make_zip "${case_dir}/build" "${case_dir}/Boss.zip"
export BOSS_NOTARY_TIMEOUT="5m"
run_signer release-zip "${case_dir}/Boss.zip" "${case_dir}/signed/Boss.zip"
expect_rc 0
expect_log "--wait --timeout 5m --output-format json"

begin "release-zip: no identity, nothing signed and no zip"
make_app "${case_dir}/build"
make_zip "${case_dir}/build" "${case_dir}/Boss.zip"
unset BOSS_DEVELOPER_ID_APPLICATION
run_signer release-zip "${case_dir}/Boss.zip" "${case_dir}/signed/Boss.zip"
expect_identity_failure "BOSS_DEVELOPER_ID_APPLICATION is not set."
refute_tool codesign
expect_no_zip "${case_dir}/signed/Boss.zip"

begin "release-zip: no notary credentials, nothing signed and no zip"
make_app "${case_dir}/build"
make_zip "${case_dir}/build" "${case_dir}/Boss.zip"
unset APP_STORE_CONNECT_PRIVATE_KEY
run_signer release-zip "${case_dir}/Boss.zip" "${case_dir}/signed/Boss.zip"
expect_rc 1
expect_out "No usable notary credentials (missing: APP_STORE_CONNECT_PRIVATE_KEY)."
refute_log "--options runtime"
expect_no_zip "${case_dir}/signed/Boss.zip"

begin "release-zip: a zip without Boss.app is refused"
mkdir -p "${case_dir}/build/Other.app/Contents"
ditto -c -k --keepParent "${case_dir}/build/Other.app" "${case_dir}/Other.zip"
run_signer release-zip "${case_dir}/Other.zip" "${case_dir}/signed/Boss.zip"
expect_rc 1
expect_out "does not hold Boss.app at its top level"
expect_no_zip "${case_dir}/signed/Boss.zip"

begin "release-zip: a missing input zip is refused"
run_signer release-zip "${case_dir}/absent.zip" "${case_dir}/signed/Boss.zip"
expect_rc 1
expect_out "no such zip: ${case_dir}/absent.zip"

# check_release_failure <name> <knob> <value> <message>: one step after
# signing fails; the run must fail and leave no zip to upload.
check_release_failure() {
  local name="$1" knob="$2" value="$3" message="$4"
  begin "release-zip: ${name}"
  make_app "${case_dir}/build"
  make_zip "${case_dir}/build" "${case_dir}/Boss.zip"
  export "${knob}=${value}"
  run_signer release-zip "${case_dir}/Boss.zip" "${case_dir}/signed/Boss.zip"
  expect_rc 1
  expect_out "${message}"
  refute_out "notarized, stapled and accepted by Gatekeeper"
  expect_no_zip "${case_dir}/signed/Boss.zip"
}

check_release_failure "notarization comes back Invalid" \
  FAKE_NOTARY_STATUS "Invalid" \
  "notarization did not succeed (notarytool exit 0, status 'Invalid'). Nothing was stapled."
# The notary log is fetched so the reason is in the build log.
expect_log "xcrun notarytool log 2efe2717-52ef-43a5-96dc-0797e4ca1041"
expect_out "fake notary issue: The signature of the binary is invalid."
refute_log "stapler staple"

check_release_failure "notarytool itself fails" \
  FAKE_NOTARY_SUBMIT_RC "1" \
  "notarization did not succeed (notarytool exit 1,"
refute_log "stapler staple"

check_release_failure "the ticket cannot be stapled" \
  FAKE_STAPLE_RC "65" \
  "could not staple the notarization ticket"

check_release_failure "Gatekeeper rejects the app" \
  FAKE_SPCTL "rejected" \
  "Gatekeeper rejected"

check_release_failure "Gatekeeper accepts only because assessment is switched off" \
  FAKE_SPCTL "override" \
  "but not as a notarized Developer ID app"

# ── notarize: on an already signed app ───────────────────────────────────────

begin "notarize: an app signed earlier is notarized into a zip"
make_app "${case_dir}"
run_signer sign "${case_dir}/Boss.app"
expect_rc 0
run_signer notarize "${case_dir}/Boss.app" "${case_dir}/notarized/Boss.zip"
expect_rc 0
if [[ ! -f "${case_dir}/notarized/Boss.zip" ]]; then
  fail "no zip was written"
fi

begin "notarize: an unsigned app does not come out as a zip"
make_app "${case_dir}"
run_signer notarize "${case_dir}/Boss.app" "${case_dir}/notarized/Boss.zip"
expect_rc 1
expect_out "codesign --verify --deep --strict rejected the app extracted from the release zip."
expect_no_zip "${case_dir}/notarized/Boss.zip"

begin "notarize-file: a pkg is notarized and stapled with the shared credentials"
printf 'pkg' >"${case_dir}/Boss.pkg"
run_signer notarize-file "${case_dir}/Boss.pkg"
expect_rc 0
expect_log "xcrun notarytool submit ${case_dir}/Boss.pkg"
expect_log "xcrun stapler staple ${case_dir}/Boss.pkg"

begin "notarize-file: a missing file is refused"
run_signer notarize-file "${case_dir}/absent.pkg"
expect_rc 1
expect_out "no such file"

if [[ "${failures}" -ne 0 ]]; then
  echo "FAIL: ${failures} check(s) failed across ${case_count} cases" >&2
  exit 1
fi
echo "PASS: ${case_count} cases"
