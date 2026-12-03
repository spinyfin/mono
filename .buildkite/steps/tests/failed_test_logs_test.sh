#!/bin/bash
set -euo pipefail
exec python3 "${TEST_SRCDIR}/${TEST_WORKSPACE}/.buildkite/steps/tests/failed_test_logs_test.py"
