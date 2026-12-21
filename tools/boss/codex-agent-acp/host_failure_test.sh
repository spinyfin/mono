#!/bin/bash
# Prove early host failures retain both the exit status and diagnostic log.
set -euo pipefail
export TMPDIR="${TEST_TMPDIR:?}"
smoke="$1"
fixtures="${TEST_TMPDIR:?}/fixtures"
mkdir -p "${fixtures}"
printf '%s\n' '#!/bin/bash' 'echo 2.14.1-boss.2' >"${fixtures}/adapter"
printf '%s\n' '#!/bin/bash' 'echo 0.177.3' >"${fixtures}/cli"
printf '%s\n' '#!/bin/bash' \
  'if [[ "$1" == "--help" ]]; then exit 0; fi' \
  "echo 'host startup diagnostic' >&2" \
  'exit 73' >"${fixtures}/host"
chmod +x "${fixtures}/adapter" "${fixtures}/cli" "${fixtures}/host"
rc=0
bash "${smoke}" "${fixtures}/adapter" "${fixtures}/cli" "${fixtures}/host" /unused-probe >"${fixtures}/output" 2>&1 || rc=$?
cat "${fixtures}/output"
[[ "${rc}" -eq 1 ]]
grep -q 'FAIL: re-signed code-mode host --listen exited 73' "${fixtures}/output"
grep -q 'host startup diagnostic' "${fixtures}/output"
