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
  `amazon-bedrock/global.amazon.ergo-1.0` with `"reasoning": true` on the
  model entry (`"reasoning": false` only while the default-off
  `bedrock_opencode_skip_low_reasoning_effort` engine flag is turned on; see [Reasoning, progress updates, and token cost](#reasoning-progress-updates-and-token-cost)).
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

## Reasoning, progress updates, and token cost

- **Encrypted reasoning (`redactedContent`) and no readable-reasoning setting:**
  On Bedrock ConverseStream (`/model/global.amazon.ergo-1.0/converse-stream`),
  `global.amazon.ergo-1.0` returns its reasoning only as encrypted
  `reasoningContent.redactedContent` blobs (roughly 5–19 KB per step with empty
  text) and bills those tokens inside `outputTokens` (`opencode` reports a
  separate reasoning token count of `0`). Neither AWS's ConverseStream API
  documentation (`ConverseStreamRequest`, `ReasoningContentBlock`) nor
  `opencode` 1.19.6 / `@ai-sdk/amazon-bedrock` 4.0.166 documents a request
  parameter that returns readable `reasoningText` or a reasoning summary for
  `global.amazon.ergo-1.0`. The default-off
  `bedrock_opencode_skip_low_reasoning_effort` engine feature flag, when turned on, renders
  `"reasoning": false` on the model entry in `opencode.json` because
  `"reasoning": true` only causes `opencode` 1.19.6 to synthesize Amazon Nova
  `{low, medium, high}` variants and default ACP sessions to an unqualified
  `additionalModelRequestFields.reasoningConfig.maxReasoningEffort = "low"`.
  With the flag off (the default), `"reasoning": true` is rendered for newly
  provisioned homes and the low-effort request shape is kept. With `"reasoning": false`,
  `opencode` omits the field while still forwarding any readable
  `reasoningContent.text` deltas over ACP as `agent_thought_chunk` (shown as
  thoughts in Boss, never as messages) and emitting no empty thought when only
  `redactedContent` is present.
- **Output-token and cost effect of dropping `maxReasoningEffort: "low"`:**
  With the flag turned on (it is off by default), root ConverseStream requests no longer carry
  `additionalModelRequestFields.reasoningConfig.maxReasoningEffort = "low"`, so
  the model runs at its own default. The effect on hidden reasoning output is
  unmeasured: output tokens and cost can rise, and the per-request output cap can be reached sooner if the model spends more
  of its budget on reasoning. `opencode` 1.19.6 clamps the wire
  `inferenceConfig.maxTokens` to `min(limit.output, 32000)` = 32,000 (the
  config's `limit.output` is 128,000, but `OPENCODE_EXPERIMENTAL_OUTPUT_TOKEN_MAX`
  is not set), so a `max_tokens` stop can end a headless run early with exit 0.
  The live comparison that would settle it is the same prompt sent to
  ConverseStream once with
  `additionalModelRequestFields.reasoningConfig.maxReasoningEffort = "low"`
  and once without that field, comparing each response's `outputTokens` and
  stop reason. This change does not make that live request.
- **Multi-turn reasoning replay:** `@ai-sdk/amazon-bedrock` 4.0.166 attaches
  `providerMetadata.bedrock.redactedContent` (and `signature` / `redactedData`
  when present) to each reasoning part, and `opencode` 1.19.6 retains and sends
  `{reasoningContent: {redactedContent}}` (or
  `{reasoningContent: {reasoningText: {text, signature}}}`) back unmodified in
  the assistant message on every subsequent ConverseStream turn in the session,
  as AWS Bedrock requires. Because `opencode` already replayed `redactedContent`,
  preserving replay adds no new input tokens beyond what ConverseStream sessions
  already carry in their cached prefix (written once as `cacheWriteInputTokens`
  at `1.25×` base input and read from cache on subsequent turns at `0.03×` base
  input).
- **Short progress updates:** `global.amazon.ergo-1.0` falls through to
  `opencode` 1.19.6's generic `default.txt` system prompt, which forbids
  preamble, postamble, and action summaries unless requested, leaving only
  `"\n\n"` delimiters before tool calls. Boss's OpenCode `AGENTS.md` preamble
  instructs Bedrock workers to write one- or two-sentence progress updates when
  starting, when changing direction, and at the end (and not with every tool
  call). That adds roughly 35 cached prompt tokens and about 60–150 output
  tokens across a whole run (`< $0.001` per run at `$5.00 / 1M` output tokens),
  while `work_runs.readable_text_arrived` records per run whether any
  non-whitespace assistant message text arrived.

## OpenRouter plugin

`boss-openrouter-plugin.mjs` is the OpenRouter provider plugin built on top of
`boss-opencode-shared.mjs`. Like `boss-bedrock-plugin.mjs`, it exports only its
default function and must sit beside `boss-opencode-shared.mjs` (never list the
shared module in `opencode.json`). It writes `openrouter-requests.jsonl` and
**does not** write `throttle-events.jsonl`.

### Configuration and policy file

- Supply `BOSS_OPENROUTER_API_KEY` only in the agent environment. On first
  initialization the plugin captures the key in memory and deletes it from
  `process.env` (opencode 1.19.6 may invoke the plugin default export more than
  once per process, so subsequent invocations reuse the captured key). It is
  also listed in `secretKeys` for `shell.env` and guard environment scrubbing.
  `config` stores a nonsecret sentinel (`boss-plugin`) under auth provider
  `openrouter` to activate `auth.loader`.
- Place `openrouter-policy.json` beside `boss-openrouter-plugin.mjs`. It is
  read once at first initialization and deep-frozen; any missing, unreadable,
  or invalid policy records an error and fails closed on every fetch and tool
  execution without throwing out of plugin init (which would cause opencode to
  skip the plugin and its guards). Schema:

  ```json
  {
    "model": "deepseek/deepseek-v4.1-flash-1214",
    "base_url": "https://openrouter.ai/api/v1",
    "approved_providers": ["Morph", "Doubleword", "Parasail", "DeepInfra", "Cohere"],
    "check_response_host": true,
    "provider": {
      "zdr": true,
      "data_collection": "deny",
      "only": ["morph/fp8", "doubleword/fp8", "parasail/fp8", "deepinfra/fp8", "cohere/fp8"],
      "quantizations": ["fp8"],
      "allow_fallbacks": true
    }
  }
  ```

  `base_url` is optional and defaults to `https://openrouter.ai/api/v1`; only
  `https://openrouter.ai/api/v1` or a loopback `http://` URL (no userinfo,
  query, or hash) is accepted. `provider.zdr` must be `true`,
  `provider.data_collection` must be `"deny"`, `provider.only` must be a
  non-empty unique list of exact endpoint tags (`provider/variant`, or a bare
  slug such as `reka`), `provider.quantizations` is optional and, when present,
  a non-empty unique list, and unknown keys (including `order`) are rejected.
  `approved_providers` is a non-empty unique list of the `provider` names
  OpenRouter reports for those endpoints, and `check_response_host` is a
  required boolean. Neither is sent to OpenRouter.

- `host_preference` is optional: a ranking of `{ "tag", "provider_name" }`
  entries, each naming a tag in `provider.only` and an approved provider. When
  present, the plugin adds `provider.order` to every request: the last host
  that answered, then the other hosts in ranked order, then hosts that have
  been throttled or failed since (oldest failure first). An explicit order
  turns off OpenRouter's sticky routing, so the plugin keeps the host itself,
  for the life of the process. Without `host_preference` no order is sent.

### Response host check

With `check_response_host` true, a successful response is forwarded only once it
names an approved provider. A response naming another provider is refused as
`unapproved_provider`. A JSON response that names none, cannot be parsed, or has
another content type is refused as `unverified_provider`. For SSE, content is
held until a chunk names an approved provider, and a stream that ends without
one is refused; later chunks may omit the field. An upstream error event keeps
its own class. Reported usage and cost are recorded even when the body is
refused. With `check_response_host` false nothing is refused on these grounds,
and the serving provider is still recorded.

### Wire enforcement

The `auth.loader` `fetch` wrapper is the only path a request can take. It:

- Rejects missing API keys, non-`POST` methods, URLs with credentials/query/hash,
  origins or paths other than `<base_url>/chat/completions`, non-JSON or
  unsupported request body types, unpinned `model` values, `models` fallback
  lists, `route` overrides, `preset` fields, and `plugins` fields — all before
  calling `fetch`.
- Sets `redirect: "error"`, injects `Authorization: Bearer <key>`, drops any
  stale `Content-Length`, and unconditionally overwrites `body.provider` with a
  fresh clone of the loaded policy (covering callers such as structured output
  that omit model options), plus `order` when the policy ranks hosts.

### Error markers and retry policy

- Plugin transport retries (shared 6-attempt jittered backoff) run on `429` and
  on `402` when `Retry-After` / `retry-after-ms` is present (in-flight budget
  backoff, recorded as `in_flight_budget` rather than `rate_limited`), unless
  `X-Should-Retry: false` is present.
- Pre-stream non-2xx responses are rewritten as a minimal JSON body
  `{ error: { code, message } }` (no upstream `metadata` / `raw`) carrying a
  stable marker prefix in `error.message` (with secrets redacted). The marker
  is always the locally computed class, even if upstream text already starts
  with `boss_openrouter_error=`:
  - `401` / `authentication` -> `boss_openrouter_error=authentication`
  - `402` without `Retry-After` / `payment_required` -> `boss_openrouter_error=credits_exhausted`
  - `402` with `Retry-After` -> `boss_openrouter_error=in_flight_budget`
  - `403` / `permission_denied` -> `boss_openrouter_error=forbidden`
  - `404` or `503` not typed `provider_overloaded` -> `boss_openrouter_error=no_compliant_provider`
  - `429` / `rate_limit_exceeded` -> `boss_openrouter_error=rate_limited`
  - `502` or `503` typed `provider_overloaded` -> `boss_openrouter_error=provider_overloaded`
  - other `5xx` -> `boss_openrouter_error=provider_error`
  - other non-2xx with a numeric status -> `boss_openrouter_error=api_error`
  - in-stream `error` object or `finish_reason: "error"` with no typed error
    object yet -> `boss_openrouter_error=in_stream_error` (sidecar only; the
    HTTP stream itself is not rewritten)
- Non-retryable classes (`authentication`, `credits_exhausted`, `forbidden`,
  `no_compliant_provider`) are returned as HTTP `400` with a fixed body of
  `boss_openrouter_error=<class> request refused` and `x-should-retry: false`.
  That keeps opencode 1.19.6 from retrying on `503` or on bodies that match
  `429`/`5xx` / `provider returned error`. The sidecar row keeps the upstream
  status.

### Sidecar: `openrouter-requests.jsonl`

Mode `0600`, one row per HTTP response (never headers, request bodies, response
bodies, raw error text, or the API key):

- `ts_ms`, `call_id`, `attempt`, `status`, `backoff_ms`
- `error_class` (`null` on clean responses), `in_stream_error` (boolean)
- `serving_provider`, `generation_id` (sanitized and capped)
- `reported_cost_nanos` (exact integer billionths of USD from `usage.cost`, or `null`)
- `prompt_tokens`, `cached_tokens`, `cache_write_tokens`, `completion_tokens`, `reasoning_tokens`

Streaming `text/event-stream` responses are observed inline through a wrapper
`ReadableStream` (handling split lines, CRLF, multi-chunk UTF-8, comments,
split `provider`/`usage` chunks, in-stream `error` objects, and stream
cancellation/errors) so the row is flushed before EOF/cancel resolves. Append
failures log a constant message without dropping a billed response.

### Measured opencode 1.19.6 OpenRouter behavior

Run `bazel test //tools/boss/opencode-acp:openrouter_plugin_test
//tools/boss/opencode-acp:openrouter_contract_test` (on one command line).

Observed against the real signed `opencode 1.19.6` binary and local mock:

- Defining `"npm": "@openrouter/ai-sdk-provider"` in `opencode.json` activates
  OpenRouter's SDK (`reasoning`, `usage`, `http-referer`, `x-title`,
  `x-session-id`, and `x-session-affinity` are sent). Multi-turn `reasoning`
  and `reasoning_details` replay works when `reasoning_details` entries include
  `format` and `index`.
- Given mock `prompt_tokens=100`, `cached_tokens=60`, `cache_write_tokens=0`,
  `completion_tokens=20`, `reasoning_tokens=10`, `usage.jsonl` records net
  `input_tokens=40`, `cache_read_tokens=60`, `cache_write_tokens=0`, and
  `output_tokens=10` (excluding reasoning tokens; ACP reports
  `thoughtTokens=10`). `openrouter-requests.jsonl` preserves the raw OpenRouter
  counts.
- `opencode 1.19.6` retries `5xx` and bodies matching `429`/`5xx` /
  `provider returned error`. The plugin therefore rewrites non-retryable
  classes (`401`, `402` without `Retry-After`, `403`, `404`, untyped `503`)
  to HTTP `400` with a fixed marker body so the binary issues exactly one
  request. ACP JSON-RPC errors (`code: -32603`, `data.errorName: "APIError"`)
  still carry `boss_openrouter_error=<class>`. In-stream `429` errors remain
  subject to opencode's own retry layer.
- `opencode serve` with `format: { type: "json_schema" }` exercises the
  session-loop `StructuredOutput` tool path, which carries the full
  `provider` policy injected by the fetch wrapper.
- `opencode agent create` (run headlessly with `--path`, `--description`,
  `--mode` and `--tools`) exercises `src/agent/agent.ts` `generateObject`, which
  sends no model options. Its single non-streaming request carries the same
  `provider` policy and writes a sidecar row.
- The only opencode 1.19.6 session code path that uses `small_model` is title
  generation (`agent.title`). `boss-opencode-shared.mjs` sets
  `config.agent.title.disable = true`, so ACP sessions emit no title or
  small-model side request. The fetch wrapper still overwrites `body.provider`
  on every request regardless of request kind.
