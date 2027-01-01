"""Contract test driving the real opencode binary against MockOpenRouter."""
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time

from acp_bridge import bridge, emit_failure_diagnostics, pythonpath_for_subprocess

FAKE_SECRET = "FAKE_OPENROUTER_SECRET"
MODEL = "deepseek/deepseek-v4.1-flash-1214"
APPROVED_PROVIDERS = ["Morph", "Doubleword", "Parasail", "DeepInfra", "Cohere"]
PROVIDER_POLICY = {
    "zdr": True,
    "data_collection": "deny",
    "only": [
        "morph/fp8",
        "doubleword/fp8",
        "parasail/fp8",
        "deepinfra/fp8",
        "cohere/fp8",
    ],
    "quantizations": ["fp8"],
    "allow_fallbacks": True,
}
METADATA_RAW_CANARY = "CANARY_METADATA_RAW_SECRET"


def scrub_secret(text):
    return text.replace(FAKE_SECRET, "<REDACTED>")


def lines(path):
    return [json.loads(line) for line in path.read_text().splitlines()]


def inject_openrouter_key(root, env):
    # Mirror the engine's ExportFromFile delivery: boss-acp-probe intentionally
    # scrubs BOSS_* env vars, so the bridge injects the key from the 0600 file.
    key_file = Path(root) / "openrouter-key"
    if key_file.exists():
        env["BOSS_OPENROUTER_API_KEY"] = key_file.read_text().strip()


def write_openrouter_workspace(root, plugin, shared, mock, *, guards_json):
    """Materialize plugin, policy, config, and isolated environment for a contract run."""
    config_dir = root / "config/opencode"
    config_dir.mkdir(parents=True)
    work = root / "work"
    work.mkdir()
    shutil.copy2(plugin, root / "boss-openrouter-plugin.mjs")
    shutil.copy2(shared, root / "boss-opencode-shared.mjs")
    key_file = root / "openrouter-key"
    key_file.write_text(FAKE_SECRET)
    key_file.chmod(0o600)
    (root / "openrouter-policy.json").write_text(
        json.dumps(
            {
                "model": MODEL,
                "base_url": mock.base_url(),
                "approved_providers": APPROVED_PROVIDERS,
                "check_response_host": True,
                "provider": PROVIDER_POLICY,
            }
        )
    )
    guards = root / "guards.json"
    guards.write_text(json.dumps(guards_json))
    config = {
        "model": f"openrouter/{MODEL}",
        "small_model": f"openrouter/{MODEL}",
        "enabled_providers": ["openrouter"],
        "plugin": [(root / "boss-openrouter-plugin.mjs").as_uri()],
        "permission": {"*": "allow"},
        "snapshot": False,
        "lsp": False,
        "formatter": False,
        "provider": {
            "openrouter": {
                "npm": "@openrouter/ai-sdk-provider",
                "options": {"baseURL": mock.base_url()},
                "models": {
                    MODEL: {
                        "name": "DeepSeek V4.1 Flash (1214)",
                        "tool_call": True,
                        "reasoning": True,
                        "limit": {"context": 1048576, "output": 128000},
                    }
                },
            }
        },
    }
    (config_dir / "opencode.json").write_text(json.dumps(config))
    (config_dir / ".gitignore").write_text("*\n")
    config_dir.chmod(0o555)
    env = {k: v for k, v in os.environ.items() if not k.startswith(("AWS_", "OPENROUTER_", "OPENCODE_"))}
    env.update(
        {
            "HOME": str(root),
            "XDG_CONFIG_HOME": str(root / "config"),
            "XDG_DATA_HOME": str(root / "data"),
            "XDG_CACHE_HOME": str(root / "cache"),
            "XDG_STATE_HOME": str(root / "state"),
            "BOSS_OPENROUTER_API_KEY": FAKE_SECRET,
            "OPENCODE_BOSS_HOME": str(root),
            "OPENCODE_BOSS_GUARDS": str(guards),
            "OPENCODE_DISABLE_AUTOUPDATE": "1",
            "OPENCODE_DISABLE_MODELS_FETCH": "1",
            "OPENCODE_DISABLE_PROJECT_CONFIG": "1",
            "OPENCODE_DISABLE_DEFAULT_PLUGINS": "1",
            "OPENCODE_DISABLE_EXTERNAL_SKILLS": "1",
            "OPENCODE_DISABLE_LSP_DOWNLOAD": "1",
            "OPENCODE_DISABLE_CLAUDE_CODE": "1",
            "PYTHONPATH": pythonpath_for_subprocess(),
        }
    )
    return config_dir, work, env


