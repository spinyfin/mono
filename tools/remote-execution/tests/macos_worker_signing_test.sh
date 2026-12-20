#!/bin/bash
# Drive the real signer/installer with the existing Apple-tool stand-ins.
set -euo pipefail
trap 'echo "FAIL at line ${LINENO}: ${BASH_COMMAND}" >&2' ERR
workspace="${TEST_SRCDIR:?}/${TEST_WORKSPACE:?}"
signer="${workspace}/tools/boss/installer/sign-boss-app.sh"
installer="${workspace}/tools/remote-execution/nativelink/install-macos-worker.sh"
root="${TEST_TMPDIR:?}/worker-signing"
mkdir -p "${root}/bin" "${root}/state" "${root}/home/nativelink"
export HOME="${root}/home" FAKE_STATE="${root}/state"
export BOSS_DEVELOPER_TEAM_ID=ABCDE12345
export BOSS_DEVELOPER_ID_APPLICATION='Developer ID Application: Example Org (ABCDE12345)'
printf '  1) 1111111111111111111111111111111111111111 "%s"\n' \
  "${BOSS_DEVELOPER_ID_APPLICATION}" >"${FAKE_STATE}/identities"
for tool in codesign security openssl; do
  cp "${workspace}/tools/boss/installer/testdata/fake_apple_tools.sh" "${root}/bin/${tool}"
done
# The real signatures are embedded. The shared Apple stand-in stores them in
# sidecars, so the install stand-in must copy that sidecar along with the file.
printf '%s\n' '#!/bin/bash' 'set -euo pipefail' \
  '[[ "$1" == -m && "$2" == 755 ]]' 'cp "$3" "$4"' 'chmod 755 "$4"' \
  'if [[ -f "$3.fakesig" ]]; then cp "$3.fakesig" "$4.fakesig"; fi' >"${root}/bin/install"
printf '%s\n' '#!/bin/bash' 'echo Darwin' >"${root}/bin/uname"
printf '%s\n' '#!/bin/bash' 'echo 501' >"${root}/bin/id"
printf '%s\n' '#!/bin/bash' 'exit "${FAKE_LAUNCHCTL_RC:-1}"' >"${root}/bin/launchctl"
chmod +x "${root}/bin/"*
export PATH="${root}/bin:${PATH}"
id=com.brianduff.nativelink
fail() { echo "FAIL: $*" >&2; exit 1; }
assert_same_bytes() {
  local first second
  first="$(od -An -v -tx1 "$1")"
  second="$(od -An -v -tx1 "$2")"
  [[ "${first}" == "${second}" ]] || fail "file bytes differ: $1 and $2"
}
reject() {
  local expected="$1"
  shift
  if "$@" >"${root}/out" 2>&1; then fail "unexpected success: $*"; fi
  grep -qF -- "${expected}" "${root}/out" || { cat "${root}/out"; fail "missing ${expected}"; }
}
for version in one two; do
  printf '\317\372\355\376%s' "${version}" >"${root}/${version}"
  bash "${signer}" sign-tool "${root}/${version}" "${id}"
  codesign -d -r- "${root}/${version}" >"${root}/${version}.req"
done
assert_same_bytes "${root}/one.req" "${root}/two.req"
grep -qF -- '--force --options runtime --timestamp --identifier com.brianduff.nativelink --requirements =designated =>' "${FAKE_STATE}/log"
grep -qF -- '--verify --strict --verbose=2 -R =identifier' "${FAKE_STATE}/log"
# Literal requirements need the source prefix; otherwise codesign reads a file.
reject 'requirement source must start with =' codesign --requirements 'designated => anchor apple' "${root}/one"
reject 'requirement source must start with =' codesign --verify -R 'anchor apple' "${root}/one"
reject 'not a Mach-O' bash "${signer}" sign-tool "${FAKE_STATE}/identities" "${id}"
reject 'BOSS_DEVELOPER_ID_APPLICATION is not set' env -u BOSS_DEVELOPER_ID_APPLICATION \
  bash "${signer}" sign-tool "${root}/one" "${id}"
reject 'expected ABCDE12345' env FAKE_DISPLAY_TEAM=ZZZZZ99999 \
  bash "${signer}" verify-tool "${root}/one" "${id}"
reject 'hardened runtime' env 'FAKE_DISPLAY_FLAGS=0x0(none)' \
  bash "${signer}" verify-tool "${root}/one" "${id}"
reject 'ad-hoc signed' env 'FAKE_DISPLAY_FLAGS=0x2(adhoc)' \
  bash "${signer}" verify-tool "${root}/one" "${id}"
reject 'no secure timestamp' env FAKE_DISPLAY_NO_TIMESTAMP=1 \
  bash "${signer}" verify-tool "${root}/one" "${id}"
reject 'signing identifier' bash "${signer}" verify-tool "${root}/one" com.example.other
requirement="$(sed 's/^designated => //' "${root}/one.req")"
reject 'differs from the stable' env "FAKE_REQUIREMENT_TEXT=${requirement} and certificate leaf = H\"abcd\"" \
  bash "${signer}" verify-tool "${root}/one" "${id}"
reject 'cdhash' env 'FAKE_REQUIREMENT_TEXT=cdhash H"abcd"' \
  bash "${signer}" verify-tool "${root}/one" "${id}"

# Installing never needs signing credentials and never replaces the old
# worker on failure (including tampered/unsigned input and a loaded job).
unset BOSS_DEVELOPER_ID_APPLICATION
printf old >"${HOME}/nativelink/nativelink"
cp "${HOME}/nativelink/nativelink" "${root}/old"
reject 'before installing' env FAKE_LAUNCHCTL_RC=0 bash "${installer}" "${root}/one"
assert_same_bytes "${root}/old" "${HOME}/nativelink/nativelink"
reject 'codesign --verify --strict rejected' env FAKE_CODESIGN_VERIFY_RC=1 bash "${installer}" "${root}/one"
assert_same_bytes "${root}/old" "${HOME}/nativelink/nativelink"
reject 'expected ABCDE12345' env FAKE_DISPLAY_TEAM=ZZZZZ99999 bash "${installer}" "${root}/one"
assert_same_bytes "${root}/old" "${HOME}/nativelink/nativelink"
printf '\317\372\355\376unsigned' >"${root}/unsigned"
reject 'codesign --verify --strict rejected' bash "${installer}" "${root}/unsigned"
assert_same_bytes "${root}/old" "${HOME}/nativelink/nativelink"
bash "${installer}" "${root}/one"
assert_same_bytes "${root}/one" "${HOME}/nativelink/nativelink"
bash "${installer}" "${root}/two"
assert_same_bytes "${root}/two" "${HOME}/nativelink/nativelink"
reject 'BOSS_DEVELOPER_TEAM_ID must be' env -u BOSS_DEVELOPER_TEAM_ID bash "${installer}" "${root}/one"
assert_same_bytes "${root}/two" "${HOME}/nativelink/nativelink"
[[ -z "$(find "${HOME}/nativelink" -name '.install.*' -print)" ]] || fail 'staging directory leaked'
echo 'PASS: stable requirements across two builds; bad signatures rejected; install preserves old binary on failure'
