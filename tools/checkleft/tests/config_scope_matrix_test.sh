#!/usr/bin/env bash
set -euo pipefail
exec python3 "${TEST_SRCDIR}/${TEST_WORKSPACE}/tools/checkleft/tests/config_scope_matrix_test.py"
