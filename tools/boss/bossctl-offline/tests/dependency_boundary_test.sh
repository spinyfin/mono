#!/usr/bin/env bash
# Use the audited Python runtime supplied by the hermetic Bazel test wrapper.
set -euo pipefail

ROOT="$TEST_SRCDIR/${TEST_WORKSPACE:-_main}"
export PYTHONPATH="$ROOT/tools/boss/engine/compile-query-graph${PYTHONPATH:+:$PYTHONPATH}"
exec python3 "$ROOT/tools/boss/bossctl-offline/tests/dependency_boundary_test.py" "$@"
