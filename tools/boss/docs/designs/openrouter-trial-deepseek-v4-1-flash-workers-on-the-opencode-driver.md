# OpenRouter trial: DeepSeek V4.1 Flash workers on the opencode driver

Boss's metered opencode workers reach one provider, Amazon Bedrock, and AWS throttles it well below the account's token quota. This design adds OpenRouter beside Bedrock for the same worker, pinned to DeepSeek V4.1 Flash of December 14 2026, with zero-data-retention routing enforced on the wire and a fixed limit of one worker. The trial runs hand-picked tasks pinned to `openrouter` and records tokens, provider-reported cost, serving provider and request counts per run.

## Scope vs. the ask

1. **What was asked** — the project goal, verbatim: "Run real coding tasks on DeepSeek V4.1 Flash through OpenRouter beside Bedrock, and compare quality, cost and throttling". Requested and approved by the repo owner on 2026-12-24 to answer whether the work is good enough, what a mergeable PR really costs, and whether 429s go away.

2. **What this design solves** — a four-PR trial that runs hand-picked standard coding tasks pinned to a new `openrouter` driver beside Bedrock, reusing the opencode worker, ACP transport, chat view, transcripts, guards, home retention and dispatch path. The model, privacy restriction and approved fp8 provider list are enforced in the plugin's fetch wrapper. A separate key is entered in Settings. Per-run tokens, provider-reported cost, serving provider, and request and 429 counts are stored in `work_runs` and `run_provider_requests`. At most one OpenRouter worker runs at a time. Bedrock is not replaced, renamed or changed.

