"""Deterministic ConverseStream peer. No AWS credentials or network are used."""
import argparse
import json
import os
import select
import socket
import struct
import sys
import threading
import zlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


def frame(event, payload):
    headers = b""
    for name, value in {":message-type": "event", ":event-type": event,
                        ":content-type": "application/json"}.items():
        name, value = name.encode(), value.encode()
        headers += bytes([len(name)]) + name + b"\x07" + struct.pack(">H", len(value)) + value
    body = json.dumps(payload).encode()
    prelude = struct.pack(">II", 16 + len(headers) + len(body), len(headers))
    message = prelude + struct.pack(">I", zlib.crc32(prelude)) + headers + body
    return message + struct.pack(">I", zlib.crc32(message))


def response(tool=None, stop_reason="end_turn", text="contract complete"):
    events = [("messageStart", {"role": "assistant"})]
    if tool:
        name, args = tool
        events += [
            ("contentBlockStart", {"contentBlockIndex": 0, "start": {"toolUse": {
                "toolUseId": "call-" + name, "name": name}}}),
            ("contentBlockDelta", {"contentBlockIndex": 0, "delta": {"toolUse": {
                "input": json.dumps(args)}}}),
        ]
    else:
        events += [("contentBlockDelta", {"contentBlockIndex": 0, "delta": {"text": text}})]
    events += [
        ("contentBlockStop", {"contentBlockIndex": 0}),
        ("messageStop", {"stopReason": "tool_use" if tool else stop_reason}),
        ("metadata", {"usage": {"inputTokens": 11, "outputTokens": 7,
                                "cacheReadInputTokens": 13, "cacheWriteInputTokens": 17},
                      "metrics": {"latencyMs": 1}}),
    ]
    return b"".join(frame(name, payload) for name, payload in events)


SCENARIOS = ("contract", "brief", "max_tokens", "throttle_storm", "expired", "cancel")


class MockBedrock(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self, scenario="contract"):
        super().__init__(("127.0.0.1", 0), Handler)
        if scenario not in SCENARIOS:
            raise ValueError(f"unknown mock scenario {scenario!r}")
        self.scenario = scenario
        self.requests = []
        self.release = threading.Event()
        self.cancel_started = threading.Event()
        self.errors = []


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def _error(self, status, errtype, message, request_id):
        self.send_response(status)
        self.send_header("x-amzn-requestid", request_id)
        self.send_header("x-amzn-errortype", errtype)
        self.end_headers()
        self.wfile.write(json.dumps({"message": message}).encode())

    def _ok(self, wire, request_id):
        self.send_response(200)
        self.send_header("Content-Type", "application/vnd.amazon.eventstream")
        self.send_header("x-amzn-requestid", request_id)
        self.send_header("Content-Length", str(len(wire)))
        self.end_headers()
        try:
            self.wfile.write(wire)
        except (BrokenPipeError, ConnectionResetError):
            pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests.append(body)
        number = len(self.server.requests)
        if not self.path.endswith("/converse-stream") or "global.amazon.ergo-1.0" not in self.path:
            self.server.errors.append(self.path)
        if self.headers.get("Authorization") != "Bearer FAKE_CONTRACT_SECRET":
            self.server.errors.append(
                f"unexpected Authorization header: {self.headers.get('Authorization')!r}"
            )
        scenario = self.server.scenario
        if scenario == "brief":
            self._ok(response(text="brief delivered"), f"mock-brief-{number}")
            return
        if scenario == "expired":
            self._error(403, "ExpiredTokenException", "mock credential expired", "mock-expired-token")
            return
        if scenario == "throttle_storm":
            if number <= 5:
                self._error(429, "ThrottlingException", "retry this mock request", f"mock-throttle-{number}")
                return
            self._ok(response(text="brief delivered"), f"mock-success-{number}")
            return
        if scenario == "max_tokens":
            stop = "max_tokens" if number == 1 else "end_turn"
            text = "truncated" if stop == "max_tokens" else "continued"
            self._ok(response(stop_reason=stop, text=text), f"mock-success-{number}")
            return
        if scenario == "cancel":
            self.server.cancel_started.set()
            self.server.release.wait(60)
            self._ok(response(text="cancelled turn"), f"mock-cancel-{number}")
            return
        if number == 1:
            self._error(429, "ThrottlingException", "retry this mock request", "mock-throttle-1")
            return
        if number == 12:
            self._error(403, "ExpiredTokenException", "mock credential expired", "mock-expired-token")
            return
        actions = {
            2: ("bash", {"description": "scrubbing and truncated exit",
                         "command": 'test -z "$AWS_BEARER_TOKEN_BEDROCK" || exit 91; i=0; while [ "$i" -lt 2500 ]; do echo long-output-line; i=$((i+1)); done; echo TOKEN_SCRUBBED; while [ ! -f CAPTURE_ACK ]; do /bin/sleep 0.01; done; exit 7'}),
            3: ("bash", {"description": "root denial", "command": "touch DENIED_ROOT"}),
            4: ("task", {"description": "subagent guard contract", "subagent_type": "general",
                         "prompt": "Exercise the subagent guard, then finish."}),
            5: ("bash", {"description": "subagent scrubbing",
                         "command": 'test -z "$AWS_BEARER_TOKEN_BEDROCK" || exit 91; echo SUB_TOKEN_SCRUBBED'}),
            6: ("bash", {"description": "subagent denial", "command": "touch DENIED_SUBAGENT"}),
        }
        if any("CANCEL_CONTRACT" in json.dumps(m) for m in body.get("messages", [])):
            self.server.cancel_started.set()
            self.server.release.wait(60)
        wire = response(actions.get(number), stop_reason="max_tokens" if number == 11 else "end_turn")
        self._ok(wire, f"mock-success-{number}")


def bridge(host, runtime, root):
    root = Path(root)
    sock = str(root / "a.sock")
    child = __import__("subprocess").Popen(
        [host, "--socket", sock, "--journal", str(root / "host.jsonl"), "--", runtime, "acp"]
    )
    connection = socket.socket(socket.AF_UNIX)
    try:
        for _ in range(1000):
            if child.poll() is not None:
                raise RuntimeError(f"host exited {child.returncode}")
            try:
                connection.connect(sock)
                break
            except FileNotFoundError:
                __import__("time").sleep(.01)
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


def serve_cli(scenario, port_file):
    mock = MockBedrock(scenario)
    threading.Thread(target=mock.serve_forever, daemon=True).start()
    if port_file:
        Path(port_file).write_text(str(mock.server_port))
    else:
        print(mock.server_port, flush=True)
    try:
        sys.stdin.read()
    finally:
        mock.release.set()
        mock.shutdown()
        mock.server_close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description="Mock Bedrock ConverseStream peer")
    parser.add_argument("--bridge", nargs=3, metavar=("HOST", "RUNTIME", "ROOT"))
    parser.add_argument("--serve", action="store_true")
    parser.add_argument(
        "--scenario",
        default=os.environ.get("BOSS_MOCK_BEDROCK_SCENARIO", "contract"),
        choices=SCENARIOS,
    )
    parser.add_argument("--port-file")
    args = parser.parse_args()
    if args.bridge:
        bridge(*args.bridge)
    elif args.serve:
        serve_cli(args.scenario, args.port_file)
    else:
        parser.error("pass --serve or --bridge HOST RUNTIME ROOT")