def requests_with_last_user_marker(mock, marker):
    matched = []
    for req in mock.requests:
        last_user = ""
        for msg in reversed(req.get("messages", [])):
            if msg.get("role") == "user":
                last_user = json.dumps(msg.get("content", ""))
                break
        if marker in last_user:
            matched.append(req)
    return matched


def contract(runtime, plugin, shared, host, probe):
    from mock_openrouter_chat import MockOpenRouter

    assert os.environ.get("MONO_TEST_ALLOW_NETWORK") != "1"
    runtime, plugin, shared, host, probe = map(
        lambda p: str(Path(p).resolve()), (runtime, plugin, shared, host, probe)
    )
    root = Path(tempfile.mkdtemp(prefix="oc-or-", dir=os.environ["TEST_TMPDIR"]))
    mock = MockOpenRouter(model=MODEL, expected_secret=FAKE_SECRET)
    threading.Thread(target=mock.serve_forever, daemon=True).start()

    guard = root / "guard.py"
    guard.write_text(
        """import json, os, sys
p = json.load(sys.stdin)
assert not os.environ.get("BOSS_OPENROUTER_API_KEY")
with open("guard-calls.jsonl", "a") as f:
    f.write(json.dumps(p) + "\\n")
print(json.dumps({"decision": "approve"}))
"""
    )
    config_dir, work, env = write_openrouter_workspace(
        root,
        plugin,
        shared,
        mock,
        guards_json=[{"argv": [sys.executable, str(guard)], "matcher": "Bash", "timeout_sec": 30}],
    )

    commands = [
        {"op": "prompt", "text": "Exercise root and subagent OpenRouter contract."},
        {"op": "await_idle", "timeout_ms": 90000},
        {"op": "prompt", "text": "/compact"},
        {"op": "await_idle", "timeout_ms": 30000},
        {"op": "prompt", "text": "MAX_TOKENS_CONTRACT"},
        {"op": "await_idle", "timeout_ms": 30000},
        {"op": "prompt", "text": "MISSING_USAGE_CONTRACT"},
        {"op": "await_idle", "timeout_ms": 30000},
        {"op": "prompt", "text": "AUTH_ERROR_CONTRACT"},
        {"op": "await_idle", "timeout_ms": 30000},
        {"op": "prompt", "text": "CREDITS_ERROR_CONTRACT"},
        {"op": "await_idle", "timeout_ms": 30000},
        {"op": "prompt", "text": "FORBIDDEN_CONTRACT"},
        {"op": "await_idle", "timeout_ms": 30000},
        {"op": "prompt", "text": "NO_PROVIDER_404_CONTRACT"},
        {"op": "await_idle", "timeout_ms": 30000},
        {"op": "prompt", "text": "NO_PROVIDER_503_CONTRACT"},
        {"op": "await_idle", "timeout_ms": 30000},
        {"op": "prompt", "text": "METADATA_RAW_CONTRACT"},
        {"op": "await_idle", "timeout_ms": 30000},
        {"op": "prompt", "text": "IN_STREAM_429_CONTRACT"},
        {"op": "await_idle", "timeout_ms": 30000},
        {"op": "prompt", "text": "CANCEL_CONTRACT"},
    ]
    finish = [
        {"op": "cancel"},
        {"op": "await_idle", "timeout_ms": 10000},
        {"op": "request", "method": "session/close", "params": {"sessionId": "$session"}},
        {"op": "await_quiet", "quiet_ms": 1000, "timeout_ms": 10000},
        {"op": "shutdown"},
    ]

    contract_started = time.monotonic()
    stage = "probe_start"
    result = None
    probe_exit = None
    failed = False
    try:
        with (root / "probe.log").open("w") as output:
            result = subprocess.Popen(
                [
                    probe,
                    "converse",
                    "--cwd",
                    str(work),
                    "--journal",
                    str(root / "wire.jsonl"),
                    "--agent-stderr",
                    str(root / "agent.log"),
                    "--permission",
                    "allow",
                    "--",
                    sys.executable,
                    str(Path(__file__).resolve()),
                    "--bridge",
                    host,
                    runtime,
                    str(root),
                ],
                env=env,
                stdin=subprocess.PIPE,
                stdout=output,
                stderr=output,
                text=True,
            )
            try:
                stage = "wait_cancel_started"
                result.stdin.write("\n".join(map(json.dumps, commands)) + "\n")
                result.stdin.flush()
                deadline = time.monotonic() + 120
                while not mock.cancel_started.wait(0.1):
                    if result.poll() is not None:
                        raise AssertionError(
                            f"probe exited {result.returncode} before cancel_started"
                        )
                    if time.monotonic() >= deadline:
                        raise AssertionError("timed out waiting for cancel_started")
                stage = "probe_finish"
                result.stdin.write("\n".join(map(json.dumps, finish)) + "\n")
                result.stdin.close()
                result.wait()
            finally:
                probe_exit = result.poll()
                if probe_exit is None:
                    result.terminate()
                    result.wait()

        stage = "assertions"
        assert result.returncode == 0, result.returncode
        assert not mock.errors, scrub_secret(str(mock.errors))
        assert mock.requests, "contract sent no model request"
        assert all(req.get("provider") == PROVIDER_POLICY for req in mock.requests), [
            req.get("provider") for req in mock.requests
        ]

        wire = [json.loads(r["line"]) for r in lines(root / "wire.jsonl")]
        prompts = [r for r in wire if r.get("method") == "session/prompt"]

        def prompt_response(marker):
            req = next(r for r in prompts if marker in json.dumps(r["params"]))
            return next(
                r for r in wire if r.get("id") == req["id"] and ("result" in r or "error" in r)
            )

        auth_err = prompt_response("AUTH_ERROR_CONTRACT")
        credits_err = prompt_response("CREDITS_ERROR_CONTRACT")
        forbidden_err = prompt_response("FORBIDDEN_CONTRACT")
        no_prov_404 = prompt_response("NO_PROVIDER_404_CONTRACT")
        no_prov_503 = prompt_response("NO_PROVIDER_503_CONTRACT")
        metadata_raw_err = prompt_response("METADATA_RAW_CONTRACT")

        dumped_auth = json.dumps(auth_err)
        dumped_credits = json.dumps(credits_err)
        dumped_forbidden = json.dumps(forbidden_err)
        dumped_404 = json.dumps(no_prov_404)
        dumped_503 = json.dumps(no_prov_503)
        dumped_raw = json.dumps(metadata_raw_err)
        assert "boss_openrouter_error=authentication" in dumped_auth, auth_err
        assert "boss_openrouter_error=credits_exhausted" in dumped_credits, credits_err
        assert "boss_openrouter_error=forbidden" in dumped_forbidden, forbidden_err
        assert "boss_openrouter_error=no_compliant_provider" in dumped_404, no_prov_404
        assert "boss_openrouter_error=no_compliant_provider" in dumped_503, no_prov_503
        assert "boss_openrouter_error=authentication" in dumped_raw, metadata_raw_err
        assert METADATA_RAW_CANARY not in dumped_raw, metadata_raw_err
        assert FAKE_SECRET not in dumped_raw

        assistant_msgs = [
            msg
            for req in mock.requests
            for msg in req.get("messages", [])
            if msg.get("role") == "assistant"
        ]
        replayed_reasoning = any(
            msg.get("reasoning") or msg.get("reasoning_details") or msg.get("reasoning_content")
            for msg in assistant_msgs
        )
        assert replayed_reasoning, "expected reasoning replay on subsequent turn (verifies @openrouter/ai-sdk-provider)"

        tool_text = json.dumps(
            [
                msg.get("content")
                for req in mock.requests
                for msg in req.get("messages", [])
                if msg.get("role") == "tool"
            ]
        )
        assert "ROOT_OR_TOKEN_SCRUBBED" in tool_text, tool_text
        assert "SUB_OR_TOKEN_SCRUBBED" in tool_text, tool_text

        or_rows = lines(root / "openrouter-requests.jsonl")
        assert (root / "openrouter-requests.jsonl").stat().st_mode & 0o777 == 0o600
        assert not (root / "throttle-events.jsonl").exists()
        assert len(or_rows) == len(mock.requests) - 1, (len(or_rows), len(mock.requests))
        assert or_rows[0]["status"] == 429 and or_rows[0]["error_class"] == "rate_limited"
        assert or_rows[1]["status"] == 200 and or_rows[1]["attempt"] == 1
        assert or_rows[1]["call_id"] == or_rows[0]["call_id"]
        assert or_rows[1]["serving_provider"] == "Morph"
        assert or_rows[1]["reported_cost_nanos"] == 100000
        assert any(r["error_class"] == "authentication" and r["status"] == 401 for r in or_rows)
        assert any(r["error_class"] == "credits_exhausted" and r["status"] == 402 for r in or_rows)
        assert any(r["error_class"] == "forbidden" and r["status"] == 403 for r in or_rows)
        assert any(r["error_class"] == "no_compliant_provider" and r["status"] == 404 for r in or_rows)
        assert any(r["error_class"] == "no_compliant_provider" and r["status"] == 503 for r in or_rows)
        assert any(r["in_stream_error"] is True and r["error_class"] == "rate_limited" for r in or_rows)
        assert any(r["serving_provider"] == "Cohere" and r["reported_cost_nanos"] is None for r in or_rows)
        assert any(r["serving_provider"] == "Doubleword" for r in or_rows)

        assert len(requests_with_last_user_marker(mock, "NO_PROVIDER_404_CONTRACT")) == 1
        assert len(requests_with_last_user_marker(mock, "NO_PROVIDER_503_CONTRACT")) == 1
        assert len(requests_with_last_user_marker(mock, "FORBIDDEN_CONTRACT")) == 1
        assert len(requests_with_last_user_marker(mock, "METADATA_RAW_CONTRACT")) == 1
        assert len(requests_with_last_user_marker(mock, "AUTH_ERROR_CONTRACT")) == 1

        usage = lines(root / "usage.jsonl")
        assert any(u["is_subagent"] for u in usage)
        assert any(u["is_compaction"] for u in usage)
        assert [u["finish_reason"] for u in usage].count("length") == 1
        # Empirical opencode 1.19.6 + @openrouter/ai-sdk-provider token accounting:
        # prompt=100, cached=60 -> input_tokens=40 (net), cache_read_tokens=60;
        # completion=20, reasoning=10 -> output_tokens=10 (excludes reasoning).
        assert usage[0]["input_tokens"] == 40, usage[0]
        assert usage[0]["cache_read_tokens"] == 60, usage[0]
        assert usage[0]["cache_write_tokens"] == 0, usage[0]
        assert usage[0]["output_tokens"] == 10, usage[0]
        assert usage[0]["reasoning_tokens"] == 10, usage[0]
        assert (root / "usage.jsonl").stat().st_mode & 0o777 == 0o600

        assert any(r.get("result", {}).get("stopReason") == "cancelled" for r in wire)
        assert not (config_dir / "node_modules").exists()

        for path in [
            root / "wire.jsonl",
            root / "host.jsonl",
            root / "probe.log",
            root / "agent.log",
            root / "usage.jsonl",
            root / "openrouter-requests.jsonl",
        ]:
            assert FAKE_SECRET not in path.read_text(), path
            assert METADATA_RAW_CANARY not in path.read_text(), path
        for subdir in ["data", "config", "cache", "state"]:
            for path in (root / subdir).rglob("*"):
                if path.is_file():
                    assert FAKE_SECRET.encode() not in path.read_bytes(), path
                    assert METADATA_RAW_CANARY.encode() not in path.read_bytes(), path
    except BaseException:
        failed = True
        raise
    finally:
        if failed:
            emit_failure_diagnostics(
                root,
                probe_exit=probe_exit,
                elapsed_s=time.monotonic() - contract_started,
                stage=stage,
                scrub=scrub_secret,
            )
            print(
                f"=== mock summary: requests={len(mock.requests)} errors={scrub_secret(str(mock.errors))} ===",
                file=sys.stderr,
            )
            print("=== mock trace ===", mock.trace, file=sys.stderr)
            if (root / "agent.log").exists():
                print("=== final agent.log tail ===", file=sys.stderr)
                print(scrub_secret((root / "agent.log").read_text())[-2000:], file=sys.stderr)
        config_dir.chmod(0o755)
        mock.release.set()
        mock.shutdown()
        mock.server_close()


