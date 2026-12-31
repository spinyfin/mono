"""Deterministic OpenRouter chat-completions mock server. No API key or network used."""
import argparse
import json
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import threading

DEFAULT_MODEL = "deepseek/deepseek-v4.1-flash-1214"
DEFAULT_PROVIDER_POLICY = {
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
ERGO_MODEL = "amazon/ergo-1.0"
DEFAULT_SECRET = "FAKE_OPENROUTER_SECRET"


def sse_event(payload):
    return f"data: {json.dumps(payload)}\n\n".encode("utf-8")


def sse_stream(
    *,
    model=DEFAULT_MODEL,
    text="contract complete",
    tool=None,
    reasoning=None,
    finish_reason="stop",
    provider="Morph",
    generation_id="gen-mock-1",
    usage=None,
    in_stream_error=None,
    split_provider=False,
):
    """Build an OpenRouter-compatible SSE chat-completions response."""
    chunks = []
    if reasoning is not None:
        chunks.append(
            {
                "id": generation_id,
                "object": "chat.completion.chunk",
                "model": model,
                "provider": provider,
                "choices": [
                    {
                        "index": 0,
                        "delta": {
                            "role": "assistant",
                            "reasoning": reasoning,
                            "reasoning_details": [
                                {
                                    "type": "reasoning.text",
                                    "text": reasoning,
                                    "format": "unknown",
                                    "index": 0,
                                }
                            ],
                        },
                        "finish_reason": None,
                    }
                ],
            }
        )
    if tool is not None:
        name, args = tool
        call_id = f"call-{name}"
        chunks.append(
            {
                "id": generation_id,
                "object": "chat.completion.chunk",
                "model": model,
                "provider": provider,
                "choices": [
                    {
                        "index": 0,
                        "delta": {
                            "role": "assistant",
                            "tool_calls": [
                                {
                                    "index": 0,
                                    "id": call_id,
                                    "type": "function",
                                    "function": {"name": name, "arguments": ""},
                                }
                            ],
                        },
                        "finish_reason": None,
                    }
                ],
            }
        )
        chunks.append(
            {
                "id": generation_id,
                "object": "chat.completion.chunk",
                "model": model,
                "provider": provider,
                "choices": [
                    {
                        "index": 0,
                        "delta": {
                            "tool_calls": [
                                {
                                    "index": 0,
                                    "function": {"arguments": json.dumps(args)},
                                }
                            ]
                        },
                        "finish_reason": None,
                    }
                ],
            }
        )
        effective_finish = "tool_calls"
    elif in_stream_error is None:
        chunks.append(
            {
                "id": generation_id,
                "object": "chat.completion.chunk",
                "model": model,
                "provider": provider,
                "choices": [
                    {
                        "index": 0,
                        "delta": {"role": "assistant", "content": text},
                        "finish_reason": None,
                    }
                ],
            }
        )
        effective_finish = finish_reason
    else:
        effective_finish = "error"

    if in_stream_error is not None:
        chunks.append(
            {
                "id": generation_id,
                "object": "chat.completion.chunk",
                "model": model,
                "provider": provider,
                "error": in_stream_error,
                "choices": [
                    {
                        "index": 0,
                        "delta": {},
                        "finish_reason": "error",
                    }
                ],
            }
        )
    else:
        final_chunk = {
            "id": generation_id,
            "object": "chat.completion.chunk",
            "model": model,
            "choices": [
                {
                    "index": 0,
                    "delta": {},
                    "finish_reason": effective_finish,
                }
            ],
        }
        if not split_provider:
            final_chunk["provider"] = provider
        if usage is not None:
            final_chunk["usage"] = usage
        chunks.append(final_chunk)

    return b"".join(sse_event(chunk) for chunk in chunks) + b"data: [DONE]\n\n"


def default_usage(
    *,
    prompt_tokens=100,
    cached_tokens=60,
    cache_write_tokens=0,
    completion_tokens=20,
    reasoning_tokens=10,
    cost=0.00012345,
):
    usage = {
        "prompt_tokens": prompt_tokens,
        "completion_tokens": completion_tokens,
        "total_tokens": prompt_tokens + completion_tokens,
        "prompt_tokens_details": {
            "cached_tokens": cached_tokens,
            "cache_write_tokens": cache_write_tokens,
        },
        "completion_tokens_details": {
            "reasoning_tokens": reasoning_tokens,
        },
    }
    if cost is not None:
        usage["cost"] = cost
    return usage


class MockOpenRouter(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(
        self,
        *,
        model=DEFAULT_MODEL,
        provider_policy=None,
        expected_secret=DEFAULT_SECRET,
        scenario="contract",
        state_file=None,
    ):
        super().__init__(("127.0.0.1", 0), Handler)
        self.model = model
        self.provider_policy = (
            DEFAULT_PROVIDER_POLICY if provider_policy is None else provider_policy
        )
        self.expected_secret = expected_secret
        self.scenario = scenario
        self.state_file = Path(state_file) if state_file else None
        self.requests = []
        self.paths = []
        self.headers_seen = []
        self.errors = []
        self.responded = False
        self.release = threading.Event()
        self.cancel_started = threading.Event()
        self.in_stream_429_count = 0
        self.seen_markers = set()
        self.trace = []
        self.state_lock = threading.Lock()
        self.custom_responder = None
        self.save_state()

    def base_url(self):
        return f"http://127.0.0.1:{self.server_port}/api/v1"

    def save_state(self):
        if self.state_file:
            state = {
                "endpoint": self.base_url(),
                "requests": self.requests,
                "paths": self.paths,
                "errors": self.errors,
                "responded": self.responded,
            }
            tmp = self.state_file.with_suffix(".tmp")
            tmp.write_text(json.dumps(state))
            tmp.replace(self.state_file)


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def _json_error(self, status, message, *, error_type=None, extra_headers=None):
        error = {"code": status, "message": message}
        if error_type is not None:
            error["metadata"] = {"error_type": error_type}
        body = json.dumps({"error": error}).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        if extra_headers:
            for k, v in extra_headers.items():
                self.send_header(k, v)
        self.end_headers()
        try:
            self.wfile.write(body)
        except (BrokenPipeError, ConnectionResetError):
            pass

    def _json_ok(self, payload):
        body = json.dumps(payload).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        try:
            self.wfile.write(body)
        except (BrokenPipeError, ConnectionResetError):
            pass

    def _sse_ok(self, wire):
        with self.server.state_lock:
            self.server.responded = True
            self.server.save_state()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream; charset=utf-8")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Content-Length", str(len(wire)))
        self.end_headers()
        try:
            self.wfile.write(wire)
        except (BrokenPipeError, ConnectionResetError):
            pass

    def _validate(self, body):
        errors = []
        if self.path != "/api/v1/chat/completions":
            errors.append(f"unexpected path: {self.path}")
        if self.headers.get("Authorization") != f"Bearer {self.server.expected_secret}":
            errors.append("unexpected Authorization header")
        if body.get("model") != self.server.model:
            errors.append(f"unexpected model: {body.get('model')!r}")
        if "models" in body and body["models"] is not None:
            errors.append("unexpected models fallback list")
        if "route" in body and body["route"] is not None:
            errors.append("unexpected route override")
        if "preset" in body and body["preset"] is not None:
            errors.append("unexpected preset override")
        if "plugins" in body and body["plugins"] is not None:
            errors.append("unexpected plugins override")
        provider = body.get("provider")
        errors.extend(self._provider_invariants(provider))
        return errors

    def _provider_invariants(self, provider):
        """Check the privacy and fallback invariants. Host lists live in the driver."""
        errors = []
        if not isinstance(provider, dict):
            return [f"unexpected provider policy: {provider!r}"]
        if provider.get("zdr") is not True:
            errors.append(f"provider.zdr must be true: {provider.get('zdr')!r}")
        if provider.get("data_collection") != "deny":
            errors.append(f"provider.data_collection must be deny: {provider.get('data_collection')!r}")
        only = provider.get("only")
        if not isinstance(only, list) or not only or not all(isinstance(tag, str) and tag for tag in only):
            errors.append(f"provider.only must be a non-empty list of tags: {only!r}")
        elif "order" in provider:
            order = provider.get("order")
            if not isinstance(order, list) or sorted(order) != sorted(only):
                errors.append(f"provider.order must rank exactly provider.only: {order!r}")
        if provider.get("allow_fallbacks") is not True:
            errors.append(f"provider.allow_fallbacks must be true: {provider.get('allow_fallbacks')!r}")
        return errors

    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length)
        try:
            body = json.loads(raw)
        except json.JSONDecodeError:
            with self.server.state_lock:
                self.server.errors.append("non-JSON request body")
                self.server.save_state()
            self._json_error(400, "invalid json")
            return

        validation_errors = self._validate(body)
        with self.server.state_lock:
            self.server.requests.append(body)
            self.server.paths.append(self.path)
            self.server.headers_seen.append(
                {k.lower(): v for k, v in self.headers.items() if k.lower() != "authorization"}
            )
            self.server.errors.extend(validation_errors)
            number = len(self.server.requests)
            self.server.save_state()

        if validation_errors:
            self._json_error(400, "; ".join(validation_errors))
            return

        if self.server.custom_responder is not None:
            self.server.custom_responder(self, number, body)
            return

        self._handle_scenario(number, body)

    def _handle_scenario(self, number, body):
        scenario = self.server.scenario
        last_user_text = ""
        for msg in reversed(body.get("messages", [])):
            if msg.get("role") == "user":
                last_user_text = json.dumps(msg.get("content", ""))
                break

        if scenario == "brief":
            # One rate limit first, so a dispatched run also has a throttled
            # request to record.
            if number == 1:
                self._json_error(
                    429,
                    "Provider rate limited",
                    error_type="rate_limit_exceeded",
                    extra_headers={"retry-after-ms": "1"},
                )
                return
            is_ergo = self.server.model == ERGO_MODEL
            self._sse_ok(
                sse_stream(
                    model=self.server.model,
                    text="contract complete",
                    provider="InferenceNet" if is_ergo else "Morph",
                    generation_id=f"gen-ok-{number}",
                    usage=default_usage(cost=0.000225 if is_ergo else 0.00012345),
                )
            )
            return

        if scenario == "auth-error":
            self._json_error(401, "Invalid API key", error_type="authentication")
            return
        if scenario == "credits-error":
            self._json_error(402, "Insufficient credits", error_type="payment_required")
            return
        if scenario == "no-provider-error":
            self._json_error(
                503,
                "No endpoints found matching your data policy",
                error_type="no_endpoints_found",
            )
            return
        if scenario == "forbidden-error":
            self._json_error(403, "Key limit exceeded", error_type="permission_denied")
            return
        if scenario == "cancel":
            self.server.cancel_started.set()
            self.server.release.wait(60)
            return

        if scenario == "contract":
            def take_marker(marker):
                with self.server.state_lock:
                    if marker in last_user_text and marker not in self.server.seen_markers:
                        self.server.seen_markers.add(marker)
                        return True
                    return False

            def record(tag):
                with self.server.state_lock:
                    self.server.trace.append((number, tag, last_user_text[:80]))

            if take_marker("AUTH_ERROR_CONTRACT"):
                record("401")
                self._json_error(401, "Invalid API key", error_type="authentication")
                return
            if take_marker("CREDITS_ERROR_CONTRACT"):
                record("402")
                self._json_error(402, "Insufficient credits", error_type="payment_required")
                return
            if take_marker("FORBIDDEN_CONTRACT"):
                record("403")
                self._json_error(403, "Key limit exceeded", error_type="permission_denied")
                return
            if take_marker("NO_PROVIDER_404_CONTRACT"):
                record("404-no-provider")
                self._json_error(
                    404,
                    "No endpoints found matching your data policy",
                    error_type="no_endpoints_found",
                )
                return
            if take_marker("NO_PROVIDER_503_CONTRACT"):
                record("503-no-provider")
                self._json_error(
                    503,
                    "No endpoints found matching your data policy",
                    error_type="no_endpoints_found",
                )
                return
            if take_marker("METADATA_RAW_CONTRACT"):
                record("metadata-raw")
                error = {
                    "code": 401,
                    "message": "Provider returned error",
                    "metadata": {
                        "provider_name": "Morph",
                        "raw": "CANARY_METADATA_RAW_SECRET",
                        "error_type": "authentication",
                    },
                }
                body = json.dumps({"error": error}).encode("utf-8")
                self.send_response(401)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                try:
                    self.wfile.write(body)
                except (BrokenPipeError, ConnectionResetError):
                    pass
                return
            if take_marker("IN_STREAM_429_CONTRACT"):
                record("in-stream-429")
                with self.server.state_lock:
                    self.server.in_stream_429_count += 1
                self._sse_ok(
                    sse_stream(
                        provider="Parasail",
                        generation_id="gen-instream-429",
                        in_stream_error={
                            "code": 429,
                            "message": "Upstream rate limit during stream",
                            "metadata": {"error_type": "rate_limit_exceeded"},
                        },
                    )
                )
                return
            if "CANCEL_CONTRACT" in last_user_text:
                record("cancel")
                self.server.cancel_started.set()
                self.server.release.wait(60)
                return
            if take_marker("MAX_TOKENS_CONTRACT"):
                record("max-tokens")
                self._sse_ok(
                    sse_stream(
                        text="truncated output",
                        reasoning="thinking about truncation",
                        finish_reason="length",
                        provider="DeepInfra",
                        generation_id=f"gen-length-{number}",
                        usage=default_usage(cost=0.0002),
                    )
                )
                return
            if take_marker("MISSING_USAGE_CONTRACT"):
                record("missing-usage")
                self._sse_ok(
                    sse_stream(
                        text="no usage chunk",
                        provider="Cohere",
                        generation_id=f"gen-nousage-{number}",
                        usage=None,
                    )
                )
                return
            record(f"seq-{number}")
            if number == 1:
                self._json_error(
                    429,
                    "Provider rate limited",
                    error_type="rate_limit_exceeded",
                    extra_headers={"retry-after-ms": "1"},
                )
                return
            if number == 2:
                self._sse_ok(
                    sse_stream(
                        reasoning="plan to scrub key",
                        tool=(
                            "bash",
                            {
                                "description": "scrub openrouter key",
                                "command": 'test -z "$BOSS_OPENROUTER_API_KEY" && echo ROOT_OR_TOKEN_SCRUBBED; while [ ! -f CAPTURE_ACK ]; do /bin/sleep 0.01; done',
                            },
                        ),
                        provider="Morph",
                        generation_id=f"gen-root-bash-{number}",
                        usage=default_usage(cost=0.0001),
                    )
                )
                return
            if number == 3:
                self._sse_ok(
                    sse_stream(
                        reasoning="plan to run subagent",
                        tool=(
                            "task",
                            {
                                "description": "subagent policy contract",
                                "subagent_type": "general",
                                "prompt": "Run one subagent bash check and finish.",
                            },
                        ),
                        provider="Morph",
                        generation_id=f"gen-root-task-{number}",
                        usage=default_usage(cost=0.0001),
                    )
                )
                return
            if number == 4:
                self._sse_ok(
                    sse_stream(
                        reasoning="subagent checks env",
                        tool=(
                            "bash",
                            {
                                "description": "subagent scrub openrouter key",
                                "command": 'test -z "$BOSS_OPENROUTER_API_KEY" && echo SUB_OR_TOKEN_SCRUBBED',
                            },
                        ),
                        provider="Doubleword",
                        generation_id=f"gen-sub-bash-{number}",
                        usage=default_usage(cost=0.00015),
                    )
                )
                return
            self._sse_ok(
                sse_stream(
                    text="contract complete",
                    reasoning="done thinking",
                    provider="Morph",
                    generation_id=f"gen-ok-{number}",
                    usage=default_usage(cost=0.00012345),
                )
            )
            return

        self._sse_ok(
            sse_stream(
                text="mock complete",
                provider="Morph",
                generation_id=f"gen-ok-{number}",
                usage=default_usage(),
            )
        )


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--scenario",
        choices=[
            "brief",
            "contract",
            "auth-error",
            "credits-error",
            "no-provider-error",
            "forbidden-error",
            "cancel",
        ],
        default="contract",
    )
    parser.add_argument(
        "--model",
        choices=["deepseek", "ergo"],
        default="deepseek",
    )
    parser.add_argument("--state-file", required=True)
    options = parser.parse_args()
    model = ERGO_MODEL if options.model == "ergo" else DEFAULT_MODEL
    with MockOpenRouter(
        model=model,
        scenario=options.scenario,
        state_file=options.state_file,
    ) as server:
        server.serve_forever()
