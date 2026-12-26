#!/usr/bin/env bash
# Probe a quarantined Spot host with pinned tests, then release that same worker.
set -euo pipefail
host=${1:?usage: spot-requalify.sh HOST}
dir=$(cd "$(dirname "$0")" && pwd)
admin() { ssh headcrash "python3 - $*" < "$dir/spot-admin.py"; }
wid=$(admin quarantined "$host")
# Require the marker as well as exit 0: a truncated probe script would exit 0 too.
ssh "$host" 'nativelink/spot-probe.sh probe' < /dev/null | grep '^SPOT_PROBE_OK '
admin release "$host" "$wid"
