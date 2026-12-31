#!/usr/bin/env bash
# Usage: sign-boss-ios.sh <unsigned.ipa> <signed.ipa> <version> <build-number>
# App Store signing with a per-invocation keychain; never uses a host identity.
set -euo pipefail
set +x

SCRIPT_DIR=$(dirname "${BASH_SOURCE[0]}")
INSTALLER_DIR="${SCRIPT_DIR}/../../installer"
LOG_PREFIX=sign-boss-ios
SIGNING_PRODUCT=BossIOS
SIGNING_DOC=tools/boss/docs/runbooks/boss-ios-testflight-release.md
IDENTITY_SETTING=BOSS_IOS_DISTRIBUTION_IDENTITY
TEAM_SETTING=BOSS_DEVELOPER_TEAM_ID
KEYCHAIN_SETTING=BOSS_IOS_CODESIGN_KEYCHAIN
KEYCHAIN_PASSWORD_SETTING=BOSS_IOS_CODESIGN_KEYCHAIN_PASSWORD
P12_SETTING=BOSS_IOS_DISTRIBUTION_P12_BASE64
P12_PASSWORD_SETTING=BOSS_IOS_DISTRIBUTION_P12_PASSWORD
PROFILE_SETTING=BOSS_IOS_PROVISIONING_PROFILE_BASE64
PROBE_TIMEOUT_SETTING=BOSS_IOS_CODESIGN_PROBE_TIMEOUT_SECONDS
IDENTITY_NAME_PREFIX="Apple Distribution: "
IDENTITY_FAILURE_HELP=("Nothing was released. See ${SIGNING_DOC} for the Buildkite secrets.")
WRONG_CERTIFICATE_NOTE="TestFlight requires an Apple Distribution certificate."
WRONG_TEAM_NOTE="The certificate must belong to the provisioning profile's team."
SCRATCH_PREFIX=boss-ios-sign.
IMPORT_KEYCHAIN_NAME=boss-ios-signing.keychain-db
APPLE_INTERMEDIATE_CN="Apple Worldwide Developer Relations Certification Authority"
APPLE_INTERMEDIATES=(
  "G3|dcf21878c77f4198e4b4614f03d696d89c66c66008d4244e1b99161aac91601f|WWDR G3|${INSTALLER_DIR}/certs/AppleWWDRCAG3.cer"
  "G6|bdd4ed6e74691f0c2bfd01be0296197af1379e0418e2d300efa9c3bef642ca30|WWDR G6|${INSTALLER_DIR}/certs/AppleWWDRCAG6.cer"
)
source "${INSTALLER_DIR}/signing-keychain.sh"
source "${SCRIPT_DIR}/ipa-signing.sh"

