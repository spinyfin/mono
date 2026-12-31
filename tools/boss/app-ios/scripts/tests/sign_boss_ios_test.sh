#!/usr/bin/env bash
# Exercise the real signer with fake Apple tools; no host keychain or identity.
set -euo pipefail
workspace="${TEST_SRCDIR:?}/${TEST_WORKSPACE:?}"
root="${TEST_TMPDIR:?}/ios-sign"
signer="$workspace/tools/boss/app-ios/scripts/sign-boss-ios.sh"
mkdir -p "$root/bin"
for tool in security plutil openssl base64 ditto; do
  cp "$workspace/tools/boss/installer/testdata/fake_apple_tools.sh" "$root/bin/$tool"
  chmod +x "$root/bin/$tool"
done
mkdir -p "$root/bin/real"
cp "$workspace/tools/boss/installer/testdata/fake_apple_tools.sh" "$root/bin/real/codesign"
chmod +x "$root/bin/real/codesign"
printf '%s\n' \
  '#!/usr/bin/env bash' \
  'args=("$@")' \
  'for ((i=0; i<${#args[@]}; i++)); do' \
  '  if [[ ${args[i]} == --entitlements && $((i+1)) -lt ${#args[@]} && ${args[i+1]} != ":-" ]]; then' \
  '    cp "${args[i+1]}" "$FAKE_STATE/entitlements.plist"' \
  '  fi' \
  'done' \
  'exec "$(dirname "$0")/real/codesign" "$@"' >"$root/bin/codesign"
chmod +x "$root/bin/codesign"
export PATH="$root/bin:$PATH"
export BOSS_DEVELOPER_TEAM_ID=ABCDE12345
export BOSS_IOS_DISTRIBUTION_IDENTITY="Apple Distribution: Example (ABCDE12345)"
export BOSS_IOS_DISTRIBUTION_P12_PASSWORD=fixture-password
hash=$(python3 -c 'import hashlib; print(hashlib.sha1(b"fixture certificate").hexdigest().upper())')

