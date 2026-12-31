#!/usr/bin/env bash
# Take a rustc self-profile of Rust targets through Bazel and summarize it.
#
#   tools/rustc-profile/profile.sh [--events EVENTS] [--filter] [--out DIR] //pkg:target...
#
# A target can be profiled once its BUILD rule opts in (see defs.bzl and the
# README). Each target is built with `-Zself-profile`; its profile is copied to
# DIR with a summary beside it, and the times of the actions that ran are
# printed from the build's execution log.
#
# EVENTS is the value of `-Zself-profile-events`:
#   default        (the default here) queries and compiler passes.
#   default,args   also what each query ran on, so costs can be named by
#                  function. Much slower to write and far larger: use it for
#                  one library at a time.
#
# Nothing here turns a cache off. A profile build has its own action key, so
# it compiles once and later runs of the same source are cache hits; edit the
# source to profile again.
set -euo pipefail

usage() {
    sed -n '2,4p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//' >&2
}

events=default
filter=0
out=
while (($#)); do
    case "$1" in
        --events)
            events=${2:?--events needs a value}
            shift 2
            ;;
        --filter)
            filter=1
            shift
            ;;
        --out)
            out=${2:?--out needs a directory}
            shift 2
            ;;
        -h | --help)
            usage
            exit 0
            ;;
        -*)
            usage
            exit 2
            ;;
        *) break ;;
    esac
done
if (($# == 0)); then
    usage
    exit 2
fi
target_name() {
    local label=${1#//}
    label=${label//:/__}
    printf '%s\n' "${label//\//_}"
}

seen_names=()
for target in "$@"; do
    if [[ $target != //*:* ]]; then
        echo "profile.sh: name each target in full, as //package:name (got $target)" >&2
        exit 2
    fi
    name=$(target_name "$target")
    for seen in "${seen_names[@]+"${seen_names[@]}"}"; do
        if [[ $seen == "$name" ]]; then
            echo "profile.sh: targets produce the same output name '$name' (got $target)" >&2
            exit 2
        fi
    done
    seen_names+=("$name")
done

if [[ -n $out ]]; then
    mkdir -p "$out"
    out=$(cd "$out" && pwd)
fi
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
cd "$here/../.."
out=${out:-$(mktemp -d "${TMPDIR:-/tmp}/rustc-profile.XXXXXX")}
out=$(cd "$out" && pwd)

# rules_rust matches the part before `@` as a prefix of the target's label, so
# `//pkg:app` also covers `//pkg:app_test` when both are built here.
flags=(
    --//tools/rustc-profile:enabled=true
    --output_groups=+self_profile
    --remote_download_outputs=toplevel
)
if ((filter)); then
    flags+=("--@rules_rust//rust/settings:zself_profile_filter=//tools/rustc-profile:slim_self_profile")
fi
for target in "$@"; do
    flags+=("--@rules_rust//rust/settings:zself_profile_events=${target}@${events}")
done

bazel build "${flags[@]}" "--execution_log_json_file=$out/execution.json" -- "$@"

found=0
for target in "$@"; do
    name=$(target_name "$target")
    # The profile directory is one of the target's outputs. One compiler
    # process writes one file into it, and because the directory is an output
    # a file from an earlier profile cannot be left in it.
    while IFS= read -r directory; do
        [[ $directory == *_self-profile ]] || continue
        for profile in "$directory"/*.mm_profdata; do
            [[ -e $profile ]] || continue
            cp -f "$profile" "$out/$name.mm_profdata"
            chmod u+w "$out/$name.mm_profdata"
            stats="${profile%.mm_profdata}.filter_stats.txt"
            if [[ -e $stats ]]; then
                cp -f "$stats" "$out/$name.filter_stats.txt"
                chmod u+w "$out/$name.filter_stats.txt"
                echo "stats: $out/$name.filter_stats.txt"
                cat "$out/$name.filter_stats.txt"
            fi
            "$here/summarize_self_profile.py" "$out/$name.mm_profdata" --callers evaluate_obligation >"$out/$name.txt"
            echo "profile: $out/$name.mm_profdata"
            echo "summary: $out/$name.txt"
            found=$((found + 1))
        done
    done < <(bazel cquery "${flags[@]}" --output=files -- "$target" 2>/dev/null)
done

if ((found == 0)); then
    echo "profile.sh: no profile was written. Does each target's BUILD rule opt in? See $here/README.md" >&2
    exit 1
fi
"$here/action_times.py" "$out/execution.json" --match Rustc
