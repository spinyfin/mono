"""Exercise the release executable through the real host and ACP probe."""
import json
import os
from pathlib import Path
import select
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time

FAKE_CONTRACT_SECRET = "FAKE_CONTRACT_SECRET"
BRIDGE_STATUS_FILE = "bridge-status.json"
BRIDGE_STATUS_WAIT_S = 2.0
DIAG_TAIL_CHARS = 6000


def scrub_secret(text):
    return text.replace(FAKE_CONTRACT_SECRET, "<REDACTED>")


def write_bridge_status(root, status):
    target = root / BRIDGE_STATUS_FILE
    tmp = root / f"{BRIDGE_STATUS_FILE}.tmp"
    try:
        tmp.write_text(json.dumps(status))
        os.replace(tmp, target)
    except OSError:
        pass


def read_tail(path, limit=DIAG_TAIL_CHARS):
    if not path.exists():
        return "<missing>"
    try:
        text = path.read_text(errors="replace")
    except OSError as exc:
        return f"<unreadable: {type(exc).__name__}>"
    return scrub_secret(text)[-limit:]


def read_bridge_status(root):
    status_path = root / BRIDGE_STATUS_FILE
    if not status_path.exists():
        return {}
    try:
        loaded = json.loads(status_path.read_text(errors="replace"))
    except (OSError, json.JSONDecodeError):
        return {}
    return loaded if isinstance(loaded, dict) else {}


def emit_failure_diagnostics(root, probe_exit, elapsed_s, stage):
    status = read_bridge_status(root)
    if status.get("exit_reason") == "running":
        deadline = time.monotonic() + BRIDGE_STATUS_WAIT_S
        while time.monotonic() < deadline:
            time.sleep(0.02)
            status = read_bridge_status(root)
            if status.get("exit_reason") != "running":
                break
    raw_reason = status.get("exit_reason", "unknown")
    reason = scrub_secret(str(raw_reason)).replace("\n", " ").replace("\r", " ")
    host_exit = status.get("host_exit_code")
    connected = bool(status.get("connected", False))
    print(
        f"ACP_CONTRACT_DIAG probe_exit={probe_exit} bridge_exit_reason={reason} "
        f"host_exit_code={host_exit} socket_connected={str(connected).lower()} "
        f"elapsed_s={elapsed_s:.2f} stage={stage}",
        file=sys.stderr,
        flush=True,
    )
    for name in ("agent.log", "probe.log", "host.jsonl"):
        print(f"--- tail {name} ---", file=sys.stderr)
        print(read_tail(root / name), file=sys.stderr, flush=True)