prepare() {
  local scenario=$1 issuer=${2:-wwdr3}
  case_dir="$root/$scenario-$issuer"
  mkdir -p "$case_dir/state" "$case_dir/tmp"
  export FAKE_STATE="$case_dir/state" TMPDIR="$case_dir/tmp"
  : >"$FAKE_STATE/log"
  : >"$FAKE_STATE/identities"
  printf '%s\n' "$case_dir/login.keychain-db" >"$FAKE_STATE/search-list"
  cp "$FAKE_STATE/search-list" "$case_dir/search-list.before"
  export BOSS_IOS_DISTRIBUTION_P12_BASE64
  BOSS_IOS_DISTRIBUTION_P12_BASE64=$(printf 'fake-p12 %s\n%s %s\tissuer=%s\n' \
    "$BOSS_IOS_DISTRIBUTION_P12_PASSWORD" "$hash" "$BOSS_IOS_DISTRIBUTION_IDENTITY" "$issuer" | base64 | tr -d '\n')
  export BOSS_IOS_PROVISIONING_PROFILE_BASE64
  BOSS_IOS_PROVISIONING_PROFILE_BASE64=$(python3 -c '
import base64, datetime, plistlib, sys, zipfile
root, scenario = sys.argv[1:]
info = {"CFBundleIdentifier": "dev.spinyfin.bossios", "CFBundleExecutable": "Boss",
        "CFBundleVersion": "0", "CFBundleShortVersionString": "0.0.0", "BossFullVersion": "dev"}
profile = {"TeamIdentifier": ["ABCDE12345"],
           "Entitlements": {"application-identifier": "ABCDE12345.dev.spinyfin.bossios",
                            "beta-reports-active": True,
                            "get-task-allow": False},
           "DeveloperCertificates": [b"fixture certificate"],
           "ExpirationDate": datetime.datetime.now() + datetime.timedelta(days=365)}
if scenario == "team": profile["TeamIdentifier"] = ["OTHER12345"]
if scenario == "appid": profile["Entitlements"]["application-identifier"] = "ABCDE12345.other"
if scenario == "debug": profile["Entitlements"]["get-task-allow"] = True
if scenario == "missing-debug": del profile["Entitlements"]["get-task-allow"]
if scenario == "missing-beta": del profile["Entitlements"]["beta-reports-active"]
if scenario == "false-beta": profile["Entitlements"]["beta-reports-active"] = False
if scenario == "devices": profile["ProvisionedDevices"] = []
if scenario == "enterprise": profile["ProvisionsAllDevices"] = True
if scenario == "expired": profile["ExpirationDate"] = datetime.datetime(2000, 1, 1)
if scenario == "certificate": profile["DeveloperCertificates"] = [b"another certificate"]
if scenario == "bundle": info["CFBundleIdentifier"] = "other.app"
with zipfile.ZipFile(root + "/input.ipa", "w") as ipa:
    ipa.writestr("Payload/Boss.app/Info.plist", plistlib.dumps(info))
    ipa.writestr("Payload/Boss.app/Boss", b"executable")
    ipa.writestr("Payload/Boss.app/Frameworks/Example.framework/Info.plist", plistlib.dumps({"CFBundleIdentifier": "example.framework"}))
    ipa.writestr("Payload/Boss.app/Frameworks/Example.framework/Example", b"library")
    ipa.writestr("Payload/Boss.app/Frameworks/Example.framework/Libraries/inner.dylib", b"library")
print(base64.b64encode(plistlib.dumps(profile)).decode())
' "$case_dir" "$scenario")
}

run_signer() {
  rc=0
  bash "$signer" "$case_dir/input.ipa" "$case_dir/output.ipa" 1.0.0 42 >"$case_dir/output.log" 2>&1 || rc=$?
  # The search list and scratch tree must be restored after success and failure.
  diff "$case_dir/search-list.before" "$FAKE_STATE/search-list"
  [[ -z $(find "$TMPDIR" -mindepth 1 -print) ]]
  if grep -qF "$BOSS_IOS_DISTRIBUTION_P12_PASSWORD" "$case_dir/output.log"; then
    echo "password leaked" >&2; exit 1
  fi
}

for issuer in wwdr3 wwdr6; do
  prepare valid "$issuer"
  run_signer
  if [[ $rc != 0 ]]; then cat "$case_dir/output.log"; exit 1; fi
  shipped="$(cat "$case_dir/output.ipa")/Payload/Boss.app"
  [[ $(plutil -extract CFBundleVersion raw -o - "$shipped/Info.plist") == 42 ]]
  [[ $(plutil -extract BossFullVersion raw -o - "$shipped/Info.plist") == '1.0.0 (42)' ]]
  [[ -f $shipped/embedded.mobileprovision ]]
  grep -q 'add-certificates' "$FAKE_STATE/log"
  grep -q -- '--norsrc --noextattr --noqtn --keepParent' "$FAKE_STATE/log"
  # Verify beta-reports-active was included in the entitlements passed to codesign.
  python3 -c '
import plistlib, sys
with open(sys.argv[1], "rb") as source:
    entitlements = plistlib.load(source)
assert entitlements.get("beta-reports-active") is True, entitlements
' "$FAKE_STATE/entitlements.plist"
  # Read the actual command log: leaf library, enclosing framework, app seal.
  python3 -c '
import sys
lines = open(sys.argv[1]).read().splitlines()
signs = [line for line in lines if "codesign --force --sign" in line]
assert signs[0].endswith("inner.dylib"), signs
assert signs[1].endswith("Example.framework"), signs
assert signs[2].endswith("Boss.app"), signs
' "$FAKE_STATE/log"
done

for scenario in team appid debug missing-debug missing-beta false-beta devices enterprise expired certificate bundle; do
  prepare "$scenario"
  run_signer
  [[ $rc != 0 && ! -e $case_dir/output.ipa ]] || { echo "accepted $scenario"; exit 1; }
  if [[ $scenario == team ]]; then
    grep -q 'does not match the configured team ABCDE12345' "$case_dir/output.log"
  fi
  if [[ $scenario == missing-beta || $scenario == false-beta ]]; then
    grep -q 'beta-reports-active' "$case_dir/output.log"
  fi
  if grep -q -- 'codesign --force --sign' "$FAKE_STATE/log"; then
    echo "signed an app with invalid $scenario"; exit 1
  fi
done

prepare verify-failure
export FAKE_CODESIGN_VERIFY_RC=1
run_signer
[[ $rc != 0 && ! -e $case_dir/output.ipa ]]
unset FAKE_CODESIGN_VERIFY_RC
prepare missing-secret
unset BOSS_IOS_DISTRIBUTION_P12_BASE64
run_signer
[[ $rc != 0 && ! -e $case_dir/output.ipa ]]
grep -q 'missing BOSS_IOS_DISTRIBUTION_P12_BASE64' "$case_dir/output.log"
prepare bad-profile-base64
BOSS_IOS_PROVISIONING_PROFILE_BASE64='!!!not-base64!!!'
run_signer
[[ $rc != 0 && ! -e $case_dir/output.ipa ]]
grep -q 'BOSS_IOS_PROVISIONING_PROFILE_BASE64' "$case_dir/output.log"
echo "sign_boss_ios_test: profile rejection, nested signing, versions and cleanup passed"
