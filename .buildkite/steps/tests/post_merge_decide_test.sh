#!/bin/bash
set -euo pipefail
exec python3 "${TEST_SRCDIR}/${TEST_WORKSPACE}/.buildkite/steps/tests/post_merge_decide_test.py"
