#!/usr/bin/env bash
# Shared IPA layout, provisioning identifiers and concrete signing entitlements.
# Caller provides die(), log(), TEAM and a private work directory.
IPA_SIGNING_DIR=$(dirname "${BASH_SOURCE[0]}")

ipa_unpack() {
  local ipa_path=$1 work=$2
  unzip -q "$ipa_path" -d "$work/ipa"
  local apps=()
  shopt -s nullglob
  apps=("$work/ipa/Payload/"*.app)
  shopt -u nullglob
  [[ ${#apps[@]} -eq 1 ]] || die "expected one Payload/*.app in the ipa, found ${#apps[@]}"
  app=${apps[0]}
  log "app $app"

}

ipa_prepare_profile() {
  local profile=$1 app=$2 work=$3
  cp "$profile" "$app/embedded.mobileprovision"
  security cms -D -i "$profile" > "$work/profile.plist"

  local profile_team application_id app_entitlements
  profile_team=$(plutil -extract TeamIdentifier.0 raw -o - "$work/profile.plist" 2>/dev/null || true)
  [[ $profile_team == "$TEAM" ]] || die "profile team ${profile_team:-unknown} does not match --team $TEAM"

  application_id=$(plutil -extract Entitlements.application-identifier raw -o - "$work/profile.plist" 2>/dev/null || true)
  [[ $application_id == "$TEAM.dev.spinyfin.bossios" ]] \
    || die "profile application-identifier is ${application_id:-missing}; expected $TEAM.dev.spinyfin.bossios"

  app_entitlements=${IPA_SIGNING_DIR}/../entitlements/BossIOS.entitlements
  [[ -f $app_entitlements ]] || die "app entitlements not found: $app_entitlements"

  # The app claims what BossIOS.entitlements lists, plus the signing identifiers.
  # A profile permits wildcard groups; the app must claim concrete identifiers.
  python3 -c '
import plistlib, sys
profile_path, app_path, output_path, application_id, team = sys.argv[1:]
with open(profile_path, "rb") as source:
    permitted = plistlib.load(source)["Entitlements"]
with open(app_path, "rb") as source:
    entitlements = plistlib.load(source)
# codesign does not expand Xcode build variables.
groups = [
    group.replace("$(AppIdentifierPrefix)", team + ".")
    for group in entitlements.get("keychain-access-groups", [])
]
entitlements.update({
    "application-identifier": application_id,
    "com.apple.developer.team-identifier": team,
    "get-task-allow": permitted.get("get-task-allow", False),
    # The first group is where the app stores new Keychain items.
    "keychain-access-groups": list(dict.fromkeys([application_id, *groups])),
})
with open(output_path, "wb") as output:
    plistlib.dump(entitlements, output)
' "$work/profile.plist" "$app_entitlements" "$work/entitlements.plist" "$application_id" "$TEAM"

}
