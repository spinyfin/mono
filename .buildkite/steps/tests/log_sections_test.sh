#!/bin/bash
set -euo pipefail
exec python3 "${TEST_SRCDIR}/${TEST_WORKSPACE}/.buildkite/steps/tests/log_sections_test.py"
