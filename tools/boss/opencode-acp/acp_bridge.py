"""Shared ACP host-bridge helper for real-binary opencode contract tests."""
import json
import os
from pathlib import Path
import select
import signal
import socket
import subprocess
import sys
import time

BRIDGE_STATUS_FILE = "bridge-status.json"
BRIDGE_STATUS_WAIT_S = 2.0
DIAG_TAIL_CHARS = 6000


def pythonpath_for_subprocess():
    """PYTHONPATH so a raw `python this_test.py --bridge` can import this helper."""
    return os.pathsep.join(p for p in sys.path if p)


def write_bridge_status(root, status):
    target = root / BRIDGE_STATUS_FILE
    tmp = root / f"{BRIDGE_STATUS_FILE}.tmp"
    try:
        tmp.write_text(json.dumps(status))
        os.replace(tmp, target)
    except OSError:
        pass


def read_tail(path, limit=DIAG_TAIL_CHARS, scrub=None):
    if not path.exists():
        return "<missing>"
    try:
        text = path.read_text(errors="replace")
    except OSError as exc:
        return f"<unreadable: {type(exc).__name__}>"
    if scrub is not None:
        text = scrub(text)
    return text[-limit:]


def read_bridge_status(root):
    status_path = root / BRIDGE_STATUS_FILE
    if not status_path.exists():
        return {}
    try:
        loaded = json.loads(status_path.read_text(errors="replace"))
    except (OSError, json.JSONDecodeError):
        return {}
    return loaded if isinstance(loaded, dict) else {}


def emit_failure_diagnostics(root, probe_exit, elapsed_s, stage, scrub=None):
    status = read_bridge_status(root)
    if status.get("exit_reason") == "running":
        deadline = time.monotonic() + BRIDGE_STATUS_WAIT_S
        while time.monotonic() < deadline:
            time.sleep(0.02)
            status = read_bridge_status(root)
            if status.get("exit_reason") != "running":
                break
    raw_reason = status.get("exit_reason", "unknown")
    reason = str(raw_reason).replace("\n", " ").replace("\r", " ")
    if scrub is not None:
        reason = scrub(reason)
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
        print(read_tail(root / name, scrub=scrub), file=sys.stderr, flush=True)


def ack_token_scrubbed_output(root, record):
    """Release the 1.19.6 fast-shell output race once streamed stdout is observed."""
    try:
        update = json.loads(record["line"]).get("params", {}).get("update", {})
    except (json.JSONDecodeError, TypeError, KeyError):
        return
    if update.get("status") != "in_progress":
        return
    for part in update.get("content", []):
        text = part.get("content", {}).get("text", "")
        if any("TOKEN_SCRUBBED" in line for line in text.splitlines()):
            (root / "work/CAPTURE_ACK").touch()
            return


def bridge(host, runtime, root, inject_env=None):
    """Proxy ACP stdio through boss-agent-host.

    inject_env(root, env) may add secrets that boss-acp-probe would scrub,
    matching the engine's ExportFromFile delivery.
    """
    root = Path(root)
    sock = str(root / "a.sock")
    started = time.monotonic()
    connected = False
    exit_reason = "running"
    host_exit_code = None
    host_env = dict(os.environ)
    if inject_env is not None:
        inject_env(root, host_env)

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
    child = subprocess.Popen(
        [host, "--socket", sock, "--journal", str(root / "host.jsonl"), "--", runtime, "acp"],
        env=host_env,
    )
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
                time.sleep(0.01)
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
                        ack_token_scrubbed_output(root, record)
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