[[ $# -eq 4 ]] || die "usage: $0 <unsigned.ipa> <signed.ipa> <version> <build-number>"
input=$1 output=$2 version=$3 build=$4
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "version must be three decimal components"
[[ $build =~ ^[1-9][0-9]*$ ]] || die "build number must be a positive integer"
[[ -f $input ]] || die "missing IPA: $input"
[[ ! -e $output ]] || die "output already exists: $output"
for setting in BOSS_IOS_DISTRIBUTION_P12_BASE64 BOSS_IOS_DISTRIBUTION_P12_PASSWORD BOSS_IOS_PROVISIONING_PROFILE_BASE64; do
  [[ -n ${!setting:-} ]] || die "missing ${setting}"
done
[[ -z ${BOSS_IOS_CODESIGN_KEYCHAIN:-} && -z ${BOSS_IOS_CODESIGN_KEYCHAIN_PASSWORD:-} ]] || die "host keychains are not supported"
require_tools python3 plutil ditto unzip
resolve_identity
probe_private_key
ipa_unpack "$input" "$WORK"
plist="$app/Info.plist"
[[ $(plutil -extract CFBundleIdentifier raw -o - "$plist") == dev.spinyfin.bossios ]] || die "unexpected bundle identifier"
plutil -replace CFBundleShortVersionString -string "$version" "$plist"
plutil -replace CFBundleVersion -string "$build" "$plist"
plutil -replace BossFullVersion -string "$version ($build)" "$plist"

printf '%s' "$BOSS_IOS_PROVISIONING_PROFILE_BASE64" | base64 --decode >"$WORK/profile.mobileprovision" \
  || die "could not base64-decode $PROFILE_SETTING"
ipa_prepare_profile "$WORK/profile.mobileprovision" "$app" "$WORK" app-store
# Device lists identify development/ad-hoc profiles; ProvisionsAllDevices
# identifies enterprise distribution, which is also not an App Store profile.
python3 -c '
import datetime, hashlib, plistlib, sys
with open(sys.argv[1], "rb") as source:
    profile = plistlib.load(source)
def require(condition, message):
    if not condition:
        sys.exit("sign-boss-ios: " + message)
require(profile["Entitlements"].get("get-task-allow") is False, "profile must disable get-task-allow")
require("ProvisionedDevices" not in profile, "profile lists devices; App Store profile required")
require(not profile.get("ProvisionsAllDevices"), "enterprise profile cannot be used for TestFlight")
expiry = profile.get("ExpirationDate")
require(isinstance(expiry, datetime.datetime), "profile has no expiration date")
require(expiry.replace(tzinfo=datetime.timezone.utc) > datetime.datetime.now(datetime.timezone.utc), "provisioning profile has expired")
require(any(hashlib.sha1(cert).hexdigest().upper() == sys.argv[2] for cert in profile.get("DeveloperCertificates", [])), "profile does not contain the signing certificate")
' "$WORK/profile.plist" "$IDENTITY_HASH"

# Framework bundles and dylibs are signed inside-out; extensions need their
# own profiles and are refused until that capability is explicitly added.
[[ -z $(find "$app" -type d \( -name '*.appex' -o -name '*.app' \) ! -path "$app" -print) ]] || die "embedded apps/extensions need separate provisioning profiles"
while IFS= read -r -d '' nested; do
  codesign --force --sign "$IDENTITY_HASH" "${KEYCHAIN_ARGS[@]}" "$nested"
done < <(find "$app" -depth \( -name '*.framework' -o -name '*.dylib' \) -print0)
codesign --force --sign "$IDENTITY_HASH" "${KEYCHAIN_ARGS[@]}" --entitlements "$WORK/entitlements.plist" "$app"
codesign --verify --deep --strict "$app"
info=$(codesign -d --verbose=4 "$app" 2>&1)
[[ $(signature_field "$info" TeamIdentifier) == "$TEAM" ]] || die "signed app has wrong team"
[[ $info == *"Authority=${IDENTITY_NAME}"* ]] || die "signed app has wrong identity"
[[ $(plutil -extract CFBundleIdentifier raw -o - "$plist") == dev.spinyfin.bossios ]] || die "signed bundle identifier changed"
[[ $(plutil -extract CFBundleShortVersionString raw -o - "$plist") == "$version" ]] || die "marketing version changed"
[[ $(plutil -extract CFBundleVersion raw -o - "$plist") == "$build" ]] || die "build number changed"
[[ $(plutil -extract BossFullVersion raw -o - "$plist") == "$version ($build)" ]] || die "full version changed"
codesign -d --entitlements :- "$app" >"$WORK/signed-entitlements.plist"
python3 -c '
import plistlib, sys
with open(sys.argv[1], "rb") as source:
    expected = plistlib.load(source)
with open(sys.argv[2], "rb") as source:
    actual = plistlib.load(source)
if actual != expected:
    sys.exit("sign-boss-ios: signed entitlements differ from the requested entitlements")
' "$WORK/entitlements.plist" "$WORK/signed-entitlements.plist"
ditto -c -k --norsrc --noextattr --noqtn --keepParent "$WORK/ipa/Payload" "$WORK/signed.ipa"
mkdir -p "$(dirname "$output")"
mv "$WORK/signed.ipa" "$output"
log "signed and verified $output: $version ($build)"
