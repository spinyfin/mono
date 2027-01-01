#!/bin/bash
# Runs the real demo binary on a small patch in both appearances and layouts, and with each way
# of giving it file contents, then benchmarks it. It must work headless, so this also covers a
# window that is never presented.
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

"$demo" capture "$TEST_TMPDIR/sample.patch" --mode side-by-side \
    --size 400x200 --output "$TEST_TMPDIR/side-by-side.png"
test -s "$TEST_TMPDIR/side-by-side.png"

printf '%s\n' 'struct Sample {' '    let name = "before"' '}' >"$TEST_TMPDIR/old.swift"
printf '%s\n' 'struct Sample {' '    let name = "after"' '}' >"$TEST_TMPDIR/new.swift"
mkdir -p "$TEST_TMPDIR/base"
cp "$TEST_TMPDIR/old.swift" "$TEST_TMPDIR/base/sample.swift"

capture() {
    local name=$1
    shift
    "$demo" capture "$@" --size 400x200 --output "$TEST_TMPDIR/$name.png"
    test -s "$TEST_TMPDIR/$name.png"
}
capture base "$TEST_TMPDIR/sample.patch" --base "$TEST_TMPDIR/old.swift"
capture base-dir "$TEST_TMPDIR/sample.patch" --base-dir "$TEST_TMPDIR/base"
# Not the patch's base, which the header says.
capture mismatched "$TEST_TMPDIR/sample.patch" --base "$TEST_TMPDIR/new.swift"
capture computed "$TEST_TMPDIR/old.swift" "$TEST_TMPDIR/new.swift"
"$demo" time "$TEST_TMPDIR/old.swift" "$TEST_TMPDIR/new.swift" --runs 2

expect_different() {
    # cmp exits 1 only when it ran and the files differ.
    local status=0
    /usr/bin/cmp -s "$TEST_TMPDIR/$1.png" "$TEST_TMPDIR/$2.png" || status=$?
    if [[ $status -ne 1 ]]; then
        echo "expected different $1 and $2 captures, cmp exited $status" >&2
        exit 1
    fi
}
expect_different light dark
expect_different light side-by-side
expect_different base mismatched
expect_different light computed

{
    i=1
    while [ "$i" -le 40 ]; do
        echo "line $i"
        i=$((i + 1))
    done
} >"$TEST_TMPDIR/expand-old.txt"
{
    i=1
    while [ "$i" -le 40 ]; do
        if [ "$i" -eq 12 ]; then echo "changed 12"; else echo "line $i"; fi
        i=$((i + 1))
    done
} >"$TEST_TMPDIR/expand-new.txt"
capture expand-closed "$TEST_TMPDIR/expand-old.txt" "$TEST_TMPDIR/expand-new.txt" --expand closed
capture expand-step "$TEST_TMPDIR/expand-old.txt" "$TEST_TMPDIR/expand-new.txt" --expand step
capture expand-all "$TEST_TMPDIR/expand-old.txt" "$TEST_TMPDIR/expand-new.txt" --expand all
expect_different expand-closed expand-step
expect_different expand-closed expand-all

# The commenting example brings its own patch and backend.
for state in compose failed conversation missing; do
    capture "comments-$state" --comments "$state"
done
capture comments-side-by-side --comments conversation --mode side-by-side
expect_different comments-compose comments-failed
expect_different comments-conversation comments-missing
expect_different comments-conversation comments-side-by-side

# Each section of the report must be there. Its times are not checked.
expect_keys() {
    local report=$1
    shift
    for key in "$@"; do
        if [[ $report != *"\"$key\""* ]]; then
            echo "no $key in the benchmark report: $report" >&2
            exit 1
        fi
    done
}
expect_keys "$("$demo" bench "$TEST_TMPDIR/sample.patch")" firstFrameMS scrollStep jump addedWithLayersMB showsMoves
expect_keys "$("$demo" bench "$TEST_TMPDIR/sample.patch" --moves off)" showsMoves
expect_keys "$("$demo" bench "$TEST_TMPDIR/sample.patch" --base "$TEST_TMPDIR/old.swift")" contentsColouredMS
