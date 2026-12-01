#!/bin/bash
set -euo pipefail
workspace="${TEST_SRCDIR:?}/${TEST_WORKSPACE:?}"
exec python3 "${workspace}/tools/remote-execution/tests/sandbox_sync_test.py" "$workspace"
