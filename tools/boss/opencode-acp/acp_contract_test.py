"""Exercise the release executable through the real host and ACP probe."""
import json
import os
from pathlib import Path
import select
import socket
import subprocess
import sys
import tempfile
import threading
import time


def bridge(host, runtime, root):
    root = Path(root)
    sock = str(root / "a.sock")
    child = subprocess.Popen([host, "--socket", sock, "--journal", str(root / "host.jsonl"),
                              "--", runtime, "acp"])
    connection = socket.socket(socket.AF_UNIX)
    try:
        for _ in range(1000):
            if child.poll() is not None:
                raise RuntimeError(f"host exited {child.returncode}")
            try:
                connection.connect(sock)
                break
            except FileNotFoundError:
                time.sleep(.01)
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
                        # Release the fixture only after the output reader has drained.
                        # 1.19.6 cancels that reader when a fast shell process exits.
                        update = json.loads(record["line"]).get("params", {}).get("update", {})
                        if update.get("status") == "in_progress" and any(
                            "TOKEN_SCRUBBED" in part.get("content", {}).get("text", "").splitlines()
                            for part in update.get("content", [])
                        ):
                            (root / "work/CAPTURE_ACK").touch()
                        print(record["line"], flush=True)
    finally:
        connection.close()
        child.terminate()
        code = child.wait()
        print(f"host teardown exit code: {code}", file=sys.stderr)


def lines(path):
    return [json.loads(line) for line in path.read_text().splitlines()]


