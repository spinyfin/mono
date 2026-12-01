#!/bin/bash
set -euo pipefail
exec python3 "${TEST_SRCDIR}/${TEST_WORKSPACE}/.buildkite/steps/tests/mac_app_build_decision_test.py"
