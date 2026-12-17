#!/bin/bash
# Exercise the actual component harness on the test executor's macOS runtime.
# Keep its screenshots as test outputs so transient OS-specific layout failures
# can be reviewed even when the developer's Mac runs a different SwiftUI build.
set -euo pipefail

binary="$PWD/$1"
plan="$TEST_TMPDIR/coordinator-chat-captures.json"
printf '{"timeoutSeconds":120,"captures":[' > "$plan"
separator=""
for state in history streaming failure; do
    settle=3
    if [[ "$state" == streaming ]]; then settle=1; fi
    printf '%s{"component":"coordinator-chat-growing-rows","state":"%s","after":%s,"output":"%s/%s.png"}' \
        "$separator" "$state" "$settle" "$TEST_UNDECLARED_OUTPUTS_DIR" "$state" >> "$plan"
    separator=,
done
printf ']}' >> "$plan"

"$binary" --plan "$plan" --attach --dry-run --caption-prefix "Coordinator row layout"
