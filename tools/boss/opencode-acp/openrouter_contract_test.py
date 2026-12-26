"""Contract test driving the real opencode binary against MockOpenRouter."""
import json
import os
from pathlib import Path
import select
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time

FAKE_SECRET = "FAKE_OPENROUTER_SECRET"
MODEL = "deepseek/deepseek-v4.1-flash-1214"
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


def scrub_secret(text):
    return text.replace(FAKE_SECRET, "<REDACTED>")


def lines(path):
    return [json.loads(line) for line in path.read_text().splitlines()]


def bridge(host, runtime, root):
    root = Path(root)
    sock = str(root / "a.sock")
    host_env = dict(os.environ)
    # Mirror the engine's ExportFromFile delivery: boss-acp-probe intentionally
    # scrubs BOSS_* env vars, so the bridge injects the key from the 0600 file.
    key_file = root / "openrouter-key"
    if key_file.exists():
        host_env["BOSS_OPENROUTER_API_KEY"] = key_file.read_text().strip()
    child = subprocess.Popen(
        [host, "--socket", sock, "--journal", str(root / "host.jsonl"), "--", runtime, "acp"],
        env=host_env,
    )
    connection = None
    try:
        for _ in range(1000):
            if child.poll() is not None:
                raise RuntimeError(f"host exited {child.returncode}")
            attempt = socket.socket(socket.AF_UNIX)
            try:
                attempt.connect(sock)
                connection = attempt
                break
            except (FileNotFoundError, ConnectionRefusedError):
                attempt.close()
                time.sleep(0.01)
        else:
            raise RuntimeError("host socket did not appear")
        connection.sendall(b'{"replay_from":1}\n')
        buffer = b""
        while True:
            readable, _, _ = select.select([connection, sys.stdin.buffer], [], [])
            if sys.stdin.buffer in readable:
                line = os.read(sys.stdin.fileno(), 65536)
                if not line:
                    break
                connection.sendall(line)
            if connection in readable:
                chunk = connection.recv(65536)
                if not chunk:
                    break
                buffer += chunk
                while b"\n" in buffer:
                    line, buffer = buffer.split(b"\n", 1)
                    record = json.loads(line)
                    if record.get("dir") == "from_agent":
                        print(record["line"], flush=True)
    finally:
        if connection is not None:
            connection.close()
        child.terminate()
        child.wait()


