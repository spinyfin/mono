#!/bin/bash
# Fails when anything the diff viewer is built from lives under tools/boss.
# Takes the file listing everything the viewer depends on, then the viewer's
# own targets, which that file must name.
set -euo pipefail

deps="$PWD/$1"
shift

under_boss() {
    /usr/bin/grep -E '^(@@?)?//tools/boss([/:]|$)' "$@"
}

# The pattern must still recognise such a label, or an empty result below
# would mean nothing.
for label in '//tools/boss/app-macos:boss_mac_app_lib' '//tools/boss:all' '@@//tools/boss/protocol:protocol'; do
    if ! echo "$label" | under_boss >/dev/null; then
        echo "the pattern no longer matches $label" >&2
        exit 1
    fi
done
if echo '//tools/bossy:thing' | under_boss >/dev/null; then
    echo "the pattern matches a label outside tools/boss" >&2
    exit 1
fi

# The list must really be the viewer's dependencies.
for target in "$@"; do
    # A label without a target name means the one named after its package.
    [[ $target == *:* ]] || target="$target:${target##*/}"
    if ! /usr/bin/grep -qxF "$target" "$deps"; then
        echo "$target is not in the dependency list, so the list cannot be trusted" >&2
        exit 1
    fi
done

if found=$(under_boss "$deps"); then
    echo "the diff viewer must not depend on anything under tools/boss, but it depends on:" >&2
    echo "$found" >&2
    exit 1
fi
