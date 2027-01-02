#!/bin/bash
set -euo pipefail
binary="$1"
if [[ "$binary" != /* ]]; then binary="$PWD/$binary"; fi
# Exercise only Bazel runfiles, from a directory without checkout fixtures.
exec env -u BUILD_WORKSPACE_DIRECTORY -C "$TEST_TMPDIR" "$binary" "${2:---verify}"
