#!/bin/bash
# Exercise the standalone distribution without Node, a production login, or PATH Codex.
set -euo pipefail
adapter="$1"
cli="$2"
host="$3"
probe="$4"

[[ "$("${adapter}" --version)" == *"2.14.1-boss.1"* ]]

runtime="${TEST_TMPDIR:?}/runtime"
session="${TEST_TMPDIR}/session"
codex_home="${TEST_TMPDIR}/codex-home"
mkdir -p "${runtime}" "${session}" "${codex_home}"
cp "${adapter}" "${runtime}/codex-agent-acp"
cp "${cli}" "${runtime}/codex-cli"
cp "${host}" "${runtime}/codex-code-mode-host"
chmod 755 "${runtime}/codex-agent-acp" "${runtime}/codex-cli" "${runtime}/codex-code-mode-host"

[[ "$("${runtime}/codex-agent-acp" --version)" == *"2.14.1-boss.1"* ]]

# A local API-key auth.json is enough for Codex to open a session; it is not a
# production ChatGPT login and is never used to send a prompt.
printf '%s\n' '{"OPENAI_API_KEY":"sk-boss-adapter-smoke"}' >"${codex_home}/auth.json"

script="${TEST_TMPDIR}/script.jsonl"
journal="${TEST_TMPDIR}/journal.jsonl"
events="${TEST_TMPDIR}/events.jsonl"
stderr="${TEST_TMPDIR}/agent.stderr"
printf '%s\n' \
  '{"op":"request","method":"session/close","params":{"sessionId":"$session"}}' \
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
if ! grep -q '2.14.1-boss.1' "${events}"; then
  echo "FAIL: ready event did not report patched adapter version" >&2
  dump_probe
  exit 1
fi
if ! grep -q '"event":"request_sent","method":"session/close"' "${events}"; then
  echo "FAIL: session/close was not sent" >&2
  dump_probe
  exit 1
fi
# Codex closes stdout as part of session/close, so the JSON-RPC reply can be
# lost. A protocol error is a failure; a closed stream plus exit 0 is the
# clean shutdown the packaging smoke test is here to prove.
if grep '"event":"response"' "${events}" | grep 'session/close' | grep -q '"error"'; then
  if ! grep '"event":"response"' "${events}" | grep 'session/close' | grep -q 'the agent closed the stream'; then
    echo "FAIL: session/close returned a protocol error" >&2
    dump_probe
    exit 1
  fi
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
echo 'PASS: standalone adapter version, initialize, session/new, and session/close shutdown'
