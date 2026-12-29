#!/usr/bin/env bash
# Build the Boss iOS app for a physical iPhone, sign it with a local Apple
# Development identity, and install it with `xcrun devicectl device install app`.
#
# CI never runs this. CI builds //tools/boss/app-ios:BossIOS ad-hoc with no
# secrets. Team, identity and provisioning profile stay on this Mac
# and are not in the repository.
#
# Usage:
#   tools/boss/app-ios/scripts/install-on-iphone.sh \
#     --team TEAMID \
#     --identity "Apple Development: Name (TEAMID)" \
#     --profile /path/to/BossIOS.mobileprovision \
#     [--device UDID-or-name] \
#     [--skip-install] \
#     [--requested]
#
# --requested runs every Bazel command here with --config=requested, so its
# remote actions go ahead of other queued builds. Use it only when the repo
# owner explicitly asked for this build; never for ordinary agent work. See
# .buildkite/README.md, "Remote execution priority".
#
# Environment (overridden by flags):
#   BOSS_IOS_DEVELOPMENT_TEAM
#   BOSS_IOS_CODESIGN_IDENTITY
#   BOSS_IOS_PROVISIONING_PROFILE
#   BOSS_IOS_DEVICE
set -euo pipefail

die() { echo "install-on-iphone: $*" >&2; exit 1; }
log() { echo "install-on-iphone: $*"; }

TEAM="${BOSS_IOS_DEVELOPMENT_TEAM:-}"
IDENTITY="${BOSS_IOS_CODESIGN_IDENTITY:-}"
PROFILE="${BOSS_IOS_PROVISIONING_PROFILE:-}"
DEVICE="${BOSS_IOS_DEVICE:-}"
SKIP_INSTALL=0
REQUESTED=0

