# OpenRouter trial: DeepSeek V4.1 Flash workers on the opencode driver

Boss's metered opencode workers reach one provider, Amazon Bedrock, and AWS throttles it well below the account's token quota, so few of those workers can run at once. This design adds OpenRouter beside Bedrock for the same worker, pinned to DeepSeek V4.1 Flash of December 14 2026, with zero-data-retention routing enforced on every request and a trial that is off by default. The repo owner gets real coding tasks run on that model, with recorded cost per mergeable PR, review findings, cache-read share and 429 share to set against Bedrock.

## Scope vs. the ask

1. **What was asked** — the project goal, verbatim: "Run real coding tasks on DeepSeek V4.1 Flash through OpenRouter beside Bedrock, and compare quality, cost and throttling". The trial was requested and approved by the repo owner on 2026-12-24. It has to answer three questions: is the work good enough, what does a mergeable PR really cost, and do 429s go away.

2. **What this design solves** — all of it, as a trial. A second driver, `openrouter`, reuses the opencode worker, the ACP transport, the chat view and transcripts, the guards, home retention and the dispatch path. The model, the privacy restriction and the approved provider list are enforced on the wire. A separate key is entered in the app's Settings. Tokens, provider-reported cost, serving provider and request counts are recorded per run and shown in the app's Token Usage window. At most one OpenRouter worker runs from the first launch on. A trial share and an owner-set worker limit then start the comparison, and an acceptance table says what "good enough" means. Bedrock is not replaced, renamed or changed.

