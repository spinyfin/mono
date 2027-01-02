#!/bin/bash
set -euo pipefail
export RUNFILES_DIR="${RUNFILES_DIR:-${TEST_SRCDIR:-$0.runfiles}}"
exec "$RUNFILES_DIR/_main/tools/boss/app-macos/RunbookPrototype/runbook_prototype_bin" "$@"
