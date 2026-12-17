#!/bin/bash
# Run the real helper against this shell, which owns no window. Whatever this
# machine grants, it must fail with a named code and write nothing. The helper
# never prompts, and this opens no window.
set -uo pipefail

helper="$1"
output="${TEST_TMPDIR}/shot.png"

report="$("$helper" capture --pid "$$" --title "no such window" \
  --output "$output" --timeout-ms 10000)"
status=$?
echo "exit=${status} report=${report}"

if [[ $status -eq 0 ]]; then
  echo "FAIL: capture of a process without windows succeeded" >&2
  exit 1
fi
if [[ -e "$output" ]]; then
  echo "FAIL: an image was written" >&2
  exit 1
fi
pattern='"code":"(screen_recording_denied|gui_session_unavailable|window_not_found|capture_timeout)"'
if ! [[ "$report" =~ $pattern ]]; then
  echo "FAIL: not a named capability failure" >&2
  exit 1
fi
