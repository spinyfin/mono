#!/bin/bash
# Runs the real demo binary on a small patch in both appearances. It must work
# headless, so this also covers capture from a window that is never presented.
set -euo pipefail

demo="$PWD/$1"
# Not a here-document: the test sandbox refuses the temporary file it needs.
printf '%s\n' \
    'diff --git a/sample.swift b/sample.swift' \
    '--- a/sample.swift' \
    '+++ b/sample.swift' \
    '@@ -1,3 +1,3 @@' \
    ' struct Sample {' \
    '-    let name = "before"' \
    '+    let name = "after"' \
    ' }' >"$TEST_TMPDIR/sample.patch"

for appearance in light dark; do
    "$demo" capture "$TEST_TMPDIR/sample.patch" --appearance "$appearance" \
        --size 400x200 --output "$TEST_TMPDIR/$appearance.png"
    test -s "$TEST_TMPDIR/$appearance.png"
done

# cmp exits 1 only when it ran and the files differ.
status=0
/usr/bin/cmp -s "$TEST_TMPDIR/light.png" "$TEST_TMPDIR/dark.png" || status=$?
if [[ $status -ne 1 ]]; then
    echo "expected different light and dark captures, cmp exited $status" >&2
    exit 1
fi
