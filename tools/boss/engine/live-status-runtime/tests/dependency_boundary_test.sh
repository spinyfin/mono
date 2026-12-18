#!/usr/bin/env bash
set -euo pipefail

exec python3 "$TEST_SRCDIR/${TEST_WORKSPACE:-_main}/tools/boss/engine/live-status-runtime/tests/dependency_boundary_test.py" "$@"
