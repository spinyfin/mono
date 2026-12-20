"""Deterministic ConverseStream peer. No AWS credentials or network are used."""
import json
import struct
import threading
import zlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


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


class MockBedrock(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self):
        super().__init__(("127.0.0.1", 0), Handler)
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
