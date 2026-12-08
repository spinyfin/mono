#!/bin/bash
# Exercise the standalone distribution without Node, a Claude install or login.
set -euo pipefail
adapter="$1"
[[ "$("${adapter}" --version)" == "0.110.0-boss.3" ]]

# The engine explicitly selects installed Claude. A harmless stand-in verifies
# that this works even though the archive's sibling Claude is not packaged.
export CLAUDE_CODE_EXECUTABLE=/usr/bin/true
"${adapter}" --cli --version
response="$(printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{"_meta":{"jetbrains":{"air":{"version":1,"capabilities":["nativeSubagentSessions"]}}}}}}' | "${adapter}")"
[[ "${response}" == *'"version":"0.110.0-boss.3"'* ]]
[[ "${response}" == *'"protocolVersion":1'* ]]
[[ "${response}" == *'"nativeSubagentLaunchMode"'* ]]
[[ "${response}" == *'"sessionContextLimit"'* ]]
echo 'PASS: standalone adapter version, installed CLI override and ACP initialize'
