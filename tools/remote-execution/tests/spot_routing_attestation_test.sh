#!/bin/bash
set -euo pipefail
export PYTHONDONTWRITEBYTECODE=1
exec python3 -B "${TEST_SRCDIR}/${TEST_WORKSPACE}/tools/remote-execution/tests/spot_routing_attestation_test.py"
