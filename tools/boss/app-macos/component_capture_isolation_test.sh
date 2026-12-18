#!/bin/bash
# Runs the real component_capture binary with none of the isolation variables
# set and checks that it neither tries to launch an engine nor writes the
# update log. The test sandbox makes a launch attempt fail, so it shows up in
# the output rather than as a running process.
set -euo pipefail

binary="$PWD/$1"
output="$TEST_TMPDIR/output.log"

unset BOSS_ENGINE_AUTOSTART BOSS_SOCKET_PATH BOSS_ENGINE_CMD
export BOSS_EVENTS_SOCKET="$TEST_TMPDIR/decoy-events.sock"

# A long settle gives any scheduled startup time to run before the process exits.
status=0
"$binary" --component work-history --appearance light --after 3 \
    --output "$TEST_TMPDIR/shot.png" >"$output" 2>&1 || status=$?
cat "$output"

[[ "$status" -eq 0 ]]
test -s "$TEST_TMPDIR/shot.png"
if grep -qi "launch engine" "$output"; then
    echo "component_capture tried to launch an engine" >&2
    exit 1
fi
updates="$(find "$HOME" -name Updates)"
if [[ -n "$updates" ]]; then
    echo "component_capture wrote the update log: $updates" >&2
    exit 1
fi

# --dry-run renders and prints the block without running boss.
fake="$TEST_TMPDIR/boss"
calls="$TEST_TMPDIR/boss-calls.log"
# printf, not a here-document: the test sandbox refuses bash's here-document temp file.
printf '%s\n' '#!/bin/bash' \
    "echo \"marker=\$CAPTURE_TEST_MARKER autostart=\${BOSS_ENGINE_AUTOSTART:-unset} args=\$*\" >>'$calls'" \
    "echo '{\"already_stored\": false, \"image_url\": \"http://127.0.0.1:1/x\"}'" >"$fake"
chmod +x "$fake"
export BOSS_BIN="$fake" CAPTURE_TEST_MARKER=inherited
attach=(--component work-history --appearance light --output "$TEST_TMPDIR/attach.png"
    --attach --caption-prefix After)

"$binary" "${attach[@]}" --dry-run >"$output" 2>&1
cat "$output"
grep -qF -- "- After: work-history, default state (light)" "$output"
[[ ! -e "$calls" ]]

# A real attach runs boss with the inherited environment, not the isolated one,
# and keeps its localhost links out of the output.
"$binary" "${attach[@]}" >"$output" 2>&1
cat "$output" "$calls"
grep -qF -- "marker=inherited autostart=unset args=attach $TEST_TMPDIR/attach.png --caption After: work-history, default state (light) --json" "$calls"
grep -qF -- "- After: work-history, default state (light)" "$output"
if grep -qF "127.0.0.1" "$output"; then
    echo "component_capture leaked an attachment link" >&2
    exit 1
fi
