#!/bin/bash
set -euo pipefail
export RUNFILES_DIR="${RUNFILES_DIR:-${TEST_SRCDIR:-$0.runfiles}}"
exec "$RUNFILES_DIR/_main/lib/swift/diff-viewer/ReviewPrototype/review_prototype_bin" "$@"
