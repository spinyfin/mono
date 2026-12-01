#!/bin/bash
set -euo pipefail
exec python3 "${TEST_SRCDIR:?}/${TEST_WORKSPACE:?}/tools/remote-execution/tests/fseventsd_monitor_test.py"