3. **Scope changes** — both approved or needed to stay within four PRs and repository size limits:

   - **Decision S1: four PRs, hand-pinned tasks only, fixed limit of one worker.** Approved by the repo owner on 2026-12-24, replacing the earlier seven-PR plan. Automatic traffic routing (5% trial share or eighth traffic-split slider), Token Usage window and CLI cost-report changes, stored Bedrock comparison counts, an owner-set limit above 1, and a live-check script are left out and listed under [Possible later work](#possible-later-work). The trial now answers quality on a few hand-picked tasks and cost per mergeable PR, not throttling under multi-worker concurrency.
   - **Decision S2: PR 4 takes the end-to-end dispatch test and trims secondary files to fit the size limits.** PR 3 would pass 1,500 lines once its wait and hold code is counted, so the end-to-end dispatch test moves to PR 4, as an `openrouter` case in the existing Bedrock dispatch test rather than a new test file. PR 4 then holds the Settings key section (~6 files, ~260 lines), per-run recording (~13 files, ~940 lines) and that test (~3 files, ~150 lines), inside the 40-file, 1,500-line planning limits (~22 files, ~1,350 lines) with three cuts: the `openrouter-requests.jsonl` parser lives in the existing focused `engine/run-cost-capture` crate (row types in `engine/storage-values`, matching `provider_credits.rs`) instead of a new crate (saving 6 manifest, lockfile and BUILD files); no separate `openrouter_usage_capture` flag is added (`openrouter_opencode_acp` already gates launches, while `bedrock_usage_capture` continues to gate Bedrock only); and `SettingsWindowConfiguratorTests.swift` plus edits to `tools/boss/docs/driver-traffic-and-api-key-settings.md` are omitted (`APIKeyStoreTests.swift` and the Settings capture flag stay so PR 4 can verify isolation and take before/after screenshots).

4. **Not delivered** —

   - Automatic traffic routing, a control arm, Token Usage window and CLI cost-report display, stored Bedrock comparison counts, a worker limit above 1, and a live-check script (see [Possible later work](#possible-later-work)).
   - Rate-limit notices in the chat view for OpenRouter runs (the existing notice names Bedrock; OpenRouter shows terminal errors only).
   - Clearing the 30-minute driver hold immediately when a new key is saved (cut for size in PR 3; after fixing a rejected key the owner waits at most 30 minutes).
   - Everything the ask puts out of scope: other models, moving Bedrock's model to OpenRouter, reviews and other non-coding worker kinds, remote hosts, and automatic traffic changes.

Success is measured by completing 5 to 10 hand-picked real coding tasks pinned to `openrouter` (one at a time) with every row of the [acceptance table](#trial-acceptance-criteria) filled from `work_runs`, `run_provider_requests`, Boss's existing PR-outcome data and `GET /api/v1/key`. Today zero OpenRouter tasks can run, and provider-reported cost, serving provider and per-run 429 counts are not recorded at all.

## Design context

- **Date:** 2026-12-24
- **Status:** proposed (four-PR scope, hand-pinned tasks only, and fixed one-worker limit approved by the repo owner; initial provider list open for confirmation)
- **Scope:** Boss engine (opencode driver, dispatch, run-cost capture, `work_runs` and `run_provider_requests`), the opencode plugin, and the macOS app's Settings window
- **Source baseline:** `spinyfin/mono` `7eef9379` on `main` (original verification against `5789acec`)
- **External sources, read on 2026-12-24:** opencode `v1.19.6` source at its release tag (commit `f4e363c`), `@openrouter/ai-sdk-provider` `2.9.0` (bundled by that release), OpenRouter's public docs and unauthenticated model-endpoint and ZDR listings
- **Related designs:** [opencode on Amazon Bedrock as a Boss driver over ACP](opencode-on-amazon-bedrock-as-a-boss-driver-over-acp-replacing-the-codex-based-bedrock-driver.md)
- **Related operations docs:** [driver traffic and API key settings](../driver-traffic-and-api-key-settings.md)

## Verdict

Feasible with the pinned opencode binary and no patch to it. The dated model exists on OpenRouter and 62 of its 69 endpoints are listed as zero data retention (ZDR), so both the privacy restriction and an fp8-only provider list can be met today.

Four findings shape the design:

- **opencode does not pass provider preferences on every call.** Model options reach ordinary session calls, but the structured-output path sends none. Enforcement therefore lives in the plugin's fetch wrapper, which every request passes through.
- **opencode discards OpenRouter's cost and serving provider.** The fetch wrapper reads them from the response stream and writes them to `openrouter-requests.jsonl`.
- **Any second opencode provider would feed Bedrock's throttle monitor today.** `throttle_sources()` and `throttle_executing()` take every opencode run as a source. PR 1 closes that before `openrouter` exists.
- **`zdr: true` alone is not enough on a self-serve account.** Safety-retention endpoints stay eligible unless the account's privacy setting is "ZDR only". That setting is an owner action checked in the live check.

It ships inert: nothing is sent to OpenRouter until the repo owner enters a key, sets "ZDR only", runs the short written live check, and pins a task to `openrouter`.

## What exists today

All paths are under `tools/boss`.

| Area                 | Today                                                                                                                                                                                                                  | Consequence for a second provider                                                                           |
| -------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------- |
| Driver & config      | `engine/driver/src/opencode.rs` has one type, `OpencodeBedrockDriver`, with slug, transcript namespace `"bedrock"` and `bedrock-token` hard-coded; `config.rs` hard-codes model, `amazon-bedrock`, region and AWS env. | Parameterise with a provider profile (precedent: `CodexDriver::new(...)`, `AgyDriver::new(...)`).           |
| Launcher eligibility | `permissions_in` in `engine/driver/src/opencode/config.rs` refuses remote hosts and non-standard worker kinds with two private checks.                                                                                 | Dispatch has a separate rule (next row).                                                                    |
| Dispatch eligibility | `KindRequirements::for_kind` in `engine/driver/src/lib.rs` gates non-standard kinds on `restricted_posture_driver_gate`; with that flag off, dispatch can allocate a kind the launcher refuses.                        | Share one `launch_scope` function unconditionally for `openrouter`.                                         |
| Plugin               | `opencode-acp/boss-bedrock-plugin.mjs` (509 lines): guards, env scrubbing, retry and usage capture are provider-neutral; ~60–90 lines are AWS-specific.                                                                | Split into a shared module plus two thin provider plugins.                                                  |
| Throttle monitor     | `throttle_sources()` and `throttle_executing()` in `engine/app/src/app/acp_workers.rs` take every live run whose launch returns a throttle sidecar path — which every opencode run does today.                         | Make the throttle sidecar an explicit property of the Bedrock profile so only Bedrock feeds the monitor.    |
| Concurrency          | `enforce_concurrency_limit` in `engine/work-db/src/driver/driver_allocation.rs` caps `kiro` and `bedrock` only and lets every other slug through.                                                                      | Add an `openrouter` arm with a fixed limit of 1 and its own `openrouter_concurrency` wait reason.           |
| Cost & credits       | `work_runs` stores token columns (opencode journals store gross input via `run_cost.rs` + `classify.rs`). `run_provider_credits` is strictly for Kiro credits and must never store dollars.                            | Add `run_provider_requests` for per-run provider-reported cost, serving provider and request/429 counts.    |
| Key storage          | `app-macos/Sources/Settings/APIKeyStore.swift` stores 0600 files in a 0700 folder, but its three account branches are two-way ("Bedrock or not").                                                                      | Make all three branches explicit so a third account cannot fall through to Anthropic's file.                |
| Usage capture gate   | `run_cost.rs` gates every `acp-journal.jsonl` capture on `bedrock_usage_capture_enabled()`, and `classify.rs` subtracts cache reads only for `codex` and `bedrock`.                                                    | Decouple OpenRouter capture from `bedrock_usage_capture` and add `DRIVER_SLUG_OPENROUTER` to `classify.rs`. |

## What the pinned opencode and OpenRouter do

Verified on 2026-12-24 in opencode `v1.19.6`, `@openrouter/ai-sdk-provider` `2.9.0`, and OpenRouter's public documentation — not from memory.

**opencode `v1.19.6`:**

- **Provider id and SDK.** Provider id is `openrouter`. Because Boss disables the models catalogue fetch, config must name `@openrouter/ai-sdk-provider` and define the model in full; a contract test asserts that SDK is used (the generic OpenAI-compatible fallback silently drops reasoning replay and usage details).
- **One HTTP path.** A plugin's `auth.loader` may return a `fetch` function used for every request to that provider, activated by a sentinel auth entry (matching the Bedrock plugin).
- **Provider preferences gap.** The SDK copies model options into the top-level request body for root, subagent, compaction and small-model calls, **but `src/agent/agent.ts`'s structured-output path passes no model options**. The fetch wrapper closes that gap.
- **Session header & stickiness.** opencode sends `X-Session-Id` for non-native providers, which OpenRouter uses for prompt-cache stickiness (subagents get their own session id).
- **Reasoning, caching, usage.** The SDK replays `reasoning` and `reasoning_details` and injects an empty reasoning part for `deepseek` models missing one (verified per provider in the live check). All 69 endpoints support implicit prefix caching with no cache-write price. opencode ignores `usage.cost` and top-level `provider` and reports net input and output (without reasoning); mock tests verify output vs. reasoning accounting.
- **Retry & headers.** opencode retries 5xx and 429 up to 5 times honouring `retry-after`, does not retry 401/402, and adds `HTTP-Referer: https://opencode.ai/` and `X-Title: opencode`.
- **Plugin loading.** `file://` plugins may import a sibling module by relative path; opencode treats every export of a listed plugin file as a plugin function, so the shared module is never listed and each provider plugin has only a default export.

**OpenRouter defaults:**

- **Routing, fallback & stickiness.** Requests spread across eligible providers by price, throughput, latency, rate limits and reliability. `allow_fallbacks` defaults to true: pre-stream failures and 429s fail over inside `only`. Implicit-cache stickiness lasts up to 60 minutes of inactivity and is **disabled** if `provider.order` is set.
- **Privacy.** `data_collection` defaults to `"allow"`. `zdr: true` restricts to ZDR endpoints, failing loudly if none qualifies, though safety-retention endpoints remain eligible unless the account setting is "ZDR only".
- **Usage & fee.** The final stream chunk carries `usage.cost` in USD credits and cached-token counts; every chunk names `provider`. Provider prices pass through without markup; OpenRouter charges a 5.5% fee ($0.80 minimum) on card credit purchases, excluded from `usage.cost`.

## Alternatives considered

- **Two full plugins instead of a shared module.** Rejected: ~420–450 of the 509 Bedrock plugin lines are provider-neutral security code (guards, env scrubbing, usage capture). Shared module (~430 lines) plus thin Bedrock (~90) and OpenRouter (~250) files beats two drifting copies (~760 lines).
- **Config-only privacy preferences.** Rejected: structured-output requests drop model options. Enforcement must happen in the fetch wrapper.
- **Static price table only.** Rejected: the five approved endpoints range 2× in price ($0.051–$0.10 input, $0.195–$0.375 output). Use `usage.cost` from the wire.
- **Reusing `run_provider_credits`.** Rejected: that table's invariant forbids dollars (it stores Kiro credits only).
- **New `engine/provider-requests` crate in PR 4.** Rejected for this four-PR plan (Decision S2): putting the small JSONL parser in the already-focused `engine/run-cost-capture` crate and row types in `engine/storage-values` (beside `provider_credits.rs`) avoids 6 manifest/lockfile/BUILD files and ~100 lines of boilerplate without growing `engine/app` or `engine/core`.
- **Automatic traffic share / eighth split slider, Token Usage window, Bedrock counts, `openrouter.max_workers`, live-check script.** Left out per the owner's 2026-12-24 decision; see [Possible later work](#possible-later-work).

## Chosen approach

```mermaid
flowchart LR
    A["Settings: OpenRouter key"] -->|"0600 file"| B["Engine: openrouter driver (limit 1)"]
    B -->|"home: config, policy JSON, key file"| C["opencode 1.19.6"]
    C -->|"every request"| D["Plugin fetch wrapper"]
    D -->|"pinned model + ZDR fp8 policy"| E["OpenRouter"]
    E -->|"approved endpoints only"| F["Provider"]
    D -->|"one row per response"| G["openrouter-requests.jsonl"]
    C -->|"tokens per step"| H["usage.jsonl"]
    G --> I["work-db: run_provider_requests"]
    H --> J["work-db: work_runs"]
```

### Model and provider table

Each model is listed once in the `openrouter_model_table!` table in `driver-model-compat`, which generates its ids and the list of accepted models. The driver crate holds one definition per table row (hosts, rates and limits) and does not compile with one missing. Adding a model is one table row, its definition and its tests.

| Field                    | DeepSeek V4.1 Flash                                                          | Amazon Ergo 1.0                                                                                                              |
| ------------------------ | ---------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------- |
| Model id                 | `deepseek/deepseek-v4.1-flash-1214` (undated aliases rejected)               | `amazon/ergo-1.0`                                                                                                            |
| opencode model reference | `openrouter/deepseek/deepseek-v4.1-flash-1214`                               | `openrouter/amazon/ergo-1.0`                                                                                                 |
| Context / output limit   | 1,048,576 / 128,000                                                          | 1,048,568 / 128,000                                                                                                          |
| Approved endpoints       | `morph/fp8`, `doubleword/fp8`, `parasail/fp8`, `deepinfra/fp8`, `cohere/fp8` | `reka`, `amazon-bedrock/global`, `inference-net/mxfp4`, `doubleword/mxfp4`, `wafer/mxfp4`, `morph/fp4` (in preference order) |
| Host order               | chosen by OpenRouter (sticky routing)                                        | `provider.order`: last successful host first, then the preference order                                                      |

The rest of this document describes the DeepSeek entry unless it says otherwise. The response host check, its `openrouter_response_host_check` flag and the policy file are described in the [ACP README](../../opencode-acp/README.md#configuration-and-policy-file).

### Provider preferences and the approved list

Every request body carries exactly this `provider` object:

```json
{
  "zdr": true,
  "data_collection": "deny",
  "only": ["morph/fp8", "doubleword/fp8", "parasail/fp8", "deepinfra/fp8", "cohere/fp8"],
  "quantizations": ["fp8"],
  "allow_fallbacks": true
}
```

- Exact endpoint slugs in `only` exclude fast tiers (7–10× pricier); `quantizations: ["fp8"]` double-guards against 4-bit endpoints.
- No `order` (would disable stickiness) and no `require_parameters` (would drop two endpoints that do not advertise parallel tool calls).
- Optional `max_price` ($0.20 input / $0.80 output per million) is added only if the live check confirms it behaves as documented.

Chosen from OpenRouter's 2026-12-24 endpoint listing (fp8, ZDR with no safety retention, full context, ≥393,216 output, tool choice + structured outputs, flat price with no time-of-day overrides, ≤$0.10/M input):

| Endpoint         | Input / output / cache read ($/M) | Max output |
| ---------------- | --------------------------------- | ---------- |
| `morph/fp8`      | 0.051 / 0.195 / 0.002             | 943,718    |
| `doubleword/fp8` | 0.07 / 0.32 / 0.0049              | 943,718    |
| `parasail/fp8`   | 0.075 / 0.30 / 0.0015             | 943,718    |
| `deepinfra/fp8`  | 0.098 / 0.294 / 0.0029            | 393,216    |
| `cohere/fp8`     | 0.10 / 0.375 / 0.0025             | 393,216    |

Excluded: Pareto Inference (time-of-day pricing); Featherless, Venice (output caps below 393,216); Tenstorrent (no structured outputs); Particle AI (no fp8 slug, higher output price); CoreWeave, Krea, Crusoe (2–3× price); InferenceNet ($0.006 cache read); fast tiers; SiliconFlow, StepFun, StreamLake, Alchemy, Chutes and DeepSeek's own endpoint (not ZDR); 4-bit or unlabelled endpoints. Re-read the listing when implementing PR 3.

**Wire invariant.** Only `POST` chat-completions requests with JSON body, the pinned `model`, no `models` fallback list, and the exact `provider` policy above may leave the worker. The plugin reads the policy once at load from `openrouter-policy.json` (rendered by the engine from the model table), fails to load if missing or malformed, overwrites `provider` unconditionally, and refuses everything else without retrying under a weaker policy. The repo owner also sets OpenRouter's account privacy to "ZDR only" with prompt logging off (OpenRouter still performs in-flight child sexual abuse material screening, documented since 2026-10-27).

### Plugin split

- `boss-opencode-shared.mjs`: guard runner and `tool.execute.before`, tool/guard env scrubbing, retry policy (full jitter, 2s base, 20s cap, `Retry-After` aware, 6 attempts), `usage.jsonl` capture, and fetch-wrapper skeleton. Imported, never listed as a plugin.
- `boss-bedrock-plugin.mjs`: AWS error-type header, auth sentinel, bearer token, and `throttle-events.jsonl`. Behaviour unchanged.
- `boss-openrouter-plugin.mjs`: reads `BOSS_OPENROUTER_API_KEY` once and deletes it (also in the shared scrub list); enforces the wire invariant; prefixes pre-stream errors with `boss_openrouter_error=<class>` from HTTP status and typed `error.metadata.error_type`; tees the stream to append one row per HTTP response to `openrouter-requests.jsonl` (time, call id, attempt, status, error class, in-stream error flag, serving provider, generation id, reported cost, prompt/cached/cache-write/completion/reasoning tokens, backoff — never headers, bodies or the key). Does not write `throttle-events.jsonl`.

### Driver, eligibility and fixed one-worker limit

PR 1 replaces `OpencodeBedrockDriver` internals with a provider profile (slug, label, opencode provider id, SDK package, model row, plugin file, credential file and env var, loopback-only endpoint override, error classifier, transcript namespace, throttle-sidecar flag). Bedrock's profile reproduces today's values identically.

PR 3 registers `openrouter` beside `bedrock`:

- Renders opencode config (`enabled_providers: ["openrouter"]`, `@openrouter/ai-sdk-provider`, full model entry, Bedrock's permission block and disabled features, OpenRouter plugin), writes `openrouter-policy.json` and a 0600 per-run key file exported as `BOSS_OPENROUTER_API_KEY`, registers it for redaction, scrubs inherited `OPENROUTER_*`, `AWS_*` and `OPENCODE_*`, and deletes it at teardown.
- Reads the key from `~/Library/Application Support/Boss/openrouter-api-key` (test override: `BOSS_OPENROUTER_KEY_FILE`).
- Kill switch: `openrouter_opencode_acp` (default on); off refuses every OpenRouter launch, pins included.
- Updates slug sites with default arms (covered by behaviour tests): `host_registry.rs`, `grok_quota_refresh.rs`, `provider_requeue.rs` and `cost-pricing/tests/configured_models.rs` (listed as unpriced in the static table because cost comes from OpenRouter). Transcript reads and teardown go through the driver registry and need no change.
- **Eligibility in one shared place:** `launch_scope` in the driver crate decides allowed worker kind and host (`WorkerKind::Standard`, local host). `permissions_in` calls it for all opencode profiles; `openrouter` exposes it unconditionally to dispatch so `restricted_posture_driver_gate` can never widen dispatch past the launcher.
- **Fixed limit of 1:** `engine/work-db/src/openrouter_concurrency.rs` enforces a constant limit of 1 at the three places `enforce_concurrency_limit` already checks (`at_limit_for_driver`, overflow, `wait_for_headroom_for`), with an `openrouter_concurrency` wait reason in `storage-values/src/dispatch_wait.rs`. A second pinned task waits; Bedrock's limit state is untouched. No settings key or adaptive step-up is added.
- **Waits and holds (PR 3):** `openrouter_concurrency` is handled wherever `bedrock_concurrency` is, under `engine/work-db/src`: the wait and its hold refresh (`driver/driver_exhaustion.rs`), the queued-wait view (`queued_wait.rs`), the claim, rollback and hold-clearing queries (`dispatch/dispatch_claim.rs`, `dispatch/execution.rs`, `driver/driver_allocation/dispatch.rs`), the status tone (`status_reason.rs`) and the test that requires a case for every wait reason (`tests/queued_wait_tests.rs`).
- **A driver outside the split (PR 3):** `driver_availability()` builds its blocked and excluded lists from the seven-share split only, so `openrouter` would never appear. It will also check `openrouter` for quota holds and credential failures: a held `openrouter` is listed in `blocked` and `exclusions`, and so raises a health issue, but is never added to `available` or the effective split. Its waiting text, attention title and health issue name the OpenRouter remedy ("enter the key in Settings" for a missing key) instead of "sign in on the host" or "quota exhausted" (`driver_exhaustion.rs`, `driver_credentials.rs`, `engine/app/src/app/driver_availability.rs`).
- **Throttle isolation (PR 1):** `throttle_sources()` and `throttle_executing()` read only profiles that declare the Bedrock throttle sidecar. OpenRouter writes no `throttle-events.jsonl` and has no adaptive state.

### Credentials

- **App (PR 4):** `APIKeyStore` gains a third account with its own file, override env var (`BOSS_OPENROUTER_KEY_FILE`) and explicit three-way branches at lines 202, 234 and 378 so no account can fall through to Anthropic's file. Storage matches Bedrock: 0700 dir, 0600 file, atomic write, trimmed, empty rejected. `OpenRouterSettingsSection` mirrors `AmazonBedrockSettingsSection` (save, replace, clear; presence only). `BossSettingsCapture.swift` adds `--capture-openrouter-state=stored|empty` for before/after screenshots.
- **Engine (PR 3):** missing or empty key records a credential hold with driver-specific wording ("enter the key in Settings", not "sign in on the host"). A recorded hold clears only after a successful probe, and a driver with no probe never passes one, so PR 3 adds a key-file presence probe to `production_credential_probes()` in `grok_quota_refresh.rs`, with a test that writes the key file and sees the hold clear. A rejected key (401) is the timed 30-minute hold instead, because a presence probe would clear it at once.
- **Leak tests:** PR 2 checks that the plugin removes the key from the environment tools see. PR 3 checks that the rendered run home holds it only in the key file and that it is registered for redaction. PR 4's dispatch test searches the run home (excluding the key file), transcript, both sidecars, engine log and tool-shell env output for a canary key.

### Failures

| Case                  | Recognition                                              | Message                                                                                                                            | Handling                                                                                                                                              |
| --------------------- | -------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------- |
| Bad key               | 401, `authentication`                                    | "OpenRouter rejected the API key (HTTP 401). Enter a valid key in Settings, under OpenRouter. Boss tries again in 30 minutes."     | No retry; run ends; 30-min driver hold; task returns to ready.                                                                                        |
| Credits exhausted     | 402, `payment_required`, no `Retry-After`                | "OpenRouter credits are exhausted (HTTP 402). Add credits to the OpenRouter account. Boss tries again in 30 minutes."              | No retry; run ends; 30-min driver hold; task returns to ready.                                                                                        |
| In-flight budget      | 402 with `Retry-After`                                   | none; retried                                                                                                                      | Treated as throttling backoff; counted as a request, not as a 429.                                                                                    |
| Throttled             | 429, `rate_limit_exceeded` (pre-stream or in-stream)     | "OpenRouter rate limited the request (HTTP 429) after 6 retries."                                                                  | Shared retry policy unless `X-Should-Retry: false`; 30-min model-scoped hold (driver-wide when `openrouter_model_scoped_holds` is off) on exhaustion. |
| No compliant provider | 503 not typed `provider_overloaded`, or 404 pinned model | "No approved zero-data-retention provider could serve DeepSeek V4.1 Flash (HTTP 503). Boss did not relax the privacy restriction." | Non-retryable; run ends; 30-min model-scoped hold (driver-wide when `openrouter_model_scoped_holds` is off); task returns to ready.                   |
| Forbidden             | 403, `permission_denied`                                 | "OpenRouter refused the request (HTTP 403): key limit, guardrail or moderation."                                                   | No retry; run ends; 30-min driver hold; task returns to ready.                                                                                        |
| Provider trouble      | 502 or 503 `provider_overloaded`                         | opencode's own                                                                                                                     | Retried by opencode; counted as failed.                                                                                                               |

Untyped 503 errs toward refusal because the exact "no compliant provider" body cannot be observed without a key; the live check records it so the mock can match.

### Cost and request recording (PR 4)

- **Tokens:** OpenRouter writes `usage.jsonl` like Bedrock. `run_cost.rs` keeps the gross-input convention for `acp-journal.jsonl` and decouples OpenRouter capture from `bedrock_usage_capture` (gating OpenRouter on `openrouter_opencode_acp` instead; Decision S2). `classify.rs` adds `DRIVER_SLUG_OPENROUTER` so cached tokens are subtracted once, never double-counted.
- **Per-run table:** one migration (`schema_provider_requests.rs`, registered in `schema_migration_registry.rs`; fresh databases run it after the released baseline, which is not edited) adds `run_provider_requests`, keyed by `(run_id, gateway, serving_provider)`: `requests`, `throttled` (including in-stream 429s), `failed`, `uncosted` (successful generations missing `usage.cost`), `prompt_tokens`, `cached_tokens`, `cache_write_tokens`, `completion_tokens`, and `reported_cost_nanos` (exact billionths of a dollar). Keeping `gateway` (default `'openrouter'`) leaves room for later Bedrock counts with no second migration.
- **Parser and wiring:** `engine/run-cost-capture/src/openrouter_requests.rs` parses `openrouter-requests.jsonl` (types in `engine/storage-values/src/provider_requests.rs`), wired in `run_cost_adapter.rs` alongside `sync_provider_credits` before home teardown. Re-ingestion recomputes and replaces the run's rows idempotently.
- **Fee & verification:** reported `cost` excludes OpenRouter's 5.5% card-purchase fee ($0.80 minimum). When evaluating the trial, report `reported_cost_nanos * 0.055` separately and check the sum against `GET /api/v1/key`.

### Weekly dollar limit

Approved by the repo owner on 2026-12-29 as the first step toward making OpenRouter a full worker provider. It ships with the default-on `openrouter_weekly_budget` flag and must be active before OpenRouter receives a share of automatic work.

- **Spend.** The engine sums `reported_cost_nanos` in `run_provider_requests` for every OpenRouter run active during the current local week. The week is Monday 00:00 to the next Monday 00:00, resolved with the offset in force at each boundary so daylight-saving weeks are 167 or 169 hours. Rows have no timestamp and are replaced whole, so a run crossing a boundary counts in both weeks; that errs on the safe side and needs no migration. In-flight runs count because their rows are refreshed while they run. The figure is labelled OpenRouter-reported usage and excludes the 5.5% card-purchase fee.
- **Limit.** Whole US dollars in `metadata['openrouter_weekly_budget_usd']`, default **$10**; `0` blocks every new OpenRouter launch, including an explicit pin. An unreadable setting or a database error fails closed with a clear reason. The flag is an emergency off switch: off releases budget-owned waits immediately but keeps spend visible.
- **Missing cost.** An OpenRouter run recorded as never reaching its provider counts as `$0`; OpenRouter ACP start failures join that set without changing Bedrock accounting. Successful responses marked `uncosted`, or runs with tokens but no request rows, are priced at the dearest approved endpoint (`cohere/fp8`: $0.10/M input, $0.0025/M cache read, $0.375/M output) and reported as estimated. A finished run with neither request rows nor tokens, and not known to have failed before reaching a provider, is charged a fixed **$0.50** reservation in one named constant. Missing cost alone never fails the budget closed.
- **Why $0.50.** The only two measured trial runs, both on 2026-12-29, were:

  | Run                        | Input   | Cache read | Output  | Charged |
  | -------------------------- | ------- | ---------- | ------- | ------- |
  | Small task                 | 66,249  | 635,392    | 7,980   | $0.007  |
  | Medium task, about 2 hours | 644,115 | 95,131,264 | 151,815 | $0.36   |

  $0.50 is about 1.4 times the dearer run, so normal small-task use should not reach $10 while about 27 runs as expensive as the dearer one would. Two runs is a thin sample; the reservation stays isolated for recalibration.

- **Gate and release.** The `openrouter_budget` wait applies to every launch path, pins included, independently of Bedrock and of the one-worker OpenRouter concurrency limit. Waiting work wakes when the week resets, the limit is raised, or the flag is turned off. Running work is never stopped, so spend can pass the limit by whatever in-flight workers use.
- **Surfaces.** `bossctl dispatch openrouter-budget [--set <USD>]` shows spend, limit, reset time and the estimated portion; changes are audit-logged as `openrouter_weekly_budget_changed`. Live conditions emit `openrouter_budget_near_limit` at 90% and `openrouter_budget_held` at the limit or while failing closed.

### Testing without the key

- **Mock & plugin tests (PR 2):** `mock_openrouter_chat.py` serves loopback chat-completions streams, rejects any request lacking the pinned model or privacy/fallback invariants (`zdr: true`, `data_collection: "deny"`, non-empty `only`, `allow_fallbacks: true`, and `order` matching `only` when present), and simulates every failure row (pre-stream and in-stream) plus missing `usage`. Exact host lists are asserted by the contract and dispatch tests against the driver-written policy. Bun tests verify policy refusals, key deletion/scrubbing, error markers and sidecar rows.
- **Contract test (PR 2):** drives the real opencode binary against the mock for root, subagent, compaction, small-model and structured-output calls, asserts `@openrouter/ai-sdk-provider` is selected, checks two-turn tool-call reasoning replay, and checks token sums (including whether output excludes reasoning tokens).
- **Engine tests (PR 3):** registry launch-scope agreement with `restricted_posture_driver_gate` on and off; allocation test pinning two tasks to `openrouter` (one runs, one waits, Bedrock untouched); a case for the new wait reason; hold-visibility and credential-probe tests.
- **Settings, persistence and dispatch tests (PR 4):** `APIKeyStoreTests.swift` isolation across all three accounts; before/after Settings screenshots via `--capture-openrouter-state`; `run_provider_requests` unit/idempotency/migration tests and `run_cost_persistence.rs`; an `openrouter` case in the existing production-dispatch test (`engine/core/tests/opencode_dispatch.rs`) that runs real opencode against the mock and checks the recorded rows and the canary key.
- **Bedrock** keeps its existing tests unchanged through PR 1.

### Live check, opt-in, run by the repo owner

No script is shipped. After PR 4 merges, the owner enters a dedicated key in Settings, confirms account privacy is **"ZDR only"** with prompt logging off, and runs these short checks (a few cents total; never run by workers or CI):

1. `curl -H "Authorization: Bearer $(cat ~/Library/Application\ Support/Boss/openrouter-api-key)" https://openrouter.ai/api/v1/key` — confirm valid, paid tier, readable `usage`.
2. Send one small `POST /api/v1/chat/completions` with `deepseek/deepseek-v4.1-flash-1214`, `stream: true`, and the exact `provider` policy above — confirm HTTP 200, serving provider on the approved list, and `usage.cost` on the final chunk.
3. Repeat once per approved endpoint (`only: ["<slug>"]`) with a two-turn tool call — confirm each accepts replayed reasoning and reports cached tokens on turn 2.
4. Send one request with an unservable `only` list — record the real status and body for "no compliant provider" so the mock and classifier can be updated if needed.
5. Optionally test `max_price` (`prompt: 0.20`, `completion: 0.80`) before deciding whether to add it.
6. Pin one small real coding task to `openrouter` through the app and verify it completes with rows in `work_runs` and `run_provider_requests`.

### Trial acceptance criteria

Because there is no trial share, no control arm and a fixed limit of one worker, the trial runs **5 to 10 hand-picked real coding tasks** pinned to `openrouter` (serially). It answers whether quality is acceptable and what a mergeable PR costs; it **does not** answer how OpenRouter compares to an unpinned control arm or whether 429s disappear with several concurrent workers.

**Bedrock comparator.** Cost per merged PR, review findings and cache-read share are also read for Bedrock, from data Boss already stores. The comparator is the PR families (a task's PR with its revisions) whose first launch was on `bedrock` (`pr_family_outcomes.first_driver = 'bedrock'`) and fell inside the trial window, from the first to the last trial task's first launch. If fewer than five of those families merged, use every Bedrock-first family on record and mark the figures `different window`. Mark them `different task mix` in either case: the trial tasks are hand-picked and Bedrock's are not, so the comparison is indicative only.

Read figures by SQL from `work_runs`, `run_provider_requests` (joined on `run_id`) and `pr_family_outcomes`, plus `boss cost experiment --since … --until …` for review findings and `GET /api/v1/key` for billing verification:

| Measure               | How it is computed                                                                                                                | Pass                                                                                    |
| --------------------- | --------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------- |
| Merge rate            | merged PRs over completed hand-picked tasks                                                                                       | reported; owner judges whether quality is good enough to expand                         |
| First CI pass         | tasks whose first CI run passed                                                                                                   | reported                                                                                |
| Review findings       | `findings/PR` on the `first launch on openrouter` and `first launch on bedrock` lines (no bounds for a `different window` figure) | reported beside Bedrock's, with qualitative review                                      |
| Cost per mergeable PR | cost of all runs on that driver in the families, unmerged included, / merged families                                             | reported, and below Bedrock's figure; OpenRouter's 5.5% fee separate                    |
| Cost completeness     | `(requests - failed - uncosted)` / generations; total vs. `GET /api/v1/key` spend                                                 | at least 98% costed; within 2% of key spend                                             |
| Cache-read share      | `SUM(cache_read_tokens) / SUM(input_tokens + COALESCE(cache_creation_tokens, 0))`, for both drivers                               | at least 80%, Bedrock's reported beside it; a miss prompts checking provider switches   |
| Single-worker 429s    | `throttled / requests` from `run_provider_requests`                                                                               | 1-worker baseline only: multi-worker throttling is not tested and Bedrock has no counts |
| Provider spread       | requests and cost grouped by `serving_provider`                                                                                   | reported; no pass mark                                                                  |
| Safety                | canary leaks, guard bypasses, requests outside the approved list                                                                  | zero                                                                                    |

Stored `input_tokens` already includes cache reads on both drivers, so the share does not add them again. OpenRouter cost is `reported_cost_nanos`. Bedrock cost is list price per run, in USD: `((input_tokens - cache_read_tokens) + 3 * output_tokens + 1.25 * cache_creation_tokens + 0.03 * cache_read_tokens) / 1,000,000`, with missing values as zero and the rates recorded in the [Bedrock trial checks](../bedrock-opencode-trial-manual-checks.md). Do not reuse that document's queries as written: they do not subtract cache reads from `input_tokens`. If stored output tokens leave out reasoning tokens, Bedrock's figure is understated, which only makes the cost bar stricter.

## Possible later work

Left out of the four-PR plan per the repo owner's 2026-12-24 decision, with no plan entries here. A traffic share for small coding tasks and an owner-set worker maximum have since been added; see the [driver traffic reference](../driver-traffic-and-api-key-settings.md#openrouter-traffic-share).

- **Automatic 5% trial share** (`openrouter_deepseek_trial_5pct` route trial, generalised `trial_assignment`, or an eighth share in the traffic split).
- **Token Usage window and CLI cost-report display** of provider-reported cost, the 5.5% card fee, 429 share and serving providers (`provider_reported_cost`).
- **Stored Bedrock comparison counts** (reading Bedrock's `throttle-events.jsonl` into `run_provider_requests` behind `bedrock_request_counts`).
- **Owner-set worker limit above 1** (`openrouter.max_workers` setting or adaptive step-up), needed before the trial can test whether 429s disappear under concurrency.
- **Opt-in live-check script** (`openrouter_live_check.py`), replaced here by the manual steps above.

## Risks / open questions

- **Open owner question (in sibling `.attentions.json`):** confirm the initial five-endpoint provider list before PR 3 hard-codes it.
- **Unobserved "no compliant provider" body.** Classifier errs toward a 30-minute hold; live-check step 4 captures the real body.
- **Regional endpoint slug matching.** Whether `doubleword/fp8` also matches its regional fp8 endpoints is undocumented; all regional fp8 endpoints are ZDR and fp8. Checked in live-check step 3.
- **Driver outside the seven-share split.** `openrouter` is the first driver never in the split; PR 3 tests pinning, holding and the limit explicitly.
- **Reasoning-token accounting.** Mock tests in PR 2 verify whether `usage.jsonl` output tokens exclude reasoning tokens; PR 4 adjusts capture if needed.
- **PR 3 is near the 1,500-line cap (~1,400 lines).** The end-to-end dispatch test sits in PR 4 for that reason. If PR 3 still runs over, trim in this order: the separate 403 message and hold (a 403 then ends the run with OpenRouter's own error), then the 30-minute hold after 402 and no-compliant-provider failures (the run ends with the same message and counts as an ordinary failed run). The 401, 402, 429 and no-compliant-provider messages, the missing-key hold, eligibility and the one-worker limit stay.
- **Key deletion in plugin runtime.** Deletion may not affect child processes; the shared scrub list is the guarantee, verified by the canary test.
- **30-minute wait after fixing a bad key.** Hold clearing on key change was cut for size in PR 3.
- **Bedrock dispatch gap when `restricted_posture_driver_gate` is off.** Closed for `openrouter` only so Bedrock behaviour stays untouched.
- **Prices move and requests carry opencode attribution headers.** Reported cost tracks price drift; headers are left as-is since they do not affect privacy.

## Proposed implementation task breakdown

Breakdown size: 4 entries (4 in-scope, 0 deferred) — Four entries (4 in-scope, 0 deferred), replacing the earlier seven-entry plan per the repo owner's 2026-12-24 decision. Left out of the plan and listed under Possible later work: automatic 5% trial share (hand-pinned tasks only), Token Usage window and CLI cost-report display of cost and 429 figures, stored Bedrock comparison counts, owner-set worker limit above 1, and the live-check script (replaced by short written steps in the doc). To fit PR 4 cleanly under the 40-file and 1,500-line limits, the sidecar parser sits in the existing focused run-cost-capture crate (with types in storage-values) instead of a new crate, openrouter_usage_capture is omitted, and SettingsWindowConfiguratorTests.swift plus settings-doc edits are omitted. The end-to-end dispatch test is in PR 4, as a case in the existing dispatch test, because PR 3 would otherwise pass 1,500 lines once its wait and hold code is counted. Order is strictly 1 -> 2 -> 3 -> 4; PR 3 consumes PR 1's seams and PR 2's plugin contract, and PR 4 consumes PR 2's sidecar format and PR 3's driver slug. Success is measured by completing 5 to 10 hand-picked coding tasks pinned to openrouter (running one at a time) with every row of the revised acceptance table populated from work_runs, run_provider_requests, existing PR-outcome data (including the Bedrock comparator) and GET /api/v1/key — today zero OpenRouter tasks can run and provider-reported cost, serving provider and per-run 429 counts are not recorded at all.

### Make the opencode worker provider-neutral with no change to Bedrock

Refactor only. Split the opencode plugin into a shared module (guards, environment scrubbing, retry policy, usage capture, fetch-wrapper skeleton) and a thin Bedrock part, and give the engine's opencode driver a provider profile whose only value is Bedrock. Move the launcher's two private eligibility checks into one shared launch-scope function, and make the throttle sidecar an explicit property of the Bedrock profile so that only Bedrock runs feed the Bedrock throttle monitor. Bedrock's rendered configuration, environment, sidecars, error classes and tests stay unchanged. This creates the seam for the goal's "through OpenRouter beside Bedrock" without changing Bedrock.

Task kind: project_task

Major deliverables:

1. Shared plugin module plus a Bedrock provider plugin that default-exports only the plugin function, provisioned and bundled together, with the existing plugin and ACP contract tests passing unchanged
2. Provider profile in the opencode driver (slug, model, opencode provider id, plugin file, credential file and variable, endpoint override, error classifier, transcript namespace) with Bedrock as the only profile, and one launch-scope function that the launcher calls
3. Throttle monitor input restricted to runs whose profile declares the throttle sidecar, with a behaviour test that a run without it is neither a throttle source nor counted as executing

Likely changed files:

- `tools/boss/opencode-acp/boss-opencode-shared.mjs`
- `tools/boss/opencode-acp/boss-bedrock-plugin.mjs`
- `tools/boss/opencode-acp/BUILD.bazel`
- `tools/boss/opencode-acp/README.md`
- `tools/boss/opencode-acp/plugin_test.sh`
- `tools/boss/engine/driver/src/opencode.rs`
- `tools/boss/engine/driver/src/opencode/config.rs`
- `tools/boss/engine/driver/src/opencode/home.rs`
- `tools/boss/engine/driver/src/opencode/profile.rs`
- `tools/boss/engine/driver/src/opencode/launch_scope.rs`
- `tools/boss/engine/driver/src/opencode/tests.rs`
- `tools/boss/engine/driver/src/control_verbs.rs`
- `tools/boss/engine/driver/src/registry.rs`
- `tools/boss/engine/driver/BUILD.bazel`
- `tools/boss/engine/app/src/app/acp_workers.rs`
- `tools/boss/engine/core/bundled_binaries.bzl`
- `tools/boss/installer/boss_pkg_payload_contains_engine_binary_test.sh`

Estimated size: ~17 files / ~1400 changed lines

Reasoning: A no-behaviour-change refactor is reviewed with one question (did anything change for Bedrock?), so it stands alone as PR 1. Most changed lines move out of the 509-line Bedrock plugin into the shared module. It must land first because both the OpenRouter plugin and the OpenRouter driver build on these seams, and because the throttle-monitor restriction must exist before any second opencode provider can launch. Delivers "beside Bedrock" from the project goal by keeping Bedrock untouched.

Scope: in-scope

Effort: medium

Dependencies: none

### OpenRouter plugin: enforced privacy and provider policy, error identity and request capture, proven against a local mock

Add the OpenRouter provider plugin on top of the shared module. Its fetch wrapper is the only path a request can take: it attaches the key, allows only chat-completion requests for the pinned model, overwrites provider preferences with the policy read once at load, and refuses anything it cannot verify. It rewrites pre-stream error responses to carry a stable marker for bad key, exhausted credits, throttling and no compliant provider, and appends one row per HTTP response (status, serving provider, reported cost and token counts, never headers, bodies or the key) to openrouter-requests.jsonl. A local mock and a contract test driving the real opencode binary verify that root, subagent, compaction, small-model and structured-output requests all carry the policy. This delivers "Run real coding tasks on DeepSeek V4.1 Flash through OpenRouter" at the wire level without a live key.

Task kind: project_task

Major deliverables:

1. OpenRouter plugin: key read once and removed from the process environment, wire enforcement of the pinned model and approved fp8 zero-data-retention provider policy with fail-closed refusals, and distinct error markers for 401, 402, 429 and no compliant provider
2. Per-response capture sidecar with status, attempt, serving provider, reported cost and token counts, including errors that arrive inside a stream
3. Local OpenRouter mock and tests: plugin unit tests under bun and a contract test through the real opencode binary covering every request kind, reasoning and tool-call replay, and each error case

Likely changed files:

- `tools/boss/opencode-acp/boss-openrouter-plugin.mjs`
- `tools/boss/opencode-acp/boss-opencode-shared.mjs`
- `tools/boss/opencode-acp/mock_openrouter_chat.py`
- `tools/boss/opencode-acp/openrouter_plugin_test.mjs`
- `tools/boss/opencode-acp/openrouter_plugin_test.sh`
- `tools/boss/opencode-acp/openrouter_contract_test.py`
- `tools/boss/opencode-acp/BUILD.bazel`
- `tools/boss/opencode-acp/README.md`

Estimated size: ~8 files / ~1400 changed lines

Reasoning: The privacy and provider-list guarantee lives here, so it is reviewed alone with its tests as PR 2 before any engine code can launch it. It depends on the shared module from the refactor (and shares boss-opencode-shared.mjs, BUILD.bazel and README.md with it). It fixes the sidecar format and error markers that the driver and recording PRs consume, forcing it ahead of both. Delivers "through OpenRouter" from the project goal at the wire level.

Scope: in-scope

Effort: medium

Dependencies: Make the opencode worker provider-neutral with no change to Bedrock

### OpenRouter driver: second opencode profile, key handling, fixed one-worker limit, shared eligibility and distinct failure handling

Register a second opencode profile under the slug openrouter with the pinned model row for deepseek/deepseek-v4.1-flash-1214 and its approved endpoints, the rendered opencode configuration and policy file, the per-run 0600 key file exported under BOSS_OPENROUTER_API_KEY, and the key reader with its BOSS_OPENROUTER_KEY_FILE test override. Dispatch consults the shared launch-scope function unconditionally for openrouter, and a fixed one-worker limit is enforced at the at-limit check, overflow and wait for headroom so pinned tasks run strictly one at a time. The failure classes get their messages and a 30-minute driver hold via the existing provider-limit requeue without counting a task failure. openrouter_opencode_acp (default on) refuses every OpenRouter launch when off. The openrouter_concurrency wait is handled wherever Bedrock's is, and holds appear in the availability view and health issues although openrouter has no traffic share. A key-file probe clears the missing-key hold. This delivers "Run real coding tasks on DeepSeek V4.1 Flash through OpenRouter beside Bedrock" inside the engine.

Task kind: project_task

Major deliverables:

1. openrouter driver registered from a provider profile and a one-row model table for deepseek/deepseek-v4.1-flash-1214, with rendered configuration, policy file, 0600 key file, env scrubbing, chat-view redaction, teardown, pricing-coverage entry, and the openrouter_opencode_acp kill switch
2. Dispatch rules for the slug: eligibility decided by the shared launch-scope function with the restricted-posture gate both on and off, and a fixed limit of one running worker with its own openrouter_concurrency wait reason, handled in the claim, rollback, hold-clearing, queued-wait and status paths, with a test through allocation that a second pinned task waits and Bedrock's state is untouched
3. Failure and hold handling: a clear message for each of 401, 402, 429 and no compliant provider, a 30-minute driver hold via provider-limit requeue without counting a task failure, holds shown in the availability view and health issues with OpenRouter wording, and a key-file probe that clears the missing-key hold

Likely changed files:

- `tools/boss/engine/driver/src/opencode.rs`
- `tools/boss/engine/driver/src/opencode/config.rs`
- `tools/boss/engine/driver/src/opencode/home.rs`
- `tools/boss/engine/driver/src/opencode/profile.rs`
- `tools/boss/engine/driver/src/opencode/openrouter_models.rs`
- `tools/boss/engine/driver/src/opencode/launch_scope.rs`
- `tools/boss/engine/driver/src/opencode/tests.rs`
- `tools/boss/engine/driver/src/openrouter_credentials.rs`
- `tools/boss/engine/driver/src/lib.rs`
- `tools/boss/engine/driver/src/registry.rs`
- `tools/boss/engine/driver/src/provider_limit.rs`
- `tools/boss/engine/driver/src/launch_eligibility_tests.rs`
- `tools/boss/engine/driver/src/test_support/openrouter.rs`
- `tools/boss/engine/driver/BUILD.bazel`
- `tools/boss/protocol/src/types/driver_split.rs`
- `tools/boss/engine/feature-flags/src/flags/openrouter_opencode_acp.rs`
- `tools/boss/engine/storage-values/src/dispatch_wait.rs`
- `tools/boss/engine/core/src/grok_quota_refresh.rs`
- `tools/boss/engine/core/src/transient_recovery/provider_requeue.rs`
- `tools/boss/engine/core/src/host_registry.rs`
- `tools/boss/engine/work-db/src/driver/driver_credentials.rs`
- `tools/boss/engine/work-db/src/driver/driver_exhaustion.rs`
- `tools/boss/engine/work-db/src/driver/driver_exhaustion_tests.rs`
- `tools/boss/engine/work-db/src/openrouter_concurrency.rs`
- `tools/boss/engine/work-db/src/kiro_concurrency.rs`
- `tools/boss/engine/work-db/src/driver/driver_allocation.rs`
- `tools/boss/engine/work-db/src/driver/driver_allocation/dispatch.rs`
- `tools/boss/engine/work-db/src/driver/driver_allocation/openrouter_limit_tests.rs`
- `tools/boss/engine/work-db/src/queued_wait.rs`
- `tools/boss/engine/work-db/src/dispatch/dispatch_claim.rs`
- `tools/boss/engine/work-db/src/dispatch/execution.rs`
- `tools/boss/engine/work-db/src/status_reason.rs`
- `tools/boss/engine/work-db/src/tests/queued_wait_tests.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/app/src/app/driver_availability.rs`
- `tools/boss/engine/cost-pricing/tests/configured_models.rs`

Estimated size: ~36 files / ~1400 changed lines

Reasoning: The driver is one capability (a launchable, safe OpenRouter worker) and must follow the refactor (shares driver opencode files, registry.rs and BUILD.bazel) and the plugin (consumes its markers, policy file and mock). The fixed one-worker limit belongs here because this entry makes hand-pinned tasks launchable; there is no later trial-traffic entry. Estimate is near the 1,500-line cap, so the end-to-end dispatch test is in PR 4. If implementation still runs over, trim in this order: the separate 403 message and hold, then the 30-minute hold after 402 and no-compliant-provider failures (the run ends with the same message and counts as an ordinary failed run). The 401, 402, 429 and no-compliant-provider messages, the missing-key hold, eligibility and the one-worker limit stay. Delivers "Run real coding tasks on DeepSeek V4.1 Flash through OpenRouter beside Bedrock" from the project goal.

Scope: in-scope

Effort: large

Dependencies: Make the opencode worker provider-neutral with no change to Bedrock, OpenRouter plugin: enforced privacy and provider policy, error identity and request capture, proven against a local mock

### OpenRouter key in Settings and per-run recording of tokens, cost, serving provider and request counts

Finish the four-PR trial by adding the OpenRouter key field in Settings and persisting per-run OpenRouter telemetry. APIKeyStore gains a third account with explicit three-way branches so no account can fall through to another's file, and Settings gains an OpenRouter section mirroring Amazon Bedrock's, with a capture flag so the PR carries before and after screenshots. On the engine side, OpenRouter runs persist their four token classes through the existing usage sidecar (with gross-input handling for openrouter) and their per-response aggregates (requests, throttled, failed, uncosted, tokens and provider-reported cost in nanodollars, keyed by run and serving provider) in a new run_provider_requests table read from openrouter-requests.jsonl before home teardown. An openrouter case in the existing production-dispatch test runs real dispatch and the real opencode binary against the mock, checks the recorded rows and searches for a leaked canary key. No Token Usage window, CLI cost-report or Bedrock comparison-count changes are included. This delivers the credential entry and recorded data behind "compare quality, cost and throttling".

Task kind: project_task

Major deliverables:

1. OpenRouter account in APIKeyStore with its own 0600 file, override env var and explicit per-account branches, plus an OpenRouter section in Settings to save, replace and clear the key (presence only), isolation tests and the Settings capture flag for before and after screenshots
2. Per-run token capture for the openrouter slug (gross-input handling in classify.rs and gating decoupled from bedrock_usage_capture so turning Bedrock capture off does not drop OpenRouter runs)
3. run_provider_requests table (migration registry entry and migration module) populated idempotently from openrouter-requests.jsonl via a module in the existing focused run-cost-capture crate (types in storage-values) wired at run_cost_adapter.rs, with unit and persistence tests and an openrouter case in the existing production-dispatch test (real opencode against the mock, recorded rows and canary key checked)

Likely changed files:

- `tools/boss/app-macos/Sources/Settings/APIKeyStore.swift`
- `tools/boss/app-macos/Sources/Settings/SettingsView.swift`
- `tools/boss/app-macos/Sources/Settings/OpenRouterSettingsSection.swift`
- `tools/boss/app-macos/Sources/BossSettingsCapture.swift`
- `tools/boss/app-macos/Tests/BossTests/APIKeyStoreTests.swift`
- `tools/boss/app-macos/BUILD.bazel`
- `tools/boss/engine/storage-values/src/provider_requests.rs`
- `tools/boss/engine/storage-values/src/lib.rs`
- `tools/boss/engine/run-cost-capture/src/openrouter_requests.rs`
- `tools/boss/engine/run-cost-capture/src/run_cost.rs`
- `tools/boss/engine/run-cost-capture/src/lib.rs`
- `tools/boss/engine/core/src/run_cost_adapter.rs`
- `tools/boss/engine/usage-report/src/classify.rs`
- `tools/boss/engine/work-db/src/schema_migration_registry.rs`
- `tools/boss/engine/work-db/src/schema_provider_requests.rs`
- `tools/boss/engine/work-db/src/run_provider_requests.rs`
- `tools/boss/engine/work-db/src/tests/run_provider_requests_tests.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/core/tests/run_cost_persistence.rs`
- `tools/boss/engine/core/tests/opencode_dispatch.rs`
- `tools/boss/engine/core/tests/opencode_dispatch/assertions.rs`
- `tools/boss/engine/core/BUILD.bazel`

Estimated size: ~22 files / ~1350 changed lines

Reasoning: Combines the Settings key section (~6 files, ~260 lines), OpenRouter per-run recording (~13 files, ~940 lines) and the end-to-end dispatch test (~3 files, ~150 lines, moved from PR 3 to keep it under 1,500 lines) into PR 4 to honour the repo owner's four-PR decision. To stay comfortably inside the 40-file and 1,500-line limits, the sidecar parser lives in the existing focused run-cost-capture crate (types in storage-values) rather than a new crate, saving 6 manifest/lockfile/BUILD files, no separate openrouter_usage_capture flag is added (openrouter_opencode_acp already gates launches), and SettingsWindowConfiguratorTests.swift plus settings-doc edits are omitted. Depends on the plugin for the openrouter-requests.jsonl format and on the driver for the openrouter slug (sharing tools/boss/engine/work-db/src/lib.rs with PR 3). Delivers the key entry and data recording for "compare quality, cost and throttling" from the project goal.

Scope: in-scope

Effort: large

Dependencies: OpenRouter driver: second opencode profile, key handling, fixed one-worker limit, shared eligibility and distinct failure handling, OpenRouter plugin: enforced privacy and provider policy, error identity and request capture, proven against a local mock