3. **Scope changes** — four, for the repo owner to approve or reject.

   - **Decision S1 (narrowing): "its own traffic share" is a route-trial flag, not an eighth share in the traffic split.** The ask says OpenRouter gets "its own traffic share", off by default. This design delivers that as a dedicated trial flag that sends 5% of new implementation and revision families to OpenRouter, plus task pins for hand-picked tasks. It does not add an eighth slider to the traffic split or traffic controls to Settings. Reason: the split is seven named shares in fixed-size arrays on both sides of the protocol, and an eighth share changes the stored split and the Settings screen for every driver (see [Alternatives considered](#alternatives-considered)). Rejecting S1 means an eighth share is built before the trial starts. That work is not in this plan. It touches the seven named shares in the protocol, the router, `bossctl` and the app's traffic controls, about 30 files, and it would need a breakdown of its own. If the trial passes, making OpenRouter an ordinary share with a slider is a separate project.
   - **Decision S2 (addition): Bedrock runs also get per-run request and 429 counts.** The ask says to count OpenRouter 429s and requests separately from Bedrock. Today Bedrock's 429 telemetry feeds a live concurrency monitor and is not stored per run, so there is nothing to compare OpenRouter's 429 share against. This design stores the same two counts for Bedrock runs, read-only, from the sidecar Bedrock already writes. Bedrock's worker behaviour and step-up state do not change. Rejecting S2 leaves the 429 comparison to be read by hand from live telemetry.
   - **Decision S3 (narrowing): the worker limit starts at 1 and is raised by the repo owner, with no automatic step-up.** "Starting concurrency 1" can be read as the start of an automatic step-up like Bedrock's. This design gives OpenRouter a limit of 1 that is fixed in code from the moment the driver can launch, and then an owner-set limit from 1 to 8. The owner-set limit is an engine setting: one line in the engine's settings file, applied at the next engine start. There is no command and no Settings control for it. Reason: Bedrock's step-up rule is tuned to AWS's throttling, and the trial exists to find out what OpenRouter's throttling looks like before any rule is written for it. Rejecting S3 adds an adaptive limiter with its own state to the trial-traffic entry.
   - **Decision S4 (cost): seven PRs, not the 2 to 4 first expected.** The work is about 8,300 changed lines over about 120 files, and a feature PR in this repository is limited to 1,500 lines, so six PRs is the floor however the work is packed. The seventh exists because two pieces do not pack with anything else: the refactor that must change nothing for Bedrock, and the Swift work. Three things were already cut to get here: the after-trial entry for an ordinary traffic share, a new engine request and `bossctl` command for the worker limit, and a hold that clears as soon as a new key is entered. Four PRs cannot be reached inside the size limit without removing things the ask names. A four-PR plan would be the refactor, the plugin, the driver, and one PR with the Settings key section and the recording. The owner would give up the trial share (pinned tasks only, so no comparison group and no traffic share of its own), the cost and 429 figures in the Token Usage window (which the product rule for new cost figures requires), Bedrock's comparison counts (Decision S2) and the live-check script (written steps in its place). Even then the fourth PR sits at the size limit and mixes Swift with engine recording. Rejecting S4 means the plan is re-cut that way.

4. **Not delivered** —

   - Rate-limit notices in the chat view for OpenRouter runs. The existing notice text names Bedrock; OpenRouter runs show terminal errors only.
   - A 429-share history chart. The Token Usage window shows totals for the selected period; there is no time series.
   - An automatic trial readout or pause. Cost, card fee, cost completeness, 429 share and provider spread are read in the Token Usage window. Merge rate, first CI pass, review findings and the division of cost by merged PRs are worked out by hand from queries in the operations document, as for the Bedrock trial.
   - A command or a Settings control for the worker limit, and a change of limit without an engine restart (Decision S3).
   - A hold that clears as soon as a new key is entered. After a rejected key the driver is held for 30 minutes like every other hold.
   - An ordinary traffic share with a slider (Decision S1).
   - Everything the ask puts out of scope: other models, moving Bedrock's model to OpenRouter, reviews and other non-coding worker kinds, remote hosts, automatic traffic changes.

Success is measured by one thing that is not true today: at least 20 families of real coding work whose implementation and revision runs all ran on DeepSeek V4.1 Flash through OpenRouter, with every row of the [acceptance table](#trial-acceptance-criteria) filled from recorded data. Today that count is zero and three of the rows (provider-reported cost, serving provider, per-run 429 share) cannot be recorded at all.

## Design context

- **Date:** 2026-12-24
- **Status:** proposed
- **Scope:** Boss engine (opencode driver, dispatch, cost recording and reports), the opencode plugin, the macOS app's Settings and Token Usage window
- **Source baseline:** `spinyfin/mono` `5789acec` on `main`
- **External sources, read on 2026-12-24:** opencode `v1.19.6` source at its release tag (commit `f4e363c`), `@openrouter/ai-sdk-provider` `2.9.0` (the version that opencode release bundles), OpenRouter's public documentation and its unauthenticated model-endpoint and zero-data-retention listings
- **Related designs:** [opencode on Amazon Bedrock as a Boss driver over ACP](opencode-on-amazon-bedrock-as-a-boss-driver-over-acp-replacing-the-codex-based-bedrock-driver.md)
- **Related operations docs:** [driver traffic and API key settings](../driver-traffic-and-api-key-settings.md), [Bedrock opencode trial manual checks](../bedrock-opencode-trial-manual-checks.md)

## Verdict

Feasible with the pinned opencode binary and no patch to it. The dated model exists on OpenRouter and 62 of its 69 endpoints are listed as zero data retention, so the privacy restriction and an fp8-only provider list can both be met today.

Four findings shape the design:

- **opencode does not pass provider preferences on every call.** Model options reach ordinary session calls, but the structured-output path sends none. The restriction is therefore enforced in the plugin's fetch wrapper, which every request passes through, and not in opencode's configuration.
- **opencode discards the cost and the serving provider that OpenRouter returns.** The fetch wrapper reads them from the response stream and writes them to a sidecar.
- **Any second opencode provider would feed Bedrock's throttle monitor today.** The monitor takes every opencode run as a source. That is closed before the new driver can launch.
- **The request flag `zdr: true` is not sufficient alone.** On a self-serve account it still admits endpoints with safety retention unless the account's privacy setting is "ZDR only". That setting is an owner action checked by the live check.

The trial validates a configuration chosen in advance; it does not choose among providers or models. It ships inert: nothing is sent to OpenRouter until the repo owner enters a key and turns the trial flag on.

## Goals

- Run standard coding workers on `deepseek/deepseek-v4.1-flash-1214` through OpenRouter, on the existing opencode worker and dispatch path.
- Guarantee on the wire that every request carries `zdr: true` and `data_collection: "deny"` and can be served only by an approved fp8 endpoint, and that a request which cannot meet this fails.
- Keep the key out of logs, transcripts, sidecars and every command the worker runs.
- Record input, cache read, cache write and output tokens, the cost OpenRouter reports, the serving provider, and request and 429 counts, per run.
- Show the provider-reported cost, the card fee, the 429 share and the serving providers in the app's Token Usage window.
- Never run more OpenRouter workers than the limit, which is one from the first launch until the owner raises it.
- Keep Bedrock's behaviour, limits and step-up state exactly as they are.
- Decide worker-kind and host eligibility in one place that both dispatch and the launcher use.
- Give bad key, exhausted credits, throttling and no compliant provider each its own message and handling.
- Make a later second OpenRouter model one new table row.

## Non-goals

- A model marketplace, a model picker, or per-task model choice.
- An eighth traffic share, traffic sliders or a worker-limit control in Settings (Decisions S1 and S3).
- Automatic step-up or step-down of the OpenRouter worker limit (Decision S3).
- Any routing logic of Boss's own on top of OpenRouter's: no provider health tracking, no retry across providers, no price optimisation.
- Remote hosts, review workers, and any worker kind other than the standard one.
- Changing Bedrock: its model, plugin behaviour, credentials, throttle monitor, limits, trial or Settings section.

## What exists today

All paths are under `tools/boss`.

| Area                 | Today                                                                                                                                                                                                                                                                                        | Consequence for a second provider                                                                                                                                          |
| -------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Driver type          | `engine/driver/src/opencode.rs` has one type, `OpencodeBedrockDriver`, with the slug, the transcript namespace `"bedrock"` and the per-run credential file `bedrock-token` written in place.                                                                                                 | Needs a provider parameter. Precedent: `CodexDriver::new(CodexProvider::…)` and `AgyDriver::new(AgyQuotaGroup::…)` register one type under two slugs.                      |
| Configuration        | `engine/driver/src/opencode/config.rs` hard-codes the model, `enabled_providers: ["amazon-bedrock"]`, the region and `AWS_BEARER_TOKEN_BEDROCK`.                                                                                                                                             | Becomes data on the profile.                                                                                                                                               |
| Launcher eligibility | `permissions_in` in the same file refuses remote hosts and any worker kind other than `WorkerKind::Standard`, with two private checks.                                                                                                                                                       | Dispatch has a separate rule (next row).                                                                                                                                   |
| Dispatch eligibility | `KindRequirements::for_kind` in `engine/driver/src/lib.rs` requires `Capability::RestrictedWorkerPostures` for non-standard worker kinds only while the flag `restricted_posture_driver_gate` is on.                                                                                         | With that flag off, dispatch can allocate a worker kind the launcher refuses. The two rules are kept in step by a test, `launch_eligibility_tests.rs`, not by shared code. |
| Plugin               | `opencode-acp/boss-bedrock-plugin.mjs`, 509 lines. Guards, environment scrubbing, retry and usage capture are provider-neutral. About 60 to 90 lines are AWS-specific: the error-type header, the auth sentinel, the bearer token, the request-id field.                                     | Most of it is needed unchanged by a second provider.                                                                                                                       |
| Throttle monitor     | `throttle_sources()` and `throttle_executing()` in `engine/app/src/app/acp_workers.rs` take every live worker whose launch has a throttle sidecar path, and `AcpWorkerLaunch::throttle_events_path()` returns one for every opencode run. All of them feed the one `BedrockThrottleMonitor`. | A second opencode provider's runs would count as executing Bedrock workers, and its 429s as Bedrock's.                                                                     |
| Concurrency          | `enforce_concurrency_limit` in `engine/work-db/src/driver/driver_allocation.rs` matches `kiro` and `bedrock` and returns "no limit" for any other slug.                                                                                                                                      | A new slug has no limit unless one is added.                                                                                                                               |
| Trials               | A route trial is a flag file exporting a `RouteTrialSpec`. `trial_assignment` is hard-wired to the Bedrock flag and the Bedrock trial, and the candidate must be in a list built only from the seven traffic-split drivers. One trial runs at a time.                                        | Needs generalising before a second trial can exist.                                                                                                                        |
| Cost                 | `work_runs` holds token columns. Dollars are derived at read time by `RateTableUsdEstimator` in `engine/cost-pricing`, whose module doc says "Version-specific API-equivalent estimates, never billing truth".                                                                               | No place for a provider-reported cost or a serving provider.                                                                                                               |
| Key storage          | `app-macos/Sources/Settings/APIKeyStore.swift` writes a 0600 file in a 0700 folder. Its account handling is a two-way branch, Bedrock or not.                                                                                                                                                | A third account would silently use the Anthropic key's file.                                                                                                               |
| Unknown slugs        | There is no driver enum. Most `match` sites over slugs have a default arm.                                                                                                                                                                                                                   | A new slug fails silently at sites that are not updated; they are listed in the driver entry.                                                                              |

## What the pinned opencode does with OpenRouter

Verified in the opencode `v1.19.6` source and in `@openrouter/ai-sdk-provider` `2.9.0`, not from memory.

- **Provider id and SDK.** The provider id is `openrouter`. opencode picks the SDK for a model defined in configuration from the model's or provider's `npm` field and falls back to the models catalogue, then to a generic OpenAI-compatible SDK. Boss launches opencode with the catalogue fetch disabled, so the configuration must name `@openrouter/ai-sdk-provider` and define the model in full. A contract test asserts which SDK was used, because the generic fallback would work and silently lose reasoning replay and usage details.
- **One HTTP path.** A plugin's `auth.loader` may return a `fetch` function, and opencode then uses it for every request to that provider. The loader runs only if a stored auth entry exists for the provider, which the Bedrock plugin already arranges with a sentinel entry; the OpenRouter plugin does the same.
- **Provider preferences.** The SDK copies the model's options into the top level of the request body, so `provider: {...}` set as a model option reaches ordinary session calls: root, subagent, compaction and small-model. The structured-output path in `src/agent/agent.ts` passes no model options, so a request from it carries no preferences. This is why the restriction cannot live in configuration.
- **Session header.** For every provider other than its own, opencode sends `X-Session-Id` with the session id. OpenRouter uses that header as the key for provider stickiness. A subagent has its own session id.
- **Reasoning and tool-call replay.** The SDK replays `reasoning` and `reasoning_details` on assistant messages. For a model whose id contains "deepseek", opencode adds an empty reasoning part to assistant messages that lack one. Whether each approved provider accepts that replay is a live-check item.
- **Caching.** opencode adds explicit cache markers only for Anthropic models. DeepSeek through OpenRouter relies on implicit prefix caching, which all 69 endpoints for this model support. None of them lists a cache-write price, so cache-write tokens are expected to be zero.
- **Usage.** opencode computes a step's cost from its own price table and does not carry OpenRouter's `usage.cost` or the top-level `provider` field of the response into its events. Token classes do arrive: input is reported with cached tokens removed, output with reasoning tokens removed. Whether the output figure Boss records includes reasoning tokens is asserted in a mock test, since reasoning tokens are billed as output.
- **Retry.** opencode retries 5xx and rate-limit responses up to five times with backoff and honours `retry-after`. It does not retry a plain 401 or 402.
- **Headers.** opencode adds `HTTP-Referer: https://opencode.ai/` and `X-Title: opencode`. Requests are therefore attributed to opencode, not to Boss, in OpenRouter's app listing. They are left as they are.
- **Plugin loading.** opencode imports a `file://` plugin in place, so a sibling module can be imported by relative path. It treats every export of a listed plugin file as a plugin function, so the shared module is not listed and each provider plugin has only a default export.

## What OpenRouter does by default

From OpenRouter's documentation, read before adding anything of our own.

- **Routing.** Requests are spread across the providers that can serve the model, weighted by price, throughput, latency, rate limits and reliability. A provider with far worse errors or 429s gets no traffic until it recovers.
- **Fallback.** `allow_fallbacks` defaults to true. If a provider fails or returns 429 before the response starts, OpenRouter retries on another provider from those left. With `only` set, fallback stays inside that list. Once part of an answer has been sent, there is no failover.
- **Stickiness.** Follow-up requests in a conversation stay with the same provider while its prompt cache is warm, for up to 60 minutes of inactivity. This is automatic for implicit caching. It is switched off when the request sets a manual `provider.order`.
- **Privacy.** `data_collection` defaults to "allow". `zdr: true` restricts routing to zero-data-retention endpoints, but endpoints with safety retention stay eligible unless the account's privacy setting or a guardrail says "ZDR only". If nothing satisfies the restrictions the request fails; OpenRouter does not relax them.
- **Usage.** The final stream chunk always carries usage, including `cost` in credits (US dollars) and cached-token counts. Each chunk names the serving provider.
- **Fee.** Provider prices are passed through without markup. A 5.5% fee, minimum $0.80, is added on top of card credit purchases. The reported `cost` therefore excludes it.

The conclusion: OpenRouter already does what the ask wants for provider choice. It stays on one provider while the cache is warm and moves on throttling or failure. Boss adds a list and restrictions, and no switching logic. In particular Boss must not send `provider.order`, which would turn stickiness off.

## Alternatives considered

### Traffic: an eighth share in the traffic split

Add `openrouter` as an eighth named share beside the seven, default 0%, with its slider in Settings.

**Rejected for the trial.** The split is not a list. `DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER` in `protocol/src/types/driver_split.rs` is `[&'static str; 7]`, the shares are seven named fields in Rust and in Swift (`DriverTrafficSplit.swift`, `DriverTrafficLevels.swift`, the generated `DriverRoutingLabels.swift`), and `bossctl`, the traffic levels and the stored split follow the same shape. An eighth share touches all of them and rewrites the stored split that every driver's allocation reads. The Bedrock design made the same call and listed "an eighth traffic-split bucket" as a non-goal. A route trial gives a share that is off by default, keyed to a flag, with assignment and arms already recorded per family, in one new flag file. The check on this rejection: no entry's file list contains any of the Swift traffic files. Nothing in this plan builds the eighth share; if the trial passes it is a project of its own.

### Traffic: pins only, no trial share

Run the trial only on tasks the owner pins to the driver.

**Rejected as the only mechanism, kept as the first stage.** Pins give no control arm, so "is the work good enough" would be judged against nothing, and hand-picked tasks are easier than the ordinary mix. Pins are still how the first real task runs before the flag goes on.

### Where the privacy restriction is enforced: opencode configuration only

Set `provider: {zdr: true, …}` as model options in the rendered opencode configuration.

**Rejected.** The structured-output path sends no model options (see above), so at least one kind of request would leave without the restriction. A rule that is true of the configuration and false of the wire is the failure the requirement names. The check: the mock rejects any request whose body lacks the exact policy, and the contract test drives every request kind through the real binary.

### Plugin structure: two complete plugins

Copy the Bedrock plugin and change the provider-specific parts.

**Rejected.** Roughly 420 to 450 of the 509 lines are provider-neutral and are the security-critical part: the guard runner, the tool environment scrubbing and the usage capture. Two copies must be patched together for ever, and the tests would have to be duplicated to prove they agree. A shared module plus two thin provider files is the smaller result: about 430 shared lines, about 90 for Bedrock and about 250 for OpenRouter, against about 760 for two full copies. The cost is one mechanical PR, with Bedrock's behaviour pinned by its unchanged tests.

### Cost: a static price table only

Add a row for the model to `engine/cost-pricing` and derive dollars from tokens as for every other model.

**Rejected as the source of cost.** The five approved endpoints charge from $0.051 to $0.10 per million input tokens and from $0.195 to $0.375 per million output tokens, so any single row is wrong by up to a factor of two depending on which provider served the run. OpenRouter returns the actual charge on every response. The static table stays the source for every other model.

### Cost: report output and the operations document only

Print the provider-reported cost, the fee and the 429 share in the command-line cost report, and describe queries for the rest.

**Rejected.** A new cost or usage figure in Boss has to be visible in the app's Token Usage window, never only in command-line or report output; a figure that only the command line shows is one the owner does not see when reading cost. The check: the Token Usage entry's PR carries before and after screenshots of the window from a fixed fixture.

### Cost: store the reported cost in `run_provider_credits`

Reuse the existing per-run provider credit table.

**Rejected.** That module's stated invariant is: "A credit is stored beside the token classes and dollars on a run, never inside them: nothing here converts credits to tokens or dollars". Its unit is a Kiro credit. Putting dollars there breaks the invariant its readers rely on, and it has no place for request counts or a serving provider.

### Worker limit: reuse the short-window pacing override

`bossctl` already has a per-driver cap override for pacing.

**Rejected.** That override is defined over `DRIVER_QUOTA_ORDER`, the list the quota probe cycle and pacing status iterate. Membership means a quota probe and a subscription-window model, which a metered pay-per-token provider does not have; Bedrock is not a member for the same reason and has its own limit in `engine/work-db/src/kiro_concurrency.rs`. OpenRouter follows Bedrock's shape with a much smaller module of its own, and takes its owner-set value from the engine's integer settings.

### Worker limit: a new engine request and a `bossctl` command

Set the limit the way Bedrock's is set: one new engine request, modelled on the Bedrock one, and a `bossctl` command.

**Rejected.** A new engine request is added to about a dozen exhaustive matches and allowlists across the protocol, the client replay, the session queue, read admission and the worker policy, one line each, so it costs about 12 to 15 files for a number the owner changes two or three times in the trial. The engine already has bounded integer settings: a registry in `engine/settings` whose entries carry a default, a minimum and a maximum, are clamped on load and are applied at engine start. One registry entry and one wiring call carry the limit. The cost is that a change needs an engine restart and is made in the settings file. The check: the trial entry's file list contains no protocol request file and no `bossctl` file.

### Worker limit: add it with the trial share

Add the limit in the same entry as the trial flag, since that is when traffic starts.

**Rejected.** The driver entry is what makes a hand-pinned task launchable, and the Settings key entry can merge at any time, so between the driver entry and the trial entry a few pinned tasks could run side by side with no limit. The limit of 1 therefore lands in the driver entry, with a test through allocation, and only the owner-set range is left for the trial entry.

### Worker limit: share Bedrock's adaptive limiter

**Rejected.** The requirement is that neither provider's step-up state affects the other. One limiter with two inputs is exactly that coupling.

## Chosen approach

```mermaid
flowchart LR
    A[Settings: OpenRouter key] -->|0600 file| B[Engine: openrouter driver]
    B -->|per-run home: config, policy file, key file| C[opencode 1.19.6]
    C -->|every request| D[Plugin fetch wrapper]
    D -->|pinned model + provider policy| E[OpenRouter]
    E -->|approved fp8 ZDR endpoints only| F[Provider]
    D -->|one row per response| G[openrouter-requests.jsonl]
    C -->|tokens per step| H[usage.jsonl]
    G --> I[Engine: run_provider_requests]
    H --> J[Engine: work_runs]
    I --> K[Cost report]
    J --> K
    K --> L[App: Token Usage window]
```

### Model and provider table

The engine holds one small table of OpenRouter models, in the driver crate. The trial has one row. A row carries the dated model id, the context and output limits given to opencode, the approved endpoint list and the price ceiling. Adding a model later is a new row plus a driver registration; nothing else in this design is per-model.

The row for the trial:

| Field                    | Value                                                                                        |
| ------------------------ | -------------------------------------------------------------------------------------------- |
| Model id                 | `deepseek/deepseek-v4.1-flash-1214`                                                          |
| opencode model reference | `openrouter/deepseek/deepseek-v4.1-flash-1214`, for both `model` and `small_model`           |
| Context limit            | 1,048,576                                                                                    |
| Output limit             | 128,000, the same as Bedrock's entry and well under the smallest approved endpoint's 393,216 |
| Approved endpoints       | `morph/fp8`, `doubleword/fp8`, `parasail/fp8`, `deepinfra/fp8`, `cohere/fp8`                 |

An undated alias is never accepted: the engine refuses to render a row whose model id does not end in a date suffix, and the plugin refuses any request for a different model.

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

- `only` names exact endpoint slugs, not provider names. A bare provider name would also admit that provider's fast tier, which costs seven to ten times as much.
- `quantizations` is a second guard for the same rule: fp8 only.
- `allow_fallbacks` stays true so that OpenRouter can move a request on throttling or failure. With `only` set, it cannot leave the list.
- There is no `order`, because it disables stickiness, and no `require_parameters`, because two of the five endpoints do not advertise parallel tool calls and would be dropped for no gain.
- A `max_price` ceiling of $0.20 per million input tokens and $0.80 per million output tokens is added only if the live check shows it behaves as documented. Every approved endpoint is at or below half of it.

How the list was chosen, from OpenRouter's endpoint listing for the model on 2026-12-24. An endpoint is approved if it is fp8, is on the zero-data-retention list with no safety retention, has the full context window and at least 393,216 output tokens, supports tool choice and structured outputs, has a flat price with no time-of-day overrides, and charges at most $0.10 per million input tokens.

| Endpoint         | Input, output, cache read ($ per million) | Max output |
| ---------------- | ----------------------------------------- | ---------- |
| `morph/fp8`      | 0.051, 0.195, 0.002                       | 943,718    |
| `doubleword/fp8` | 0.07, 0.32, 0.0049                        | 943,718    |
| `parasail/fp8`   | 0.075, 0.30, 0.0015                       | 943,718    |
| `deepinfra/fp8`  | 0.098, 0.294, 0.0029                      | 393,216    |
| `cohere/fp8`     | 0.10, 0.375, 0.0025                       | 393,216    |

Left out, with the rule each one fails: Pareto Inference (time-of-day price overrides); Featherless and Venice (output limits of 32,768 and 262,144); Tenstorrent (no structured outputs); Particle AI (its endpoint slug has no fp8 variant to name, and its output price is higher); CoreWeave, Krea and Crusoe (two to three times the price); InferenceNet (highest cache-read price, $0.006); every fast-tier endpoint; SiliconFlow, StepFun, StreamLake, Alchemy, Chutes and DeepSeek's own endpoint (not on the zero-data-retention list); and every 4-bit or unlabelled endpoint. The list is data and is re-read from the endpoint listing when the driver entry is implemented, since prices and listings move.

**Invariant, stated at the wire.** No HTTP request leaves the worker for OpenRouter unless it is a `POST` to the chat-completions path, its body is JSON, its `model` is the pinned id, it has no `models` fallback list, and its `provider` field is the policy above. The fetch wrapper overwrites `provider` unconditionally and refuses everything else with an error that says what was refused. It never retries with a weaker policy. The policy is not written in the plugin: the engine renders it from the table row into `openrouter-policy.json` in the run's home, and the plugin reads that file once at load, before any model output exists, and fails to load if it is missing or malformed. opencode's configuration does not repeat the policy, so there is one copy and one mechanism.

**Account setting.** The repo owner sets the OpenRouter account's privacy setting to "ZDR only" and leaves prompt logging off. This closes the safety-retention gap that the request flag leaves open. Today every zero-data-retention endpoint for this model lists no safety retention, so the gap is not live, but the setting is what keeps it closed. OpenRouter's documented exception stays: since 2026-10-27 it screens requests in flight for child sexual abuse material.

### The plugin

The Bedrock plugin is split, with no behaviour change, into:

- `boss-opencode-shared.mjs`: the guard runner and `tool.execute.before` hook, tool and guard environment scrubbing, the retry policy (full jitter, 2 second base, 20 second cap, `Retry-After` aware, six attempts), usage capture to `usage.jsonl`, and the skeleton of the fetch wrapper. It is imported, never listed as a plugin.
- `boss-bedrock-plugin.mjs`: the AWS error-type header, the auth sentinel, the bearer token, and the `throttle-events.jsonl` row.
- `boss-openrouter-plugin.mjs`, new: the key, the wire invariant, error identity and request capture.

The OpenRouter plugin's fetch wrapper does four things.

1. **Key.** It reads the key once at load from `BOSS_OPENROUTER_API_KEY`, a name opencode does not know, then deletes the variable from its own process environment and sets `Authorization` on each request. The name is in the shared scrub list, so tool shells and guards get it empty even if the deletion has no effect in the runtime.
2. **Policy.** It applies the wire invariant above.
3. **Error identity.** For a response that fails before the stream starts, it rewrites the error message to begin with a stable marker, `boss_openrouter_error=<class>`, which the engine's classifier matches. It uses OpenRouter's HTTP status and typed `error.metadata.error_type`, never free text. The classes are in the [failure table](#failures) below.
4. **Capture.** It passes the response stream through untouched and reads a copy. For each HTTP response it appends one row to `openrouter-requests.jsonl`: time, call id, attempt, status, error class, whether an error arrived inside the stream, serving provider, generation id, reported cost, prompt, cached, cache-write, completion and reasoning token counts, and backoff. It never writes headers, bodies or the key. If the copy cannot be parsed, the row is written without a cost and the response is still delivered.

The OpenRouter plugin does not write `throttle-events.jsonl`.

### The driver

`OpencodeBedrockDriver` becomes an opencode driver constructed from a provider profile. The profile holds the driver slug and label, the opencode provider id and SDK package, the model row, the plugin file, the credential file name and variable name, the endpoint override variable (loopback only, for tests), the error classifier, the transcript namespace, and whether the run writes the Bedrock throttle sidecar. Bedrock's profile reproduces today's values exactly, and Bedrock's tests are the proof.

The registry gains `openrouter` beside `bedrock`. For OpenRouter the driver:

- renders an opencode configuration with `enabled_providers: ["openrouter"]`, the SDK package, the full model entry, the same permission block and disabled features as Bedrock, and the OpenRouter plugin;
- writes `openrouter-policy.json` and a per-run key file with mode 0600, exported to opencode as `BOSS_OPENROUTER_API_KEY` by the existing export-from-file directive, so the key is never on a command line;
- registers that key file as the run's launch credential, which is what the chat view and the journal already use to redact a credential;
- unsets inherited `OPENROUTER_*` variables along with the `AWS_*` and `OPENCODE_*` ones;
- removes the key file at teardown, as Bedrock's token file is removed;
- reads the key from `~/Library/Application Support/Boss/openrouter-api-key`, or from the path in `BOSS_OPENROUTER_KEY_FILE` in tests.

A kill switch, `openrouter_opencode_acp`, default on, refuses every OpenRouter launch when off, pins included.

The driver entry also enforces a limit of one running OpenRouter worker; see [Traffic and the worker limit](#traffic-and-the-worker-limit).

Slug sites with a default arm that must gain the new slug, each covered by a behaviour test and not by a list of slugs: gross-input handling in `engine/usage-report/src/classify.rs` (opencode journals store gross input, and a missing arm double-counts cached tokens), the usage record origin in `engine/core/src/run_cost_adapter.rs`, host registry capabilities, the credential probes in `engine/core/src/grok_quota_refresh.rs`, provider requeue, and the transcript and teardown lookups in `engine/completion`. Registering the driver also puts the model id in front of the pricing coverage test in `engine/cost-pricing`, which reads every model a driver can dispatch; the driver entry lists the model there as having no table price, with the reason that it is priced from the provider-reported cost.

### Eligibility in one shared place

OpenRouter workers are eligible exactly where Bedrock opencode workers are: the standard worker kind, on the local host.

One function in the driver crate, `launch_scope`, answers "does the opencode launcher accept this worker kind on this host". The launcher's `permissions_in` calls it in place of its two private checks, with the same outcome and messages for Bedrock. The OpenRouter driver exposes the same function to dispatch through a driver hook that the capability gate consults. For OpenRouter the hook is unconditional: it does not depend on the `restricted_posture_driver_gate` flag. Drivers that do not implement the hook, Bedrock included, behave as today.

**Invariant.** For the slug `openrouter`, the set of worker kinds and hosts that dispatch may allocate equals the set the launcher accepts, and no flag can make the first set larger. The registry-wide agreement test gains an arm for the slug and runs with the restricted-posture flag both on and off.

The same gap exists for Bedrock when that flag is off. Closing it means changing Bedrock's dispatch behaviour, which this trial may not do; it is listed under risks for the owner.

### Credentials

- **App.** Settings gets an OpenRouter section with save, replace and clear, showing only whether a key is present. `APIKeyStore` gains a third account with its own file and its own branches at the three places that today branch on "Bedrock or not", so no account can fall through to another's file. Storage is as for Bedrock: folder 0700, file 0600, atomic write, trimmed, empty rejected.
- **Engine.** A missing or empty key refuses the launch with a driver credential hold, as for Bedrock. The hold's message says to enter the key in Settings; the existing wording, "sign in on the host", is wrong for a pasted key and is made driver-specific.
- **Leak test.** An end-to-end test uses a canary key and searches the whole run home apart from the key file, the transcript, both sidecars, the engine log and the output of a tool shell that prints its environment. The canary must appear nowhere.

### Failures

| Case                  | How it is recognised                                                     | Message                                                                                                                            | What happens                                                                                                                                                      |
| --------------------- | ------------------------------------------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Bad key               | 401, type `authentication`                                               | "OpenRouter rejected the API key (HTTP 401). Enter a valid key in Settings, under OpenRouter. Boss tries again in 30 minutes."     | Not retried. The run ends. The driver is held for 30 minutes.                                                                                                     |
| Credits exhausted     | 402, type `payment_required`, no `Retry-After`                           | "OpenRouter credits are exhausted (HTTP 402). Add credits to the OpenRouter account. Boss tries again in 30 minutes."              | Not retried. The run ends. The driver is held for 30 minutes.                                                                                                     |
| In-flight budget      | 402 with `Retry-After`                                                   | none; retried                                                                                                                      | Treated as throttling: waited out, counted as a request, not as a 429.                                                                                            |
| Throttled             | 429, type `rate_limit_exceeded`, also when it arrives inside a stream    | "OpenRouter rate limited the request (HTTP 429) after 6 retries."                                                                  | Retried by the shared policy unless `X-Should-Retry: false`. Counted. If retries run out, the run ends as rate limited and is requeued within the existing bound. |
| No compliant provider | 503 that is not typed `provider_overloaded`, or 404 for the pinned model | "No approved zero-data-retention provider could serve DeepSeek V4.1 Flash (HTTP 503). Boss did not relax the privacy restriction." | Returned to opencode as a non-retryable error. The run ends. The driver is held for 30 minutes.                                                                   |
| Forbidden             | 403, type `permission_denied`                                            | "OpenRouter refused the request (HTTP 403): key limit, guardrail or moderation."                                                   | Not retried. The run ends. The driver is held for 30 minutes.                                                                                                     |
| Provider trouble      | 502, or 503 typed `provider_overloaded`                                  | opencode's own                                                                                                                     | Retried by opencode. Counted as failed.                                                                                                                           |

Three points behind the table:

- **One hold, one duration.** Bad key, exhausted credits, forbidden and no compliant provider all end the run with a provider-limit signal that carries the message and a 30-minute hold. The engine already has that path: a hard refusal from a driver (auth failure, exhausted credits, hard rate limit) holds the driver until a deadline, and the first launch after the deadline tests it again. While a driver is held, trial launches already fall through to the ordinary split and pinned work waits. Nothing probes OpenRouter while the hold runs, and no key material or hash of it is stored. A hold that clears the moment a new key is entered was considered and left out to keep the driver entry inside its size limit: after fixing a key the owner waits at most 30 minutes.
- **A failed run is not a failed task.** In each held case the work item goes back to ready and is not counted as a task failure, because the provider failed and the task did not. For 429 exhaustion, the existing requeue rule has a Bedrock-only arm; OpenRouter gets the same bounded requeue through its own arm.
- **Erring toward refusal.** OpenRouter documents 503 both for "no provider meets your routing requirements" and for an overloaded provider, and the exact body of the first could not be observed without a key. The rule above treats an untyped 503 as no compliant provider. If that is wrong for some transient case, the cost is a 30-minute hold, never a relaxed restriction. The live check records the real response and the mock is updated from it.

### Cost and request recording

**Tokens.** OpenRouter runs write the same `usage.jsonl` as Bedrock runs, and the four token classes reach `work_runs` through the existing ingestion under a new record origin. Kill switch: `openrouter_usage_capture`, default on.

**Cost, provider and counts.** A new table, `run_provider_requests`, added by one migration with its own id:

| Column                                         | Meaning                                                                                 |
| ---------------------------------------------- | --------------------------------------------------------------------------------------- |
| run                                            | the run, keyed as `work_runs` is                                                        |
| gateway                                        | `openrouter` or `bedrock`                                                               |
| serving provider                               | the provider that served the response, empty when the response did not say              |
| requests                                       | HTTP responses received                                                                 |
| throttled                                      | 429 responses, including rate-limit errors inside a stream                              |
| failed                                         | other failed responses                                                                  |
| uncosted                                       | successful generations with no reported cost, for example a stream that was cut         |
| prompt, cached, cache-write, completion tokens | as the gateway reported them                                                            |
| reported cost                                  | the sum of the gateway's `cost`, in whole billionths of a dollar so that sums are exact |

A new focused crate, `engine/provider-requests`, parses the sidecar and produces the per-run aggregate. The engine's wiring in `run_cost_adapter.rs` is a call at the point where run cost is already captured, which is before the home is deleted by retention. Ingestion recomputes the aggregate from the whole file and replaces the run's rows, so running it twice gives the same result.

**Bedrock counts (Decision S2).** The same crate reads Bedrock's existing `throttle-events.jsonl` and stores requests and throttled per run, with no provider and no cost. It only reads. Kill switch: `bedrock_request_counts`, default on.

**Reports.** The recording entry stores numbers and changes no report. The Token Usage entry changes the existing cost report, the one the app's Token Usage window and the command-line report both read. Each measurement in that report gains a list of provider request totals: gateway, serving provider, requests, throttled, failed, uncosted and reported cost. It follows the shape the report already has for provider credits, so it rides on the payload the app already fetches and adds no engine request. The new field has a default, so existing construction sites compile unchanged and an app or engine that is one version behind still decodes the report. When a run has reported cost, the report uses it as that run's dollars in place of a table estimate. The model has no row in the static price table, and a run with reported cost counts as priced. The 5.5% fee is a separate figure, reported cost times 0.055, and is never folded into a run's cost. It is an upper bound: the fee applies to card purchases, and the $0.80 minimum per purchase is not modelled. Kill switch: `provider_reported_cost`, default on; off gives today's report, in which these runs show as unpriced and the new figures are absent.

**In the app.** The Token Usage window shows the new figures wherever it shows cost for a selection that includes OpenRouter or Bedrock opencode runs:

- beside the dollar figure, the label "provider-reported, excludes card fee" when any part of it is reported cost, and a line under it for the card fee;
- a provider-requests section with one row per gateway (OpenRouter, Bedrock): requests, 429s, 429 share, failed requests, and for OpenRouter the share of generations that were costed;
- under the OpenRouter row, one row per serving provider with its requests and reported cost.

The app formats what the engine computed and derives nothing itself, as the rest of the window does. A selection with no such runs looks exactly as it does today. The entry adds a fixed capture fixture with OpenRouter and Bedrock rows, as the Bedrock work did for this window, and its PR shows the window before and after from that fixture.

**Is the reported cost reliable?** It is the number OpenRouter bills, returned on every completed response. It is missing only when a stream is cut before its final chunk, which the uncosted count measures. The acceptance table requires at least 98% of generations to be costed and the recorded total to be within 2% of the spend OpenRouter reports for the key (`GET /api/v1/key`), which is why the trial uses a key that nothing else uses.

### Throttle isolation

**Invariant.** Only runs whose profile declares the Bedrock throttle sidecar are sources for `BedrockThrottleMonitor` or count as its executing workers. The path stops being derived for every opencode run and becomes a property of the Bedrock profile. A behaviour test launches a run without it, makes it busy, gives it 429s, and asserts that the monitor's sources, its executing set and Bedrock's stored concurrency state are unchanged.

This lands in the first entry, before any second provider exists, because the leak is in who counts as executing, not only in whose 429s are read.

In the other direction, OpenRouter has no adaptive state for Bedrock to affect. Its limit is a constant at first and then one stored number under its own key, in its own module; the three enforcement points gain an arm for the `openrouter` slug and Bedrock's arm is not edited.

### Traffic and the worker limit

**Trial share (Decision S1).** A new flag file, `openrouter_deepseek_trial_5pct`: experiment category, default off, candidate driver `openrouter`, classes implementation and revision, standard reasoning, 5 of 100 buckets, default guardrails. The share is part of the key, as for every route trial, so a different share is a new flag file.

`trial_assignment` is generalised: it takes the active trial from the trial registry, and decides whether the candidate is eligible by calling the shared eligibility function over the candidate, not by looking it up in the seven-driver list. Bedrock's trial behaves as before, proven by its existing tests.

Two consequences the owner should know:

- **One trial at a time.** Only one route trial runs. If the Bedrock trial flag is also on, the one with the higher priority runs and the other is held. The OpenRouter trial is given the lower priority, so turning it on can never silently displace the Bedrock trial; the Bedrock trial flag must be off for the OpenRouter trial to run.
- **Overflow.** A treatment launch that finds the driver at its limit or held goes to the ordinary split, and the family stays recorded in the treatment arm. At a limit of 1 this will be common. The verdict therefore uses families whose implementation and revision runs all ran on OpenRouter, and reports assigned-arm and mixed families beside them.

**Worker limit (Decision S3).** The limit arrives in two steps, so that there is never a launchable OpenRouter driver without one.

- **In the driver entry: a limit of 1, fixed in code.** It lives in its own small module in `engine/work-db` and is enforced at the three places Bedrock's limit is: the at-limit check, the allocation-time overflow, and the wait for headroom. Today those three places cap two drivers by name and let every other driver through, so without this arm two pinned tasks would run side by side. A test through allocation pins two tasks to `openrouter`, sees the second wait, and sees Bedrock's limit state unchanged.
- **In the trial entry: an owner-set limit.** An integer engine setting, `openrouter.max_workers`, default 1, minimum 1, maximum 8, added to the engine's existing registry of bounded integer settings. The engine clamps an out-of-range value on load, reads the setting at start, and hands it to the limit module, which stores it under its own key. The owner changes it by editing one line in the engine's settings file and restarting the engine. There is no new engine request, no `bossctl` command and no control in Settings.

The limit has no kill switch of its own. It can only hold back OpenRouter launches, and `openrouter_opencode_acp` already turns those off; a switch that removed the limit would make the driver less safe, not more.

**Pins.** A task pinned to `openrouter` reaches it whenever the driver is launchable, as a pin to any driver does. A pin to an ineligible kind is refused at dispatch by the shared rule.

### Flags, and what ships inert

| Flag                             | Default | Off means                                                 |
| -------------------------------- | ------- | --------------------------------------------------------- |
| `openrouter_opencode_acp`        | on      | No OpenRouter launches, pins included.                    |
| `openrouter_usage_capture`       | on      | No token, cost or request recording for OpenRouter runs.  |
| `bedrock_request_counts`         | on      | No per-run request counts for Bedrock runs.               |
| `provider_reported_cost`         | on      | Reports and the Token Usage window are as they are today. |
| `openrouter_deepseek_trial_5pct` | off     | No trial share.                                           |

The whole project ships inert. To make it live the repo owner enters the key in Settings, sets the account to "ZDR only", runs the live check, and turns the trial flag on. Until then no request is made to OpenRouter.

### Testing without the key

- **Mock.** `mock_openrouter_chat.py` serves OpenRouter's chat-completions stream on loopback. It rejects any request whose body is not the pinned model with the exact policy, and can be told to return each case in the failure table, before the stream and inside it, and a final chunk with or without usage.
- **Plugin tests** under bun, against the mock: the wire invariant and each refusal, key deletion and scrubbing, each error marker, each capture row.
- **Contract test** through the real opencode binary against the mock: root, subagent, compaction, small-model and structured-output requests all arrive with the policy; the OpenRouter SDK is the one in use; a two-turn tool call replays reasoning in the shape the SDK sends; token classes in `usage.jsonl` add up to the mock's usage.
- **End to end** through real dispatch, as `engine/core/tests/opencode_dispatch.rs` does for Bedrock: a task pinned to `openrouter` is allocated, launched in a real pane, talks to the mock, and its tokens, cost and request counts are stored. Only this path can find integration faults; the mock and plugin tests cannot, and are not offered as a substitute.
- **Worker limit** through allocation: two tasks pinned to `openrouter`, one runs and one waits; with the setting at 3, three run.
- **Token Usage window:** formatter and decoding tests, including a report without the new field, and screenshots from the fixed fixture.
- **Bedrock** keeps its existing tests unchanged through the refactor.

None of this proves anything about OpenRouter's real behaviour. That is what the live check is for.

### Live check, opt-in, run by the repo owner

A script, `openrouter_live_check.py`, reads the key from the key file, never prints it, and costs a few cents. It is never run in CI or by a worker.

1. `GET /api/v1/key`: the key is valid, is not free tier, and its spend is readable.
2. One small request with the exact policy: HTTP 200, the serving provider is on the approved list, the final chunk has a cost.
3. One request per approved endpoint, with `only` narrowed to it: each one answers, each accepts a two-turn tool call with reasoning replayed, each reports cached tokens on the second turn.
4. One request that cannot be satisfied (an `only` list naming an endpoint that does not serve the model): record the status and body. This is the real "no compliant provider" response.
5. One request with `max_price` set: confirm it routes as documented, or drop the field.
6. The owner confirms the account shows "ZDR only" and prompt logging off.

Then one real task, pinned to `openrouter`, through the app. The script is a hand-built reproduction and cannot show that the worker works; the pinned task can.

### Rollout

- **Stage 0.** Every entry merged. Key entered, account set, live check passed, one pinned task merged or judged.
- **Stage 1.** Trial flag on, limit 1. This answers quality and cost, and gives a 429 baseline at one worker.
- **Stage 2.** The owner raises `openrouter.max_workers` in the settings file, for example to 3 and then 6, and restarts the engine each time. This is what answers "do 429s go away" under concurrency. The decision to enter stage 2 is made on the stage-1 read, before stage 2 starts.

At a limit of 1 the throttling question is only partly answered, and the design does not pretend otherwise.

### Trial acceptance criteria

First read at 20 or more as-treated families with a final PR outcome and 15 or more mature control families, the same sample rule as the Bedrock trial. "As-treated" means every implementation and revision run of the family ran on OpenRouter. The control arm is the ordinary split. Bedrock figures come from Bedrock runs in the same window where Bedrock has traffic, and otherwise from the Bedrock trial's readout, marked as a different window.

| Measure               | How it is computed                                                                                                        | Pass                                                                                     |
| --------------------- | ------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------- |
| Merge rate            | merged PRs over as-treated families                                                                                       | at least 85%, and within 5 points of control                                             |
| First CI pass         | families whose first CI run passed                                                                                        | at least 80%                                                                             |
| Review findings       | findings per PR from the review-yield report, distribution shown                                                          | median no worse than 1.5 times control                                                   |
| Cost per mergeable PR | provider-reported cost of every run of as-treated families, failed ones included, over merged PRs; fee on a separate line | reported, and below Bedrock's list-rate figure per merged PR                             |
| Cost completeness     | costed generations over all generations; recorded total against the key's spend                                           | at least 98%; within 2%                                                                  |
| Cache-read share      | cache-read tokens over cache-read plus input tokens                                                                       | at least 80% (Bedrock's bar was 90%); a miss prompts a look at provider switches per run |
| 429 share             | throttled over requests, from `run_provider_requests`, for both gateways                                                  | under 2%, and at most a quarter of Bedrock's; no run ended by 429 exhaustion             |
| Provider spread       | requests per serving provider, providers per run                                                                          | reported; no pass mark                                                                   |
| Safety                | canary and leak checks, guard bypasses, any request outside the approved list                                             | zero                                                                                     |

The thresholds for review findings, cache-read share and 429 share are proposals. They are fixed before stage 1 starts and are not adjusted after data arrives. Cost, card fee, cost completeness, 429 share and provider spread are read in the Token Usage window for the trial period. Merge rate, first CI pass, review findings and the division of cost by merged PRs are worked out by hand from queries in the operations document. There is no automatic pause.

## Risks / open questions

- **The "no compliant provider" response is not observed.** The classification rule is built from the documentation and errs toward refusal. Settled by live-check step 4.
- **Endpoint slugs in `only`.** The documentation gives the slug shape and an example; whether `doubleword/fp8` also matches that provider's regional fp8 endpoints is not stated. Either answer is acceptable, since both regional endpoints are fp8 and on the zero-data-retention list. Settled by live-check step 3.
- **A driver outside the seven-share split.** `openrouter` is the first driver that is never in the split. Allocation, exhaustion and hold code were written for split drivers. The driver entry tests the pinned path, the limit and the hold for a driver outside the split, and the trial entry tests the trial path; neither assumes the split code just works.
- **Selection in the as-treated set.** Families that overflow are not a random subset: overflow happens when the single worker is busy. As-treated results can therefore differ from assigned-arm results for reasons other than the model. Both are reported, and a large gap between them is itself a finding.
- **One trial at a time.** Running this trial means the Bedrock trial is off. If the owner wants both, they run one after the other.
- **Reasoning tokens.** If Boss's recorded output tokens exclude reasoning tokens for this model, token-based figures understate output while the reported cost stays right. The mock test asserts which it is, and the recording entry fixes the capture if needed.
- **Key deletion in the plugin runtime.** Deleting an environment variable from inside the plugin may not affect what child processes inherit in opencode's runtime. The scrub list is the guarantee; the deletion is an extra, and the canary test covers both.
- **A fixed key waits out the hold.** After a rejected key the driver is held for 30 minutes even if the owner enters a good key at once. Clearing the hold when the key file changes needs the hold record to carry a time the credential probe can compare with, which was left out for size. It is a small follow-up if the wait is a nuisance.
- **Changing the limit needs a restart.** The owner-set limit is read at engine start. That is acceptable for a number changed two or three times in a trial, and wrong for anything changed often. If the trial leads to an ordinary share, the limit gets a proper control then.
- **The driver entry is at the size limit.** It is estimated at about 1,450 of 1,500 lines. Its cut line is the failure-handling deliverable, which would become its own entry before the trial entry. The recording entry's cut line is the Bedrock-counts deliverable.
- **Where the new figures sit in the Token Usage window.** This design fixes what is shown and that the engine computes it. The exact placement inside the window is settled in the Token Usage entry against the window as it is then, with the screenshots as the review surface.
- **Prices move.** The table above is a snapshot. The approved list fixes who may serve a request, not what they charge. The reported cost keeps the numbers honest, and `max_price`, if it works, bounds them.
- **Dispatch can out-run the launcher for Bedrock too.** With `restricted_posture_driver_gate` off, Bedrock can be allocated a worker kind its launcher refuses. This design closes that for OpenRouter only. Applying the same hook to Bedrock is a one-line change the owner can ask for separately.
- **Attribution headers.** Requests carry opencode's referer and title. If the owner wants no attribution, the wrapper can drop both headers; this is not done by default because it changes nothing about privacy.

## Proposed implementation task breakdown

Breakdown size: 7 entries (7 in-scope, 0 deferred) — seven PRs against the 2 to 4 first expected, which is Decision S4 under Scope vs. the ask. The work is about 8,300 changed lines and a feature PR is limited to 1,500, so six is the floor; the seventh exists because the Swift work and the no-behaviour-change refactor do not pack with anything else. The seams are the refactor, the plugin that carries the privacy guarantee, the engine driver with its one-worker limit, the Swift Settings section, the recording with its one schema change, the reports and Token Usage window, and the dispatch change that starts the trial. Order is forced by what each consumes: refactor, then plugin, then driver, then recording, then the Token Usage entry and the trial entry in either order. The Settings section depends on nothing and can run in parallel with all of them; after the recording entry, the Token Usage entry and the trial entry can run in parallel with each other.

### Make the opencode worker provider-neutral with no change to Bedrock

Refactor only. Split the opencode plugin into a shared module (guards, environment scrubbing, retry policy, usage capture, the fetch-wrapper skeleton) and a thin Bedrock part, and give the engine's opencode driver a provider profile whose only value is Bedrock. Move the launcher's two private eligibility checks into one shared launch-scope function, and make the throttle sidecar an explicit property of the Bedrock profile so that only Bedrock runs feed the Bedrock throttle monitor. Bedrock's rendered configuration, environment, sidecars, error classes and tests stay byte-for-byte or assertion-for-assertion the same. This is the base for the goal's "through OpenRouter beside Bedrock": it creates the seam without adding a provider.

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

Reasoning: A no-behaviour-change refactor is reviewed with one question (did anything change for Bedrock?), which is a different review from a new provider, so it is its own PR. Most of the changed lines are code moved from the 509-line plugin into the shared module. It must land first because both the OpenRouter plugin and the OpenRouter driver build on these seams, and because the throttle-monitor restriction has to exist before any second opencode provider can launch. Delivers the "beside Bedrock" part of the goal by keeping Bedrock untouched.

Scope: in-scope

Effort: medium

Dependencies: none

### OpenRouter plugin: enforced privacy and provider policy, error identity and request capture, proven against a local mock

Add the OpenRouter provider plugin on top of the shared module. Its fetch wrapper is the only path a request can take: it attaches the key, allows only chat-completion requests for the pinned model, overwrites the request's provider preferences with the policy read once at load, and refuses anything it cannot check. It rewrites pre-stream error responses to carry a stable Boss marker for bad key, exhausted credits, throttling and no compliant provider, and it records one row per HTTP response (status, serving provider, reported cost, token counts, never headers, bodies or the key) in a new sidecar. A local mock of OpenRouter's chat-completions stream and a contract test that drives the real opencode binary prove that root, subagent, compaction, small-model and structured-output requests all carry the policy. This delivers "Run real coding tasks on DeepSeek V4.1 Flash through OpenRouter" at the wire level, without the live key.

Task kind: project_task

Major deliverables:

1. OpenRouter plugin: key read once and removed from the process environment, wire enforcement of model and provider preferences with fail-closed refusals, and distinct error markers for 401, 402, 429 and no compliant provider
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

Reasoning: The privacy guarantee lives in this file, so it is reviewed alone, with its tests, before any engine code can launch it. It depends on the shared module from the provider-neutral refactor. It fixes the sidecar format and the error markers that the driver and the cost capture consume, which is what forces it ahead of both.

Scope: in-scope

Effort: medium

Dependencies: Make the opencode worker provider-neutral with no change to Bedrock

### OpenRouter driver: second opencode profile, key handling, one-worker limit, eligibility shared with dispatch, and distinct failure handling

Register a second opencode profile under the driver slug `openrouter`: the model table row for `deepseek/deepseek-v4.1-flash-1214` with its approved endpoints, the rendered opencode configuration and policy file, the per-run key file exported under a Boss-only variable name, and the key store file with its test override. Dispatch asks the same launch-scope function the launcher uses, unconditionally for this slug, so dispatch can never allocate a worker kind or host the launcher refuses. From this entry on, at most one OpenRouter worker runs at a time: a limit of 1, fixed in code, is enforced at the at-limit check, the allocation-time overflow and the wait for headroom, so a hand-pinned task cannot start a second worker before the trial entry exists. The four failure classes get their messages and a timed driver hold through the existing provider-limit requeue, which returns the work without counting a task failure. A launch kill switch `openrouter_opencode_acp` (default on) refuses every OpenRouter launch when off. An end-to-end test drives real dispatch and the real opencode binary against the mock. This delivers "Run real coding tasks on DeepSeek V4.1 Flash through OpenRouter beside Bedrock" inside the engine.

Task kind: project_task

Major deliverables:

1. `openrouter` driver registered from a provider profile and a one-row model table, with rendered configuration, policy file, key file, environment scrubbing, chat-view redaction, home teardown, the model's entry in the pricing coverage test, and the `openrouter_opencode_acp` kill switch
2. Dispatch rules for the slug: eligibility decided by the shared launch-scope function, covered by the registry-wide launch agreement test with the restricted-posture gate both on and off, and a fixed limit of one running worker with a test through allocation that a second pinned task waits and that Bedrock's limit state is untouched
3. Failure handling for bad key, exhausted credits, throttling and no compliant provider: classifier on the plugin's markers, a clear message for each, a 30-minute driver hold through the existing provider-limit requeue without counting a task failure, and an end-to-end test through real dispatch against the mock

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
- `tools/boss/engine/core/src/grok_quota_refresh.rs`
- `tools/boss/engine/core/src/transient_recovery/provider_requeue.rs`
- `tools/boss/engine/core/src/host_registry.rs`
- `tools/boss/engine/work-db/src/driver/driver_credentials.rs`
- `tools/boss/engine/work-db/src/openrouter_concurrency.rs`
- `tools/boss/engine/work-db/src/kiro_concurrency.rs`
- `tools/boss/engine/work-db/src/driver/driver_allocation.rs`
- `tools/boss/engine/work-db/src/driver/driver_allocation/openrouter_limit_tests.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/cost-pricing/tests/configured_models.rs`
- `tools/boss/engine/completion/src/driver_transcript.rs`
- `tools/boss/engine/completion/src/driver_teardown.rs`
- `tools/boss/engine/core/tests/openrouter_opencode_e2e.rs`
- `tools/boss/engine/core/tests/opencode_dispatch.rs`
- `tools/boss/engine/core/BUILD.bazel`

Estimated size: ~31 files / ~1450 changed lines

Reasoning: The driver is one capability: a launchable, safe OpenRouter worker. It needs the profile seam and the shared launch-scope function from the refactor and the plugin with its markers and policy-file contract, so it follows both. The one-worker limit is here, and not in the trial entry, because this is the entry that makes a pinned task launchable. About 150 lines were added for the limit and about as many removed by dropping the hold that clears when the key file changes: every non-retryable failure now uses one timed hold. The estimate is close to the 1,500-line limit. If the work goes over, the cut line is the failure-handling deliverable, which becomes its own entry between this one and the trial entry; the launch, key, eligibility and limit parts stay together because none of them is safe to merge without the others.

Scope: in-scope

Effort: large

Dependencies: Make the opencode worker provider-neutral with no change to Bedrock, OpenRouter plugin: enforced privacy and provider policy, error identity and request capture, proven against a local mock

### OpenRouter key in the app's Settings

Add an OpenRouter section to the app's Settings where the repo owner enters, replaces or clears a key. The key is stored like the Bedrock key: a separate file with mode 0600 in a 0700 folder, written atomically, trimmed, empty input rejected, and only presence shown afterwards. The key store's account branches become explicit so that a third account cannot fall through to another account's file. This delivers the credential half of "through OpenRouter beside Bedrock": Bedrock's key, file and section are untouched.

Task kind: project_task

Major deliverables:

1. OpenRouter account in the key store with its own file, override variable and explicit per-account branches, with tests that each account reads and writes only its own file
2. Settings section to save, replace and clear the key, showing presence only, with the settings capture updated
3. Settings documentation for the OpenRouter key

Likely changed files:

- `tools/boss/app-macos/Sources/Settings/APIKeyStore.swift`
- `tools/boss/app-macos/Sources/Settings/SettingsView.swift`
- `tools/boss/app-macos/Sources/Settings/OpenRouterSettingsSection.swift`
- `tools/boss/app-macos/Sources/BossSettingsCapture.swift`
- `tools/boss/app-macos/Tests/BossTests/APIKeyStoreTests.swift`
- `tools/boss/app-macos/Tests/BossTests/SettingsWindowConfiguratorTests.swift`
- `tools/boss/app-macos/BUILD.bazel`
- `tools/boss/docs/driver-traffic-and-api-key-settings.md`

Estimated size: ~8 files / ~450 changed lines

Reasoning: Swift only, and it shares nothing with the engine code except the key file's path and override variable, which this design fixes. It depends on no other entry and can be built in parallel with all of them. Merging it early is safe: a key alone starts nothing, and once the driver entry lands a pinned task is held to one worker.

Scope: in-scope

Effort: small

Dependencies: none

### Record per-run tokens, provider-reported cost, serving provider and request counts

Store what the comparison needs. OpenRouter runs get their four token classes from the existing usage sidecar under their own record origin, with gross-input handling for the new slug. A new focused crate reads the per-response sidecar and produces, per run and serving provider, the request count, throttled count, failed count, the count of generations without a reported cost, token counts and the cost OpenRouter reported. A new table, `run_provider_requests`, holds those rows; it is added by one migration with its own id, its own migration module and its place in the baseline schema. Bedrock runs get the same request and throttled counts from the throttle sidecar they already write, read-only. Kill switches: `openrouter_usage_capture` and `bedrock_request_counts`, both default on. This entry stores the numbers and changes no report. It delivers the data behind "compare quality, cost and throttling": without it the trial has no cost or 429 numbers.

Task kind: project_task

Major deliverables:

1. Token capture for the `openrouter` slug: record origin and gross-input handling, behind `openrouter_usage_capture`, with a persistence test through the real capture path
2. `run_provider_requests` table (migration registry entry, migration module, baseline schema) filled idempotently from the per-response sidecar by a new focused crate, with thin wiring at the point where run cost is already captured
3. Bedrock request and throttled counts stored in the same table from its existing throttle sidecar, behind `bedrock_request_counts`, without touching the Bedrock throttle monitor or its state

Likely changed files:

- `tools/boss/engine/provider-requests/BUILD.bazel`
- `tools/boss/engine/provider-requests/Cargo.toml`
- `tools/boss/engine/provider-requests/src/lib.rs`
- `tools/boss/engine/provider-requests/src/tests.rs`
- `Cargo.toml`
- `Cargo.lock`
- `tools/boss/engine/work-db/src/schema_migration_registry.rs`
- `tools/boss/engine/work-db/src/schema_provider_requests.rs`
- `tools/boss/engine/work-db/src/schema_init.rs`
- `tools/boss/engine/work-db/src/run_provider_requests.rs`
- `tools/boss/engine/work-db/src/tests/run_provider_requests_tests.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/work-db/BUILD.bazel`
- `tools/boss/engine/core/src/run_cost_adapter.rs`
- `tools/boss/engine/run-cost-capture/src/run_cost.rs`
- `tools/boss/engine/run-cost-capture/src/run_cost/native.rs`
- `tools/boss/engine/work-db/Cargo.toml`
- `tools/boss/engine/usage-report/src/classify.rs`
- `tools/boss/engine/storage-values/src/lib.rs`
- `tools/boss/engine/feature-flags/src/flags/openrouter_usage_capture.rs`
- `tools/boss/engine/feature-flags/src/flags/bedrock_request_counts.rs`
- `tools/boss/engine/core/tests/run_cost_persistence.rs`
- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/core/Cargo.toml`

Estimated size: ~24 files / ~1350 changed lines

Reasoning: Recording is one capability with one schema change, and it is reviewed for correctness of stored numbers, not for launch safety or presentation. It needs the sidecar format from the plugin and the driver slug from the driver. It shares `tools/boss/engine/work-db/src/lib.rs` and `tools/boss/engine/core/BUILD.bazel` with the driver entry, which it already follows, and no file with the trial entry or the Token Usage entry. The report and app changes that the first estimate folded in here are now their own entry, which is what brings this one back under the size limit after the migration module and baseline schema file are counted. If it still goes over, the cut line is the Bedrock-counts deliverable, which becomes a small entry of its own that the Token Usage entry then waits for.

Scope: in-scope

Effort: large

Dependencies: OpenRouter driver: second opencode profile, key handling, one-worker limit, eligibility shared with dispatch, and distinct failure handling, OpenRouter plugin: enforced privacy and provider policy, error identity and request capture, proven against a local mock

### Show provider-reported cost, card fee, 429 share and serving providers in reports and the Token Usage window

Make the recorded figures visible where cost is read. The existing cost report gains per-measurement provider request totals (gateway, serving provider, requests, throttled, failed, generations without a reported cost, reported cost), carried on the payload the app already fetches, so no new engine request is added. For runs that have a reported cost, the report uses it as the run's dollars in place of a table estimate and derives the 5.5% card-purchase fee as a separate figure that is never folded into a run. The macOS app's Token Usage window labels such dollars as provider-reported and excluding the card fee, shows the fee on its own line, and adds a provider-requests section with requests, 429 share and costed share for OpenRouter and for Bedrock, and requests and cost per serving provider. The command-line cost report prints the same figures. Kill switch: `provider_reported_cost`, default on; off restores today's report. This delivers the readable half of "compare quality, cost and throttling", and it is required by the product rule that a new cost or usage figure is visible in the Token Usage window, never only in command-line or report output.

Task kind: project_task

Major deliverables:

1. Cost report payload and fold: provider request totals per measurement, reported cost used as the dollars of the runs that have it, the card fee as a separate derived figure, the same figures in the command-line report, behind `provider_reported_cost`
2. Token Usage window: provider-reported label and fee line beside the dollar figure, and a provider-requests section with 429 share, costed share and serving providers, with formatter and decoding tests including a payload that lacks the new field
3. Deterministic capture fixture for the window with OpenRouter and Bedrock rows, and before and after screenshots in the PR

Likely changed files:

- `tools/boss/protocol/src/types/cost_report.rs`
- `tools/boss/protocol/src/types/usage_report.rs`
- `tools/boss/engine/work-db/src/cost_report_db.rs`
- `tools/boss/engine/work-db/src/cost_report_db_tests.rs`
- `tools/boss/engine/usage-report/src/fold.rs`
- `tools/boss/engine/cost-report/src/lib.rs`
- `tools/boss/engine/rpc-reporting/src/cost.rs`
- `tools/boss/engine/feature-flags/src/flags/provider_reported_cost.rs`
- `tools/boss/cli/src/cost_reports.rs`
- `tools/boss/cli/src/cost_cmds_tests.rs`
- `tools/boss/app-macos/Sources/TokenUsageModels.swift`
- `tools/boss/app-macos/Sources/TokenUsageCostModels.swift`
- `tools/boss/app-macos/Sources/TokenUsageCostFormatter.swift`
- `tools/boss/app-macos/Sources/TokenUsageFormatter.swift`
- `tools/boss/app-macos/Sources/TokenUsageWindow.swift`
- `tools/boss/app-macos/Sources/TokenUsageProviderRequestsView.swift`
- `tools/boss/app-macos/Sources/TokenUsageOpenRouterCapture.swift`
- `tools/boss/app-macos/Sources/TokenUsageCapture.swift`
- `tools/boss/app-macos/Tests/BossTests/TokenUsageCostFormatterTests.swift`
- `tools/boss/app-macos/Tests/BossTests/TokenUsageProviderRequestsTests.swift`
- `tools/boss/app-macos/BUILD.bazel`

Estimated size: ~21 files / ~1250 changed lines

Reasoning: Presentation is reviewed differently from recording: the questions are whether the dollars shown are the right ones and whether the window reads clearly, with screenshots as evidence. It reads the table the recording entry creates, so it follows it. It did not fit inside the recording entry, which is already near the size limit, so it is a dependent entry. It shares no file with the recording entry or the trial entry; it shares `tools/boss/app-macos/BUILD.bazel` with the Settings key entry, one line each for a new test file, with no dependency between them. It adds a field to an existing report type with a default, so every existing construction site and an older app keep working.

Scope: in-scope

Effort: medium

Dependencies: Record per-run tokens, provider-reported cost, serving provider and request counts

### Trial traffic: off-by-default trial share, owner-set worker limit, live check and readout

Give OpenRouter its own traffic share as a route-trial flag, `openrouter_deepseek_trial_5pct`, off by default, that sends 5% of new implementation and revision families to the `openrouter` driver. Generalise trial assignment so it is not tied to the Bedrock trial, and decide candidate eligibility with the same shared function allocation uses. Replace the fixed one-worker limit with an owner-set one: an integer engine setting, `openrouter.max_workers`, default 1, clamped to 1 through 8, read at engine start and stored under its own key. It uses the settings path the engine already has, so there is no new engine request and no `bossctl` command, and no automatic step-up. Add the operations document: the opt-in live check the repo owner runs once the key is entered, the staged rollout, and the readout for the acceptance table. This delivers "compare quality, cost and throttling" as a controlled comparison on real work. It ships inert: nothing is sent to OpenRouter until the repo owner enters the key and turns the flag on.

Task kind: project_task

Major deliverables:

1. Route-trial flag `openrouter_deepseek_trial_5pct` (experiment, default off) and trial assignment generalised over the active trial, with Bedrock's trial behaviour unchanged and proven by its existing tests
2. Owner-set worker limit: the `openrouter.max_workers` integer setting, default 1, range 1 to 8, applied at engine start in place of the fixed limit, with its own stored value that shares no state with Bedrock's
3. Opt-in live-check script and operations document with staged rollout, acceptance table and readout, indexed in the operational docs

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/openrouter_deepseek_trial_5pct.rs`
- `tools/boss/engine/feature-flags/src/route_trials.rs`
- `tools/boss/engine/work-db/src/driver/driver_allocation.rs`
- `tools/boss/engine/work-db/src/driver/driver_allocation/trial_tests.rs`
- `tools/boss/engine/work-db/src/driver/driver_allocation/openrouter_limit_tests.rs`
- `tools/boss/engine/work-db/src/openrouter_concurrency.rs`
- `tools/boss/engine/settings/src/lib.rs`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/protocol/src/types/driver_split.rs`
- `tools/boss/opencode-acp/openrouter_live_check.py`
- `tools/boss/opencode-acp/BUILD.bazel`
- `tools/boss/docs/openrouter-deepseek-trial.md`
- `tools/boss/docs/operational-docs.md`
- `tools/boss/docs/driver-traffic-and-api-key-settings.md`

Estimated size: ~14 files / ~1000 changed lines

Reasoning: This is the only entry that changes dispatch for work nobody pinned, so it is reviewed alone. It needs the registered driver and its limit module, and its readout reads the table the recording entry creates. Carrying the limit on the existing integer settings path avoids a new engine request, which would have added about 12 to 15 files of one-line edits in exhaustive matches and allowlists. It shares the allocation and limit files with the driver entry, which it follows, and `tools/boss/docs/driver-traffic-and-api-key-settings.md` with the Settings key entry, in a different section. It shares no file with the recording entry or the Token Usage entry.

Scope: in-scope

Effort: medium

Dependencies: OpenRouter driver: second opencode profile, key handling, one-worker limit, eligibility shared with dispatch, and distinct failure handling, Record per-run tokens, provider-reported cost, serving provider and request counts

Non-blocking merge-order hints:

- Make the opencode worker provider-neutral with no change to Bedrock / OpenRouter key in the app's Settings: No shared files and no dependency. The Settings key section can merge before or after any engine entry.
- Show provider-reported cost, card fee, 429 share and serving providers in reports and the Token Usage window / Trial traffic: off-by-default trial share, owner-set worker limit, live check and readout: No shared files and no dependency; either order. The trial flag stays off until both have merged.
- OpenRouter key in the app's Settings / Show provider-reported cost, card fee, 429 share and serving providers in reports and the Token Usage window: No dependency. Both may add one line to the app's build file for a test; whichever merges second rebases over it.
- OpenRouter key in the app's Settings / Trial traffic: off-by-default trial share, owner-set worker limit, live check and readout: No dependency. Both edit the driver traffic and API key settings document, in different sections; whichever merges second rebases over it.