def contract(runtime, plugin, shared, host, probe):
    from mock_openrouter_chat import MockOpenRouter

    assert os.environ.get("MONO_TEST_ALLOW_NETWORK") != "1"
    runtime, plugin, shared, host, probe = map(
        lambda p: str(Path(p).resolve()), (runtime, plugin, shared, host, probe)
    )
    root = Path(tempfile.mkdtemp(prefix="oc-or-", dir=os.environ["TEST_TMPDIR"]))
    mock = MockOpenRouter(model=MODEL, provider_policy=PROVIDER_POLICY, expected_secret=FAKE_SECRET)
    threading.Thread(target=mock.serve_forever, daemon=True).start()
    config_dir = root / "config/opencode"
    config_dir.mkdir(parents=True)
    work = root / "work"
    work.mkdir()

    # Materialize plugin, shared module, policy file, and private key file like the engine does.
    shutil.copy2(plugin, root / "boss-openrouter-plugin.mjs")
    shutil.copy2(shared, root / "boss-opencode-shared.mjs")
    key_file = root / "openrouter-key"
    key_file.write_text(FAKE_SECRET)
    key_file.chmod(0o600)
    policy = {
        "model": MODEL,
        "base_url": mock.base_url(),
        "provider": PROVIDER_POLICY,
    }
    (root / "openrouter-policy.json").write_text(json.dumps(policy))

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
    guards = root / "guards.json"
    guards.write_text(
        json.dumps([{"argv": [sys.executable, str(guard)], "matcher": "Bash", "timeout_sec": 30}])
    )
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
        }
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
        {"op": "prompt", "text": "NO_PROVIDER_CONTRACT"},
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
                result.stdin.write("\n".join(map(json.dumps, finish)) + "\n")
                result.stdin.close()
                result.wait()
            finally:
                if result.poll() is None:
                    result.terminate()
                    result.wait()

        print("=== agent.log ===")
        print(scrub_secret((root / "agent.log").read_text()))
        print("=== mock requests ===", len(mock.requests))
        print("=== mock errors ===", mock.errors)
        assert result.returncode == 0, result.returncode
        assert not mock.errors, scrub_secret(str(mock.errors))

        wire = [json.loads(r["line"]) for r in lines(root / "wire.jsonl")]
        prompts = [r for r in wire if r.get("method") == "session/prompt"]

        def prompt_response(marker):
            req = next(r for r in prompts if marker in json.dumps(r["params"]))
            return next(
                r for r in wire if r.get("id") == req["id"] and ("result" in r or "error" in r)
            )

        auth_err = prompt_response("AUTH_ERROR_CONTRACT")
        credits_err = prompt_response("CREDITS_ERROR_CONTRACT")
        no_prov_err = prompt_response("NO_PROVIDER_CONTRACT")
        print("auth_err:", scrub_secret(str(auth_err)))
        print("credits_err:", scrub_secret(str(credits_err)))
        print("no_prov_err:", scrub_secret(str(no_prov_err)))

        assert "boss_openrouter_error=authentication" in json.dumps(auth_err), auth_err
        assert "boss_openrouter_error=credits_exhausted" in json.dumps(credits_err), credits_err
        assert "boss_openrouter_error=no_compliant_provider" in json.dumps(no_prov_err), no_prov_err

        # Confirm reasoning was replayed on follow-up turn after tool call.
        assistant_msgs = [
            msg
            for req in mock.requests
            for msg in req.get("messages", [])
            if msg.get("role") == "assistant"
        ]
        print("sample request keys:", list(mock.requests[2].keys()) if len(mock.requests) > 2 else [])
        print("sample headers:", mock.headers_seen[2] if len(mock.headers_seen) > 2 else {})
        print("assistant_msgs count:", len(assistant_msgs), "sample:", json.dumps(assistant_msgs[:2])[:1000])
        replayed_reasoning = any(
            msg.get("reasoning") or msg.get("reasoning_details") or msg.get("reasoning_content")
            for msg in assistant_msgs
        )
        print("replayed_reasoning:", replayed_reasoning)
        assert replayed_reasoning, "expected reasoning replay on subsequent turn (verifies @openrouter/ai-sdk-provider)"

        # Confirm tool execution scrubbed BOSS_OPENROUTER_API_KEY in both root and subagent.
        tool_text = json.dumps(
            [
                msg.get("content")
                for req in mock.requests
                for msg in req.get("messages", [])
                if msg.get("role") == "tool"
            ]
        )
        assert "OR_TOKEN_SCRUBBED" in tool_text, tool_text
        assert "SUB_OR_TOKEN_SCRUBBED" in tool_text, tool_text

        # Confirm sidecar rows.
        or_rows = lines(root / "openrouter-requests.jsonl")
        print("openrouter-requests rows:", len(or_rows))
        print("sample row:", or_rows[0], or_rows[1])
        # Also check that our NO_PROVIDER 404 test and 503 test both record correctly.
        print("mock trace:", mock.trace)
        print("in_stream_429_count:", mock.in_stream_429_count)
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
        assert any(r["error_class"] == "no_compliant_provider" and r["status"] in (404, 503) for r in or_rows)
        assert any(r["in_stream_error"] is True and r["error_class"] == "rate_limited" for r in or_rows)
        assert any(r["serving_provider"] == "Cohere" and r["reported_cost_nanos"] is None for r in or_rows)
        assert any(r["serving_provider"] == "Doubleword" for r in or_rows)

        usage = lines(root / "usage.jsonl")
        print("usage rows:", len(usage), "sample:", usage[0])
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
        for subdir in ["data", "config", "cache", "state"]:
            for path in (root / subdir).rglob("*"):
                if path.is_file():
                    assert FAKE_SECRET.encode() not in path.read_bytes(), path
    finally:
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
    """Verify opencode's structured-output path (which sends no model options) still carries the policy."""
    import urllib.request
    from mock_openrouter_chat import MockOpenRouter, default_usage, sse_stream

    runtime, plugin, shared = map(lambda p: str(Path(p).resolve()), (runtime, plugin, shared))
    root = Path(tempfile.mkdtemp(prefix="oc-or-so-", dir=os.environ["TEST_TMPDIR"]))
    mock = MockOpenRouter(model=MODEL, provider_policy=PROVIDER_POLICY, expected_secret=FAKE_SECRET)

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
    config_dir = root / "config/opencode"
    config_dir.mkdir(parents=True)
    work = root / "work"
    work.mkdir()
    shutil.copy2(plugin, root / "boss-openrouter-plugin.mjs")
    shutil.copy2(shared, root / "boss-opencode-shared.mjs")
    (root / "openrouter-policy.json").write_text(
        json.dumps({"model": MODEL, "base_url": mock.base_url(), "provider": PROVIDER_POLICY})
    )
    guards = root / "guards.json"
    guards.write_text(json.dumps([{"argv": [sys.executable, "-c", "print('{}')"]}]))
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
        }
    )
    port = _free_port()
    base = f"http://127.0.0.1:{port}"
    log_path = root / "serve.log"
    proc = None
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
            msg = post_json(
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
            print("structured_output requests:", len(mock.requests), "errors:", mock.errors)
            print("structured_output msg keys:", list(msg.keys()))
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
    finally:
        if proc is not None and proc.poll() is None:
            proc.terminate()
            proc.wait(timeout=10)
        config_dir.chmod(0o755)
        mock.shutdown()
        mock.server_close()


if __name__ == "__main__":
    if sys.argv[1] == "--bridge":
        bridge(*sys.argv[2:])
    else:
        contract(*sys.argv[1:])
        contract_structured_output(*sys.argv[1:4])
