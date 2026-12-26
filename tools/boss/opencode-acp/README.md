# Pinned Bedrock ACP runtime

`opencode` is the unmodified upstream **1.19.6** macOS executable, fetched by
archive SHA-256 for arm64 and x64 and ad-hoc signed with hardened runtime and
Bun JIT entitlements. Release signing applies the same entitlements with the
Boss Developer ID. The app bundles the runtime in `Resources/bin/opencode`,
the local plugin in `Resources/opencode`, and the upstream MIT license.

This package does not select a worker driver or allocate Bedrock traffic. It
becomes active when an engine driver explicitly resolves and launches it.
`boss_engine_worker_bin::resolve_opencode_from_process()` honors
`BOSS_OPENCODE_BIN`, then the bundle, engine runfiles, workspace `bazel-bin`,
and engine siblings. It never searches PATH or installs a runtime. No
`opencode` launcher is added to the worker tool PATH.

## Launch contract

Use an isolated per-run HOME and XDG config/data/cache/state directories.
Load `boss-bedrock-plugin.mjs` by an absolute `file://` URL in `opencode.json`.
It imports the sibling shared module `boss-opencode-shared.mjs` (guards,
environment scrubbing, retry backoff, usage capture, and fetch-wrapper skeleton),
which must be provisioned and bundled beside it but never listed in
`opencode.json` because opencode treats every export of a listed plugin file
as a plugin function. Both modules import only built-in modules; no npm
packages are needed.

- Set `OPENCODE_BOSS_HOME` to the absolute private telemetry directory and
  `OPENCODE_BOSS_GUARDS` to a protected JSON file containing a nonempty array
  of guard objects (`{"argv": ["/abs/path", ...], "matcher": "Bash" | "*",
"timeout_sec": 30}`). Each `argv[0]` must be absolute; `matcher` defaults to
  `"*"` (also accepting `".*"` or an exact canonical tool name such as
  `"Bash"` or `"Read"`); `timeout_sec` defaults to 30 seconds and may be set
  higher for long-running guards such as the checkleft push guard. The driver
  must materialize the complete applicable Boss PreToolUse suite there.
- Supply `AWS_BEARER_TOKEN_BEDROCK` only in the agent environment. The plugin
  clears it and its private configuration variables from tool and guard
  environments. Its `config` hook stores a **nonsecret sentinel** (`boss-plugin`)
  to activate opencode's provider `auth.loader` without persisting the real
  token. Because opencode 1.19.6 forwards that stored key as the Bedrock SDK
  `apiKey` (taking precedence over `AWS_BEARER_TOKEN_BEDROCK`), the `auth.loader`
  `fetch` wrapper replaces the outbound `Authorization` header with
  `Bearer <AWS_BEARER_TOKEN_BEDROCK>` from the plugin process environment on
  every request and fails closed if the token is absent.
- Disable auto-update, model fetching, project config, default plugins,
  external skills, Claude config, and LSP downloads using the
  `OPENCODE_DISABLE_*` settings exercised in `acp_contract_test.py`. Disable
  LSP/formatters in config. Pin both `model` and `small_model` to
  `amazon-bedrock/global.amazon.ergo-1.0`.
- Make the completed config directory read-only before launch, including a
  pre-created `.gitignore`. In 1.19.6 a writable config directory triggers an
  automatic npm dependency install even for a dependency-free local plugin.
  Do not set `OPENCODE_PURE`: it disables external plugins, including guards.
- Keep the guard file and plugin protected from worker writes using the
  materialized path guards. Guards run asynchronously in their own process
  group so long timeouts do not block cancellation or telemetry. Both `allow`
  and `approve` decisions are accepted; missing/invalid guards, nonzero exits,
  malformed decisions, `block`/`deny`/`ask` decisions, and per-guard timeouts
  deny tools, forwarding any guard `reason` / `permissionDecisionReason`
  (with secrets redacted) in the error. Unknown tools are denied until an
  explicit canonical mapping is added. The side-effect-free internal `invalid`
  repair tool is exempt so argument validation errors reach the model.

## Measured wire and telemetry contract

Run `bazel test //tools/boss/opencode-acp:acp_contract_test
//tools/boss/opencode-acp:plugin_test` (on one command line).

The contract uses the actual signed release through `boss-agent-host` and
`boss-acp-probe`, with a local ConverseStream event-stream server and a fake
credential. The standard test sandbox denies external networking. It tests
initialize, multi-turn execution, root/task-subagent guard denials, shell
secret scrubbing, 429 retry and request-id telemetry, root/subagent/compaction
usage, output-token truncation, expired credentials, cancellation during an
outstanding request, and session close.

These details differ from assuming a generic ACP implementation:

- Bedrock `max_tokens` returns ACP `stopReason: "end_turn"` in 1.19.6.
  `usage.jsonl` preserves the step-finish `finish_reason: "length"`; downstream
  continuation must use this signal rather than trust ACP completion. Correlate
  new records with the active root session/turn, excluding subagent and compaction
  records and already consumed parts. A later normal turn must not inherit a
  previous turn's truncation.
- HTTP `403 ExpiredTokenException` produces JSON-RPC error `-32603`,
  `data.errorName: "APIError"`, and
  `Internal error: ExpiredTokenException: <message>`. The plugin copies
  `x-amzn-errortype` into the error body's `type` field before the provider SDK
  parses it, preserving the credential class for the driver. ACP still omits
  the HTTP status and request ID; use plugin telemetry for those fields.
- `session/new` does **not** forward a title. The plugin disables the built-in
  title agent in its config hook; the mock asserts the expected request
  sequence without a title/model side request.
- Completed bash updates retain integer `rawOutput.metadata.exit` and
  `rawOutput.metadata.truncated` even when output is truncated. `session/close`
  returns an empty success result; it closes a session, not the host process.
  Host process teardown remains the caller's responsibility.
- **Upstream output-loss limitation:** a fast shell command can exit before
  1.19.6 drains its output stream. The shell implementation cancels its scoped
  reader on process exit; one observed run retained only the beginning of a
  2,500-line output. Do not infer complete stdout from a successful ACP result.
  The truncation fixture waits for an acknowledgement of its streamed final
  marker before exiting, testing the truncated-output exit code independently
  of that upstream race without relaxing its output assertions.

`usage.jsonl` records are mode 0600, keyed by `(session_id, message_id, part_id)`.
They carry model, step-finish `finish_reason` (`stop`, `tool-calls`, or `length`),
subagent/compaction classification, timestamps, and **net**
`input_tokens`, `cache_write_tokens`, `cache_read_tokens`, `output_tokens`.
The plugin reserves each key before asynchronous lookups to deduplicate
concurrent event deliveries. Consumers should also fold by this key across
replays. A usage-write failure refuses further tools and provider requests.

`throttle-events.jsonl` is mode 0600 and contains `ts_ms`, `call_id`, `status`,
`attempt` (zero-based), `streak`, `backoff_ms`, and `x-amzn-requestid`. One row
is written per Bedrock HTTP response, including first-try successes (attempt 0,
streak 0): the engine's rolling 429 share uses them as its denominator.
`call_id` is shared by all attempts of one logical request. Six transport
retries use full jitter with a 2-second base and 20-second cap, respecting
`Retry-After` and `retry-after-ms`, beneath opencode's own retry layer. The
final exhausted 429 has zero backoff; a response after retries resets the
streak. No authorization headers, request bodies, or response bodies are logged.
