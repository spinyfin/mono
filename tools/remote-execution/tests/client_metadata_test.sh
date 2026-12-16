#!/bin/bash
set -euo pipefail
exec python3 "${TEST_SRCDIR}/${TEST_WORKSPACE}/tools/remote-execution/tests/client_metadata_test.py"
