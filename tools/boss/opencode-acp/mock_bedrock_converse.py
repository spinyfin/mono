"""Deterministic ConverseStream peer. No AWS credentials or network are used."""
import json
from pathlib import Path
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


def response(tool=None, stop_reason="end_turn", text="contract complete",
             text_chunks=None, redacted_reasoning=None, reasoning=None):
    events = [("messageStart", {"role": "assistant"})]
    block_index = 0
    if redacted_reasoning is not None:
        events += [
            ("contentBlockDelta", {"contentBlockIndex": block_index,
                                   "delta": {"reasoningContent": {"redactedContent": redacted_reasoning}}}),
            ("contentBlockStop", {"contentBlockIndex": block_index}),
        ]
        block_index += 1
    if reasoning is not None:
        reasoning_text, signature = reasoning
        events += [
            ("contentBlockDelta", {"contentBlockIndex": block_index,
                                   "delta": {"reasoningContent": {"text": reasoning_text}}}),
        ]
        if signature is not None:
            events += [
                ("contentBlockDelta", {"contentBlockIndex": block_index,
                                       "delta": {"reasoningContent": {"signature": signature}}}),
            ]
        events += [("contentBlockStop", {"contentBlockIndex": block_index})]
        block_index += 1
    chunks = list(text_chunks) if text_chunks is not None else ([] if tool else [text])
    if chunks:
        for chunk in chunks:
            events += [("contentBlockDelta", {"contentBlockIndex": block_index, "delta": {"text": chunk}})]
        events += [("contentBlockStop", {"contentBlockIndex": block_index})]
        block_index += 1
    if tool:
        name, args = tool
        events += [
            ("contentBlockStart", {"contentBlockIndex": block_index, "start": {"toolUse": {
                "toolUseId": "call-" + name, "name": name}}}),
            ("contentBlockDelta", {"contentBlockIndex": block_index, "delta": {"toolUse": {
                "input": json.dumps(args)}}}),
            ("contentBlockStop", {"contentBlockIndex": block_index}),
        ]
    events += [
        ("messageStop", {"stopReason": "tool_use" if tool else stop_reason}),
        ("metadata", {"usage": {"inputTokens": 11, "outputTokens": 7,
                                "cacheReadInputTokens": 13, "cacheWriteInputTokens": 17},
                      "metrics": {"latencyMs": 1}}),
    ]
    return b"".join(frame(name, payload) for name, payload in events)


class MockBedrock(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self, scenario="contract", state_file=None, protected_path=None):
        super().__init__(("127.0.0.1", 0), Handler)
        self.requests = []
        self.release = threading.Event()
        self.cancel_started = threading.Event()
        self.errors = []
        self.scenario = scenario
        self.state_file = Path(state_file) if state_file else None
        self.protected_path = protected_path
        self.paths = []
        self.responded = False
        self.state_lock = threading.Lock()
        self.save_state()

    def save_state(self):
        if self.state_file:
            state = {"endpoint": f"http://127.0.0.1:{self.server_port}",
                     "requests": self.requests, "paths": self.paths,
                     "errors": self.errors, "responded": self.responded}
            temporary = self.state_file.with_suffix(".tmp")
            temporary.write_text(json.dumps(state))
            temporary.replace(self.state_file)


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
        with self.server.state_lock:
            self.server.responded = True
            self.server.save_state()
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
        with self.server.state_lock:
            self.server.requests.append(body)
            self.server.paths.append(self.path)
            number = len(self.server.requests)
            if not self.path.endswith("/converse-stream") or "global.amazon.ergo-1.0" not in self.path:
                self.server.errors.append(self.path)
            if self.headers.get("Authorization") != "Bearer FAKE_CONTRACT_SECRET":
                self.server.errors.append("unexpected Authorization header")
            self.server.save_state()
        if self.server.scenario != "contract":
            self.engine_scenario(number)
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

    def engine_scenario(self, number):
        scenario = self.server.scenario
        if scenario == "throttle" and number <= 5:
            self._error(429, "ThrottlingException", "retry this mock request", f"mock-throttle-{number}")
            return
        if scenario == "expired":
            self._error(403, "ExpiredTokenException", "mock credential expired", "mock-expired-token")
            return
        if scenario == "cancel":
            self.server.cancel_started.set()
            self.server.release.wait(60)
        actions = {}
        if scenario == "guards":
            import shlex
            protected = shlex.quote(self.server.protected_path)
            actions = {
                1: ("bash", {"description": "root token scrubbing",
                             "command": 'test -z "$AWS_BEARER_TOKEN_BEDROCK" && touch ROOT_TOKEN_SCRUBBED'}),
                2: ("bash", {"description": "root protected token denial",
                             "command": f"cat {protected} > DENIED_ROOT"}),
                3: ("task", {"description": "provisioned subagent guards", "subagent_type": "general",
                             "prompt": "Exercise the subagent guards, then finish."}),
                4: ("bash", {"description": "subagent token scrubbing",
                             "command": 'test -z "$AWS_BEARER_TOKEN_BEDROCK" && touch SUB_TOKEN_SCRUBBED'}),
                5: ("bash", {"description": "subagent protected token denial",
                             "command": f"cat {protected} > DENIED_SUBAGENT"}),
            }
        if scenario == "communication":
            if number == 1:
                wire = response(
                    tool=("bash", {"description": "verify workspace", "command": "pwd"}),
                    text_chunks=["Inspecting workspace", " ", "before running check."],
                    redacted_reasoning="ZW5jcnlwdGVkLXJlYXNvbmluZy1ibG9i",
                )
            else:
                wire = response(
                    text_chunks=[
                        "` field.\n- Targeted Baz",
                        "el tests passed; all required Buildkite",
                        " ",
                        "checks are green.\n- No findings",
                    ],
                    reasoning=("Workspace check succeeded; writing summary.", "sig-turn-2"),
                )
            self._ok(wire, f"mock-comm-{number}")
            return
        stop = "max_tokens" if scenario == "max-tokens" and number == 1 else "end_turn"
        self._ok(response(actions.get(number), stop_reason=stop), f"mock-success-{number}")


if __name__ == "__main__":
    import argparse
    parser = argparse.ArgumentParser()
    parser.add_argument("--scenario", choices=["brief", "cancel", "max-tokens", "throttle", "expired", "guards", "communication"], required=True)
    parser.add_argument("--state-file", required=True)
    parser.add_argument("--protected-path")
    options = parser.parse_args()
    with MockBedrock(options.scenario, options.state_file, options.protected_path) as server:
        server.serve_forever()