def _free_port():
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def contract_structured_output(runtime, plugin, shared):
    """Cover the session `format: json_schema` StructuredOutput tool path.

    opencode 1.19.6's session loop injects a StructuredOutput tool when the
    HTTP `/session/:id/message` body includes `format: { type: "json_schema" }`.
    That is an ordinary session request. The `generateObject` path is covered
    by `contract_agent_generate`.
    """
    import urllib.request
    from mock_openrouter_chat import MockOpenRouter, default_usage, sse_stream

    runtime, plugin, shared = map(lambda p: str(Path(p).resolve()), (runtime, plugin, shared))
    root = Path(tempfile.mkdtemp(prefix="oc-or-so-", dir=os.environ["TEST_TMPDIR"]))
    mock = MockOpenRouter(model=MODEL, expected_secret=FAKE_SECRET)

    def responder(handler, number, _body):
        handler._sse_ok(
            sse_stream(
                tool=("StructuredOutput", {"answer": "ok"}),
                provider="Morph",
                generation_id=f"gen-so-{number}",
                usage=default_usage(cost=0.00005),
            )
        )

    mock.custom_responder = responder
    threading.Thread(target=mock.serve_forever, daemon=True).start()
    config_dir, work, env = write_openrouter_workspace(
        root,
        plugin,
        shared,
        mock,
        guards_json=[{"argv": [sys.executable, "-c", "print('{}')"]}],
    )
    port = _free_port()
    base = f"http://127.0.0.1:{port}"
    log_path = root / "serve.log"
    proc = None
    failed = False
    try:
        with log_path.open("w") as log:
            proc = subprocess.Popen(
                [runtime, "serve", "--hostname", "127.0.0.1", "--port", str(port)],
                cwd=str(work),
                env=env,
                stdout=log,
                stderr=log,
            )
            deadline = time.monotonic() + 30
            while True:
                if proc.poll() is not None:
                    raise RuntimeError(f"opencode serve exited {proc.returncode}: {log_path.read_text()}")
                try:
                    with urllib.request.urlopen(f"{base}/global/health", timeout=1) as resp:
                        if resp.status == 200:
                            break
                except OSError:
                    if time.monotonic() >= deadline:
                        raise RuntimeError(f"opencode serve did not become ready: {log_path.read_text()}")
                    time.sleep(0.1)

            def post_json(path, payload):
                req = urllib.request.Request(
                    f"{base}{path}",
                    data=json.dumps(payload).encode("utf-8"),
                    headers={"Content-Type": "application/json"},
                    method="POST",
                )
                with urllib.request.urlopen(req, timeout=30) as resp:
                    return json.loads(resp.read().decode("utf-8"))

            session = post_json("/session", {})
            session_id = session["id"]
            post_json(
                f"/session/{session_id}/message",
                {
                    "parts": [{"type": "text", "text": "Return structured output."}],
                    "format": {
                        "type": "json_schema",
                        "schema": {
                            "type": "object",
                            "properties": {"answer": {"type": "string"}},
                            "required": ["answer"],
                            "additionalProperties": False,
                        },
                    },
                },
            )
            assert mock.requests, "structured output sent no model request"
            assert not mock.errors, scrub_secret(str(mock.errors))
            assert all(req.get("provider") == PROVIDER_POLICY for req in mock.requests)
            assert any(
                any(t.get("function", {}).get("name") == "StructuredOutput" for t in req.get("tools", []))
                for req in mock.requests
            ), "expected StructuredOutput tool in request"
            or_rows = lines(root / "openrouter-requests.jsonl")
            assert len(or_rows) == len(mock.requests)
            assert (root / "openrouter-requests.jsonl").stat().st_mode & 0o777 == 0o600
            assert FAKE_SECRET not in (root / "openrouter-requests.jsonl").read_text()
    except BaseException:
        failed = True
        raise
    finally:
        if failed and log_path.exists():
            print("=== serve.log ===", file=sys.stderr)
            print(scrub_secret(log_path.read_text())[-2000:], file=sys.stderr)
        if proc is not None and proc.poll() is None:
            proc.terminate()
            proc.wait(timeout=10)
        config_dir.chmod(0o755)
        mock.shutdown()
        mock.server_close()


