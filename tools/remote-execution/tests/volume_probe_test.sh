#!/bin/bash
set -euo pipefail
exec python3 "${TEST_SRCDIR}/${TEST_WORKSPACE}/tools/remote-execution/tests/volume_probe_test.py"