def contract(runtime, plugin, host, probe):
    from mock_bedrock_converse import MockBedrock
    assert os.environ.get("MONO_TEST_ALLOW_NETWORK") != "1"
    runtime, plugin, host, probe = map(lambda p: str(Path(p).resolve()), (runtime, plugin, host, probe))
    root = Path(tempfile.mkdtemp(prefix="oc-", dir=os.environ["TEST_TMPDIR"]))
    # The test wrapper supplies a short TEST_TMPDIR for macOS AF_UNIX paths.
    mock = MockBedrock()
    threading.Thread(target=mock.serve_forever, daemon=True).start()
    config_dir = root / "config/opencode"
    config_dir.mkdir(parents=True)
    work = root / "work"
    work.mkdir()
    guard = root / "guard.py"
    guard.write_text('''import json, os, sys
p = json.load(sys.stdin)
assert not os.environ.get("AWS_BEARER_TOKEN_BEDROCK")
with open("guard-calls.jsonl", "a") as f: f.write(json.dumps(p) + "\\n")
if "DENIED_" in p["tool_input"].get("command", ""):
    print(json.dumps({"decision": "block", "reason": "contract guard denied command"}))
else:
    print(json.dumps({"decision": "approve"}))
''')
    guards = root / "guards.json"
    guards.write_text(json.dumps([{"argv": [sys.executable, str(guard)], "matcher": "Bash", "timeout_sec": 30}]))
    config = {
        "model": "amazon-bedrock/global.amazon.ergo-1.0",
        "small_model": "amazon-bedrock/global.amazon.ergo-1.0",
        "enabled_providers": ["amazon-bedrock"],
        "plugin": [Path(plugin).as_uri()], "permission": {"*": "allow"},
        "snapshot": False, "lsp": False, "formatter": False,
        "provider": {"amazon-bedrock": {"options": {
            "region": "us-east-2", "endpoint": f"http://127.0.0.1:{mock.server_port}"},
            "models": {"global.amazon.ergo-1.0": {"name": "Mock Ergo", "tool_call": True,
                "limit": {"context": 1048568, "output": 128000}}}}},
    }
    (config_dir / "opencode.json").write_text(json.dumps(config))
    (config_dir / ".gitignore").write_text("*\n")
    config_dir.chmod(0o555)
    env = {k: v for k, v in os.environ.items() if not k.startswith(("AWS_", "OPENCODE_"))}
    env.update({"HOME": str(root), "XDG_CONFIG_HOME": str(root / "config"),
                "XDG_DATA_HOME": str(root / "data"), "XDG_CACHE_HOME": str(root / "cache"),
                "XDG_STATE_HOME": str(root / "state"), "AWS_BEARER_TOKEN_BEDROCK": "FAKE_CONTRACT_SECRET",
                "AWS_EC2_METADATA_DISABLED": "true", "AWS_CONFIG_FILE": "/dev/null",
                "AWS_SHARED_CREDENTIALS_FILE": "/dev/null", "OPENCODE_BOSS_HOME": str(root),
                "OPENCODE_BOSS_GUARDS": str(guards), "OPENCODE_DISABLE_AUTOUPDATE": "1",
                "OPENCODE_DISABLE_MODELS_FETCH": "1", "OPENCODE_DISABLE_PROJECT_CONFIG": "1",
                "OPENCODE_DISABLE_DEFAULT_PLUGINS": "1", "OPENCODE_DISABLE_EXTERNAL_SKILLS": "1",
                "OPENCODE_DISABLE_LSP_DOWNLOAD": "1", "OPENCODE_DISABLE_CLAUDE_CODE": "1"})
    commands = [
        {"op": "prompt", "text": "Exercise the root and subagent contract."},
        {"op": "await_idle", "timeout_ms": 90000},
        {"op": "prompt", "text": "A second turn."},
        {"op": "await_idle", "timeout_ms": 30000},
        {"op": "prompt", "text": "/compact"},
        {"op": "await_idle", "timeout_ms": 30000},
        {"op": "prompt", "text": "MAX_TOKENS_CONTRACT"},
        {"op": "await_idle", "timeout_ms": 30000},
        {"op": "prompt", "text": "EXPIRED_TOKEN_CONTRACT"},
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
            result = subprocess.Popen([probe, "converse", "--cwd", str(work), "--journal", str(root / "wire.jsonl"),
                "--agent-stderr", str(root / "agent.log"), "--permission", "allow", "--",
                sys.executable, str(Path(__file__).resolve()), "--bridge", host, runtime, str(root)],
                env=env, stdin=subprocess.PIPE, stdout=output, stderr=output, text=True)
            try:
                result.stdin.write("\n".join(map(json.dumps, commands)) + "\n")
                result.stdin.flush()
                assert mock.cancel_started.wait(120), (root / "probe.log").read_text()[-6000:]
                result.stdin.write("\n".join(map(json.dumps, finish)) + "\n")
                result.stdin.close()
                result.wait()
            finally:
                if result.poll() is None:
                    result.terminate()
                    result.wait()
        # Preserve the wire without flooding test logs with intentionally long output.
        for line in (root / "probe.log").read_text().splitlines():
            print(line[:1200])
        print((root / "agent.log").read_text())
        print("mock requests:", len(mock.requests))
        assert result.returncode == 0, result.returncode
        wire = [json.loads(r["line"]) for r in lines(root / "wire.jsonl")]
        assert any(r.get("result", {}).get("agentInfo", {}).get("version") == "1.19.6" for r in wire)
        prompts = [r for r in wire if r.get("method") == "session/prompt"]
        def prompt_response(marker):
            request = next(r for r in prompts if marker in json.dumps(r["params"]))
            return next(r for r in wire if r.get("id") == request["id"] and ("result" in r or "error" in r))
        truncated = prompt_response("MAX_TOKENS_CONTRACT")
        expired = prompt_response("EXPIRED_TOKEN_CONTRACT")
        print("truncated response:", truncated)
        print("expired response:", expired)
        assert truncated.get("result", {}).get("stopReason") == "end_turn", truncated
        assert expired.get("error") == {
            "code": -32603,
            "message": "Internal error: ExpiredTokenException: mock credential expired",
            "data": {"service": "session", "errorName": "APIError"},
        }, expired
        usage = lines(root / "usage.jsonl")
        print("usage:", usage)
        assert [u["finish_reason"] for u in usage].count("length") == 1, usage
        successful = len(mock.requests) - 3  # 429, 403, and cancelled request have no tokens
        assert len(mock.requests) == 13, "unexpected title/auxiliary model request or missing conversation turn"
        assert all(r["inferenceConfig"]["maxTokens"] == 32000 for r in mock.requests)
        assert len(usage) == successful, usage
        assert any(u["is_subagent"] for u in usage)
        assert any(u["is_compaction"] for u in usage)
        assert len({(u["session_id"], u["message_id"], u["part_id"]) for u in usage}) == len(usage)
        for field, per_step in {"input_tokens": 11, "output_tokens": 7,
                                "cache_read_tokens": 13, "cache_write_tokens": 17}.items():
            assert sum(u[field] for u in usage) == per_step * successful, (field, usage)
        updates = [r["params"]["update"] for r in wire if r.get("method") == "session/update"]
        completed = [u for u in updates if u.get("status") == "completed" and "rawOutput" in u]
        bash = next(u["rawOutput"] for u in completed if u["rawOutput"].get("metadata", {}).get("exit") == 7)
        assert bash["metadata"]["truncated"] is True, bash
        assert "TOKEN_SCRUBBED" in bash["output"]
        assert bash["output"].startswith("...output truncated...")
        tool_results = [part["toolResult"] for request in mock.requests
                        for message in request.get("messages", []) for part in message["content"]
                        if "toolResult" in part]
        assert any(r["content"] == [{"text": "SUB_TOKEN_SCRUBBED\n"}] for r in tool_results)
        assert any(r.get("result", {}).get("stopReason") == "cancelled" for r in wire), wire[-10:]
        close_id = next(r["id"] for r in wire if r.get("method") == "session/close")
        assert any(r.get("id") == close_id and r.get("result") == {} for r in wire)
        throttle = lines(root / "throttle-events.jsonl")
        # Every response is recorded (the engine's rolling 429 share needs first-try successes
        # as its denominator): one throttled attempt, then its retry succeeding.
        assert [r["status"] for r in throttle if r["status"] == 429] == [429], throttle
        assert throttle[0]["status"] == 429 and throttle[0]["streak"] == 1, throttle
        assert throttle[0]["x-amzn-requestid"] == "mock-throttle-1"
        assert throttle[1]["status"] == 200 and throttle[1]["attempt"] == 1, throttle
        assert all(r["status"] != 429 and r["streak"] == 0 for r in throttle[1:]), throttle
        calls = lines(work / "guard-calls.jsonl")
        denied = [c for c in calls if "DENIED_" in c["tool_input"].get("command", "")]
        assert len(denied) == 2 and len({c["session_id"] for c in denied}) == 2, calls
        assert not list(work.glob("DENIED_*"))
        for name in ["usage.jsonl", "throttle-events.jsonl"]:
            assert (root / name).stat().st_mode & 0o777 == 0o600
        assert not (config_dir / "node_modules").exists()
        assert not (config_dir / "package-lock.json").exists()
        for path in [root / "wire.jsonl", root / "host.jsonl", root / "probe.log", root / "agent.log", root / "usage.jsonl", root / "throttle-events.jsonl"]:
            assert "FAKE_CONTRACT_SECRET" not in path.read_text(), path
        for subdir in ["data", "config", "cache", "state"]:
            for path in (root / subdir).rglob("*"):
                if path.is_file():
                    assert b"FAKE_CONTRACT_SECRET" not in path.read_bytes(), path
        assert not mock.errors, mock.errors
    finally:
        config_dir.chmod(0o755)
        mock.release.set()
        mock.shutdown()
        mock.server_close()


if __name__ == "__main__":
    if sys.argv[1] == "--bridge":
        bridge(*sys.argv[2:])
    else:
        contract(*sys.argv[1:])