def bridge(host, runtime, root):
    root = Path(root)
    sock = str(root / "a.sock")
    started = time.monotonic()
    connected = False
    exit_reason = "running"
    host_exit_code = None

    def record_status():
        write_bridge_status(
            root,
            {
                "connected": connected,
                "exit_reason": exit_reason,
                "host_exit_code": host_exit_code,
                "elapsed_s": round(time.monotonic() - started, 3),
            },
        )

    def handle_sigterm(_signum, _frame):
        nonlocal exit_reason
        if exit_reason == "running":
            exit_reason = "sigterm"
        raise SystemExit(143)

    signal.signal(signal.SIGTERM, handle_sigterm)
    child = subprocess.Popen([host, "--socket", sock, "--journal", str(root / "host.jsonl"),
                              "--", runtime, "acp"])
    record_status()
    connection = None
    try:
        for _ in range(1000):
            if child.poll() is not None:
                exit_reason = f"host_exited_before_connect:{child.returncode}"
                raise RuntimeError(f"host exited {child.returncode}")
            attempt = socket.socket(socket.AF_UNIX)
            try:
                attempt.connect(sock)
                connection = attempt
                connected = True
                record_status()
                break
            except (FileNotFoundError, ConnectionRefusedError):
                attempt.close()
                time.sleep(.01)
            except BaseException:
                attempt.close()
                raise
        else:
            exit_reason = "host_socket_timeout"
            raise RuntimeError("host socket did not appear")
        connection.sendall(b'{"replay_from":1}\n')
        buffer = b""
        while True:
            readable, _, _ = select.select([connection, sys.stdin.buffer], [], [])
            if sys.stdin.buffer in readable:
                line = os.read(sys.stdin.fileno(), 65536)
                if not line:
                    exit_reason = "stdin_eof"
                    break
                connection.sendall(line)
            if connection in readable:
                chunk = connection.recv(65536)
                if not chunk:
                    exit_reason = "host_closed_socket"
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
    except BaseException as exc:
        if exit_reason == "running":
            if isinstance(exc, OSError) and exc.errno is not None:
                exit_reason = f"{type(exc).__name__}(errno={exc.errno})"
            else:
                exit_reason = type(exc).__name__
        raise
    finally:
        if connection is not None:
            connection.close()
        child.terminate()
        code = child.wait()
        host_exit_code = code
        if exit_reason == "running":
            exit_reason = "completed"
        record_status()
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
                "XDG_STATE_HOME": str(root / "state"), "AWS_BEARER_TOKEN_BEDROCK": FAKE_CONTRACT_SECRET,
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
    contract_started = time.monotonic()
    stage = "probe_start"
    result = None
    probe_exit = None
    failed = False
    try:
        with (root / "probe.log").open("w") as output:
            result = subprocess.Popen([probe, "converse", "--cwd", str(work), "--journal", str(root / "wire.jsonl"),
                "--agent-stderr", str(root / "agent.log"), "--permission", "allow", "--",
                sys.executable, str(Path(__file__).resolve()), "--bridge", host, runtime, str(root)],
                env=env, stdin=subprocess.PIPE, stdout=output, stderr=output, text=True)
            try:
                stage = "wait_cancel_started"
                result.stdin.write("\n".join(map(json.dumps, commands)) + "\n")
                result.stdin.flush()
                deadline = time.monotonic() + 120
                while not mock.cancel_started.wait(min(0.1, max(0.0, deadline - time.monotonic()))):
                    if result.poll() is not None:
                        raise AssertionError(
                            f"probe exited with code {result.returncode} before cancel_started"
                        )
                    if time.monotonic() >= deadline:
                        raise AssertionError("timed out after 120s waiting for cancel_started")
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
        # Preserve the wire without flooding test logs with intentionally long output.
        for line in (root / "probe.log").read_text().splitlines():
            print(scrub_secret(line)[:1200])
        print(scrub_secret((root / "agent.log").read_text()))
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
        print("truncated response:", scrub_secret(str(truncated)))
        print("expired response:", scrub_secret(str(expired)))
        assert truncated.get("result", {}).get("stopReason") == "end_turn", scrub_secret(str(truncated))
        assert expired.get("error") == {
            "code": -32603,
            "message": "Internal error: ExpiredTokenException: mock credential expired",
            "data": {"service": "session", "errorName": "APIError"},
        }, scrub_secret(str(expired))
        usage = lines(root / "usage.jsonl")
        print("usage:", scrub_secret(str(usage)))
        assert [u["finish_reason"] for u in usage].count("length") == 1, scrub_secret(str(usage))
        successful = len(mock.requests) - 3  # 429, 403, and cancelled request have no tokens
        assert len(mock.requests) == 13, "unexpected title/auxiliary model request or missing conversation turn"
        assert all(r["inferenceConfig"]["maxTokens"] == 32000 for r in mock.requests)
        assert len(usage) == successful, scrub_secret(str(usage))
        assert any(u["is_subagent"] for u in usage)
        assert any(u["is_compaction"] for u in usage)
        assert len({(u["session_id"], u["message_id"], u["part_id"]) for u in usage}) == len(usage)
        for field, per_step in {"input_tokens": 11, "output_tokens": 7,
                                "cache_read_tokens": 13, "cache_write_tokens": 17}.items():
            assert sum(u[field] for u in usage) == per_step * successful, scrub_secret(str((field, usage)))
        updates = [r["params"]["update"] for r in wire if r.get("method") == "session/update"]
        completed = [u for u in updates if u.get("status") == "completed" and "rawOutput" in u]
        bash = next(u["rawOutput"] for u in completed if u["rawOutput"].get("metadata", {}).get("exit") == 7)
        assert bash["metadata"]["truncated"] is True, scrub_secret(str(bash))
        assert "TOKEN_SCRUBBED" in bash["output"]
        assert bash["output"].startswith("...output truncated...")
        tool_results = [part["toolResult"] for request in mock.requests
                        for message in request.get("messages", []) for part in message["content"]
                        if "toolResult" in part]
        assert any(r["content"] == [{"text": "SUB_TOKEN_SCRUBBED\n"}] for r in tool_results)
        assert any(r.get("result", {}).get("stopReason") == "cancelled" for r in wire), scrub_secret(str(wire[-10:]))
        close_id = next(r["id"] for r in wire if r.get("method") == "session/close")
        assert any(r.get("id") == close_id and r.get("result") == {} for r in wire)
        throttle = lines(root / "throttle-events.jsonl")
        # Every response is recorded (the engine's rolling 429 share needs first-try successes
        # as its denominator): one throttled attempt, then its retry succeeding.
        assert [r["status"] for r in throttle if r["status"] == 429] == [429], scrub_secret(str(throttle))
        assert throttle[0]["status"] == 429 and throttle[0]["streak"] == 1, scrub_secret(str(throttle))
        assert throttle[0]["x-amzn-requestid"] == "mock-throttle-1"
        assert throttle[1]["status"] == 200 and throttle[1]["attempt"] == 1, scrub_secret(str(throttle))
        assert all(r["status"] != 429 and r["streak"] == 0 for r in throttle[1:]), scrub_secret(str(throttle))
        calls = lines(work / "guard-calls.jsonl")
        denied = [c for c in calls if "DENIED_" in c["tool_input"].get("command", "")]
        assert len(denied) == 2 and len({c["session_id"] for c in denied}) == 2, scrub_secret(str(calls))
        assert not list(work.glob("DENIED_*"))
        for name in ["usage.jsonl", "throttle-events.jsonl"]:
            assert (root / name).stat().st_mode & 0o777 == 0o600
        assert not (config_dir / "node_modules").exists()
        assert not (config_dir / "package-lock.json").exists()
        for path in [root / "wire.jsonl", root / "host.jsonl", root / "probe.log", root / "agent.log", root / "usage.jsonl", root / "throttle-events.jsonl"]:
            assert FAKE_CONTRACT_SECRET not in path.read_text(), path
        for subdir in ["data", "config", "cache", "state"]:
            for path in (root / subdir).rglob("*"):
                if path.is_file():
                    assert FAKE_CONTRACT_SECRET.encode() not in path.read_bytes(), path
        assert not mock.errors, scrub_secret(str(mock.errors))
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
            )
        config_dir.chmod(0o755)
        mock.release.set()
        mock.shutdown()
        mock.server_close()