usage() {
  sed -n '2,/^set -euo/{/^set /!p;}' "$0" | sed 's/^# \?//'
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --team) [[ $# -ge 2 && -n $2 && $2 != --* ]] || die "$1 requires a value"; TEAM="$2"; shift 2 ;;
    --identity) [[ $# -ge 2 && -n $2 && $2 != --* ]] || die "$1 requires a value"; IDENTITY="$2"; shift 2 ;;
    --profile) [[ $# -ge 2 && -n $2 && $2 != --* ]] || die "$1 requires a value"; PROFILE="$2"; shift 2 ;;
    --device) [[ $# -ge 2 && -n $2 && $2 != --* ]] || die "$1 requires a value"; DEVICE="$2"; shift 2 ;;
    --skip-install) SKIP_INSTALL=1; shift ;;
    --requested) REQUESTED=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) die "unknown argument: $1 (see --help)" ;;
  esac
done

[[ ${#TEAM} -eq 10 ]] || die "need --team / BOSS_IOS_DEVELOPMENT_TEAM (10-character Apple team id)"
[[ -n $IDENTITY ]] || die "need --identity / BOSS_IOS_CODESIGN_IDENTITY (from security find-identity -v -p codesigning)"
[[ -n $PROFILE ]] || die "need --profile / BOSS_IOS_PROVISIONING_PROFILE (path to a .mobileprovision for dev.spinyfin.bossios)"
[[ -f $PROFILE ]] || die "provisioning profile not found: $PROFILE"

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
root=$here
while [[ $root != / ]]; do
  if [[ -f $root/MODULE.bazel ]]; then
    break
  fi
  root=$(dirname "$root")
done
[[ -f $root/MODULE.bazel ]] || die "could not find MODULE.bazel above $here"

build_flags=(
  --ios_multi_cpus=arm64
  --apple_platform_type=ios
  --features=disable_legacy_signing
  --remote_download_outputs=toplevel
)
if ((REQUESTED)); then
  build_flags+=(--config=requested)
fi

log "building //tools/boss/app-ios:BossIOS (arm64 device slice)"
(
  cd "$root"
  bazel build "${build_flags[@]}" //tools/boss/app-ios:BossIOS
)

ipa_path=
if [[ -f $root/bazel-bin/tools/boss/app-ios/BossIOS.ipa ]]; then
  ipa_path=$root/bazel-bin/tools/boss/app-ios/BossIOS.ipa
else
  queried=$(
    cd "$root"
    bazel cquery "${build_flags[@]}" --output=files //tools/boss/app-ios:BossIOS \
      | grep '\.ipa$' | tail -n 1
  )
  [[ -n $queried ]] || die "bazel did not produce a .ipa"
  if [[ -f $queried ]]; then
    ipa_path=$queried
  elif [[ -f $root/$queried ]]; then
    ipa_path=$root/$queried
  else
    die "ipa path from cquery is not a file: $queried"
  fi
fi
log "ipa $ipa_path"

work=$(mktemp -d "${TMPDIR:-/tmp}/boss-ios-install.XXXXXX")
cleanup() { rm -rf "$work"; }
trap cleanup EXIT

source "$here/ipa-signing.sh"
ipa_unpack "$ipa_path" "$work"
ipa_prepare_profile "$PROFILE" "$app" "$work"

log "signing with $IDENTITY"
codesign --force --sign "$IDENTITY" --entitlements "$work/entitlements.plist" "$app"

dump=$(codesign -dv --verbose=4 "$app" 2>&1) || die "codesign -dv failed after signing"
echo "$dump" | grep -q 'Signature=adhoc' && die "the app is still ad-hoc; the identity was not used"
echo "$dump" | grep -q "TeamIdentifier=$TEAM" || die "signed app is not team $TEAM"$'\n'"$dump"
echo "$dump" | grep -E -q 'Authority=Apple (Development|iPhone Developer):' \
  || die "signed app is not an Apple Development identity"$'\n'"$dump"
log "signature ok (Apple Development, team $TEAM)"

if ((SKIP_INSTALL)); then
  stage_dir=$(mktemp -d "${TMPDIR:-/tmp}/boss-ios-signed.XXXXXX")
  staged=$stage_dir/Boss.app
  cp -R "$app" "$staged"
  log "skipping install; signed app copied to $staged"
  exit 0
fi

pick_device() {
  local json=$work/devices.json
  xcrun devicectl list devices --json-output "$json" >/dev/null
  python3 -c '
import json, sys
path, wanted = sys.argv[1], sys.argv[2]
data = json.load(open(path))
devices = data.get("result", data).get("devices", [])
usable = []
for device in devices:
    hardware = device.get("hardwareProperties") or {}
    connection = device.get("connectionProperties") or {}
    props = device.get("deviceProperties") or {}
    product = str(hardware.get("productType") or "")
    platform = str(hardware.get("platform") or props.get("platform") or "")
    if "iphone" not in product.lower() and platform.lower() not in ("ios", "iphoneos"):
        continue
    tunnel = str(connection.get("tunnelState") or "").lower()
    if tunnel == "unavailable":
        continue
    udid = device.get("identifier") or hardware.get("udid") or device.get("coreDeviceIdentifier") or ""
    # Xcode and the developer portal show the hardware UDID, not the CoreDevice id.
    hardware_udid = str(hardware.get("udid") or "")
    name = props.get("name") or hardware.get("name") or udid
    transport = str(connection.get("transportType") or tunnel or "")
    usable.append((udid, name, transport, hardware_udid))

if wanted:
    for udid, name, transport, hardware_udid in usable:
        if wanted in (udid, name, hardware_udid):
            print(udid)
            sys.exit(0)
    print(f"no connected device matching {wanted!r}. seen:", file=sys.stderr)
    for udid, name, transport, hardware_udid in usable:
        print(f"  {name}  {udid}  {hardware_udid}  {transport}", file=sys.stderr)
    sys.exit(2)

if len(usable) == 1:
    print(usable[0][0])
    sys.exit(0)
if not usable:
    print("no iPhone is connected over USB or paired Wi-Fi. Plug one in, trust this Mac, and retry.", file=sys.stderr)
    sys.exit(2)
print("more than one device is connected; pass --device UDID:", file=sys.stderr)
for udid, name, transport, hardware_udid in usable:
    print(f"  {name}  {udid}  {hardware_udid}  {transport}", file=sys.stderr)
sys.exit(2)
' "$json" "$1"
}

udid=$(pick_device "$DEVICE") || exit $?
log "installing on $udid"
xcrun devicectl device install app --device "$udid" "$app"
log "installed. Open Boss on the iPhone, then pair with bossctl devices pair."
