#!/bin/bash
set -euo pipefail
# Imports must not add bytecode files to the deployment inputs inspected by the tests.
exec python3 -B "${TEST_SRCDIR:?}/${TEST_WORKSPACE:?}/tools/remote-execution/tests/fseventsd_monitor_test.py"
