#!/bin/bash
# Exercise the standalone distribution without Node, a production login, or PATH Codex.
set -euo pipefail
adapter="$1"
cli="$2"
host="$3"
probe="$4"

[[ "$("${adapter}" --version)" == *"2.14.1-boss.3"* ]]

runtime="${TEST_TMPDIR:?}/runtime"
session="${TEST_TMPDIR}/session"
codex_home="${TEST_TMPDIR}/codex-home"
mkdir -p "${runtime}" "${session}" "${codex_home}"
cp "${adapter}" "${runtime}/codex-agent-acp"
cp "${cli}" "${runtime}/codex-cli"
cp "${host}" "${runtime}/codex-code-mode-host"
chmod 755 "${runtime}/codex-agent-acp" "${runtime}/codex-cli" "${runtime}/codex-code-mode-host"

[[ "$("${runtime}/codex-agent-acp" --version)" == *"2.14.1-boss.3"* ]]
[[ "$("${runtime}/codex-cli" --version)" == *"0.177.3"* ]]

# Verify that the re-signed host starts under the hardened runtime. No code-mode
# session is created here, so this does not exercise V8 or validate JIT execution.
host_log="${TEST_TMPDIR}/host.log"
host_rc=0
"${runtime}/codex-code-mode-host" --help >"${host_log}" 2>&1 || host_rc=$?
if [[ "${host_rc}" -ne 0 ]]; then
  echo "FAIL: re-signed code-mode host --help exited ${host_rc}" >&2
  cat "${host_log}" >&2 || true
  exit 1
fi
"${runtime}/codex-code-mode-host" --listen grpc+stdio:// >"${host_log}" 2>&1 &
host_pid=$!
sleep 1
if kill -0 "${host_pid}" 2>/dev/null; then
  kill "${host_pid}" 2>/dev/null || true
  wait "${host_pid}" 2>/dev/null || true
else
  host_rc=0
  wait "${host_pid}" 2>/dev/null || host_rc=$?
  if [[ "${host_rc}" -ne 0 ]]; then
    echo "FAIL: re-signed code-mode host --listen exited ${host_rc}" >&2
    cat "${host_log}" >&2 || true
    exit 1
  fi
fi

# A local API-key auth.json is enough for Codex to open a session; it is not a
# production ChatGPT login and is never used to send a prompt.
printf '%s\n' '{"OPENAI_API_KEY":"sk-boss-adapter-smoke"}' >"${codex_home}/auth.json"

script="${TEST_TMPDIR}/script.jsonl"
journal="${TEST_TMPDIR}/journal.jsonl"
events="${TEST_TMPDIR}/events.jsonl"
stderr="${TEST_TMPDIR}/agent.stderr"
printf '%s\n' \
  '{"op":"request","method":"session/close","params":{"sessionId":"$session"}}' \
  '{"op":"await_event","event":"response","timeout_ms":10000}' \
  '{"op":"shutdown"}' \
  >"${script}"

set +e
"${probe}" converse \
  --cwd "${session}" \
  --journal "${journal}" \
  --agent-stderr "${stderr}" \
  --script "${script}" \
  --env "CODEX_HOME=${codex_home}" \
  --env "OPENAI_API_KEY=sk-boss-adapter-smoke" \
  -- "${runtime}/codex-agent-acp" \
  >"${events}"
probe_rc=$?
set -e

dump_probe() {
  echo "---- probe events ----" >&2
  sed 's/^/  | /' "${events}" >&2 || true
  echo "---- agent stderr ----" >&2
  sed 's/^/  | /' "${stderr}" >&2 || true
}

if [[ "${probe_rc}" -ne 0 ]]; then
  echo "FAIL: boss-acp-probe exited ${probe_rc}" >&2
  dump_probe
  exit 1
fi

if ! grep -q '"event":"ready"' "${events}"; then
  echo "FAIL: missing ready event" >&2
  dump_probe
  exit 1
fi
if ! grep -q '2.14.1-boss.3' "${events}"; then
  echo "FAIL: ready event did not report patched adapter version" >&2
  dump_probe
  exit 1
fi
if ! grep -q '"event":"request_sent","method":"session/close"' "${events}"; then
  echo "FAIL: session/close was not sent" >&2
  dump_probe
  exit 1
fi
# Wait for the JSON-RPC reply before closing stdin. A missing result, or an
# error on that reply, means session/close was not handled.
if ! grep '"event":"response"' "${events}" | grep -q '"method":"session/close"'; then
  echo "FAIL: no session/close response event" >&2
  dump_probe
  exit 1
fi
if grep '"event":"response"' "${events}" | grep '"method":"session/close"' | grep -q '"error"'; then
  echo "FAIL: session/close returned an error" >&2
  dump_probe
  exit 1
fi
if ! grep '"event":"response"' "${events}" | grep '"method":"session/close"' | grep -q '"result"'; then
  echo "FAIL: session/close response had no result" >&2
  dump_probe
  exit 1
fi
if grep -q '"event":"shutdown_timed_out"' "${events}"; then
  echo "FAIL: adapter did not exit after session/close; probe SIGKILLed it" >&2
  dump_probe
  exit 1
fi
if ! grep -q '"event":"exit","code":0' "${events}"; then
  echo "FAIL: adapter did not exit 0 after session/close" >&2
  dump_probe
  exit 1
fi
echo 'PASS: standalone adapter version, initialize, session/new, session/close reply, and clean exit'
