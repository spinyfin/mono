#!/usr/bin/env bash
set -euo pipefail
export PYTHONDONTWRITEBYTECODE=1
exec python3 -B "${TEST_SRCDIR}/${TEST_WORKSPACE}/tools/remote-execution/tests/local_network_metadata_test.py"