def contract_agent_generate(runtime, plugin, shared):
    """Cover `src/agent/agent.ts` `generateObject`, which sends no model options.

    `opencode agent create` is its only CLI entry and runs headlessly when
    path, description, mode and tools are all supplied. The call is not a
    session: it has no tools and no session-loop request transforms, so the
    provider policy can only come from the plugin's fetch wrapper.
    """
    from mock_openrouter_chat import MockOpenRouter, default_usage

    runtime, plugin, shared = map(lambda p: str(Path(p).resolve()), (runtime, plugin, shared))
    root = Path(tempfile.mkdtemp(prefix="oc-or-ag-", dir=os.environ["TEST_TMPDIR"]))
    mock = MockOpenRouter(model=MODEL, expected_secret=FAKE_SECRET)
    generated = {
        "identifier": "contract-reviewer",
        "whenToUse": "Use this agent to exercise the contract.",
        "systemPrompt": "You exercise the contract.",
    }

    def responder(handler, number, _body):
        handler._json_ok(
            {
                "id": f"gen-ag-{number}",
                "object": "chat.completion",
                "model": MODEL,
                "provider": "Morph",
                "choices": [
                    {
                        "index": 0,
                        "message": {"role": "assistant", "content": json.dumps(generated)},
                        "finish_reason": "stop",
                    }
                ],
                "usage": default_usage(cost=0.00005),
            }
        )

    mock.custom_responder = responder
    threading.Thread(target=mock.serve_forever, daemon=True).start()
    config_dir, work, env = write_openrouter_workspace(
        root,
        plugin,
        shared,
        mock,
        guards_json=[{"argv": [sys.executable, "-c", "print('{}')"]}],
    )
    agents = work / "generated"
    try:
        result = subprocess.run(
            [
                runtime,
                "agent",
                "create",
                "--path",
                str(agents),
                "--description",
                "Exercise structured agent generation.",
                "--mode",
                "subagent",
                "--tools",
                "read",
                "--model",
                f"openrouter/{MODEL}",
            ],
            cwd=str(work),
            env=env,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=60,
        )
        output = scrub_secret(result.stdout + result.stderr)
        assert result.returncode == 0, output
        assert not mock.errors, scrub_secret(str(mock.errors))
        assert len(mock.requests) == 1, (len(mock.requests), output)
        request = mock.requests[0]
        assert request.get("provider") == PROVIDER_POLICY, request.get("provider")
        assert not request.get("tools"), request.get("tools")
        assert list(agents.rglob("contract-reviewer.md")), output
        or_rows = lines(root / "openrouter-requests.jsonl")
        assert len(or_rows) == 1 and or_rows[0]["serving_provider"] == "Morph", or_rows
        assert FAKE_SECRET not in result.stdout + result.stderr
    finally:
        config_dir.chmod(0o755)
        mock.shutdown()
        mock.server_close()


if __name__ == "__main__":
    if sys.argv[1] == "--bridge":
        bridge(*sys.argv[2:], inject_env=inject_openrouter_key)
    else:
        contract(*sys.argv[1:])
        contract_structured_output(*sys.argv[1:4])
        contract_agent_generate(*sys.argv[1:4])
