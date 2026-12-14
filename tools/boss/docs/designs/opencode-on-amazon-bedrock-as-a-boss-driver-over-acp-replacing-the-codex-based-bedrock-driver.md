# opencode on Amazon Bedrock (`global.amazon.ergo-1.0`) as a Boss worker driver over ACP

- **Date:** 2026-12-14
- **Status:** Design only. Changes no runtime behavior, traffic allocation, or stored settings.
- **Repository baseline:** `ef0d7eecf87b` on `main` (`mono#4906`).
- **Evidence base:** [Amazon Bedrock agent workload qualification with opencode](../investigations/opencode-bedrock-agent-workload-spike.md) (`mono#4857`), [US inference profile and `maxTokens` evaluation](../investigations/opencode-bedrock-us-inference-profile-spike.md) (`mono#4882`), and [post-upgrade request-rate throttling evaluation](../investigations/opencode-bedrock-post-upgrade-throttling-spike.md) (`mono#4906`).
- **Related designs:** [Optional Codex coordinator over ACP](codex-as-an-optional-coordinator-driver.md), [Router: capacity-aware driver, model, and effort allocation](router-automatic-driver-model-and-effort-allocation-for-all-work.md), [Kiro workers](add-kiro-kiro-cli-as-a-worker-driver.md).
- **Related operational docs:** [Driver traffic split and API key storage](../driver-traffic-and-api-key-settings.md), [Worker liveness contract](../worker-liveness-contract.md), [Worker prompt delivery](../worker-prompt-delivery.md), [Run process teardown](../run-process-teardown.md).

The central bet of this design is **driving a Boss coding worker over an engine-owned Agent Client Protocol (ACP v1) session rather than interactive TUI screen-scraping, while keeping `opencode`'s built-in `task` subagents enabled under an unlisted ~11–14 RPM account-wide Amazon Bedrock request-rate ceiling**. That bet replaces the existing `CodexProvider::Bedrock` variant (`tools/boss/engine/driver/src/codex.rs:1083-1108`), which aborts on its first HTTP `429`, without introducing a parallel second Bedrock driver.

## Verdict

Replace `CodexDriver::new(CodexProvider::Bedrock)` behind the existing `"bedrock"` (`DRIVER_SLUG_BEDROCK`) driver entry with `OpencodeBedrockDriver`, backed by a hermetically packaged `opencode` `1.19.6` runtime running `opencode acp` under `boss-agent-host` against `global.amazon.ergo-1.0` in `us-east-2`:

1. **ACP over `boss-agent-host`, never terminal paste or scraping.** Each Bedrock worker slot runs `boss-agent-host --socket <sock> --journal <acp-journal.jsonl> -- opencode acp` inside its detached worker tmux session. A new `tools/boss/engine/acp-worker` crate drives `initialize`, `session/new`, initial `session/prompt`, follow-up probes, `session/cancel`, and `session/close` over the Unix socket, while `acp-journal.jsonl` feeds the existing `ProgressIngress::AgentJsonlFile` pipeline and survives engine restarts via `boss-agent-host`'s takeover replay fence.
2. **Subagents stay enabled, protected by a 1-worker default cap and a local Bedrock plugin.** Per the repo owner's 2026-12-14 decision, `opencode` `task` subagents remain enabled (`"task"` is not denied). A Boss-owned local `opencode` plugin (`boss-bedrock-plugin.mjs`) scrubs `AWS_BEARER_TOKEN_BEDROCK` from every tool subshell (`shell.env`), enforces Boss's `PreToolUse` safety guards across both root and subagent tool calls, emits deduplicated 4-class token usage (`usage.jsonl`) and per-attempt HTTP `429` telemetry (`throttle-events.jsonl`), and adds full-jitter transport `429` retries (`auth.loader`) underneath `opencode`'s 5-retry `SessionProcessor` loop.
3. **Capacity limiting lands in today's `work-db` routing and projects into the in-flight router.** Generalize Kiro's adaptive per-driver concurrency limiter (`tools/boss/engine/work-db/src/kiro_concurrency.rs`, `mono#4735`) so `"bedrock"` defaults to a configurable hard cap of **`1` concurrent worker**, overflowing excess unpinned launches onto remaining eligible drivers (`REASON_ALLOCATION_OVERFLOW`) rather than queueing, and stepping up above `1` (when `max_limit > 1` is configured) **only** after sustained active low-`429` execution—never from idle wall-clock silence.
4. **Reversible cutover on `"bedrock"`, followed by post-trial retirement of `CodexProvider::Bedrock`.** Reuse the existing `DriverTrafficSplit.bedrock` share (default `0%`), `bedrock_traffic_allocation` kill switch, and `APIKeyStore` bearer-token file (`~/Library/Application Support/Boss/bedrock-bearer-token`). Gate `OpencodeBedrockDriver` on the `"bedrock"` slug behind a default-on `bedrock_opencode_acp` kill switch that restores `CodexDriver(CodexProvider::Bedrock)` immediately at runtime if turned off during rollout, validate on a default-off 5% `RouteTrialSpec` (`bedrock_opencode_trial_5pct`) with explicit quantitative pass criteria, and delete `CodexProvider::Bedrock` in a dedicated post-trial cleanup PR once those criteria pass.
5. **`opencode` `1.19.6` recommended over Goose `1.63.0` for v1, behind a runtime-agnostic ACP worker spine.** Primary-source inspection of Goose `v1.63.0` (`aaif-goose/goose`, Apache-2.0) confirms a mature Rust ACP v1 server, native `AWS_BEARER_TOKEN_BEDROCK` ConverseStream support, `6`-retry Bedrock `429` exponential backoff, and subagent `PreToolUse` hook inheritance (`## Runtime evaluation: Goose vs opencode`). We still recommend `opencode` `1.19.6` for v1 because it already carries `5,822` measured AWS Bedrock exchanges with zero failures and CloudWatch-exact `97.1%–98.5%` cache-read hit rates, emits both 4-class `usage.jsonl` and `x-amzn-requestid` `throttle-events.jsonl` sidecars in-process (whereas Goose's ACP `UsageUpdate` strips cache tokens and its lean `goose-acp` release artifact compiles out `aws-providers`), and shares `mono`'s pinned Bun ACP packaging path—while `tools/boss/engine/acp-worker`, engine `ControlVerbs`, and the 10-PR implementation breakdown remain valid for either runtime with subagents kept enabled.

## Goals

- Deliver a reliable Amazon Bedrock (`global.amazon.ergo-1.0`, `us-east-2`) coding-worker driver using pinned `opencode` `1.19.6` over ACP v1 that absorbs transient ~10–26% HTTP `429` request-rate throttling without aborting runs.
- Keep `opencode` subagents (`task`) enabled per the repo owner's 2026-12-14 ruling while maintaining Boss's pre-tool safety boundaries (`boss-path-guard.py`, `boss-git-store-guard.py`, `boss-checkleft-push-guard.py`, revision-PR guard, launch guard) and zero-leak bearer-token hygiene across both primary and subagent tool calls.
- Reuse Boss's existing ACP protocol client (`tools/boss/acp_client`), durable line relay (`tools/boss/agent-host`), Bazel hardened-runtime binary packaging (`tools/boss/claude-agent-acp:compile.bzl`), JSONL progress fan-out, and per-run home retention (`tools/boss/engine/driver-home-retention`).
- Record exact 4-class ConverseStream token usage (`input`, 30m `cache_write`, `cache_read`, `output`) across primary, subagent, and compaction calls, price `global.amazon.ergo-1.0` accurately as metered spend in `tools/boss/engine/cost-pricing`, and surface Bedrock usage and active duration in both `boss cost` and the macOS app's **Token Usage** window.
- Surface sustained `429` retry storms as an observable live worker state and engine condition (`ConditionKind::DriverThrottlingStorm`) without raising false alarms on normal 1–3 retry solo turns.
- Enforce a default concurrency cap of `1` active Bedrock worker (configurable, with automatic activity-gated upward probing when `max_limit > 1`) that overflows unpinned work to other eligible drivers rather than queueing behind the single Bedrock slot.
- Remove `CodexProvider::Bedrock` cleanly so Boss maintains a single `"bedrock"` driver identity, migrating existing settings and split shares seamlessly.

## Non-goals

- **A parallel second Bedrock driver slug or eighth traffic-split bucket.** Per the repo owner's 2026-12-14 decision, `OpencodeBedrockDriver` replaces `CodexProvider::Bedrock` on the existing `"bedrock"` slug (`DRIVER_SLUG_BEDROCK`); Boss will never expose two Bedrock drivers simultaneously.
- **Migrating existing interactive-TUI worker drivers (`claude`, `codex`, `grok`, `agy`, `agy-3p`, `kiro`) onto ACP.** The new `tools/boss/engine/acp-worker` crate is driver-agnostic so future ACP workers can adopt it, but converting existing TUI drivers is out of scope.
- **Building a new SwiftUI native worker-chat pane in `Boss.app`.** Running `boss-agent-host` inside the worker slot's detached tmux session preserves the existing Ghostty Agents-grid tile attachment (`WorkersWorkspaceModel.swift`) while `LiveWorkerState` and `bossctl agents transcript` / `TailRunTranscript` render structured ACP progress and transcripts.
- **AWS SigV4 IAM credential chains or remote SSH worker hosts in v1.** Authentication uses the existing per-launch Bedrock bearer token from Settings (`APIKeyStore.bedrockBearerTokenAccount`), which resides only on the local Mac (`remote_spawn_host_independent() == false`).
- **Automated two-reviewer PR review batches (`PrReview`) or dedicated architecture-design / `ReasoningMode::Investigation` allocation in v1.** Pre-merge review pairs remain restricted to `claude`, `codex`, and `agy` (`tools/boss/docs/driver-traffic-and-api-key-settings.md:72-74`), and v1 automatic allocation targets the `ReasoningMode::Standard` coding and revision workloads qualified in the spikes.

## Evidence base and unmeasured boundaries

### Measured facts from the three Bedrock spikes (`mono#4857`, `mono#4882`, `mono#4906`)

1. **Built-in retry survival vs Codex immediate failure (`mono#4857`).** Custom `[model_providers.*]` entries in Codex CLI `0.169.0` configure zero HTTP retries, causing `CodexProvider::Bedrock` to abort in `0 ms` on its first HTTP `429` after 3–21 requests. `opencode` `1.19.6` wraps every turn in `SessionProcessor`'s 5-retry exponential backoff (`2.0–2.5 s`, `4.0–5.0 s`, `8.0–10.0 s`, `16.0–20.0 s`, `32.0–40.0 s`; `62.0–77.5 s` cumulative budget). Across `377` requests in `mono#4857`, `929` requests in `mono#4882`, and `4,516` exchanges in `mono#4906`, `opencode` `1.19.6` recorded **zero fatal session errors** across every solo and dual-session coding workload.
2. **Account-level front-door RPM cap, unchanged after support upgrade (`mono#4857`, `mono#4882`, `mono#4906`).** Every `429` returned `x-amzn-errortype: ThrottlingException` (`"Too many requests, please wait before trying again..."`) with `Retry-After: null` and `AWS/Bedrock` `InvocationThrottles = 0`. Peak 1-minute `EstimatedTPMQuotaUsage` (`InputTokenCount + CacheWriteInputTokenCount + 10 * OutputTokenCount`, with `0×` weight on cache reads) stayed at `3.32%–4.04%` of the `10,000,000` TPM quota (`L-A0973153`). Re-measurement after the 2026-12-14 AWS account support-plan upgrade (`mono#4906`) confirmed the limit is unchanged (`9.4%` solo `429` rate at `7.45` admitted RPM; sustained `N = 4` hold decaying `168 -> 79 -> 39 -> 16 -> 20 -> 23` admitted RPM as multi-minute burst reserve drains), and AWS Support declined an immediate quota increase citing account history (`CaseId: 179722601000542`). Practical comfortable capacity today is **`1` concurrent worker** (`2` saturated ceiling).
3. **Profile, context window, and wire `maxTokens` (`mono#4882`).** `us.amazon.ergo-1.0` throttled identically to `global.amazon.ergo-1.0` (`19.0%` vs `19.1%` workload `429` share; `10.68` vs `12.21` dual-worker admitted RPM) while costing **+10% more** at regional `standard` list rates. Varying ConverseStream `inferenceConfig.maxTokens` across a 4,096× range (`16` to `65,536`) left cold burst admissions invariant (`13–16` on `global.`). Lowering `limit.output` to `8,192` caused silent premature `exit 0` truncation on Turn 35 (`stopReason: "max_tokens"`, `0` visible chars, `0` tool calls) when internal reasoning consumed all `8,192` tokens, whereas `opencode`'s default **`32,000` effective wire `maxTokens`** (`ProviderTransform.maxOutputTokens` clamping `limit.output: 128000`) had `0` `max_tokens` stops across `557+` HTTP `200` turns (legitimate peak output `10,468–16,766` tokens). Forcing `~100k` auto-compaction reduced prompt-cache read share from `97.65%` to `79.93%`, raised `429`s to `34.0%`, and increased run cost **3.6×** (`$3.65` vs `$1.02`).
4. **Native ConverseStream accounting and plugin hooks (`mono#4857`).** `opencode`'s native `amazon-bedrock` provider (`@ai-sdk/amazon-bedrock` `4.0.166`) authenticates directly from `AWS_BEARER_TOKEN_BEDROCK` without SigV4, matches CloudWatch invocations and all four token classes to the single integer (with `$0.00` billed on `429`s), and achieves `97.1%–98.5%` cache-read hit rates (`$0.70–$1.50` list price per 11–22 minute multi-crate Rust + `bazel test` run at `$1.00` / `$1.25` / `$0.03` / `$3.00` per 1M tokens). A 45-line local `opencode` plugin verified both `shell.env` scrubbing of `AWS_BEARER_TOKEN_BEDROCK` in child `bash` tools and `auth.loader` transport-level `fetch` wrapping.

### Unmeasured boundaries treated as design findings

Silence in the record is treated as an unmade measurement rather than assumed equivalence:

1. **`opencode acp` wire dialect vs `opencode run --format json`.** All three spikes invoked headless `opencode run --pure --auto --title ... --format json`; none exercised `opencode acp`. How `opencode` `1.19.6`'s built-in ACP server suppresses the Turn 1 `agent=title` side request (`--title` in `opencode run`), whether `tool_call_update` payloads include structured integer bash exit codes on truncated output (`Capability::CommandOutcomeObservation`), and whether `opencode`'s plugin `tool.execute.before` hook intercepts spawned `task` subagent tool calls identically to root tool calls are **unverified** at this baseline. Packaging (Task 1) therefore gates the driver on a hermetic `boss-acp-probe` contract test against the real `opencode` `1.19.6` binary and a local mock ConverseStream server before downstream tasks freeze those wire shapes.
2. **Reasoning-effort knob on `global.amazon.ergo-1.0`.** `CodexProvider::Bedrock` (`tools/boss/engine/driver/src/codex.rs:392-394`) forwarded Codex effort strings (`low`..`xhigh`) to Bedrock's `/openai/v1/responses` endpoint without any recorded check that Bedrock honoured them, whereas Kiro's qualification (`tools/boss/docs/designs/add-kiro-kiro-cli-as-a-worker-driver.md:56-59`) measured that `amazon-ergo` rejects effort levels and approved running Ergo with `EFFORT_SOURCE_NO_KNOB`. `opencode` `1.19.6` likewise defines no verified ConverseStream reasoning-effort `variant` for `amazon.ergo-1.0`, so `OpencodeBedrockDriver` reports `effort_value_for_level -> None` (`REPORTED_EFFORT_NONE`) rather than pretending an unverified flag controls reasoning expenditure.

## Alternatives considered

### A. Patch or configure `CodexDriver` (`CodexProvider::Bedrock`) to retry HTTP 429s

We could retain `CodexProvider::Bedrock` over Bedrock's `/openai/v1/responses` gateway, upgrade or patch `codex-cli` to set non-zero `request_max_retries` / `stream_max_retries` on `[model_providers.bedrock-runtime]`, and avoid shipping `opencode`.

Rejected for three checkable reasons:

- **No native ConverseStream 30-minute cache-write accounting in Boss's Codex rollout pipeline.** `CodexDriver` against OpenAI omits `cache_creation_tokens` (`None` in `tools/boss/engine/core/src/run_cost.rs:124-127`), whereas `opencode`'s native `amazon-bedrock` ConverseStream path reports exact integer `input`, `cache.write`, `cache.read`, and `output` tokens reconciled 1-to-1 against AWS CloudWatch (`mono#4857`).
- **TUI paste and terminal-scraping fragility.** `CodexDriver` workers run an interactive TUI driven by `initial-prompt.py` paste-and-Return markers, folder-trust dialog suppression, and tmux keystrokes (`tools/boss/engine/driver/src/codex.rs:1057-1072`). Driving a new model integration over ACP removes terminal scraping entirely.
- **Why existing `codex` (OpenAI) practice survives this rejection.** `CodexDriver` remains the right harness for the `"codex"` OpenAI subscription driver because it natively manages ChatGPT OAuth refresh (`boss_codex_auth`), OpenAI Responses API features, and the qualified `gpt-6.1-sol` / `gpt-6-astra` model catalog (`tools/boss/docs/driver-traffic-and-api-key-settings.md:194-227`)—none of which applies to a bearer-token Bedrock ConverseStream endpoint.

### B. Drive `opencode` via its interactive TUI in tmux or one-shot `opencode run --format json`

We could run `opencode`'s terminal TUI inside a tmux pane with `initial-prompt.py` (matching `claude`, `codex`, `grok`, `agy`, and `kiro`) or invoke `opencode run --format json` once per turn as the spikes did.

Rejected:

- **One-shot `opencode run` per turn violates `WorkerProcessLifetime::Persistent`.** `DriverRegistry::refuse_one_turn_per_process` (`tools/boss/engine/driver/src/registry.rs:131-139`) panics at startup if a registered driver runs one turn per process, because Boss's `dead_pid_sweep` and `dead_pane_sweep` treat process exit as unexpected worker death; reviving one-turn-per-process caused ~20× redispatch storms on early `codex exec` runs.
- **Interactive TUI adds unmeasured composer/keystroke races with zero upside.** Existing TUI worker drivers use PTY paste and `PaneEsc` only because those CLIs lacked a qualified persistent ACP server when integrated (or, in Kiro's case, coupled V3 `/usage` and hook semantics to `kiro-cli chat --v3`). `opencode` ships a native `opencode acp` stdio JSON-RPC server in the same binary, while Boss already ships `acp_client` and `boss-agent-host`.

### C. Spawn `opencode acp` as a direct `boss-engine` child pipe without `boss-agent-host`

`boss-engine` could spawn `opencode acp` directly via `tokio::process::Command` with piped `stdin`/`stdout`, skipping `boss-agent-host` and the worker slot's tmux session.

Rejected:

- **Breaks survival across engine restarts and automatic Boss updates.** `boss-engine` restarts during app updates and crash recovery (`tools/boss/docs/post-crash-recovery.md`). A direct child pipe dies on `SIGPIPE`/EOF when `boss-engine` exits, killing active 20-minute Bedrock runs mid-turn. `boss-agent-host` (`tools/boss/agent-host/src/lib.rs:1-17`) was built specifically to keep a line-speaking ACP child alive across engine restarts behind a Unix socket and `0600` replay journal. Precedent: `DriverRegistry::refuse_stdout_jsonl_ingress` (`tools/boss/engine/driver/src/registry.rs:106-113`) already forbids engine-owned stdout-pipe worker hosting for the same lifecycle reason, and both `claude-agent-acp` and `codex-agent-acp` coordinator backends use `boss-agent-host`.
- **Breaks Agents-grid slot visibility and `dead_pane_sweep`.** Running `boss-agent-host` as the foreground command of the worker slot's detached tmux session preserves `WorkersWorkspaceModel.swift` Ghostty pane attachment (showing `boss-agent-host` / redacted `opencode` stderr diagnostics) and existing process-group reaping (`ReapDelivery::ProcessGroup`) with zero UI special-casing.

### D. Add a parallel `opencode-bedrock` slug or defer concurrency limiting to `engine/router`

We considered (1) registering a second `"opencode-bedrock"` slug alongside `"bedrock"` during rollout, and (2) implementing the `1`-worker concurrency cap only inside `tools/boss/engine/router/`.

Both are rejected:

- **Parallel slug contradicts the owner decision and churns the 7-way split schema.** Adding an eighth field to `DriverTrafficSplit` (`tools/boss/protocol/src/types/driver_split.rs:113-134`) touches protocol wire validation, `work-db`, `bossctl`, and `app-macos` steppers only to delete `"bedrock"` immediately afterward, and violates the 2026-12-14 ruling ("no parallel second Bedrock driver"). Cutting `"bedrock"` over directly preserves the seventh bucket (`0%` default), `bedrock_traffic_allocation`, and `APIKeyStore.bedrockBearerTokenAccount`.
- **`engine/router` has no live dispatch callers yet and requires a safe fallback path.** At baseline `b52a3b3befc6`, `tools/boss/engine/router/src/lib.rs:4` states _"It has no engine callers"_, and the router design (`router-automatic-driver-model-and-effort-allocation-for-all-work.md:23`) mandates shadow collection before per-scope default-off enforcement flags turn on—with `work-db/src/driver_allocation.rs` remaining the runtime kill-switch fallback. Landing Bedrock's `1`-worker cap only in `engine/router` would leave today's live dispatch (and any future router kill-switch fallback) uncapped, triggering multi-worker `429` saturation. Kiro's adaptive limiter (`mono#4735`) already proved the pattern in `work-db/src/driver_allocation.rs`.

## Runtime evaluation: Goose vs opencode

Before freezing `opencode` `1.19.6` as the worker runtime behind `boss-agent-host`, we audited **Goose**—originally created by Block and contributed to the Linux Foundation's Agentic AI Foundation (`github.com/aaif-goose/goose`, audited at release tag `v1.63.0` published `2026-12-10` and `main` commit `6c4ab23bb976` on `2026-12-14`)—directly against its upstream Rust source, Cargo manifests, documentation, and GitHub release workflows, comparing it dimension by dimension with `opencode` `1.19.6` (`github.com/anomalyco/opencode`).

### Side-by-side comparison across the nine evaluation criteria

| Dimension                                                               | `opencode` `1.19.6` (**recommended v1 runtime**)                                                                                                                                                                                                                                                                                                                                                             | Goose `1.63.0` (`aaif-goose/goose`, evaluated alternative)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| ----------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **1. ACP support & maturity**                                           | Built-in `opencode acp` stdio JSON-RPC server (ACP v1) in the main binary. Secondary surface relative to `opencode` TUI/`run`; three wire details (`session/new` title side-request suppression, truncated-output bash exit codes, and `tool.execute.before` subagent coverage over ACP) are unmeasured and gated on Task 1's `boss-acp-probe` contract test.                                                | First-class Rust ACP v1 server (`goose acp --with-builtin developer`, `agent-client-protocol` `2.2.0` / schema `=1.9.1`, `crates/goose/src/acp/`), used as Goose Desktop's own backend since `2026-04`. Supports `initialize`, `session/new` (`_meta.title`), `session/prompt`, `session/cancel`, `session/close`, `session/set_config_option`, and `StopReason::MaxTokens`, and preserves integer `ShellOutput.exit_code` in `ToolCallUpdate.raw_output` even when output is truncated.                                                                                                                                                                                   |
| **2. Amazon Bedrock provider (`global.amazon.ergo-1.0` & bearer auth)** | Native `amazon-bedrock` (`@ai-sdk/amazon-bedrock` `4.0.166`) over ConverseStream. Authenticates directly from `AWS_BEARER_TOKEN_BEDROCK` without SigV4. Live-qualified across `5,822` real requests on `global.amazon.ergo-1.0` (`us-east-2`) with `97.1%–98.5%` cache-read hit rates (`mono#4857`, `mono#4882`, `mono#4906`). Needs `small_model` pinned and `shell.env` plugin scrubbing.                  | Native Rust `aws_bedrock` (`aws-sdk-bedrockruntime =1.143.0`, `crates/goose/src/providers/bedrock.rs`). Natively supports `AWS_BEARER_TOKEN_BEDROCK` via `HTTP_BEARER_AUTH_SCHEME_ID` (`bedrock.rs:250-311`) and keeps the token out of `std::env` when loaded from `0600` `secrets.yaml` (`bedrock.rs:240-248`). Routes uncatalogued `global.amazon.ergo-1.0` to ConverseStream (`bedrock.rs:178-187`), **but** defaults `GOOSE_CONTEXT_LIMIT` to `128,000` / `GOOSE_AUTO_COMPACT_TOKEN_LIMIT` to `225,000`, omits wire `maxTokens` unless `GOOSE_MAX_TOKENS` is set, and skips `CachePoint` on non-Anthropic models (`bedrock.rs:376-383`, unmeasured live on Ergo 1.0). |
| **3. Bedrock HTTP `429` throttling retry/backoff (decisive property)**  | **Live-proven:** `SessionProcessor` retries `429` up to `5` times (`2.0–2.5 s` .. `32.0–40.0 s`; `62.0–77.5 s` budget), surviving `19.0%–26.0%` `429` rates with **`0` session failures** (`mono#4857`–`#4906`). `boss-bedrock-plugin.mjs` (`auth.loader`) adds `6` full-jitter transport retries underneath and writes structured `throttle-events.jsonl` (`x-amzn-requestid`, streak, backoff) in-process. | **Source-verified strong backoff, unmeasured live on Ergo 1.0:** Maps `ThrottlingException` to retryable `ProviderError::RateLimitExceeded` (`bedrock.rs:1241-1246`) with Bedrock-specific defaults of **`6` outer retries** (`2 s` base, `2.0×` multiplier, `120 s` cap, `±20%` jitter; **`100.8–151.2 s` budget**), tunable via `BEDROCK_MAX_RETRIES` (`bedrock.rs:189-193, 351-374`). **Two caveats:** (a) inner `aws_config` `RetryConfig::standard()` multiplies attempts `3×` unless `AWS_MAX_ATTEMPTS=1` is set; (b) no transport hook exists to emit `throttle-events.jsonl` or `x-amzn-requestid` without log scraping or a localhost HTTP relay.                 |
| **4. Subagents (kept enabled either way)**                              | Native `task` subagents (`"permission": { "task": "allow" }`), already exercised on live Ergo 1.0 coding runs (`mono#4882`). No built-in cap on parallel `task` fan-out per turn (mitigated by `1`-worker global cap + `auth.loader` retries/pacing); `PreToolUse` guard coverage relies on `boss-bedrock-plugin.mjs` (`tool.execute.before`).                                                               | Native internal `delegate` subagents and YAML subrecipes (`crates/goose/src/agents/subagent_handler.rs`), enabled automatically in `GOOSE_MODE=auto`. Exposes declarative **`GOOSE_MAX_CONCURRENT_SUBAGENTS`** (default `5`, tunable to `1`) and `GOOSE_SUBAGENT_MAX_TURNS`, and unit-tests parent `PreToolUse` Open Plugins hook inheritance (`"on_failure": "block"`) across subagent `shell` calls (`agent_reply.rs:878-934`).                                                                                                                                                                                                                                          |
| **5. Headless operation & early-termination risks**                     | Persistent `opencode acp` daemon isolated via `XDG_*`, `OPENCODE_DISABLE_AUTOUPDATE=1`, `OPENCODE_DISABLE_MODELS_FETCH=1`, and `"question": "deny"`. Zero premature exits across `557+` turns at `32,000` wire `maxTokens`; `acp-worker` adds `stopReason == "max_tokens"` continuation.                                                                                                                     | Persistent `goose acp` daemon (`GOOSE_MODE=auto`, `GOOSE_MAX_TURNS=1000` default). Requires **`GOOSE_DISABLE_KEYRING=1`** (to prevent macOS Keychain unlock dialogs from `system-keyring`), `GOOSE_PATH_ROOT` isolation, `GOOSE_DISABLE_SESSION_NAMING=true`, and `GOOSE_TELEMETRY_OFF=1`. Cleanly flags `StopReason::MaxTokens` and fails truncated tool-call JSON safely (`bedrock.rs:708-724, 911-964`).                                                                                                                                                                                                                                                                |
| **6. Hermetic Bazel packaging & patch-build cost**                      | Single self-contained `opencode-darwin-{arm64,x64}` binary (SHA-256 already pinned in `mono#4857`), codesigned with `//tools/boss/claude-agent-acp:compile.bzl` Bun JIT entitlements (`mono#4871`). Extends via plain `.mjs` plugin without recompiling; fallback source patches reuse `mono`'s pinned `@acp_bun_*` toolchain.                                                                               | **Packaging trap:** Goose's lean `goose-acp-{aarch64,x86_64}-apple-darwin.tar.gz` archive builds with `--no-default-features` **excluding `aws-providers`** (`.github/workflows/build-acp.yml:86-90`), so it lacks Bedrock support. Boss must bundle the full `goose-*.tar.bz2` CLI (native Mach-O, no JIT entitlements, but includes `llama-cpp-2`/`candle`/`tree-sitter`), and any emergency source patch requires a 17-crate Rust `1.95.0` + C/C++ `*-sys` build graph not present in `mono`.                                                                                                                                                                           |
| **7. Usage & 4-class Bedrock cost reporting**                           | Exact net `input`, `cache.write`, `cache.read`, and `output` integers verified 1-to-1 against CloudWatch (`mono#4857`), written as an append-only `0600` `<opencode_home>/usage.jsonl` sidecar across root, `task` subagent, and compaction calls (`InputConvention::Net`).                                                                                                                                  | Extracts all 4 token classes (`formats/bedrock.rs:641-653`, converting `input_tokens` to **gross** `uncached + cache_read + cache_write`) into SQLite `usage_ledger` across parent and recursive `parent_session_id` subagents (`session_manager.rs:2784-2845`), **but strips `cache_read` and `cache_write` from ACP `PromptResponse.usage` and `UsageUpdate`** (`acp/server.rs:775-845`). Pricing ACP wire usage directly would overstate Bedrock cost ~14×; `NativeUsage` must query `<goose_home>/data/sessions/sessions.db`.                                                                                                                                          |
| **8. Licence**                                                          | **MIT** (`anomalyco/opencode`) — permissive; bundle unmodified `LICENSE` in `Boss.app`.                                                                                                                                                                                                                                                                                                                      | **Apache-2.0** (`aaif-goose/goose`, `Cargo.toml:12`, `LICENSE`) — permissive with explicit patent grant; matches `codex-agent-acp` / `claude-agent-acp` Apache-2.0 bundling in `Boss.app`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| **9. Project activity**                                                 | Very active (`233.1k` stars, `32.0k` forks, daily commits through `2026-12-14`, active `v1.x`/`v2.5.x` releases plus `cli-rs` preview port). Immutable `1.19.6` pin insulates Boss from upstream `v2.x` churn.                                                                                                                                                                                               | Very active (`57.7k` stars, `6.8k` forks, ~weekly minor releases through `v1.63.0` on `2026-12-10`, daily commits through `2026-12-14`), backed by Block and vendor-neutral Linux Foundation AAIF governance.                                                                                                                                                                                                                                                                                                                                                                                                                                                              |

### Source-verified findings on Goose (`v1.63.0`)

1. **ACP maturity and wire fidelity (`crates/goose/src/acp/`):**
   - Unlike agents where ACP is an external wrapper, Goose Desktop migrated onto Goose's native Rust ACP server (`agent-client-protocol` `2.2.0`, `agent-client-protocol-schema =1.9.1`). Invoking `goose acp --with-builtin developer` (`crates/goose-cli/src/cli.rs:848-863`) speaks ACP v1 over stdio and implements `initialize`, `session/new`, `session/load`, `session/prompt`, `session/cancel`, `session/close` (`CloseSessionRequest`), and `session/set_config_option` (`provider`, `model`, `mode`, `thinking_effort`) (`acp/server/dispatch.rs:30-200, 422`).
   - Passing a client title in `session/new` `_meta` records `user_set_name = true` (`acp/server/new_session.rs:33-36, 58-61`), and `GOOSE_DISABLE_SESSION_NAMING=true` (`documentation/docs/guides/environment-variables.md:142`) independently suppresses background session-naming model calls. Goose also has per-tool-call and tool-chain LLM label enrichment (`crates/goose/src/tool_call_labels.rs:30-105`), which would otherwise multiply Bedrock request rates on every tool call, **but source inspection confirms it is gated off unless the ACP client explicitly opts in via `_meta`** (`requests_tool_call_label_enrichment()` defaults to `false` in `acp/server.rs:997-1002, 1484, 1514`).
   - Goose's built-in `ShellTool` (`crates/goose/src/agents/platform_extensions/developer/shell.rs:204-227, 315-380`) serializes `ShellOutput { stdout, stderr, exit_code: Option<i32>, timed_out, output_truncated, ... }` into MCP `structured_content`, which `tool_call_update_fields_from_response` (`acp/server/tool_calls/conversion.rs:296-314`) forwards verbatim into `ToolCallUpdate.raw_output`—proving from source that integer command exit codes survive output truncation (`Capability::CommandOutcomeObservation`).
2. **Amazon Bedrock provider, bearer-token hygiene, and uncatalogued `global.amazon.ergo-1.0` traps (`crates/goose/src/providers/bedrock.rs`):**
   - `BedrockProvider::from_env` (`bedrock.rs:250-314`) natively supports `AWS_BEARER_TOKEN_BEDROCK` (requiring `AWS_REGION`, e.g. `us-east-2`) by configuring `aws_sdk_bedrockruntime::Config` with `.bearer_token(Token::new(token, None))` and `.auth_scheme_preference([HTTP_BEARER_AUTH_SCHEME_ID])`, skipping SigV4 credential providers completely (`crates/goose/tests/providers.rs:829-835`). When `GOOSE_DISABLE_KEYRING=1` and `GOOSE_PATH_ROOT=<goose_home>` are set, `AWS_BEARER_TOKEN_BEDROCK` can live exclusively in `<goose_home>/config/secrets.yaml` (`0600`): `BedrockProvider::from_env` (`bedrock.rs:240-248`) **explicitly filters `AWS_BEARER_TOKEN_BEDROCK` out when re-exporting `AWS_*` keys to `std::env`**, keeping the bearer token out of child `shell` tool environments without a shell-env plugin.
   - `BEDROCK_MODEL_TABLE` (`bedrock.rs:59-144`) lists Anthropic Claude, `openai.gpt-5.*`, and `google.gemma-4-*` entries, not `global.amazon.ergo-1.0`. Because `mantle_model_id("global.amazon.ergo-1.0")` returns `None` (`bedrock.rs:178-187`), Goose routes `global.amazon.ergo-1.0` to `ConverseStream` (`POST /model/global.amazon.ergo-1.0/converse-stream`). However, **three defaults for uncatalogued Bedrock models require explicit overrides**:
     1. _Premature `~102.4k` auto-compaction:_ Uncatalogued models fall back to `GOOSE_CONTEXT_LIMIT = 128,000` (`environment-variables.md:237`) and `GOOSE_AUTO_COMPACT_TOKEN_LIMIT = 225,000` at `GOOSE_AUTO_COMPACT_THRESHOLD = 0.8` (`environment-variables.md:155-156`), compacting near `102,400` tokens—the exact `~100k` compaction cliff measured in `mono#4882` (`3.6×` higher cost and `34.0%` `429`s). Both `GOOSE_CONTEXT_LIMIT=1048568` and `GOOSE_AUTO_COMPACT_TOKEN_LIMIT=1016568` must be set.
     2. _Unset wire `maxTokens`:_ `bedrock_inference_config` (`crates/goose/src/providers/formats/bedrock.rs:125-149`) sends `inferenceConfig.maxTokens` only when `GOOSE_MAX_TOKENS` is explicitly configured; `GOOSE_MAX_TOKENS=32000` must be set to match the truncation-free `32,000` wire limit proven in `mono#4882`.
     3. _No explicit `CachePoint` injection on non-Anthropic models:_ `should_enable_caching` (`bedrock.rs:376-383`) checks `BEDROCK_ENABLE_CACHING && model.model_name.contains("anthropic.claude")`, so Goose never attaches `CachePoint` blocks on `global.amazon.ergo-1.0`. While `opencode` (`@ai-sdk/amazon-bedrock`) likewise sent no `cachePoint` options in `mono#4857` and still achieved `97.1%–98.5%` automatic Mantle prefix-cache reads (`USE2-amazon.ergo-1.0-mantle-cache-read-tokens-global-standard`), Goose's actual cache-read share on `global.amazon.ergo-1.0` has not yet been measured against live Bedrock.
3. **HTTP `429` throttling survival and telemetry (`bedrock.rs` + `crates/oi-kit-provider-types/src/retry.rs`):**
   - Goose does **not** share Codex CLI's zero-retry defect. `map_converse_stream_error` (`bedrock.rs:1239-1246`) maps `ConverseStreamError::ThrottlingException` to `ProviderError::RateLimitExceeded { retry_delay: None }`, and `BedrockProvider` overrides Goose's generic 3-retry default with **`BEDROCK_DEFAULT_MAX_RETRIES = 6`** (`7` outer attempts), `2,000 ms` initial delay, `2.0×` exponential multiplier, `120,000 ms` cap, and `0.8..1.2×` uniform jitter (`bedrock.rs:189-193, 351-374`; `retry.rs:71-88`)—giving `1.6–2.4 s`, `3.2–4.8 s`, `6.4–9.6 s`, `12.8–19.2 s`, `25.6–38.4 s`, and `51.2–76.8 s` (**`100.8–151.2 s` total wait budget per turn**, declaratively extensible via `BEDROCK_MAX_RETRIES=8..10`).
   - **Two source-level caveats affect Boss's throttling architecture:** First, `aws_config::defaults(BehaviorVersion::latest())` (`bedrock.rs:270`) leaves the AWS Rust SDK's inner `RetryConfig::standard()` (`3` attempts) active inside each outer Goose attempt (`7 × 3 = 21` total HTTP attempts, firing rapid `~1 s` inner retries into an exhausted RPM bucket) unless **`AWS_MAX_ATTEMPTS=1`** is set. Second, Goose has no in-process transport hook equivalent to `opencode`'s `auth.loader`: in-flight `429` retries emit only `tracing::warn!("Request failed, retrying ({}/{}): {:?}", ...)` (`retry.rs:238`) with no structured `throttle-events.jsonl` or `x-amzn-requestid` sidecar unless Boss either scrapes Goose's tracing logs or points `AWS_ENDPOINT_URL_BEDROCK_RUNTIME` at a lightweight localhost telemetry forwarder.
4. **Subagents, `PreToolUse` hooks, headless safety, packaging, and 4-class cost accounting:**
   - _Subagents & hooks:_ Goose's `delegate` subagents (`crates/goose/src/agents/subagent_handler.rs`) stay enabled in `GOOSE_MODE=auto`, can be concurrency-capped declaratively via `GOOSE_MAX_CONCURRENT_SUBAGENTS=1` (default `5`, `environment-variables.md:139`), and inherit parent Open Plugins `PreToolUse` command hooks (`<GOOSE_PATH_ROOT>/.agents/plugins/<plugin>/hooks/hooks.json` with `exit 2` denial and `"on_failure": "block"` fail-closed semantics, verified by `a_subagent_runs_the_parents_hooks_and_is_released_when_it_finishes` in `crates/goose/src/agents/state_machine/tests/agent_reply.rs:878-934`). Tool names in Goose hook payloads use bare identifiers (`shell`, `write`, `edit`, `tree` in `documentation/docs/guides/context-engineering/hooks.md:232-239`), requiring a thin schema adapter in front of Boss's `PreToolUse` scripts.
   - _Bazel packaging split:_ `.github/workflows/build-acp.yml:86-90` compiles the lean `goose-acp-{aarch64,x86_64}-apple-darwin.tar.gz` release asset with `--no-default-features --features rustls-tls,system-keyring,online-model-meta,live-voice,zstd/thin`, **omitting `aws-providers`** (`crates/goose/Cargo.toml:48-55`). Packaging Goose for Bedrock therefore requires the full `goose-{aarch64,x86_64}-apple-darwin.tar.bz2` CLI archive (`.github/workflows/bundle-macos.yml:136-180`), and any in-repo source patch would have to build a 17-crate Rust `1.95.0` workspace (`Cargo.toml:10`) with C/C++ `*-sys` dependencies (`llama-cpp-sys-2`, `tree-sitter-*`, `aws-lc-sys`) and a git `[patch.crates-io]` override (`cudaforge`, `Cargo.toml:108-109`).
   - _4-class token accounting:_ `from_bedrock_usage` (`formats/bedrock.rs:641-653`) folds `cache_read` and `cache_write` into **gross** `input_tokens` while recording all four columns in SQLite `usage_ledger` (`<GOOSE_PATH_ROOT>/data/sessions/sessions.db`, summed recursively across `parent_session_id` subagents in `crates/goose/src/session/session_manager.rs:1237-1251, 2784-2845`). Because Goose's ACP `PromptResponse.usage` and `UsageUpdate` (`acp/server.rs:775-845`) omit `cache_read` and `cache_write`—which would overstate Ergo 1.0 cost ~14× (`$14.96` vs `$1.04` on `mono#4857` `run_b1`) if gross input were billed at `$1.00 / 1M`—a Goose driver must read `usage_ledger` from an immutable copy/read-only view of `sessions.db` rather than relying on ACP wire usage frames.

### Runtime recommendation

**Recommend `opencode` `1.19.6` as the v1 runtime for `DRIVER_SLUG_BEDROCK`, while keeping `tools/boss/engine/acp-worker`, engine `ControlVerbs`, and the 10-PR task breakdown runtime-agnostic so Goose `1.63.0+` remains a clean fallback.**

Three concrete, checkable reasons decide the v1 choice in favor of `opencode` `1.19.6`:

1. **Live empirical proof on `global.amazon.ergo-1.0` already exists for `opencode` (`5,822` exchanges, `0` session failures) and does not yet exist for Goose.** Across `mono#4857`, `mono#4882`, and `mono#4906`, `opencode` `1.19.6` is already proven against real AWS Bedrock front-door throttling (`9.4%–26.0%` `429`s) and CloudWatch-reconciled `97.1%–98.5%` prompt-cache read hit rates. Selecting Goose today would either ship unmeasured cache-hit and nested-SDK-retry assumptions or block Task 1 behind a fourth live AWS qualification spike.
2. **In-process `usage.jsonl` and `throttle-events.jsonl` sidecars avoid cross-process SQLite reads and extra localhost proxies.** `opencode`'s 45-line `boss-bedrock-plugin.mjs` (`auth.loader` + `step-finish`, already verified in `mono#4857`) produces both 4-class net token records and per-attempt `429` / `x-amzn-requestid` records directly inside the worker process, matching Boss's existing append-only JSONL tail ingesters (`run_cost/native.rs` and `worker_throttle.rs`). Goose strips cache tokens from ACP messages (forcing SQLite `sessions.db` `usage_ledger` reads) and exposes no transport hook for `x-amzn-requestid` `429` telemetry (requiring tracing-log parsing or a localhost `AWS_ENDPOINT_URL_BEDROCK_RUNTIME` relay).
3. **Lower Bazel packaging and emergency-patch friction in `mono`.** `opencode` `1.19.6` is already SHA-256-pinned from `mono#4857`, adapts behavior via plain `.mjs` files without recompilation, and shares `//tools/boss/claude-agent-acp:source.bzl` + `compile.bzl` (`@acp_bun_*`) if an upstream source patch is ever required—whereas Goose's lean `goose-acp` artifact omits `aws-providers` and patching full `goose` in Bazel would pull in a 17-crate Rust `1.95.0` + C/C++ `llama-cpp-sys-2` build graph.

**When Goose should be picked instead:** Goose is genuinely stronger on native Rust ACP maturity (including guaranteed integer `ShellOutput.exit_code` on truncated output), non-env `secrets.yaml` bearer-token isolation, declarative subagent concurrency limiting (`GOOSE_MAX_CONCURRENT_SUBAGENTS=1`), source-tested Open Plugins `PreToolUse` hook inheritance across subagents, and Linux Foundation AAIF Apache-2.0 governance. If Task 1's hermetic `boss-acp-probe` contract test uncovers a blocker in `opencode acp` (for example, `tool.execute.before` failing to intercept `task` subagent tool calls over ACP, or an unsuppressible Turn 1 side request that plugins cannot block), or if the repo owner prefers a pure-Rust Apache-2.0 runtime before Task 1 lands, Boss should run the 40-minute Goose qualification spike below and swap Task 1 / Task 4 / Task 5 to Goose without altering the rest of the project plan.

### What a short Goose qualification spike on the existing Bedrock harness would measure

Static source and docs settle Goose's licence, binary feature flags, ACP method table, `AWS_BEARER_TOKEN_BEDROCK` auth path, outer retry math, and SQLite `usage_ledger` schema, **but cannot settle three live runtime interactions**. Reusing the exact `mono#4857` / `mono#4882` / `mono#4906` harness (the non-buffering `127.0.0.1` TLS ConverseStream telemetry relay forwarding to `bedrock-runtime.us-east-2.amazonaws.com` with `Authorization` redaction, local-only APFS copy-on-write `mono` scratch clones, and the 7-milestone `brief_a.md` Rust + `bazel test` workload; ~40 minutes wall clock, `~$1.00–$1.50` list-price equivalent, `$0.00` net under account credits), a short Goose spike would measure:

1. **Live Mantle automatic prefix-cache hit rate without `CachePoint` and CloudWatch reconciliation:** Point `goose acp --with-builtin developer` (`goose-aarch64-apple-darwin.tar.bz2` `v1.63.0`, `GOOSE_PROVIDER=aws_bedrock`, `GOOSE_MODEL=global.amazon.ergo-1.0`, `AWS_REGION=us-east-2`, `AWS_ENDPOINT_URL_BEDROCK_RUNTIME=http://127.0.0.1:<relay_port>`, `GOOSE_CONTEXT_LIMIT=1048568`, `GOOSE_AUTO_COMPACT_TOKEN_LIMIT=1016568`, `GOOSE_MAX_TOKENS=32000`) at an 11-minute `brief_a.md` run. Verify that ConverseStream responses still achieve `>= 95%` `CacheReadInputTokenCount` share without explicit `CachePoint` blocks and that `<GOOSE_PATH_ROOT>/data/sessions/sessions.db` `usage_ledger` (`input_tokens - cache_read_tokens - cache_write_tokens`, `cache_write_tokens`, `cache_read_tokens`, `output_tokens` summed over `WITH RECURSIVE tree`) reconciles to the single integer against relay frames and AWS CloudWatch.
2. **Live `429` survival and `AWS_MAX_ATTEMPTS=1` retry pacing with `delegate` subagents enabled:** Verify on the relay that setting `AWS_MAX_ATTEMPTS=1` eliminates inner 3× AWS SDK retry bursts, that Goose's `6`-retry outer backoff (`BEDROCK_MAX_RETRIES=6..8`) absorbs `10%–26%` front-door `429`s with `0` failed turns while subagents remain enabled, and compare `GOOSE_MAX_CONCURRENT_SUBAGENTS=1` vs `2` on a multi-subagent prompt to confirm single-slot subagent serialization prevents `6+`-streak `429` storms.
3. **ACP wire, `secrets.yaml` child-env isolation, and fail-closed subagent `PreToolUse` guards under `boss-acp-probe`:** Drive `boss-agent-host -- goose acp --with-builtin developer` via `boss-acp-probe` with `GOOSE_PATH_ROOT=<goose_home>`, `GOOSE_DISABLE_KEYRING=1`, `GOOSE_DISABLE_SESSION_NAMING=true`, `GOOSE_TELEMETRY_OFF=1`, `AWS_BEARER_TOKEN_BEDROCK` stored only in `0600` `<goose_home>/config/secrets.yaml`, and Boss's guard wrapper installed at `<goose_home>/.agents/plugins/boss-guards/hooks/hooks.json` (`"on_failure": "block"`). Assert `0` background label-enrichment or session-naming LLM requests, empty `AWS_BEARER_TOKEN_BEDROCK` in root and `delegate` subagent `shell` environments, fail-closed `exit 2` denial across both root and subagent `shell`/`edit`/`write` calls, and clean `acp-journal.jsonl` normalization of subagent tool notifications.

### Runtime-swap invariance: what changes across the 10-PR breakdown if Goose is picked

The 10-entry implementation breakdown in `## Proposed implementation task breakdown` is structured along runtime-neutral ACP, telemetry, `work-db`/`router`, and UI seams so **all 10 PR boundaries, dependency edges, and `<= 18`-file footprints hold unchanged under either runtime, with subagents kept enabled in both**:

- **Byte-for-byte unchanged PRs (6 of 10):**
  - **Task 2 (`tools/boss/engine/acp-worker`)** and **Task 3 (engine ACP spawn, `ControlVerbs`, restart readoption, `max_tokens` continuation)** speak standard ACP v1 over `boss-agent-host` (`initialize`, `session/new`, `session/prompt`, `session/cancel`, `session/close`, `stopReason == "max_tokens"`), which both `opencode acp` and `goose acp` implement identically.
  - **Task 6 (`throttle-events.jsonl` -> `LiveWorkerState` & `DriverThrottlingStorm`)**, **Task 7 (`work-db` + `router` adaptive 1-worker concurrency cap & overflow)**, and **Task 8 (`DriverEffectiveRouting` / `bossctl` / Engine Settings exposure)** key strictly off `DRIVER_SLUG_BEDROCK` (`"bedrock"`) and the `<driver_home>/throttle-events.jsonl` schema.
  - **Task 10 (post-trial `CodexProvider::Bedrock` retirement)** deletes the identical `codex.rs` Bedrock provider code and delegates legacy `CodexRuntimeState` cleanup and Codex rollout transcript fallback from whichever ACP driver owns `"bedrock"`.
- **Bounded in-place substitutions in the 4 runtime-touching PRs if Goose `1.63.0` is selected (subagents enabled in both):**
  - **Task 1 (Packaging & wire contract, ~15 files):** Replace `tools/boss/opencode-acp/` with `tools/boss/goose-acp/` fetching `goose-{aarch64,x86_64}-apple-darwin.tar.bz2` (`v1.63.0` full CLI, _not_ `goose-acp-*.tar.gz`), codesigning with standard Mach-O hardened-runtime entitlements (no Bun JIT entitlements), and exposing `resolve_goose_from_process()`. Replace `boss-bedrock-plugin.mjs` with `<goose_home>/.agents/plugins/boss-guards/hooks/hooks.json` (`"on_failure": "block"`, translating Goose's `shell`/`write`/`edit` payloads to Boss's `PreToolUse` guards for parent and `delegate` subagents) plus a tiny localhost ConverseStream forwarder (`AWS_ENDPOINT_URL_BEDROCK_RUNTIME`) emitting the same `0600` `throttle-events.jsonl` records; run the identical `mock_bedrock_converse.py` + `boss-acp-probe` contract test.
  - **Task 4 (Bedrock ACP driver behind kill switch, ~18 files):** Implement `GooseBedrockDriver` (`HARNESS_GOOSE = "goose"`, `driver/src/goose*`) behind the same default-on runtime kill switch (restoring `CodexProvider::Bedrock` when `false`), provisioning `GOOSE_PATH_ROOT=<goose_home>`, `GOOSE_DISABLE_KEYRING=1`, `0600` `<goose_home>/config/secrets.yaml` (never exporting `AWS_BEARER_TOKEN_BEDROCK` into `std::env`), `GOOSE_PROVIDER=aws_bedrock`, `GOOSE_MODEL=global.amazon.ergo-1.0`, `AWS_REGION=us-east-2`, `AWS_MAX_ATTEMPTS=1`, `BEDROCK_MAX_RETRIES=8`, `GOOSE_MAX_TOKENS=32000`, `GOOSE_CONTEXT_LIMIT=1048568`, `GOOSE_AUTO_COMPACT_TOKEN_LIMIT=1016568`, `GOOSE_MODE=auto`, `GOOSE_DISABLE_SESSION_NAMING=true`, `GOOSE_TELEMETRY_OFF=1`, `OTEL_SDK_DISABLED=true`, and subagents kept enabled with `GOOSE_MAX_CONCURRENT_SUBAGENTS=1`, while declaring `Capability::CommandOutcomeObservation` directly from `ShellOutput.exit_code` in `ToolCallUpdate.raw_output`.
  - **Task 5 (4-class Bedrock usage & Token Usage UI, ~15 files):** In `engine/core/src/run_cost/native.rs`, read Goose's `<goose_home>/data/sessions/sessions.db` (`?immutable=1` over the copied durable snapshot) querying `usage_ledger` across the root session and recursive `parent_session_id` subagent tree (`uncached_input = input_tokens - cache_read_tokens - cache_write_tokens`, `cache_write_tokens`, `cache_read_tokens`, `output_tokens`); `cost-pricing` (`global.amazon.ergo-1.0` rates) and all macOS **Token Usage** Swift views remain unchanged.
  - **Task 9 (5% route trial & isolated-engine E2E, ~12 files):** Identical `RouteTrialSpec` and graduation gates; the isolated-engine E2E test spawns `boss-agent-host -- goose acp --with-builtin developer` against `mock_bedrock_converse.py`.

## Chosen approach

```mermaid
flowchart LR
  App["Boss.app (Agents Grid / Settings / Token Usage)"]
  Eng["boss-engine (AcpWorkerController + Progress & Cost Tails)"]
  Host["boss-agent-host (detached worker tmux pane)"]
  OC["opencode acp (1.19.6 + boss-bedrock-plugin.mjs)"]
  Sh["Tool subshells (AWS_BEARER_TOKEN_BEDROCK scrubbed + PreToolUse guards)"]
  BR["Amazon Bedrock ConverseStream (global.amazon.ergo-1.0, us-east-2)"]

  App <-->|"Frontend RPC + Ghostty pane attach"| Eng
  Eng <-->|"JSON-RPC over acp.sock (takeover: true)"| Host
  Host -->|"0600 acp-journal.jsonl"| Eng
  Host <-->|"stdio JSON-RPC (ACP v1)"| OC
  OC -->|"0600 usage.jsonl + throttle-events.jsonl"| Eng
  OC -->|"bash / edit / read / task"| Sh
  OC <-->|"Bearer token + full-jitter 429 retry"| BR
```

### 1. Driver identity, kill-switch fallback, and post-trial retirement of the Codex Bedrock variant

`OpencodeBedrockDriver` takes ownership of `DRIVER_SLUG_BEDROCK` (`"bedrock"`, display label `DRIVER_LABEL_BEDROCK = "Bedrock"`) with a new harness constant `HARNESS_OPENCODE = "opencode"` in `tools/boss/engine/driver/src/lib.rs`:

- **Credential helper extraction.** Move `BOSS_BEDROCK_TOKEN_FILE_ENV`, `AWS_BEARER_TOKEN_BEDROCK_ENV`, `BEDROCK_AWS_REGION`, `bedrock_token_store_path()`, `read_bedrock_bearer_token()`, and `probe_bedrock_credentials()` out of `tools/boss/engine/driver/src/codex.rs:381-505` into `tools/boss/engine/driver/src/bedrock_credentials.rs` so `grok_quota_refresh.rs`, `CodexDriver(CodexProvider::Bedrock)`, and `OpencodeBedrockDriver` share them from one source.
- **Reversible driver cutover behind `bedrock_opencode_acp` (no parallel second Bedrock driver).** Once `tools/boss/opencode-acp` (Task 1), `tools/boss/engine/acp-worker` (Task 2), and engine ACP `ControlVerbs` wiring (Task 3) are on `main`, Task 4 implements `OpencodeBedrockDriver` and adds the default-on `bedrock_opencode_acp` engine feature flag (`tools/boss/engine/feature-flags/src/flags/bedrock_opencode_acp.rs`). When `bedrock_opencode_acp` is **on** (default), `"bedrock"` resolves to `OpencodeBedrockDriver`; turning `bedrock_opencode_acp` **off** at runtime (`bossctl flags set bedrock_opencode_acp false`) immediately restores `"bedrock"` to `CodexDriver::new(CodexProvider::Bedrock)` for subsequent launches with no engine restart, code change, or database edit, while runs already in flight keep their recorded harness in `DriverRuntimeState` for teardown and transcript reading.
- **Post-trial removal of `CodexProvider::Bedrock` and migration of settings, split shares, and historical rows (Task 10).**
  - _Ordered after the trial:_ `CodexProvider::Bedrock`, `BEDROCK_DESCRIPTOR`, and the `[model_providers.bedrock-runtime]` TOML branches (`codex.rs:380-438`, `:1083-1108`, `:2069-2142`, `:2324-2338`) stay intact in `codex.rs` throughout Phase 0 and the Phase 1 5% route trial, and are deleted in Task 10 only after `OpencodeBedrockDriver` passes the trial graduation criteria (retiring the temporary Codex fallback branch on `bedrock_opencode_acp` while keeping `bedrock_traffic_allocation` as the runtime allocation off-switch).
  - _Bearer token & traffic split:_ `~/Library/Application Support/Boss/bedrock-bearer-token` (`APIKeyStore.bedrockBearerTokenAccount`) and `DriverTrafficSplit.bedrock` (seventh bucket in `metadata['driver_traffic_split']`, default `0%`) carry forward unchanged onto `OpencodeBedrockDriver` with zero re-entry or bucket shift.
  - _Pre-cutover execution rows:_ Any historical `work_executions` row recorded with `driver = "bedrock"` under the Codex harness carries a `CodexRuntimeState` JSON payload (`codex_home`) or a Codex rollout transcript. `OpencodeBedrockDriver::teardown_workspace` recognizes legacy `codex_home` payloads and delegates cleanup to `codex::reclaim_codex_home`, and `OpencodeTranscriptSession` falls back to Codex rollout normalization when reading a non-ACP legacy transcript line so `bossctl agents transcript` and orphan sweeps never fail after `CodexProvider::Bedrock` is deleted.

### 2. Hermetic Bazel packaging of pinned `opencode` 1.19.6 and local Bedrock plugin

Follow the `tools/boss/codex-agent-acp` and `tools/boss/claude-agent-acp` pattern established in `mono#4871`:

- **Pinned release archives in `MODULE.bazel`.** Add repository definitions under `tools/boss/opencode-acp/repositories.bzl` fetching the pinned `opencode` `1.19.6` platform archives (`opencode-darwin-arm64`, SHA-256 `caf965f08f58574a79a9b5b579856d1cf443e8ed55d310e3529ddd5ae8cf5698` from `mono#4857`, and `opencode-darwin-x64`) plus `LICENSE` by exact SHA-256 with **no network or package-manager steps in build actions**.
- **Hardened-runtime codesigning and bundle distribution.** `tools/boss/opencode-acp/BUILD.bazel` wraps the selected platform binary with `signed_binary` from `//tools/boss/claude-agent-acp:compile.bzl` (applying the Bun JIT entitlements required by macOS hardened runtime and `hermetic_test_wrapper.sh`, which forbids running `codesign` inside test sandboxes), exports `:opencode` and `:license` with minimal visibility to `//tools/boss/app-macos:__pkg__`, `//tools/boss/installer:__pkg__`, and `//tools/boss/engine/worker-bin:__pkg__`, and bundles `opencode` into `Boss.app/Contents/Resources/bin/opencode`.
- **Deterministic resolution in `boss_engine_worker_bin`.** Add `resolve_opencode_from_process()` (`BOSS_OPENCODE_BIN` test override → `$BOSS_BIN_DIR/opencode` → Bazel runfiles → `bazel-bin`, never searching ambient `PATH` and never falling back to a global install). `opencode` stays **out** of `launcher_names()` in the worker's `BOSS_WORKER_BIN_DIR` so worker tool shells are not encouraged to spawn nested `opencode` instances.
- **Fallback patch compilation seam.** Because `opencode` `1.19.6` is a TypeScript/Bun application, if the Task 1 ACP wire contract test uncovers a protocol defect in `opencode acp` that configuration and plugins cannot address, `//tools/boss/claude-agent-acp:source.bzl` and `compile.bzl` (`bun build --compile` using the repo's pinned `@acp_bun_*` `1.4.5` toolchain) already provide an in-repo hermetic source-patch build path without new external build tooling.
- **Bundled local plugin (`tools/boss/opencode-acp/boss-bedrock-plugin.mjs`).** Materialized read-only into each worker's per-run directory and loaded via `"plugin": ["file:///.../boss-bedrock-plugin.mjs"]` in `opencode.json`, providing four capabilities verified in `mono#4857`:
  1. **`shell.env` secret scrubbing:** Overwrites `output.env.AWS_BEARER_TOKEN_BEDROCK = ""` (and strips internal plugin sidecar paths) on every child `bash` tool execution so worker commands, build scripts, and tests never inherit the bearer token.
  2. **`tool.execute.before` fail-closed Boss guard mediation:** Executes Boss's materialized per-run `PreToolUse` guard suite (`boss-path-guard.py`, `boss-git-store-guard.py`, `boss-checkleft-push-guard.py`, revision PR-creation guard, reviewer read-only guard, and `github_repo_admin_guard`) before any tool runs—covering **both** the primary session and every `task` subagent child session inside `opencode`—and aborts the tool call immediately on any non-zero exit or `deny`/`block` decision (translating timeouts or internal guard errors fail-closed to denial, matching Kiro's `mono#4254` invariant).
  3. **`auth.loader` (`provider: "amazon-bedrock"`) transport `429` retry headroom & telemetry:** Wraps outbound Bedrock `fetch` with up to `6` full-jitter transport retries on HTTP `429` (`2.0 s` base, `20.0 s` cap, honouring `Retry-After` / `retry-after-ms` if present) underneath `opencode` `SessionProcessor`'s 5-retry turn loop so transient `task` subagent bursts (`6`-retry streaks observed in `mono#4882`) do not prematurely abort 20-minute runs. Every `429` and post-retry `200` appends a secret-free JSON line (`ts_ms`, `status`, `attempt`, `streak`, `backoff_ms`, `x-amzn-requestid`) to `<opencode_home>/throttle-events.jsonl` (never logging `Authorization` headers).
  4. **Deduplicated 4-class token sidecar (`<opencode_home>/usage.jsonl`):** Subscribes to `opencode`'s internal `step-finish` / assistant-message completion events across the root session, `task` subagent sessions, and `compaction` turns, writing one atomic JSONL record keyed by `(session_id, message_id, part_id)` with `model`, `is_subagent`, `input_tokens`, `cache_write_tokens`, `cache_read_tokens`, `output_tokens`, and turn timing.

### 3. ACP worker architecture: hosting, brief delivery, live progress, control verbs, and transcripts

#### Process hosting and macOS socket path discipline

`PaneSpawnRunner` launches `boss-agent-host` as the foreground command of the worker slot's detached tmux session:

```text
exec <boss-agent-host> --socket <short-sock-path> --journal <opencode_home>/acp-journal.jsonl -- <opencode> acp --cwd <workspace>
```

- **Unix domain socket path length (`SUN_LEN <= 104` bytes on macOS).** `tools/boss/agent-host/src/lib.rs:83` notes the ~100-byte `sockaddr_un` limit. While `<opencode_home>` lives under `<state_root>/opencode-homes/<run_id>/`, the Unix socket is placed under a short `0700` per-engine socket directory (`/tmp/boss-acp-<engine_hash>/<short_run_hash>.sock`, `< 72` bytes) recorded in `OpencodeRuntimeState` and unlinked on teardown.
- **Persistent process contract.** `opencode acp` stays alive across turns until `session/close` / teardown, satisfying `WorkerProcessLifetime::Persistent` (`tools/boss/engine/driver/src/registry.rs:131`).

#### `tools/boss/engine/acp-worker` session controller and brief delivery

Following the repo's small-crate convention (`Cargo.toml`), `tools/boss/engine/acp-worker` sits one way above `boss_acp_client`, `boss_agent_host`, `boss_engine_driver`, and `boss_protocol` (with no dependency on `coordinator-chat` or `engine/core`):

1. **Connect & takeover fence:** Connects to `acp.sock` and sends `Handshake { replay_from, takeover: true }`, waiting for `TAKEOVER_BOUNDARY_LINE` (`DEFAULT_TAKEOVER_TIMEOUT = 10 s`, extended on replay progress).
2. **Handshake & model verification:** Sends `initialize` (`protocolVersion: 1`, `clientCapabilities: { fs: { readTextFile: false, writeTextFile: false }, terminal: false }`), asserts `protocolVersion == 1` and `agentInfo.version == "1.19.6"`, then sends `session/new` (`cwd: <workspace>`, `mcpServers: []`, and explicit session title `"boss-<execution_id>"` so `opencode` suppresses its Turn 1 parallel `agent=title` side request). If `configOptions` advertises a `model` selector, verifies or sets `"amazon-bedrock/global.amazon.ergo-1.0"` via `session/set_config_option`, failing closed if rejected.
3. **Initial brief delivery:** Sends `session/prompt` carrying the rendered worker brief (`ContentBlock::Text`). Unlike TUI drivers (`tools/boss/docs/worker-prompt-delivery.md`), no PTY paste markers or synthetic `Return` keystrokes are used; `boss-agent-host` journalling the `session/prompt` request plus the first agent `session/update` or response is deterministic delivery confirmation.
4. **Engine-restart readoption:** `OpencodeRuntimeState` persists `socket_path`, `journal_path`, `opencode_home`, and `session_id` on the execution row. On engine restart (`worker_readoption.rs`), `AcpWorkerController` reconnects with `replay_from: persisted_seq, takeover: true`, reconstructs whether a `session/prompt` request id is still awaiting its JSON-RPC response via `acp_client::Connection`'s in-flight request registration (`coordinator-acp-spike.md` S15), and resumes without interrupting the worker.

#### Mapping ACP journal events to `WorkerEvent`, `LiveWorkerState`, and completion

`OpencodeBedrockDriver` declares `ProgressIngress::AgentJsonlFile` over `<opencode_home>/acp-journal.jsonl` with `ProgressFidelity::Rich`. `OpencodeProgressNormalizer` (`ProgressSessionNormalizer`) decodes each `WireRecord` (`{"seq","ts_ms","dir","line"}`) into Boss's shared `WorkerEvent` stream (`tools/boss/engine/app/src/app/worker_events.rs:80`), reusing every downstream engine state machine unchanged:

| ACP wire frame in `acp-journal.jsonl`                           | Normalized `WorkerEvent` / engine action                                                                                                                               | Downstream lifecycle effect                                                                                                                                                          |
| --------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `session/new` response (`result.sessionId`)                     | Claim root `sessionId` in `ProgressIdentityStore`; emit `WorkerEvent::SessionStart`                                                                                    | Confirms spawn attach (`spawn_ack_sweep`, `spawn_health`) and binds durable transcript custody.                                                                                      |
| Outbound `session/prompt` (`dir: "in"`)                         | `WorkerEvent::UserPromptSubmit`                                                                                                                                        | Moves `LiveWorkerState` to `WorkerActivity::Working`.                                                                                                                                |
| `session/update`: `agent_message_chunk` / `agent_thought_chunk` | `WorkerEvent::ModelProgress`                                                                                                                                           | Refreshes live activity timestamp and feeds periodic Haiku status summaries (`live_status_loop.rs`).                                                                                 |
| `session/update`: `tool_call` (`pending` / `in_progress`)       | `WorkerEvent::PreToolUse` (canonical tool names `Bash`, `Read`, `Edit`, `Write`, `Grep`, `Glob`, `Agent`; `last_event_from_subagent = true` for `task` child sessions) | Populates `current_tool` in `LiveWorkerState`, protecting long `bazel build` / `bazel test` calls from `stale_worker_sweep` (`driver/src/lib.rs:1192-1198`).                         |
| `session/update`: `tool_call_update` (`completed` / `failed`)   | `WorkerEvent::PostToolUse` with normalized `{ "command" }` and `{ "stdout", "stderr", "exit_code" }`                                                                   | Clears `current_tool`; feeds `default_pr_url_capture_feed` (`cube pr create` URL capture) and, if Task 1 confirms untruncated structured exit codes, `default_command_outcome_feed`. |
| `session/prompt` response: `stopReason == "end_turn"`           | `WorkerEvent::Stop { stop_reason: StopReason::Completed }` (`TurnEnd`)                                                                                                 | Triggers completion evaluation, PR-URL checks, and turn-boundary probe/nudge dispatch.                                                                                               |
| `session/prompt` response: `stopReason == "cancelled"`          | `WorkerEvent::Stop { stop_reason: StopReason::Interrupted }` (`TurnEnd`)                                                                                               | Confirms `InterruptDelivery::AcpCancel` (`TurnEndEvidence::TurnBoundarySignal`) so queued interrupting probes fire immediately.                                                      |
| `session/prompt` response: `stopReason == "max_tokens"`         | Log truncation diagnostic + emit `WorkerEvent::Stop` + queue continuation prompt if run has not declared `propose done`                                                | Prevents the silent mid-task halt observed at `8,192` tokens in `mono#4882` by automatically prompting the persistent session to continue.                                           |
| `session/prompt` JSON-RPC `error`                               | Classify via `classify_error` (`401`/`403` auth hold vs `429` retry-exhausted backoff vs permanent error) + `WorkerEvent::Stop`                                        | Triggers `DriverCredentialsUnavailable` hold or bounded transient requeue.                                                                                                           |

Completion and PR binding use the exact mediated worker CLI channels all Boss workers use: inside `opencode`'s `bash` tool, the worker runs `"$CUBE_BIN" pr create` / `"$CUBE_BIN" pr update`, writes `$BOSS_PR_URL_OUTPUT` (`Capability::StructuredOutput` via `default_structured_output_wiring`), and invokes `"$BOSS_BIN" propose done` (`--outcome delivered | no-changes-needed | blocked`) or `"$BOSS_BIN" propose wait`.

#### Steering, probes, interrupts, and teardown (`ControlVerbs`)

Extend `tools/boss/engine/driver/src/lib.rs` and `tools/boss/engine/app/src/app/probes.rs` + `probe_interrupt.rs` with three ACP-native control arms:

- **`ProbeDelivery::AcpPrompt`:** Delivers turn-boundary nudges, operator probes (`bossctl agents probe`), and gatekeeper plan-review findings as a new `session/prompt` turn on the live ACP `sessionId` via `AcpWorkerController`'s single-flight queue. Non-urgent probes sent mid-turn wait for the active `session/prompt` to settle; `--urgent` / interrupting nudges first execute `InterruptDelivery::AcpCancel` and dispatch the follow-up `session/prompt` as soon as `stopReason: "cancelled"` lands.
- **`InterruptDelivery::AcpCancel`:** Sends ACP `session/cancel` (`{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"..."}}`) over `acp.sock`. Because ACP v1 guarantees the cancelled `session/prompt` resolves with `stopReason: "cancelled"`, `TurnEndEvidence::TurnBoundarySignal` applies directly (`confirm_window: 10 s`, `max_attempts: 2`, generalizing `InterruptPlan` so non-keystroke transports do not carry a dummy `"Escape"` key).
- **`StopDelivery::AcpClose` + `ReapDelivery::ProcessGroup`:** Sends `session/close` (when advertised in `agentCapabilities.sessionCapabilities.close`, avoiding the 10-second teardown hang documented in `codex-as-an-optional-coordinator-driver.md:125`) followed by socket EOF and `reap_worker_process_tree` (`SIGTERM` → `SIGKILL`) plus CWD process cleanup sparing the workspace Bazel server (`tools/boss/docs/run-process-teardown.md`).

#### Transcripts (`Capability::TranscriptAccess`)

`acp-journal.jsonl` is linked/persisted into Boss's durable worker transcript store under slug `"bedrock"` (`tools/boss/engine/driver/src/transcript_store.rs`) and passed through `CredentialRedactor` initialized with the launched bearer token. `OpencodeTranscriptSession` (`TranscriptSessionNormalizer`) projects ACP user prompts, assistant text, reasoning blocks, and correlated `tool_call` + `tool_call_update` records into the canonical role-structured format consumed by `bossctl agents transcript`, `TailRunTranscript`, and `tools/boss/engine/transcript-markdown`.

### 4. Bedrock configuration, runtime bearer-token hygiene, and work eligibility

#### Rendered `opencode.json` per run

Every launch writes a fresh `0600` `<opencode_home>/xdg/config/opencode/opencode.json` derived directly from the qualified `mono#4857` and `mono#4882` configurations, honoring the 2026-12-14 owner decision to keep `task` subagents enabled:

```json
{
  "$schema": "https://opencode.ai/config.json",
  "model": "amazon-bedrock/global.amazon.ergo-1.0",
  "small_model": "amazon-bedrock/global.amazon.ergo-1.0",
  "plugin": ["file:///abs/path/to/opencode-home/plugins/boss-bedrock-plugin.mjs"],
  "permission": {
    "*": "allow",
    "task": "allow",
    "question": "deny",
    "webfetch": "deny",
    "websearch": "deny"
  },
  "provider": {
    "amazon-bedrock": {
      "options": {
        "region": "us-east-2"
      },
      "models": {
        "global.amazon.ergo-1.0": {
          "name": "Amazon Ergo 1.0 (Global)",
          "tool_call": true,
          "reasoning": true,
          "limit": {
            "context": 1048568,
            "output": 128000
          }
        }
      }
    }
  }
}
```

- **Why `limit.output: 128000` with `OPENCODE_EXPERIMENTAL_OUTPUT_TOKEN_MAX` unset:** `opencode` `1.19.6`'s `ProviderTransform.maxOutputTokens` clamps `Math.min(128000, 32000) = 32,000` on the wire (`mono#4882`), preserving the exact `32,000` wire `maxTokens` that achieved `0` reasoning-exhaustion truncations while keeping `SessionCompaction.isOverflow` at `1,048,568 - 32,000 = 1,016,568` tokens (avoiding `~100k` compaction cache-miss penalties).
- **Posture-specific permissions (`WorkerKind`):** For restricted worker postures (`Triage`, `AnswerAgent`, `Progression`, `Reviewer`), `write_permission_config` narrows `permission` (`"edit": "deny"`, `"write": "deny"`, `"patch": "deny"`) in addition to the mandatory `PreToolUse` command guards in `boss-bedrock-plugin.mjs`.
- **Environment isolation:** The spawn environment exports `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_STATE_HOME`, `XDG_CACHE_HOME` under `<opencode_home>/xdg`, `OPENCODE_CONFIG`, `OPENCODE_DISABLE_AUTOUPDATE=1`, `OPENCODE_DISABLE_MODELS_FETCH=1`, `AWS_REGION=us-east-2`, `AWS_SHARED_CREDENTIALS_FILE=/dev/null`, and `AWS_CONFIG_FILE=/dev/null`, and explicitly unsets `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`, `AWS_PROFILE`, and `OPENCODE_EXPERIMENTAL_OUTPUT_TOKEN_MAX`.
- **Non-secret `auth.json` stub:** Writes `{"amazon-bedrock":{"type":"api","key":"env"}}` (`0600`) to `XDG_DATA_HOME/opencode/auth.json` solely so `opencode` invokes `boss-bedrock-plugin.mjs`'s `auth.loader` (`mono#4857`), while `@ai-sdk/amazon-bedrock` reads the real credential exclusively from `process.env.AWS_BEARER_TOKEN_BEDROCK`.

#### Runtime bearer-token injection and secret redaction

1. On each launch, `provision_workspace` calls `read_bedrock_bearer_token()` (`~/Library/Application Support/Boss/bedrock-bearer-token`, or `BOSS_BEDROCK_TOKEN_FILE` in isolated engines/tests), trims whitespace, fails closed with `DriverCredentialsUnavailable` if missing/empty, and writes the token atomically to `<opencode_home>/bedrock-token` (`0600`, after `remove_file` to defeat symlink reuse, outside the cube workspace).
2. The pane launch shell populates `AWS_BEARER_TOKEN_BEDROCK` via file read immediately before `exec boss-agent-host ... -- opencode acp` so the token never appears in `tmux` command strings, `engine-audit.log`, `state.db`, or `ps` argv.
3. `boss-bedrock-plugin.mjs` clears `AWS_BEARER_TOKEN_BEDROCK` in `shell.env` for every tool subshell, `CredentialRedactor` scrubs the literal token bytes from `LiveWorkerState`, notices, and transcripts, and `teardown_workspace` + `driver-home-retention` unlink `<opencode_home>/bedrock-token` on every exit path.

#### Work-kind, reasoning, and effort eligibility

| Dimension                                                                                                                                                              | v1 `OpencodeBedrockDriver` policy                                                                                                                                                                      | Rationale                                                                                                                                                                                                                                                                           |
| ---------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Standard coding & revisions** (`TaskImplementation`, `ChoreImplementation`, `RevisionImplementation` including CI-fix, merge-conflict, and review-finding revisions) | **Eligible** (via `RouteTrialSpec` / `DriverTrafficSplit.bedrock` and `--driver bedrock` pins)                                                                                                         | Matches the multi-crate Rust + `bazel test` + Clippy workloads qualified across `mono#4857`, `mono#4882`, and `mono#4906`.                                                                                                                                                          |
| **Design & `ReasoningMode::Investigation`** (`ProductDesign`, `ProjectDesign`, `InvestigationImplementation`, `reasoning = investigation`)                             | **Not automatically allocated in v1** (`ModelMenu.design_investigation_model = None`, matching `grok` and `agy-3p`); **reachable by explicit pin** (`--driver bedrock --model global.amazon.ergo-1.0`) | `Ergo 1.0` has not been benchmarked against Opus/Fable/Astra on multi-PR architecture design; `StructuredOutput` and `ToolUseInterception` are both provided so pinned qualification runs work cleanly.                                                                             |
| **`DesignPostmortem`, `AutomationTriage`, `AnswerAgent`, `Progression`**                                                                                               | **Capability-eligible when pinned** (`AutomationTriage` stays pool-pinned to `claude` by default)                                                                                                      | All required capabilities (`Spawn`, `WorkspaceProvisioning`, `PermissionPolicy`, `PromptComposition`, `ToolUseInterception`, `StructuredOutput`) are satisfied.                                                                                                                     |
| **Legacy `ConflictResolution` & `CiRemediation` executions**                                                                                                           | **Gated on Task 1 `CommandOutcomeObservation` proof**                                                                                                                                                  | `KindRequirements::for_kind` requires strict integer command exit-code observation (`driver/src/lib.rs:638`); declared only if Task 1 proves `opencode acp` never drops bash exit codes on truncated output (ordinary conflict/CI revisions already ride `RevisionImplementation`). |
| **Two-reviewer `PrReview` & `PrReviewGuide`**                                                                                                                          | **Ineligible**                                                                                                                                                                                         | Review pairs are restricted to `claude`, `codex`, and `agy`; holding a 12 RPM single-concurrency driver for parallel review batches would bottleneck PR merge latency.                                                                                                              |
| **Effort tiers (`trivial` .. `max`)**                                                                                                                                  | **All `Standard`-reasoning effort tiers eligible**; `effort_value_for_level -> None` (`EFFORT_SOURCE_NO_KNOB`); `Large`/`Max` prepend `LARGE_EFFORT_PROMPT_ADDENDUM`                                   | `global.amazon.ergo-1.0` exposes no verified ConverseStream reasoning-effort knob; recording `REPORTED_EFFORT_NONE` matches Kiro's approved `amazon-ergo` accounting (`mono#4458`) without fabricating effort rungs.                                                                |
| **Execution host**                                                                                                                                                     | **Local Mac only** (`remote_spawn_host_independent() -> false`)                                                                                                                                        | Bearer token lives in local `APIKeyStore` and is never copied to remote SSH hosts.                                                                                                                                                                                                  |

### 5. Usage, Bedrock pricing, and macOS Token Usage visibility

- **4-class net token ingestion (`tools/boss/engine/core/src/run_cost/native.rs`).** Extend `NativeUsage` to tail `<opencode_home>/usage.jsonl` (durable sidecar copied into transcript custody alongside `acp-journal.jsonl`), folding records idempotently by `(session_id, message_id, part_id)`. Because `boss-bedrock-plugin.mjs` observes every provider response inside the `opencode` process, **root turns, `task` subagent turns, and auto-compaction turns are all counted** (no `caveat::SUBAGENTS_EXCLUDED` blind spot), while HTTP `429` rejections—which emit zero CloudWatch tokens (`mono#4857`)—add zero tokens.
- **Net input convention and metered spend semantics (`tools/boss/engine/usage-report/src/classify.rs`).** Bedrock ConverseStream `inputTokens` is net uncached input (`mono#4857` CloudWatch reconciliation: `188` uncached + `186,586` cache write + `6,290,287` cache read = `6,477,061` gross), so `input_convention(Some("bedrock"))` returns `InputConvention::Net`. Unlike subscription drivers (`claude`, `codex`, `grok`, `agy`, `agy-3p`), Bedrock is metered per token, so `PricingNotes.subscription` is `false` (retaining `caveat::ESTIMATE_ONLY` because AWS account credits are applied on the invoice rather than in list rates).
- **Pricing table (`tools/boss/engine/cost-pricing/src/table.rs`).** Add `global.amazon.ergo-1.0` (`us-east-2` `global-standard`, verified via `aws pricing get-products` on 2026-12-14 in `mono#4857`) and regional `us.amazon.ergo-1.0` (+10% `standard` SKU, in case an explicit model override ever selects it):
  - `global.amazon.ergo-1.0`: `input = $1.00 / 1M`, `cache_write (30m) = Some($1.25 / 1M)`, `cache_write_long = None`, `cache_read = $0.03 / 1M`, `output = $3.00 / 1M`, `long = None`, `openai_cache = false`, `proxy = false`.
  - `us.amazon.ergo-1.0`: `input = $1.10 / 1M`, `cache_write (30m) = Some($1.375 / 1M)`, `cache_write_long = None`, `cache_read = $0.033 / 1M`, `output = $3.30 / 1M`.
- **Experiment eligibility (`tools/boss/engine/feature-flags/src/experiments.rs:111-115`).** Remove `"bedrock"` from the unpriced-driver exclusion in `ApplicableDrivers::includes` once 4-class token capture and `MODEL_PRICING` land (leaving `"kiro"` excluded as credit-billed). Any already-running experiment whose population basis changes must bump its experiment version key per `BOSS_COORDINATOR.md`.
- **macOS App Token Usage window (`BOSS_COORDINATOR.md` cost-visibility rule).** Wire and verify `"bedrock"` (`Bedrock`) and `global.amazon.ergo-1.0` across `TokenUsageSeriesMapper.swift`, `TokenUsageCostFormatter.swift`, `TokenUsageDurationView.swift`, and `WorkItemCostSection.swift` so per-driver token series, 30-minute cache-write/read breakdowns, active run duration, and metered USD estimates appear in **Token Usage** as well as `boss cost`, verified with quiet isolated-app / component screenshots attached via `boss attach --caption`.

### 6. Throttling detection, 429 storm condition, and adaptive 1-worker concurrency limiter

#### Grounding storm thresholds in measured real traffic (`BOSS_COORDINATOR.md`)

Across the three Bedrock spikes at concurrency `1` on `global.amazon.ergo-1.0`, normal healthy runs experienced `9.4%–14.5%` HTTP `429`s (`5/52` in `mono#4857` `run_a`, `22/152` in `run_c`, `8/85` in `mono#4906` `post_upgrade_run_a`) with consecutive `429` retry streaks peaking at **`1` to `3`** (`2.1–8.5 s` backoff, `< 3%` wall-clock impact). Under dual-worker contention (`run_b`) streaks reached **`4`** (`26.0%` `429`s), under `task` subagent fan-out (`mono#4882` `us_cap100k_solo`) streaks reached **`6`** (`40.1%` `429`s, `63` peak 60s RPM), and under sustained 4-way overload (`mono#4906` `hold_global_n4_6m`) `429` share hit **`90.9%–93.7%`** (`53` streak).

Setting a storm threshold at 1–3 retries would misfire on normal solo runs; setting none hides subagent retry storms and quota regressions. Using a generous margin above the measured `1–3` normal solo peak:

- **Live worker retry indicator (`LiveWorkerState`):** Whenever `throttle-events.jsonl` reports an in-flight retry with `streak >= 2`, `LiveWorkerState` surfaces `"Retrying Bedrock 429 (attempt <k>, backoff <X.X>s)"` and refreshes driver liveness so the Agents card explains the pause and clears immediately on the next `200 OK`.
- **Storm condition (`ConditionKind::DriverThrottlingStorm`, scope `ConditionScope::Driver("bedrock")`):** Fires when **either**:
  1. Any request reaches consecutive `429` retry **`streak >= 5`** (exceeding both the `1–3` solo peak and `4` dual-worker peak, entering the plugin's extended transport retry reserve), **or**
  2. Within a rolling **`120 s`** window containing **`>= 12` attempted requests**, the `429` rejection share is **`>= 50%`** (`> 3×` the `9.4%–14.5%` solo baseline).
- **Surface and auto-clear:** Projected by `build_current_conditions` (`tools/boss/engine/app/src/app/conditions.rs`) into `GetConditions`, `bossctl conditions`, `bossctl state`, and the Settings Health / Conditions list (never a modal dialog), carrying rolling `429` count/share, max streak, latest `x-amzn-requestid`, and live Bedrock occupancy. Clears automatically after **`5 minutes`** without a threshold breach (`ConditionSinceTracker`).

#### Reusing Kiro's adaptive limiter and choosing where capacity lives relative to `engine/router`

**Routing placement decision:** Land Bedrock's concurrency cap and overflow routing **in today's live `work-db/src/driver_allocation.rs` path** by generalizing `tools/boss/engine/work-db/src/kiro_concurrency.rs` (`mono#4735`), **and** project the same per-driver concurrency snapshot into `tools/boss/engine/router`'s `FleetSnapshot` (`DriverState`).

- _Why today's routing cannot be skipped:_ `engine/router` currently has zero engine dispatch callers (`tools/boss/engine/router/src/lib.rs:4`), will enter shadow mode for at least 7 days before per-scope enforcement flags turn on, and keeps `work-db/src/driver_allocation.rs` as its runtime kill-switch fallback (`router-automatic-driver-model-and-effort-allocation-for-all-work.md:23, 58`). Enforcing the cap in `work-db` protects live Bedrock launches immediately and guarantees that flipping a future router flag off can never uncap Bedrock.
- _Load-bearing invariant difference between Kiro and Bedrock:_ Kiro's limiter (`kiro_concurrency.rs:151-163`) starts **unlimited (`None`)**, drops below live occupancy on a credit-rate signal, steps up `+1` after every `10`-minute wall-clock quiet interval, and **lifts back to unlimited** once `next > occupancy_at_signal`. Applying wall-clock idle recovery to Bedrock would violate Bedrock's physical `~11–14` RPM ceiling: 10 idle minutes overnight with zero Bedrock workers running has zero authority to prove AWS loosened the RPM cap, and lifting to unlimited would let a morning burst launch 8+ Bedrock workers at once.

Generalize the `work-db` concurrency state machine via a per-driver policy profile while keeping Kiro's behavior byte-for-byte unchanged:

| Parameter / rule                                | Kiro (`DRIVER_SLUG_KIRO`, unchanged)                                                                                                                                  | Bedrock (`DRIVER_SLUG_BEDROCK`, new)                                                                                                                                                                                                                                                                                                                                                 |
| ----------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| **Default baseline cap (`initial_limit`)**      | `None` (unlimited until first credit-rate signal)                                                                                                                     | **`Some(1)`** (hard cap of `1` concurrent `claimed` / `running` / `waiting_human` execution out of the box)                                                                                                                                                                                                                                                                          |
| **Floor / ceiling (`min_limit` / `max_limit`)** | `min = 1`, `max = None` (lifts to unlimited past `occupancy_at_signal`)                                                                                               | `min = 1`, **`max = 1` by default** (configurable in metadata `bedrock_concurrency_config`, e.g. `max_limit = 2..8` to opt into upward probing)                                                                                                                                                                                                                                      |
| **Overflow behavior at cap**                    | Unpinned work overflows onto remaining eligible funded drivers with `REASON_ALLOCATION_OVERFLOW`; explicit pins wait (`RECHECK_SECS = 60`); running workers untouched | **Identical** (`REASON_ALLOCATION_OVERFLOW` to remaining eligible drivers for both percentage-split and `RouteTrialSpec` treatment selections; explicit `--driver bedrock` pins hold cleanly until the active Bedrock run finishes)                                                                                                                                                  |
| **Step-down trigger**                           | Mid-session credit-rate message or terminal Kiro `429` / `CREDIT_CONSUMPTION_RATE_EXCEEDED` (`limit = max(1, min(limit - step, occupancy - step))`)                   | `DriverThrottlingStorm` signal **or** terminal retry-exhausted Bedrock `429` (`limit = max(1, min(limit - decrease_step, occupancy - decrease_step))`)                                                                                                                                                                                                                               |
| **Step-up rule (load-bearing invariant)**       | `10 min` wall-clock quiet interval (`DEFAULT_QUIET_INTERVAL_SECS = 600`)                                                                                              | **Activity-gated only** (when `limit < max_limit`): requires `>= 1,800 s` (`30 min`) of active Bedrock execution time at `occupancy == limit` (covering `>= 100` admitted requests) with **zero** storm events and rolling `429` rate **`< 5%`** (well below today's `9.4%–14.5%` solo `429` rate, so `limit` rises to `2+` **only** if AWS actually loosens the account RPM bucket) |
| **Runtime kill switch**                         | Existing Kiro gates                                                                                                                                                   | Default-on `bedrock_adaptive_concurrency`; setting it `false` pins Bedrock to a static `1`-worker cap (never unlimited)                                                                                                                                                                                                                                                              |

### 7. Failure modes, end-to-end zero-quota testing, and staged rollout

#### Failure modes and operator-visible surfaces

| Failure mode                                                                                             | Detection point                                                                                                           | Engine & routing response                                                                                                                                                                                                                  | Operator-visible surface (never modal)                                                                                                                              |
| -------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Bearer token missing or whitespace-only**                                                              | Pre-spawn `read_bedrock_bearer_token()` (`bedrock_credentials.rs`)                                                        | Fails closed (`DriverCredentialsUnavailable`); records credential hold; unpinned work renormalizes/overflows to other drivers; `probe_bedrock_credentials()` auto-clears hold as soon as a token is saved in Settings (no engine restart). | `ConditionKind::DriverCredentialFailure` in Settings Health / `bossctl conditions`; pinned card shows credential wait reason.                                       |
| **Bearer token expired or unauthorized (`401` / `403 AccessDeniedException` / `ExpiredTokenException`)** | `session/prompt` JSON-RPC error classified by `opencode/classify_error.rs`                                                | Records Bedrock credential hold with redacted AWS message and `x-amzn-requestid`; requeues uncompleted execution onto remaining eligible drivers without burning retries.                                                                  | `ConditionKind::DriverCredentialFailure` in Settings Health / `bossctl conditions`.                                                                                 |
| **`opencode acp` or `boss-agent-host` crash / `SIGKILL`**                                                | `boss-agent-host` exits with child status (`128 + sig`); `AcpWorkerController` EOF + `dead_pid_sweep` / `dead_pane_sweep` | Persists all `usage.jsonl` tokens captured up to crash (`RunCostCapture`); unlinks ephemeral token/socket via `teardown_workspace`; increments pre-start or post-start streak and runs bounded transient recovery.                         | Run error diagnostic + `driver_spawn_failure_streak` condition if repeated (`>= 2` consecutive pre-start failures).                                                 |
| **Engine restart mid-run**                                                                               | `worker_readoption.rs` on startup                                                                                         | `boss-agent-host` keeps `opencode acp` alive in tmux; new engine connects to `acp.sock` (`takeover: true`), replays `acp-journal.jsonl` from checkpointed offset, and resumes in-flight turn tracking.                                     | Seamless continuation in Agents view and `LiveWorkerState`.                                                                                                         |
| **In-session `429` retry storm (`streak >= 5` or `>= 50%` `429`s over `120 s`)**                         | `boss-bedrock-plugin.mjs` → `throttle-events.jsonl` → `worker_throttle.rs`                                                | Transport + `SessionProcessor` retries keep the session alive; adaptive concurrency steps down toward `1`; `LiveWorkerState` shows active retry attempt/backoff.                                                                           | `LiveWorkerState` retry status on Agents card + `ConditionKind::DriverThrottlingStorm` in Settings Health / `bossctl conditions` (auto-clears after `5 min` quiet). |
| **Terminal `429` retry exhaustion (all transport + `SessionProcessor` retries spent)**                   | `session/prompt` error (`AI_RetryError` / `ThrottlingException`)                                                          | Classified as rate-limit (`WorkerErrorClass::Transient`), steps concurrency cap to `1`, sets `dispatch_not_before` cooldown (`90 s` full token-bucket refill), and overflows/requeues cleanly.                                             | `ConditionKind::DriverThrottlingStorm` + run audit trail (`x-amzn-requestid` preserved).                                                                            |
| **Output-token ceiling hit (`stopReason == "max_tokens"`)**                                              | `AcpWorkerController` + `OpencodeProgressNormalizer` on `session/prompt` result                                           | Logs truncation warning; if run has not submitted `boss propose done`, queues an immediate in-session continuation `session/prompt`.                                                                                                       | Notice in run transcript and `engine-audit.log`; run continues instead of exiting `0` mid-task.                                                                     |

#### End-to-end testing without burning real Bedrock quota

All automated CI and pre-push verification runs hermetically with **zero real AWS traffic and zero quota burn**:

1. **Local mock Bedrock ConverseStream server (`tools/boss/opencode-acp/mock_bedrock_converse.py`):** Binds `127.0.0.1:0` and speaks AWS Bedrock's binary event-stream (`application/vnd.amazon.eventstream`) framing for `/model/global.amazon.ergo-1.0/converse-stream`, supporting scripted multi-turn tool calls, `task` subagent spawns, exact `{inputTokens, outputTokens, cacheWriteInputTokens, cacheReadInputTokens}` metadata frames, injected HTTP `429 ThrottlingException` streaks, HTTP `403 ExpiredTokenException`, and `stopReason: "max_tokens"`, while asserting `Authorization: Bearer <synthetic-token>` on every request and recording every wire `inferenceConfig.maxTokens` and model ID.
2. **Packaged `opencode acp` contract test (`bazel test //tools/boss/opencode-acp:acp_contract_test`):** Runs inside `hermetic_test_wrapper.sh` using `boss-agent-host`, `boss-acp-probe`, and the signed `opencode` `1.19.6` binary pointed at `http://127.0.0.1:<port>`. Asserts zero Turn 1 `claude-haiku-5-5` / `agent=title` side requests, `shell.env` scrubbing (`AWS_BEARER_TOKEN_BEDROCK` empty in tool subshells and absent from all logs/journals), fail-closed `PreToolUse` guard denial (`exit 2`) in both root and `task` subagent calls, `429` retry absorption + `throttle-events.jsonl` records, `usage.jsonl` root+subagent totals, `session/cancel` interruption, and `session/close` exit `0`.
3. **Isolated-engine E2E suite (`bazel test //tools/boss/engine/core:bedrock_opencode_acp_e2e`):** Boots a real isolated engine (`--socket-path /tmp/boss-test-<uuid>.sock`, `BOSS_EVENTS_SOCKET` unset, `BOSS_BEDROCK_TOKEN_FILE` pointing to a synthetic `0600` canary token) and dispatches pinned and trial-allocated tasks through `PaneSpawnRunner` → `boss-agent-host` → `opencode acp` → mock ConverseStream server, testing brief delivery, mid-turn `interrupt` and `probe`, simulated engine-restart takeover, credential holds and recovery, `1`-worker concurrency overflow to a second mock driver, `DriverThrottlingStorm` conditions, `GetTokenUsage` USD calculations, and `boss propose done --outcome delivered`.

#### Quota/health display and staged rollout

1. **Settings Quota & Traffic display:** Because AWS Service Quotas publishes zero self-service RPM metrics for `Amazon Ergo 1.0`, **Settings → Engine → Driver Quota** retains `DriverQuotaOutcome::NotTracked` ("Not tracked") as its quota headline while displaying Bedrock's active concurrency limit and occupancy (`1 / 1 active — overflow routed to eligible drivers`) in `DriverEffectiveRouting`, `bossctl dispatch traffic-split`, and Settings alongside active `DriverThrottlingStorm` or `DriverCredentialFailure` health conditions.
2. **Phase 0 — Ship at `0%` split share with `bedrock_opencode_acp` fallback active:** Land Tasks 1–9 on `main`. `DriverTrafficSplit.bedrock` defaults to `0%` and `bedrock_opencode_trial_5pct` defaults **off**, so zero automatic production work hits Bedrock until the owner opts in, and flipping `bedrock_opencode_acp` to `false` restores `CodexDriver(CodexProvider::Bedrock)` immediately if needed. Run 2–3 explicit `--driver bedrock` canary tasks against real AWS ConverseStream to confirm live bearer-token auth and CloudWatch / Token Usage parity.
3. **Phase 1 — Controlled 5% route trial (`bedrock_opencode_trial_5pct`):** Declare a `RouteTrialSpec` (`tools/boss/engine/feature-flags/src/flags/bedrock_opencode_trial_5pct.rs`, `TrialCandidate::Driver("bedrock")`, `treatment_buckets: 5`, eligible `Standard`-reasoning `implementation` and `revision` classes, `TrialGuardrails::DEFAULT`). When enabled by the repo owner (`bossctl flags set bedrock_opencode_trial_5pct true`), ~5% of eligible families route to `"bedrock"` while capped at `1` concurrent worker (any second concurrent treatment launch overflows cleanly via `REASON_ALLOCATION_OVERFLOW` rather than queueing).
   - **Explicit trial graduation criteria (evaluated at `>= 20` completed Bedrock families / `40`-family `TrialGuardrails::DEFAULT` readout before raising `DriverTrafficSplit.bedrock` above `0%` or retiring `CodexProvider::Bedrock`):**
     1. **Throttling resilience:** `0%` of launched Bedrock runs abort due to HTTP `429` throttling.
     2. **Outcome quality:** Merged-PR rate within `5` percentage points of control (`>= 85%`), first-attempt CI pass rate `>= 80%`, and revisions per merged PR within standing experiment guardrails.
     3. **Accounting completeness:** `100%` of completed Bedrock runs record all four token classes and a USD estimate in **Token Usage** (`0` unmeasured completed runs), with aggregate prompt-cache read share `>= 90%` on multi-turn runs.
     4. **Boundary & secret integrity:** `0` credential leaks and `0` bypassed `PreToolUse` guard checks across root and `task` subagent transcripts.
4. **Phase 2 — Steady-state allocation, post-trial retirement of `CodexProvider::Bedrock` (Task 10), & instant rollback:** Once Phase 1 passes, turn off `bedrock_opencode_trial_5pct`, merge Task 10 to delete `CodexProvider::Bedrock` and migrate legacy state cleanly, and fund a steady-state `DriverTrafficSplit.bedrock` share (e.g. `5%–10%`, bounded by the `1`-worker concurrency cap, or higher if AWS loosens the RPM limit and `max_limit` is raised). During rollout, `bossctl flags set bedrock_opencode_acp false` restores the previous Codex variant; at steady state, `bossctl flags set bedrock_traffic_allocation false` (or setting `bedrock=0` in Settings) halts new Bedrock allocations immediately with no engine restart.

#### Implementation dependency graph and parallel execution

- **Depth 0 (parallel, zero file overlap):** Task 1 (`Package pinned opencode 1.19.6 ACP runtime and verify wire contract`) and Task 2 (`Add tools/boss/engine/acp-worker crate for ACP worker session control`) touch disjoint build/runtime and standalone crate paths and may dispatch concurrently.
- **Depth 1 (parallel, zero file overlap):** Task 3 (`Wire ACP worker spawn, ControlVerbs, restart readoption, and max_tokens continuation`, depending on Task 2) and Task 5 (`Wire Bedrock token capture, Ergo 1.0 pricing, and Token Usage app views`, depending on Task 1) touch disjoint engine-control vs cost/UI trees and run concurrently.
- **Depth 2–5 (single-owner driver, throttle, limiter, and UI-exposure spine):** Task 4 (`Implement OpencodeBedrockDriver behind bedrock_opencode_acp flag`, depending on Tasks 1 and 3; merge-order hint with Task 5 on `tools/boss/engine/feature-flags`) feeds Task 6 (`Ingest Bedrock 429 throttle telemetry and surface live retry status and storm conditions`), which produces the rolling `429` and storm signals consumed by Task 7 (`Enforce adaptive 1-worker Bedrock concurrency cap and overflow in work-db and router` — sole owner of `kiro_concurrency.rs`), which in turn feeds Task 8 (`Expose Bedrock concurrency cap and occupancy in protocol, bossctl, and Engine Settings`).
- **Depth 6–7 (trial acceptance gate, then post-trial legacy removal):** Task 9 (`Declare 5% Bedrock route trial and run isolated-engine end-to-end acceptance suite`, depending on Tasks 5 and 8) verifies the complete stack end-to-end and ships the route trial, gating Task 10 (`Retire CodexProvider::Bedrock and migrate legacy Bedrock state after trial graduation`).

## Risks / open questions

- **`task` subagent bursts inside a single worker can still reach 6+ consecutive `429`s at today's ~11–14 RPM account cap.** Keeping subagents enabled per the 2026-12-14 owner decision means a single worker fanning out parallel `task` subagents can temporarily demand `20–25+` RPM (`mono#4882` `us_cap100k_solo`). `boss-bedrock-plugin.mjs` mitigates this with `6` full-jitter transport retries underneath `SessionProcessor`'s `5` retries and `1`-worker global concurrency, while `DriverThrottlingStorm` makes any resulting storm visible. If live Phase 1 trial runs show excessive wall-clock stalls from subagent fan-out before AWS raises the account RPM limit, `boss-bedrock-plugin.mjs` can optionally enable the `4,000–4,500 ms` per-worker `auth.loader` inter-request pacer verified in `mono#4857` behind an engine metadata knob without disabling subagents.
- **Unverified `opencode acp` title-request and exit-code behaviors are gated on Task 1 (with Goose `1.63.0` as the mapped fallback runtime).** Because the three Bedrock spikes used `opencode run --format json` rather than `opencode acp`, Task 1's hermetic `boss-acp-probe` contract test must verify before Task 4 merges: (a) that `session/new` over ACP does not fire an unentitled `claude-haiku-5-5` or `agent=title` startup request, (b) whether `tool.execute.before` in `boss-bedrock-plugin.mjs` intercepts `task` subagent tool calls identically to root calls, and (c) whether completed `bash` `tool_call_update` frames carry untruncated integer exit codes sufficient to declare `Capability::CommandOutcomeObservation`. If (c) is absent on truncated output, `OpencodeBedrockDriver` leaves `CommandOutcomeObservation` undeclared (`Degrade`, never `Synthesize`); if (a) or (b) fails and cannot be fixed via `opencode.json` / `boss-bedrock-plugin.mjs`, Boss executes the 40-minute Goose `1.63.0` qualification spike (`## Runtime evaluation: Goose vs opencode`) and swaps Tasks 1, 4, 5, and 9 to Goose without reshaping the remaining breakdown.
- **AWS account credits vs list-price USD estimates.** Cost Explorer currently offsets 100% of Bedrock usage against AWS account credits (`$0.00` net `UnblendedCost` in `mono#4857` and `mono#4906`). `boss cost --usd` and the **Token Usage** window intentionally display `global-standard` list-price spend (`~$0.70–$1.50` per heavy coding run) with `caveat::ESTIMATE_ONLY` so workload heaviness is visible before credits deplete; when the router's budget-share valuation basis (`router-automatic-driver-model-and-effort-allocation-for-all-work.md` §4) lands, the owner can record the account's credit/metered valuation basis separately.

## Proposed implementation task breakdown

Breakdown size: 10 entries (10 in-scope, 0 deferred) — Ten PR-sized entries follow repository crate-first and exposed-field seams and remain valid whether the recommended opencode 1.19.6 runtime or the evaluated Goose 1.63.0 alternative is selected (with subagents kept enabled in both): (1) hermetic ACP runtime Bazel packaging (opencode 1.19.6 default, or full goose 1.63.0 CLI under tools/boss/goose-acp/ if swapped) with mock-ConverseStream ACP wire verification, (2) runtime-agnostic standalone tools/boss/engine/acp-worker crate, (3) runtime-agnostic engine ACP spawn/ControlVerbs/readoption/max_tokens wiring, (4) Bedrock ACP AgentDriver behind bedrock_opencode_acp (falling back to CodexProvider::Bedrock until trial graduation; GooseBedrockDriver if swapped), (5) 4-class Bedrock token/cost accounting and Token Usage UI (usage.jsonl tail for opencode, or immutable sessions.db usage_ledger read for Goose), (6) runtime-agnostic 429 throttle telemetry ingestion plus live retry status and DriverThrottlingStorm conditions, (7) runtime-agnostic work-db and router adaptive 1-worker concurrency limiter consuming those throttle signals, (8) runtime-agnostic protocol/bossctl/Settings concurrency cap and occupancy exposure, (9) 5% route-trial declaration and isolated-engine E2E acceptance suite, and (10) post-trial removal of CodexProvider::Bedrock and legacy state migration.

### Package pinned opencode 1.19.6 ACP runtime and verify wire contract

Package pinned opencode 1.19.6 as a hermetic, hardened-runtime-signed worker binary resolved via boss_engine_worker_bin without PATH lookup or runtime package downloads, bundle the Boss Bedrock plugin for token scrubbing, transport 429 retry headroom, usage/throttle sidecars, and PreToolUse guard mediation across root and task subagent sessions, and gate downstream driver assumptions with a hermetic boss-acp-probe test against a local mock ConverseStream server. (If Goose 1.63.0 is selected instead, this same entry packages full goose-{aarch64,x86_64}-apple-darwin.tar.bz2 under tools/boss/goose-acp/ with an Open Plugins PreToolUse hook directory and localhost throttle-telemetry relay against the identical mock_bedrock_converse.py contract test.)

Task kind: project_task

Major deliverables:

1. Fetch and codesign pinned opencode 1.19.6 macOS release archives (darwin_aarch64 and darwin_x64) hermetically in Bazel under tools/boss/opencode-acp/, bundle opencode into Boss.app and the installer, and expose deterministic non-PATH binary resolution in boss_engine_worker_bin.
2. Ship the Boss-owned opencode local plugin (boss-bedrock-plugin.mjs) implementing shell.env AWS_BEARER_TOKEN_BEDROCK scrubbing, auth.loader full-jitter HTTP 429 retry headroom and throttle-events.jsonl emission, deduplicated root-plus-subagent usage.jsonl token capture, and fail-closed PreToolUse guard execution across root and task subagent tool calls.
3. Add a hermetic Bazel contract test driving boss-agent-host and opencode acp via boss-acp-probe against a local mock Bedrock ConverseStream server, verifying initialize, session/new title side-request suppression, multi-turn tool execution, task subagents, guard denials, 429 retry telemetry, session/cancel, and session/close with zero AWS network traffic.
   Likely changed files:

- `MODULE.bazel`
- `MODULE.bazel.lock`
- `tools/boss/opencode-acp/BUILD.bazel`
- `tools/boss/opencode-acp/repositories.bzl`
- `tools/boss/opencode-acp/source.BUILD`
- `tools/boss/opencode-acp/LICENSE`
- `tools/boss/opencode-acp/boss-bedrock-plugin.mjs`
- `tools/boss/opencode-acp/mock_bedrock_converse.py`
- `tools/boss/opencode-acp/acp_contract_test.sh`
- `tools/boss/installer/BUILD.bazel`
- `tools/boss/app-macos/BUILD.bazel`
- `tools/boss/engine/worker-bin/BUILD.bazel`
- `tools/boss/engine/worker-bin/src/lib.rs`
- `tools/boss/engine/worker-bin/src/launcher_tests.rs`
  Estimated size: ~15 files / ~1050 changed lines

Reasoning: Self-contained Bazel runtime packaging, local plugin, and mock-ConverseStream ACP wire contract test with zero overlap against engine Rust crates; runs in parallel at depth 0 with the standalone acp-worker crate (and keeps the same 15-file footprint if swapped to tools/boss/goose-acp/).
Scope: in-scope
Effort: medium
Dependencies: none

### Add tools/boss/engine/acp-worker crate for ACP worker session control

Introduce the standalone, runtime-agnostic tools/boss/engine/acp-worker library crate encapsulating ACP v1 worker session initialization, brief delivery, single-flight prompt queueing, cancellation, orderly close, and takeover journal replay over boss-agent-host Unix sockets, verified in isolation against a mock ACP agent process before wiring engine consumers.

Task kind: project_task

Major deliverables:

1. Create the standalone tools/boss/engine/acp-worker crate with build plumbing (Cargo.toml, BUILD.bazel, minimal visibility) depending one-way on boss_acp_client, boss_agent_host, and boss_protocol before any engine crate consumes it.
2. Implement ACP v1 worker session setup (connect with takeover fence, initialize, session/new with explicit title, optional model verification), initial brief delivery via session/prompt, single-flight follow-up prompt queueing, session/cancel, session/close, and replay recovery from boss-agent-host journals.
3. Cover handshake validation, single-flight prompt ordering, mid-turn cancel, graceful close, and client-restart takeover replay with hermetic unit and boss-agent-host mock-agent tests.
   Likely changed files:

- `Cargo.toml`
- `Cargo.lock`
- `tools/boss/engine/acp-worker/BUILD.bazel`
- `tools/boss/engine/acp-worker/Cargo.toml`
- `tools/boss/engine/acp-worker/src/lib.rs`
- `tools/boss/engine/acp-worker/src/session.rs`
- `tools/boss/engine/acp-worker/src/queue.rs`
- `tools/boss/engine/acp-worker/src/tests.rs`
  Estimated size: ~8 files / ~750 changed lines

Reasoning: Lands the new ACP v1 crate on its own first with build plumbing, minimal public surface, and hermetic boss-agent-host tests per BOSS_COORDINATOR.md crate-split rules; 100% invariant between opencode acp and goose acp and parallelizable at depth 0 with runtime packaging.
Scope: in-scope
Effort: medium
Dependencies: none

### Wire ACP worker spawn, ControlVerbs, restart readoption, and max_tokens continuation

Connect tools/boss/engine/acp-worker to Boss's worker spawn, readoption, and ControlVerbs dispatch paths so any ACP-backed worker driver (opencode acp or goose acp) gets deterministic brief delivery, single-flight turn-boundary and interrupting probes, session/cancel interruption, max_tokens truncation continuation, and post-restart socket takeover.

Task kind: project_task

Major deliverables:

1. Extend driver ControlVerbs with ProbeDelivery::AcpPrompt, InterruptDelivery::AcpCancel (sending ACP session/cancel with TurnEndEvidence::TurnBoundarySignal), and StopDelivery::AcpClose (sending session/close before process-group reap), updating DriverRegistry interrupt-plan invariants.
2. Integrate tools/boss/engine/acp-worker into engine/core (spawn_flow.rs and worker_readoption.rs) and engine/app (probes.rs, probe_interrupt.rs, and worker_events.rs) so ACP workers deliver initial briefs, turn-boundary and interrupting probes, cancels, and engine-restart takeover without terminal keystrokes.
3. Detect stopReason == max_tokens on unfinished ACP worker turns, log a structured truncation event, and automatically queue an in-session continuation prompt, covered by engine integration tests.
   Likely changed files:

- `tools/boss/engine/driver/src/lib.rs`
- `tools/boss/engine/driver/src/registry.rs`
- `tools/boss/engine/driver/src/tests.rs`
- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/core/src/spawn_flow.rs`
- `tools/boss/engine/core/src/worker_readoption.rs`
- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/probes.rs`
- `tools/boss/engine/app/src/app/probe_interrupt.rs`
- `tools/boss/engine/app/src/app/worker_events.rs`
- `tools/boss/engine/app/src/app/tests/probe_interrupt.rs`
  Estimated size: ~14 files / ~850 changed lines

Reasoning: Focused, runtime-agnostic engine integration of the already-landed acp-worker crate across driver ControlVerbs, spawn/readoption, probes/interrupts, and max_tokens continuation; runs in parallel with Bedrock cost/UI work.
Scope: in-scope
Effort: medium
Dependencies: Add tools/boss/engine/acp-worker crate for ACP worker session control

### Implement OpencodeBedrockDriver behind bedrock_opencode_acp flag

Implement OpencodeBedrockDriver over the packaged opencode 1.19.6 ACP runtime and engine ACP worker controller, sharing the Bedrock bearer-token reader (BOSS_BEDROCK_TOKEN_FILE / APIKeyStore contract) and gating selection on the bedrock slug behind the default-on bedrock_opencode_acp flag so turning the flag off restores CodexDriver(CodexProvider::Bedrock) for new launches until post-trial retirement. (If Goose 1.63.0 is selected instead, this entry implements GooseBedrockDriver under driver/src/goose\* with GOOSE_PATH_ROOT, GOOSE_DISABLE_KEYRING=1, 0600 secrets.yaml, AWS_MAX_ATTEMPTS=1, GOOSE_CONTEXT_LIMIT=1048568, GOOSE_AUTO_COMPACT_TOKEN_LIMIT=1016568, GOOSE_MAX_TOKENS=32000, and subagents enabled at GOOSE_MAX_CONCURRENT_SUBAGENTS=1.)

Task kind: project_task

Major deliverables:

1. Extract shared Bedrock bearer-token secret-store and credential-recovery probe helpers from driver/src/codex.rs into driver/src/bedrock_credentials.rs so both OpencodeBedrockDriver and CodexDriver(CodexProvider::Bedrock) share one reader.
2. Implement OpencodeBedrockDriver (HARNESS_OPENCODE) targeting global.amazon.ergo-1.0 in us-east-2 (1,048,568 context, 32,000 effective wire maxTokens, small_model pinned, task subagents enabled, standard-reasoning v1 menu) with isolated per-run XDG/plugin/0600-token provisioning, driver-home-retention cleanup, and acp-journal.jsonl ProgressSessionNormalizer and TranscriptSessionNormalizer.
3. Add the default-on bedrock_opencode_acp engine feature flag selecting OpencodeBedrockDriver for the bedrock slug when enabled and restoring CodexDriver(CodexProvider::Bedrock) immediately at runtime when turned off (preserving per-run recorded harness identity for in-flight teardown and transcripts, with no parallel second Bedrock driver).
   Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/bedrock_opencode_acp.rs`
- `tools/boss/engine/driver/BUILD.bazel`
- `tools/boss/engine/driver/src/lib.rs`
- `tools/boss/engine/driver/src/registry.rs`
- `tools/boss/engine/driver/src/bedrock_credentials.rs`
- `tools/boss/engine/driver/src/opencode.rs`
- `tools/boss/engine/driver/src/opencode/config.rs`
- `tools/boss/engine/driver/src/opencode/home.rs`
- `tools/boss/engine/driver/src/opencode/progress.rs`
- `tools/boss/engine/driver/src/opencode/transcript.rs`
- `tools/boss/engine/driver/src/opencode/classify_error.rs`
- `tools/boss/engine/driver/src/opencode/tests.rs`
- `tools/boss/engine/driver/src/codex.rs`
- `tools/boss/engine/core/src/grok_quota_refresh.rs`
- `tools/boss/engine/core/src/codex_home_retention_sweep.rs`
- `tools/boss/engine/execution-runner/src/runner/pane_spawn.rs`
  Estimated size: ~18 files / ~1200 changed lines

Reasoning: Coherent AgentDriver implementation and kill-switch wiring on the existing bedrock slug while keeping CodexProvider::Bedrock intact as the live runtime kill-switch fallback until trial graduation.
Scope: in-scope
Effort: large
Dependencies: Package pinned opencode 1.19.6 ACP runtime and verify wire contract, Wire ACP worker spawn, ControlVerbs, restart readoption, and max_tokens continuation

### Wire Bedrock token capture, Ergo 1.0 pricing, and Token Usage app views

Capture exact 4-class ConverseStream token usage (uncached input, 30m cache write, cache read, output) across primary and subagent calls, price global.amazon.ergo-1.0 as metered pay-per-token usage rather than a flat subscription proxy, and ensure the Bedrock series and per-run breakdowns render accurately in both boss cost and the macOS Token Usage UI with screenshot evidence. (If Goose 1.63.0 is selected instead, NativeUsage reads <goose_home>/data/sessions/sessions.db usage_ledger across parent and recursive subagent sessions with uncached input = input_tokens - cache_read_tokens - cache_write_tokens; pricing and all macOS Token Usage views are unchanged.)

Task kind: project_task

Major deliverables:

1. Ingest deduplicated opencode Bedrock usage.jsonl records (covering root turns, task subagents, and auto-compaction steps) in engine/core/src/run_cost/native.rs, and configure InputConvention::Net with metered non-subscription pricing notes for bedrock in engine/usage-report/src/classify.rs.
2. Add Amazon Bedrock global.amazon.ergo-1.0 (and regional us.amazon.ergo-1.0) USD list rates ($1.00 input, $1.25 30m cache-write, $0.03 cache-read, $3.00 output per 1M tokens) to engine/cost-pricing/src/table.rs and admit bedrock in ApplicableDrivers::includes once priced.
3. Verify and wire Bedrock driver series, global.amazon.ergo-1.0 model breakdowns, 30m cache-write/read columns, and metered USD estimates in the macOS app Token Usage window and work-item cost section, attaching before/after screenshots via boss attach.
   Likely changed files:

- `tools/boss/engine/cost-pricing/src/table.rs`
- `tools/boss/engine/cost-pricing/src/tests.rs`
- `tools/boss/engine/core/src/run_cost/native.rs`
- `tools/boss/engine/core/src/run_cost.rs`
- `tools/boss/engine/usage-report/src/classify.rs`
- `tools/boss/engine/usage-report/src/tests.rs`
- `tools/boss/engine/feature-flags/src/experiments.rs`
- `tools/boss/engine/feature-flags/src/experiments/tests.rs`
- `tools/boss/app-macos/Sources/TokenUsageSeriesMapper.swift`
- `tools/boss/app-macos/Sources/TokenUsageCostFormatter.swift`
- `tools/boss/app-macos/Sources/WorkItemCostSection.swift`
- `tools/boss/app-macos/Tests/BossTests/TokenUsageSeriesMapperTests.swift`
- `tools/boss/app-macos/Sources/TokenUsageCapture.swift`
  Estimated size: ~15 files / ~750 changed lines

Reasoning: End-to-end cost accounting slice from native usage ingestion and pricing table through boss cost and the macOS Token Usage window (per BOSS_COORDINATOR.md cost-visibility rules); parallelizable once packaging fixes the usage sidecar contract.
Scope: in-scope
Effort: medium
Dependencies: Package pinned opencode 1.19.6 ACP runtime and verify wire contract

### Ingest Bedrock 429 throttle telemetry and surface live retry status and storm conditions

Make Bedrock 429 throttling observable ahead of concurrency limiting: ingest throttle-events.jsonl into rolling per-driver 429 and active-duration metrics, show active retry backoffs in LiveWorkerState without false-alarming on normal 1-3 retry solo turns, and surface genuine 429 storms (streak >= 5 or >= 50% 429s over 120s) as ConditionKind::DriverThrottlingStorm across engine conditions, bossctl, and Settings Health.

Task kind: project_task

Major deliverables:

1. Tail per-run throttle-events.jsonl records in engine/core/src/worker_throttle.rs to update LiveWorkerState with active HTTP 429 retry attempt and backoff (attempt >= 2) and maintain rolling per-driver Bedrock 429 rate, active execution duration, and storm episodes.
2. Evaluate rolling Bedrock throttle metrics against measured spike baselines (consecutive 429 streak >= 5 or rolling 120s 429 share >= 50% across >= 12 attempts, auto-clearing after 5 quiet minutes) to emit ConditionKind::DriverThrottlingStorm without touching work-db concurrency state.
3. Project DriverThrottlingStorm through GetConditions, bossctl conditions, bossctl state, and the macOS Settings Health / Conditions view (never modal dialogs), verified with unit tests and before/after Settings screenshots via boss attach.
   Likely changed files:

- `tools/boss/protocol/src/health_wire.rs`
- `tools/boss/protocol/src/wire/frontend_event_field_tests.rs`
- `tools/boss/engine/live-worker-state/src/lib.rs`
- `tools/boss/engine/core/src/worker_throttle.rs`
- `tools/boss/engine/app/src/app/worker_events.rs`
- `tools/boss/engine/app/src/app/conditions.rs`
- `tools/boss/engine/app/src/app/conditions_tests.rs`
- `tools/boss/bossctl/src/lib.rs`
- `tools/boss/app-macos/Sources/EngineProtocolTypes.swift`
- `tools/boss/app-macos/Sources/Settings/SettingsView.swift`
- `tools/boss/app-macos/Tests/BossTests/EngineHealthBannerTests.swift`
- `tools/boss/app-macos/Tests/BossTests/SettingsWindowConfiguratorTests.swift`
- `tools/boss/app-macos/Sources/BossSettingsCapture.swift`
  Estimated size: ~15 files / ~800 changed lines

Reasoning: Runtime-agnostic ingestion of throttle-events.jsonl, rolling 429 metrics, LiveWorkerState retry display, and DriverThrottlingStorm conditions landed first as the sole producer of Bedrock throttle signals before the work-db concurrency limiter consumes them.
Scope: in-scope
Effort: medium
Dependencies: Implement OpencodeBedrockDriver behind bedrock_opencode_acp flag

### Enforce adaptive 1-worker Bedrock concurrency cap and overflow in work-db and router

Generalize work-db's per-driver concurrency limiter as the sole editor of kiro_concurrency.rs, consuming worker_throttle.rs signals to enforce Bedrock's default 1-worker cap, overflow unpinned launches onto remaining eligible drivers, support activity-gated upward probing when max_limit > 1, mirror concurrency caps into engine/router FleetSnapshot, and guard adaptive stepping behind bedrock_adaptive_concurrency.

Task kind: project_task

Major deliverables:

1. Generalize work-db/src/kiro_concurrency.rs for Bedrock with a configurable default hard cap of 1 concurrent worker (min 1, default max_limit 1, activity-gated < 5% 429 step-up over >= 30 active minutes when max_limit > 1, and storm or terminal-429 step-down fed by worker_throttle.rs) while keeping Kiro's unlimited-until-signal behavior byte-identical.
2. Route unpinned Bedrock overflow to remaining eligible drivers with REASON_ALLOCATION_OVERFLOW in work-db/src/driver_allocation.rs (holding explicit --driver bedrock pins until the active Bedrock slot frees) and project per-driver concurrency caps into engine/router FleetSnapshot.
3. Gate adaptive concurrency transitions behind the default-on bedrock_adaptive_concurrency engine feature flag, falling back to a static 1-worker Bedrock cap when disabled.
   Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/bedrock_adaptive_concurrency.rs`
- `tools/boss/engine/storage-values/src/dispatch_wait.rs`
- `tools/boss/engine/work-db/src/kiro_concurrency.rs`
- `tools/boss/engine/work-db/src/kiro_concurrency_tests.rs`
- `tools/boss/engine/work-db/src/driver_allocation.rs`
- `tools/boss/engine/work-db/src/driver_allocation/tests.rs`
- `tools/boss/engine/work-db/src/queued_wait.rs`
- `tools/boss/engine/work-db/src/status_reason.rs`
- `tools/boss/engine/work-db/src/wait_root.rs`
- `tools/boss/engine/router/src/request.rs`
- `tools/boss/engine/router/src/candidates.rs`
- `tools/boss/engine/core/src/worker_throttle.rs`
- `tools/boss/engine/core/src/transient_recovery/provider_requeue.rs`
- `tools/boss/docs/dispatch-wait-reasons.md`
  Estimated size: ~15 files / ~900 changed lines

Reasoning: Runtime-agnostic single owner of work-db concurrency state (kiro_concurrency.rs), overflow routing, and engine/router FleetSnapshot projection, consuming the throttle/storm signals landed in the preceding row without bundling protocol/CLI/Settings UI exposure.
Scope: in-scope
Effort: large
Dependencies: Ingest Bedrock 429 throttle telemetry and surface live retry status and storm conditions

### Expose Bedrock concurrency cap and occupancy in protocol, bossctl, and Engine Settings

Plumb Bedrock's live concurrency cap, occupancy, and overflow state from work-db through DriverEffectiveRouting into bossctl dispatch traffic-split and the macOS Engine Settings Driver Traffic and Driver Quota sections, capturing visual verification screenshots for every rendered state.

Task kind: project_task

Major deliverables:

1. Extend DriverEffectiveRouting (and driver-quota/traffic-split snapshots) in boss-protocol and engine/app to carry Bedrock's configured/effective concurrency cap, live occupancy, and last throttle step-down metadata.
2. Render Bedrock's active concurrency limit and overflow status in bossctl dispatch traffic-split (text and --json) alongside existing Kiro concurrency output.
3. Display Bedrock's active concurrency cap and live occupancy alongside its Not tracked quota headline in macOS Settings -> Engine -> Driver Traffic and Driver Quota, verified with unit tests and before/after screenshots attached via boss attach.
   Likely changed files:

- `tools/boss/protocol/src/types/driver_split.rs`
- `tools/boss/protocol/src/wire/frontend_event_field_tests.rs`
- `tools/boss/protocol/src/request_contract_tests.rs`
- `tools/boss/engine/work-db/src/driver_exhaustion.rs`
- `tools/boss/engine/work-db/src/driver_exhaustion_tests.rs`
- `tools/boss/engine/app/src/app/tests/driver_traffic_split.rs`
- `tools/boss/bossctl/src/traffic_split.rs`
- `tools/boss/app-macos/Sources/DriverTrafficSplit.swift`
- `tools/boss/app-macos/Sources/Settings/DriverQuotaSection.swift`
- `tools/boss/app-macos/Sources/Settings/SettingsView.swift`
- `tools/boss/app-macos/Sources/BossSettingsCapture.swift`
- `tools/boss/app-macos/Tests/BossTests/DriverTrafficSplitTests.swift`
- `tools/boss/app-macos/Tests/BossTests/DriverQuotaSectionTests.swift`
  Estimated size: ~16 files / ~700 changed lines

Reasoning: Runtime-agnostic protocol, bossctl, and macOS Settings exposed-field slice (~16 files, matching BOSS_COORDINATOR.md per-field fan-out costs) cleanly separated from the work-db limiter implementation.
Scope: in-scope
Effort: medium
Dependencies: Enforce adaptive 1-worker Bedrock concurrency cap and overflow in work-db and router

### Declare 5% Bedrock route trial and run isolated-engine end-to-end acceptance suite

Ship the default-off bedrock_opencode_trial_5pct route trial alongside a full isolated-engine end-to-end test suite exercising the real packaged ACP worker runtime (opencode 1.19.6 default, or Goose 1.63.0 if swapped) against scripted mock ConverseStream scenarios (zero real AWS quota burned), and document the quantitative graduation criteria required before retiring CodexProvider::Bedrock.

Task kind: project_task

Major deliverables:

1. Declare the default-off bedrock_opencode_trial_5pct RouteTrialSpec (TrialCandidate::Driver("bedrock"), treatment_buckets: 5, Standard-reasoning implementation and revision eligibility, TrialGuardrails::DEFAULT) and wire trial-allocated Bedrock overflow through the 1-worker concurrency limiter.
2. Add an isolated-engine end-to-end test suite (tools/boss/engine/core/tests/bedrock_opencode_acp_e2e.rs) driving real PaneSpawnRunner, boss-agent-host, and packaged opencode 1.19.6 against the local mock Bedrock ConverseStream server across brief delivery, subagent guards, token scrubbing, mid-turn cancel/probe, restart takeover, credential holds, max_tokens continuation, 429 storm conditions, 1-worker trial/split overflow, and 4-class token plus USD reporting.
3. Document the 5% route-trial procedure, explicit quantitative graduation gates, and bedrock_opencode_acp fallback runbook in tools/boss/docs/driver-traffic-and-api-key-settings.md and tools/boss/docs/operational-docs.md.
   Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/bedrock_opencode_trial_5pct.rs`
- `tools/boss/engine/feature-flags/src/tests.rs`
- `tools/boss/engine/work-db/src/driver_allocation.rs`
- `tools/boss/engine/work-db/src/driver_allocation/launch_tests.rs`
- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/core/tests/bedrock_opencode_acp_e2e.rs`
- `tools/boss/opencode-acp/BUILD.bazel`
- `tools/boss/opencode-acp/mock_bedrock_converse.py`
- `tools/boss/docs/driver-traffic-and-api-key-settings.md`
- `tools/boss/docs/operational-docs.md`
- `tools/boss/docs/forensic-surfaces.md`
  Estimated size: ~12 files / ~950 changed lines

Reasoning: Groups the 5% RouteTrialSpec declaration with the genuine isolated-engine end-to-end acceptance gate and trial graduation runbook so the trial ships fully verified and ready for owner enablement under whichever ACP runtime is packaged.
Scope: in-scope
Effort: medium
Dependencies: Expose Bedrock concurrency cap and occupancy in protocol, bossctl, and Engine Settings, Wire Bedrock token capture, Ergo 1.0 pricing, and Token Usage app views

### Retire CodexProvider::Bedrock and migrate legacy Bedrock state after trial graduation

After the ACP Bedrock driver passes the 5% route trial graduation criteria, remove the obsolete CodexProvider::Bedrock provider variant from CodexDriver while preserving saved DriverTrafficSplit.bedrock shares, APIKeyStore bearer-token settings, and backward-compatible teardown and transcript reading for historical pre-cutover bedrock executions.

Task kind: project_task

Major deliverables:

1. Delete CodexProvider::Bedrock, BEDROCK_DESCRIPTOR, [model_providers.bedrock-runtime] TOML rendering, and Codex-Bedrock unit tests from tools/boss/engine/driver/src/codex.rs once the ACP Bedrock driver graduates from the 5% route trial.
2. Retire the temporary Codex fallback branch on bedrock_opencode_acp (making the ACP Bedrock driver the sole implementation of DRIVER_SLUG_BEDROCK while keeping bedrock_traffic_allocation as the runtime allocation off-switch) and preserve legacy CodexRuntimeState home cleanup plus Codex rollout transcript read fallback for pre-cutover execution rows.
3. Remove the retired Codex Bedrock harness documentation from tools/boss/docs/driver-traffic-and-api-key-settings.md, leaving the single ACP Bedrock driver contract.
   Likely changed files:

- `tools/boss/engine/driver/src/codex.rs`
- `tools/boss/engine/driver/src/codex_tests.rs`
- `tools/boss/engine/driver/src/codex/config_compatibility_tests.rs`
- `tools/boss/engine/driver/src/registry.rs`
- `tools/boss/engine/driver/src/opencode/home.rs`
- `tools/boss/engine/driver/src/opencode/transcript.rs`
- `tools/boss/engine/driver/src/opencode/tests.rs`
- `tools/boss/engine/feature-flags/src/flags/bedrock_opencode_acp.rs`
- `tools/boss/engine/feature-flags/src/retired.rs`
- `tools/boss/docs/driver-traffic-and-api-key-settings.md`
  Estimated size: ~11 files / ~600 changed lines

Reasoning: Post-trial cleanup PR ordered strictly after the route trial and isolated-engine acceptance row so CodexProvider::Bedrock remains available as the bedrock_opencode_acp fallback until the new ACP driver is proven live.
Scope: in-scope
Effort: small
Dependencies: Declare 5% Bedrock route trial and run isolated-engine end-to-end acceptance suite

Non-blocking merge-order hints:

- Implement OpencodeBedrockDriver behind bedrock_opencode_acp flag / Wire Bedrock token capture, Ergo 1.0 pricing, and Token Usage app views: Both entries touch tools/boss/engine/feature-flags (adding bedrock_opencode_acp.rs vs updating ApplicableDrivers::includes in experiments.rs); whichever lands second should preserve both registry tests cleanly.
