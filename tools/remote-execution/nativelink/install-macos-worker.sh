#!/bin/bash
# Install a previously signed worker at the stable launchd/TCC path. Run from
# a trusted checkout on each Mac, after draining and booting out the worker.
set -euo pipefail
set +x

die() { echo "install-macos-worker: $*" >&2; exit 1; }
[[ $# -eq 1 ]] || die "usage: install-macos-worker.sh <signed-nativelink>"
[[ "$(uname -s)" == Darwin ]] || die "requires macOS"
[[ "$(id -u)" != 0 ]] || die "run as the worker's login user, not root"
[[ -f "$1" ]] || die "no such binary: $1"
if launchctl print "gui/$(id -u)/com.brianduff.nativelink" >/dev/null 2>&1; then
  die "drain the worker, then launchctl bootout gui/$(id -u)/com.brianduff.nativelink before installing"
fi
script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
signer="${script_dir}/../../boss/installer/sign-boss-app.sh"
destination="${HOME}/nativelink"
mkdir -p "${destination}"
stage="$(mktemp -d "${destination}/.install.XXXXXX")"
trap 'rm -rf -- "${stage}"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
install -m 755 "$1" "${stage}/nativelink"
bash "${signer}" verify-tool "${stage}/nativelink" com.brianduff.nativelink
# Rename on the same filesystem only after verification. Never truncate the
# old executable, and leave it intact on every verification failure.
[[ ! -d "${destination}/nativelink" ]] || die "destination is a directory"
mv -f "${stage}/nativelink" "${destination}/nativelink"
echo "Installed verified worker: ${destination}/nativelink"
echo "Grant access once in System Settings, then bootstrap the existing LaunchAgent. See macos-worker-signing.md."
