#!/usr/bin/env bash
set -euo pipefail
checked_in="$(cat "$1"; echo x)"
generated="$(cat "$2"; echo x)"
if [[ "$checked_in" != "$generated" ]]; then
  echo "Regenerate Sources/DriverRoutingLabels.swift from :driver_routing_labels_swift." >&2
  exit 1
fi