def test_bridge_retries_bind_before_listen():
    root = Path(tempfile.mkdtemp(prefix="oc-b-", dir=os.environ["TEST_TMPDIR"]))
    try:
        standin_py = root / "standin_host.py"
        standin_py.write_text('''import json, signal, socket, sys, time
signal.signal(signal.SIGTERM, lambda _s, _f: sys.exit(0))
sock_path = sys.argv[sys.argv.index("--socket") + 1]
server = socket.socket(socket.AF_UNIX)
try:
    server.bind(sock_path)
    time.sleep(0.25)
    server.listen(1)
    conn, _ = server.accept()
    with conn:
        buf = b""
        while b"\\n" not in buf:
            chunk = conn.recv(4096)
            if not chunk:
                break
            buf += chunk
        if buf.strip() == b'{"replay_from":1}':
            conn.sendall((json.dumps({"dir": "from_agent", "line": '{"ok":true}'}) + "\\n").encode())
        while conn.recv(4096):
            pass
finally:
    server.close()
''')
        standin = root / "standin_host.sh"
        standin.write_text(
            f"#!/bin/sh\nexec {shlex.quote(sys.executable)} {shlex.quote(str(standin_py))} \"$@\"\n"
        )
        standin.chmod(0o755)
        proc = subprocess.Popen(
            [
                sys.executable,
                str(Path(__file__).resolve()),
                "--bridge",
                str(standin),
                "unused-runtime",
                str(root),
            ],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            line = proc.stdout.readline()
            proc.stdin.close()
            proc.stdin = None
            stdout_rest, stderr = proc.communicate(timeout=10)
        except BaseException:
            proc.kill()
            proc.wait()
            raise
        status = read_bridge_status(root)
        assert proc.returncode == 0, f"bridge failed ({proc.returncode}): {stderr!r} status={status}"
        assert status.get("connected") is True, f"bridge did not connect: {status} stderr={stderr!r}"
        assert status.get("exit_reason") == "stdin_eof", f"unexpected status: {status}"
        assert line.strip() == '{"ok":true}', f"unexpected bridge output: {(line + stdout_rest)!r}"
    finally:
        shutil.rmtree(root, ignore_errors=True)


if __name__ == "__main__":
    if sys.argv[1] == "--bridge":
        bridge(*sys.argv[2:])
    else:
        test_bridge_retries_bind_before_listen()
        contract(*sys.argv[1:])
