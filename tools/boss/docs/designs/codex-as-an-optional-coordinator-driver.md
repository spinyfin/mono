# Optional Codex coordinator with the same chat UI and recoverable handoff

- Date: 2026-12-11
- Status: proposed; source inspection, not live compatibility certification
- Source baseline: `4254059e` on `main`
- Related designs: [native coordinator chat](native-swiftui-coordinator-chat-panel.md), [ACP investigation](../investigations/coordinator-acp-spike.md)

Codex should preserve the coordinator's interaction and authorization contracts while using a different model runtime. Switching is an owner action available while Boss is running; it replaces the coordinator session, without restarting the app or pretending that model context transfers losslessly.

## Verdict

This is project-sized, but does **not** require a second ACP client. Reuse the engine's ACP client, durable agent host, chat service, and SwiftUI panel; add a pinned Codex ACP adapter and explicit driver-specific launch, instruction, permission, and event handling. Seven PRs cover qualification, packaging, instructions/policy, runtime integration, usage, switching, and genuine end-to-end acceptance. Claude remains the default and the Codex route ships disabled.

## Goals

- Offer Codex as an opt-in alternative for the single interactive coordinator, with Claude unchanged by default.
- Keep the same pane, chat rendering, titlebar layout, tool blocks, permission cards, and attachment interaction. Add selection in existing settings, not a second chat experience.
- Compare coordination quality with equivalent project guidance and continuity inputs.
- Provide a quick owner-controlled escape from exhausted Claude quota. A switch must not depend on the exhausted model completing another turn.
- Retain handoff provenance, prior conversation evidence, unsent input, and authorization boundaries across a switch.

## Non-goals

Automatic provider failover, changing worker traffic shares, replacing the background coordinator, migrating model-internal conversation state between providers, and reproducing Claude's classifier inside Boss are out of scope. No new memory product, memory cleanup campaign, alternate terminal UI, or generic multi-provider framework is proposed. Existing worker execution remains unchanged.

## Current state, with citations

Paths below are repository-relative; line citations refer to the source baseline above. These are code findings, not observations of the installed app or production configuration.

1. **Prompt and preparation.** `bossSystemPrompt` is the coordinator instruction source (`tools/boss/app-macos/Sources/Ghostty/BossPaneModel.swift:439`). `renderSessionDirectory` writes it as `CLAUDE.md` and merges `.claude/settings.local.json` allow rules (`:172`, `:279`). The isolated directory derives from the test socket (`:156`). The prompt explicitly relies on background Agent calls (`:601`) and private handoff writes (`:550`).
2. **Ownership and launch.** The app's Ghostty model attaches to the engine-owned tmux session (`tools/boss/app-macos/Sources/Ghostty/BossPaneModel.swift:6`, `:46`). Engine attach/recovery is in `tools/boss/engine/core/src/coordinator_tmux.rs:259`; `coordinator_tmux/session_start.rs:27` persists the spawn intent, loads product guidance (`:98`), builds the initial brief (`:244`), and launches either the terminal relay (`:146`) or chat host. The native-chat flag defaults on (`tools/boss/engine/feature-flags/src/flags/coordinator_native_chat.rs:25`); this does not prove a particular installation has enabled it.
3. **Native host.** `tools/boss/engine/core/src/coordinator_tmux/chat_backend.rs:616` builds the `boss-agent-host` invocation around the bundled Claude adapter. Setup sends `initialize`, `session/new`, model configuration, and mode (`:770`, `:892`, `:986`), with Claude-specific settings metadata and required AIR capabilities. `tools/boss/agent-host/src/lib.rs:1` describes the protocol-agnostic child process, Unix socket, replay journal, and client takeover fence. The host survives app/engine reconnection.
4. **Message delivery.** `tools/boss/app-macos/Sources/ChatViewModel+CoordinatorChat.swift:6` wires send, fetch, cancel, permission answers, and subscriptions to engine requests. `tools/boss/engine/coordinator-chat/src/service.rs:1` owns a durable intent log and single-flight prompt queue, with engine messages prioritized. `coordinator_tmux/chat_delivery.rs:1` implements the existing `HandoffDelivery` seam through this queue, distinguishing durable acceptance, wire delivery, and turn completion. Terminal mode instead uses Claude's registered peer inbox (`coordinator_tmux/inbox.rs:191`, `:419`), configured with `crossSessionInbound: accept` (`:101`).
5. **Rendering and transcript.** The native UI does not tail the Claude JSONL transcript. `tools/boss/engine/coordinator-chat/src/reducer.rs:461` projects the host's ACP journal; `:942` handles session updates, `:1187` tool calls, and `:1475` usage. `tools/boss/app-macos/Sources/CoordinatorChat/CoordinatorChatModel.swift:595` builds display items and `CoordinatorChatPanel.swift:149` renders rows. Separate Claude transcript discovery still exists for handoff fallback (`tools/boss/engine/core/src/coordinator_handoff.rs:487`) and usage (`tools/boss/engine/app/src/app/coordinator_state.rs:119`).
6. **Continuity.** `tools/boss/engine/core/src/coordinator_tmux/reset_handoff.rs:94` constructs a reset request requiring verification and a private write authorization. `:209` onward observes a fresh write and, where required, its completed turn. `tools/boss/engine/app/src/app/coordinator_handoff.rs:29` checks process ancestry; its write handler (`:521`) also checks authorization. Product guidance and the credential are placed in the startup brief (`coordinator_tmux/session_start.rs:98`, `:344`).

## Claude dependency inventory

“Equivalent” below means equivalent on the named behavior, not identical capabilities, permissions, or model quality. A gap remains a gap until tested against the pinned runtime.

| Dependency and source                                                                                                                                                 | Codex equivalent or required change                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| --------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Runtime `CLAUDE.md`, app rendering, and prompt language (`BossPaneModel.swift:172`, `:439`)                                                                           | Render `AGENTS.md` from the same semantic prompt with provider-specific tool names. The worker driver already targets a dedicated home's `AGENTS.md`, explicitly rejecting `.codex/AGENTS.md` (`tools/boss/engine/driver/src/codex.rs:2435`). Prove the full coordinator prompt is loaded without truncation; inherited host instructions must not silently replace it.                                                                                                                                                                                                                                                               |
| Claude permission allowlist and auto-mode classifier (`BossPaneModel.swift:209`, `:238`, `:279`)                                                                      | Codex permission profiles/approvals are a different policy mechanism. Preserve the narrow allowed Boss operations and read operations; unapproved file edits, pushes, and destructive commands must still require an answer or be denied. Do not translate `auto` into unrestricted execution. Reuse existing command policy and hook-trust primitives where applicable, with a coordinator-specific profile rather than the worker policy.                                                                                                                                                                                           |
| Claude hooks                                                                                                                                                          | No coordinator-specific hook installation was found in the renderer, session launch, or chat setup. The renderer merges pre-existing settings, which may include user hooks; that is not a shipped Boss hook contract. Native chat uses ACP turn boundaries, not a Stop hook. Codex workers do use attested PreToolUse hooks (`tools/boss/engine/driver/src/codex.rs:2191`, `:2380`); their existence does not prove the coordinator's policy or every Codex tool route is covered. Qualification must test actual coordinator shell/tool routes.                                                                                     |
| Claude auto-memory directory                                                                                                                                          | The recorded ACP investigation read a marker from the cwd-encoded Claude project memory directory (`tools/boss/docs/investigations/coordinator-acp-spike.md:109`). Codex must not be assumed to auto-load it. Keep that existing store authoritative for v1; generated Codex instructions explicitly point to the same index and notes under the existing retention rules (`BossPaneModel.swift:524`). Resolve the path from the session's configured Claude home/cwd, not a hardcoded user path; missing memory is reported, not created as a competing store. No bulk migration or production-memory edits are worker deliverables. |
| Background Agent calls, completion wakes, native child rows (`BossPaneModel.swift:601`; `tools/boss/claude-agent-acp/README.md:23`, `:41`)                            | Codex collaboration tools and the adapter's child-session/AIR events are candidates. The property is responsiveness while delegated work runs, authoritative parent/child identity, and delivery of completion once; a tool named Agent is not required. Test child completion after the parent turn ends, duplicate notices, cancellation, and reconnect. A foreground wait loop is not a substitute.                                                                                                                                                                                                                                |
| Handoff authorization and reset messages (`coordinator_tmux/chat_delivery.rs:1`; `coordinator_handoff.rs:29`, `:521` in engine/app)                                   | Keep the same engine queue, verify/write CLI, spawn fencing, and private credential. Codex child ancestry alone cannot distinguish the main session from descendants. Prove credentials are not inherited in child context or exposed through shared files. If that fails, revise authorization before enabling Codex; never waive this invariant because the transport is ACP.                                                                                                                                                                                                                                                       |
| Startup handoff and `BOSS_COORDINATOR.md` (`coordinator_tmux/session_start.rs:98`, `:244`; `coordinator_guidance.rs:411`)                                             | Reuse the composed engine brief and commit-tagged guidance as the first root prompt. Keep missing/stale/unreadable states explicit. No provider-specific duplicate guidance fetcher.                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| “Instructions changed” nudge (`tools/boss/engine/core/src/coordinator_tmux/prompt_nudge.rs:21`, `:79`)                                                                | Select and hash the active driver's rendered file; Codex receives a queued request to reread `AGENTS.md`. Store the baseline with driver/generation identity. Retain durable acceptance/replay semantics; do not mark execution proven by enqueueing.                                                                                                                                                                                                                                                                                                                                                                                 |
| Images and screenshots                                                                                                                                                | Reuse `tools/boss/engine/coordinator-chat/src/images.rs` and the Swift composer/attachment staging. The Codex adapter advertises image prompts; qualify MIME handling, image-only sends, cancellation, replay, and actual visual understanding. Local path text alone is not equivalent to image input.                                                                                                                                                                                                                                                                                                                               |
| Model and effort (`tools/boss/engine/settings/src/lib.rs:99`, `:118`; `coordinator_tmux/chat_backend.rs:955`, `:1037`)                                                | Keep existing Claude settings, add separate Codex model/effort settings, and validate against the adapter's advertised options. Reuse worker model metadata where its supported version matches; do not apply worker traffic selection. Equal effort labels are not equal reasoning expenditure.                                                                                                                                                                                                                                                                                                                                      |
| ACP transcript extensions (`coordinator-chat/src/reducer.rs:655`, `:954`, `:1203`, `:1484`)                                                                           | Standard chunks/tools remain reusable. Normalize Codex parent IDs, native child lifecycle, autonomous turns, compaction, errors and usage at an adapter-specific boundary. Preserve provenance and unknown fields as unknown; do not label every non-operator message as an engine instruction.                                                                                                                                                                                                                                                                                                                                       |
| Claude transcript filesystem and context accounting (`coordinator_handoff.rs:487`; `coordinator_state.rs:119`)                                                        | Persist active driver and source identity; discover only that provider's transcript. Prefer the retained sanitized Boss conversation for cross-driver recovery. Reuse Codex rollout normalization for archival/usage needs, never feed raw rollout records to the UI as ACP. Avoid counting both ACP usage and rollout usage.                                                                                                                                                                                                                                                                                                         |
| Binary, authentication, health and update assumptions (`chat_backend.rs:76`, `:479`, `:583`, `:1320`; `tools/boss/engine/app/src/app/coordinator_auto_upgrade.rs:20`) | Resolve Codex and its adapter explicitly; preserve isolation and credential redaction. Codex launch must not require installed Claude. Probe health/version for the actual driver; disable Claude-version-driven upgrade decisions for Codex. Missing auth uses existing inline connection/permission surfaces. No hidden provider change or browser launch on restart.                                                                                                                                                                                                                                                               |
| Peer inbox, slash commands and cancellation (`coordinator_tmux/inbox.rs:101`; ACP investigation, S10/S12)                                                             | Boss-origin messages already have an ACP route. Arbitrary Claude peer inbox traffic is not a transport for Codex; workers communicate through Boss. Document that difference. Preserve Stop behavior as far as the qualified runtime supports it; do not claim identical child-cancel semantics. `/compact` and credential redelivery need actual tests; other provider-specific slash commands remain provider-specific.                                                                                                                                                                                                             |

No recorded decision establishing cross-provider memory loading or authorization equivalence was found. These are unmade compatibility decisions, not missing historical justifications.

## Alternatives considered

| Option                                                        | Assessment                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| ------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Engine-owned ACP with the existing Codex adapter — chosen** | Fits the already-shipped host, journal, queue, permission cards and panel. Additional work is provider adaptation and qualification. The maintained Claude adapter patches are precedent for compatibility work; an adapter is not disqualified merely because patches might be needed.                                                                                                                                                                                                           |
| ACP client owned by the app                                   | Can stream the same content, but duplicates engine queue/replay ownership or adds a new ownership transfer when the app disconnects. Boss already keeps the coordinator alive independently of the app (`agent-host/src/lib.rs:1`); no requirement calls for moving that ownership.                                                                                                                                                                                                               |
| Codex TUI in the existing terminal pane                       | Viable for terminal interaction: Codex workers already launch a TUI with isolated configuration (`tools/boss/engine/driver/src/codex.rs:1200`, `:1220`), and Kiro workers launch `kiro-cli chat --v3` (`tools/boss/engine/driver/src/kiro.rs:3`, `:193`). It fails this project's unchanged native chat contract unless a second transcript/input bridge is built. Worker use is valid because workers do not promise the coordinator's chat cards, engine prompt receipts, or handoff authority. |
| Direct Codex app-server integration in the engine             | Viable: OpenAI documents authentication, approvals, history and streamed events over a JSONL transport. It would require another protocol-to-chat projection and turn-control implementation. The existing Codex ACP adapter already performs that translation; choose direct integration only if qualification demonstrates a contract the adapter cannot represent. Reusing the line host would still be possible.                                                                              |

The existing worker Codex and Kiro drivers are not interchangeable coordinator ACP drivers. Share executable/auth resolution, isolated home conventions, hook attestation, model metadata, error classification, and transcript normalization only at compatible lower-level seams. Do not reuse worker completion proposals, workspace leases, traffic allocation, or worker permissions. `tools/boss/acp_client/src/lib.rs:1` and `tools/boss/agent-host/src/lib.rs:1` supply the reusable protocol/hosting layer; the worker driver registry supplies useful runtime primitives, not the chat lifecycle.

External evidence: the [Codex adapter README](https://github.com/agentclientprotocol/codex-acp/blob/17caeb5725aa9416840cc1c087bdf0b8b0b56bc5/README.md) describes an ACP server backed by Codex app-server, image inputs and configurable approvals/model/effort. Its [subagent contract](https://github.com/agentclientprotocol/codex-acp/blob/17caeb5725aa9416840cc1c087bdf0b8b0b56bc5/docs/subagent-sessions.md) documents both standard and legacy AIR routes, with version-dependent cancellation. These are advertised interfaces, not Boss integration results. The [official app-server guide](https://developers.openai.com/codex/app-server/) establishes the direct-hosting alternative and version-specific schema generation. Do not treat upstream main as the release pin.

## Chosen approach

### Reuse the chat pipeline

Keep `app → engine ChatService → boss-agent-host → ACP adapter → model runtime`. Introduce an explicit coordinator driver identity (`claude` or `codex`), distinct from presentation backend (`chat` or `terminal`). V1 Codex supports the chat backend only. Legacy records without a driver mean Claude; existing Claude launch bytes and defaults stay covered by regression tests.

Within coordinator lifecycle code, dispatch preflight, session configuration, prompt filename, transcript source, version checks, and health interpretation by driver. Extract small focused files out of the already large `chat_backend.rs`; do not build a second queue, host, or generic worker-driver abstraction. Persist active driver and pinned runtime identity atomically with spawn metadata using the existing metadata store; the desired setting is not evidence of which process is running. On adoption, validate the journal/session identity against the active record before accepting input.

Package a pinned released `codex-acp` and compatible Codex runtime through Bazel and the existing bundle/worker-bin path. No startup `npx` downloads. Use an isolated coordinator `CODEX_HOME`, explicit credentials through the existing auth helpers, and a process tree owned by the host; a shared daemon outside that tree would break ancestry, teardown and recovery. The qualifying version determines exact configuration syntax.

Prefer the adapter's ACP v1 AIR route initially because that is the existing Boss reducer contract. Check behavior, not just identical capability strings. Standard ACP v2 migration is not required for this project. Missing required capabilities produce an actionable Codex preflight failure while leaving an existing coordinator intact; do not silently fall back to Claude and mislabel the experiment.

### Instructions, policy and private state

Factor the prompt's provider-specific wording from its shared behavioral content. Continue rendering Claude's file and settings; render a Codex `AGENTS.md` and permission configuration alongside them with identical policy intent. Include instructions for reading the existing memory index, responding to background completion, guidance provenance, and handoff freshness. Hash the exact active rendered instruction content for refresh detection.

Qualification must establish that the complete prompt and memory pointer are model-visible, permitted Boss operations work without spurious approvals, and non-precleared operations use the existing permission cards. Tool routing must not offer an unguarded path around shell policy. Reuse the worker's hook-trust library where hooks are needed, but verify the adapter-launched process actually loads them. Global/user hooks are not silently copied into a new trust domain.

Private authorization remains bound to the root coordinator generation. Never place it in `AGENTS.md`, reusable memory, shared environment variables, child briefs, or the switch recovery excerpt. The existing private prompt channel is necessary but not sufficient: root-to-child context inheritance must be checked. Failure blocks enabling Codex until a reviewed root-only authorization mechanism exists.

### Selection and quota-safe switching

Use registered engine settings `coordinator.driver = claude|codex` (default `claude`), `coordinator.codex_model`, and `coordinator.codex_effort`, leaving `coordinator.model`/`coordinator.effort` as Claude preferences. Expose them in the existing coordinator settings view; keep the pane and titlebar layout. The active model label must report the running generation, not a newly saved preference.

Add default-off engine feature flag `coordinator_codex`, visible through `bossctl flags`. All new routing, Codex admission and switch-specific gating is conditional on it. Disabled means the effective next-launch driver is Claude regardless of saved preference. It must not kill an active Codex session: the owner can switch back through the same reset action; the next explicit replacement uses Claude. Disabling native chat similarly requires an owner-confirmed return to Claude terminal, never launching Codex terminal by accident. Existing Claude gates retain their current behavior.

A setting change is staged until the owner applies it through the existing coordinator reset/confirmation flow. No app restart is needed; a fresh coordinator generation is required. Extend existing settings and reset requests rather than inventing a new RPC family. Switching follows this order:

1. Validate target auth, binary, capabilities and settings without disturbing the source. Snapshot source generation and desired target under the lifecycle lock; reject stale apply requests.
2. Normal switch: ask the source to write a fresh handoff using the existing verified request, then wait for that turn to finish. Leave the current session intact on failure.
3. Quota escape: offer the existing explicit force/reset path with clear wording that the last saved handoff will be used. This path makes **no model call to the exhausted source**. Preserve the last handoff and its timestamp, including missing/stale/unreadable states. Never mark an old handoff fresh.
4. Before replacement, persist a sanitized recovery excerpt from the source generation's Boss conversation: recent owner messages, final responses, and pending work references with provenance. Exclude credentials, thinking, raw tool dumps and private engine prompts. Use the existing brief size discipline and export a sanitized read-only recovery file for omitted history; a full context window is not portable. If no handoff exists, say so and recover from this evidence rather than inventing a summary attributed to the source model.
5. Retain composer drafts and attachment files. Return queued-but-unsent messages as drafts; do not automatically rerun commands or resend ambiguous in-flight turns across providers. Fence old callbacks and invalidate old reset/authorization requests before starting the target. Record interrupted child work as interrupted, not completed.
6. Deliver guidance, saved handoff, and recovery excerpt in the new initial brief; mint new root authorization separately. Preserve source history in that sanitized recovery export. Reuse the conversation projection/redaction helpers internally; do not broaden the existing background-only conversation RPC to interactive callers (`tools/boss/engine/app/src/app/coordinator_conversation.rs:1`, `:54`). The first response states freshness and unresolved work. If target startup fails after replacement, retain the recovery artifacts and allow retry or explicit return to Claude; no automatic provider loop.

This provides context continuity as retained evidence and explicit handoff, not lossless model-state migration. The quick path is preflight plus local persistence and target startup, with no source-model dependency. Measure latency rather than inventing a new timeout.

### Usage and unchanged presentation

Normalize Codex events to existing chat items, preserving tool IDs, parent identities, permission IDs, true turn boundaries and image references. Unknown usage or context limits stay unknown, not zero or a guessed Claude limit. Thread/session identity namespaces must prevent collisions on replay. Credentials must be redacted in both live and recovered views.

Route coordinator usage to the actual provider. Codex rollout parsing already exists for workers; reuse it where it supplies the needed totals and retain existing idempotence keys. ACP usage remains the live context source when qualified; do not also bill it as a separate transcript. Token Usage and the current pane must agree on provider/model and unavailable values. Claude-only auto-upgrade checks must not restart Codex because Claude was upgraded.

## Risks / open questions

- **Compatibility evidence is missing.** The upstream adapter advertises most needed capabilities, but this design did not launch it. The first task validates the selected route, not a comparative study disguised as validation. A failed load-bearing criterion stops subsequent enablement and requires a visible design amendment; it does not authorize direct app-server implementation by default.
- **Root credential isolation is decisive.** Codex subagents may inherit root context. Process ancestry and a private channel do not by themselves prove root-only authority. Qualification must try a child read/write attempt against a synthetic credential in an isolated engine. Do not reduce this to a prompt-obedience test.
- **Memory access changes mechanism.** Explicit file reading may retrieve different notes than Claude's automatic injection. Keep the same store and record this experimental difference; no claim of equal memory retrieval quality.
- **Cancellation is provider-dependent.** The adapter documents different v1/v2 child semantics. Preserve actual outcomes, and test that an interrupted coordinator remains usable and does not duplicate side effects.
- **Quota exhaustion leaves incomplete context.** A retained transcript can recover stated facts, not unspoken reasoning or unfinished side effects. The incoming coordinator must verify state before acting. Missing handoff must be visible but must not prevent the owner choosing the emergency switch.
- **Scope may change after qualification.** A new root authorization protocol or missing adapter lifecycle contract could exceed these estimates. Re-estimate and amend this design before scheduling implementation beyond the qualification result. No hidden extra subsystem is included in the estimates.

## Evaluation plan

Two separate questions are evaluated. First, qualify that the selected integration satisfies the coordinator contract; later, compare coordinator quality. Passing integration tests is not evidence that Codex is the better coordinator.

Qualification uses the pinned adapter and real Codex runtime, the real host/chat service, and an isolated engine. Exercise prompt markers, permitted and denied commands, screenshot understanding, root/child credential separation, background completion with an intervening owner message, permission answers, cancellation, compaction, reconnect, instruction refresh, and target startup failure. Use recorded native messages as fixtures for replay tests; synthetic fixtures supplement rather than replace the genuine path.

After integration, run both providers on the same small set of synthetic project scenarios: scope a vague request, review a design breakdown, respond to changed priorities while a child investigates, and resume an interrupted thread. Give each the same guidance revision, memory fixture and handoff. Record runtime/adapter versions, actual model/effort, missing-context differences, time to first useful response, unnecessary questions, incorrect state claims, and owner corrections. Summarize qualitatively; equal effort names do not make an equal-compute benchmark.

Exercise Claude→Codex and Codex→Claude with fresh, stale, missing and unreadable handoffs; include a forced switch with the source unable to answer, queued text plus image, active child work, and an ambiguous in-flight action. Use isolated credential/provider-failure injection for repeatability and a genuine target turn for continuity verification. Do not exhaust a production account to create evidence.

Final acceptance uses the actual app chat path connected to the isolated engine and the real adapter/runtime. Capture the existing titlebar, chat/tools, permission and attachment states using the quiet capture recipe, register screenshots, and verify no UI regression. This final gate blocks opt-in availability, not code already merged during earlier phases. Every earlier PR must test its own deliverables. The owner performs any later subjective production comparison; no implementation task writes private coordinator notes or touches production state.

## Proposed implementation task breakdown

Breakdown size: 7 entries (7 in-scope, 0 deferred) — adapter qualification and packaging, prompt/policy rendering, engine chat integration, provider usage, owner switching, and end-to-end acceptance are distinct reviewable capabilities with existing consumers.

Estimates include tests and build wiring, stay below 25 files and 1,500 changed lines each, and leave margin under the enforced 30-file limit in `BOSS_COORDINATOR.md` (“Sizing rows”). Existing settings, reset operations and metadata avoid a new RPC family or SQL column; introducing either requires re-estimating the documented 12–15-file RPC or migration costs. No new Rust crate is assumed. New paths are explicitly marked. Tasks are serial except packaging and instruction/policy work, which can run in parallel after qualification. Later runtime and switch work share lifecycle files and must preserve earlier changes when forward-porting.

### Qualify Codex ACP coordinator contracts

Validate the chosen engine-owned ACP route using a pinned candidate and real runtime against isolated fixtures. This is discovery of version-specific behavior and a gate for subsequent implementation, not a prototype coordinator shipped to users. Record failures and amend the design if root authority or asynchronous responsiveness cannot be met.

Major deliverables:

1. Reproducible Bazel probe covering instructions, approvals, images, background completion, root credential isolation and runtime ancestry.
2. Versioned evidence report and recorded sanitized native event fixtures identifying the compatible release and remaining gaps.

Likely changed files:

- `tools/boss/docs/investigations/codex-coordinator-acp-qualification.md` (new)
- `tools/boss/acp_client/src/bin/probe/codex_coordinator.rs` (new)
- `tools/boss/acp_client/src/bin/probe.rs`
- `tools/boss/acp_client/BUILD.bazel`
- `tools/boss/acp_client/testdata/codex_coordinator/*.jsonl` (~4 new files)
- `tools/boss/docs/designs/codex-as-an-optional-coordinator-driver.md`

Estimated size: ~9 files / ~950 changed lines

Effort: large

Dependencies: none

Scope: in-scope

### Package the qualified Codex ACP runtime

Build and bundle the qualified released adapter with pinned dependencies, an explicit compatible Codex executable, and installed/runfiles resolution. Exercise the packaged binary through the existing ACP probe so the package is independently reviewable before coordinator routing exists.

Major deliverables:

1. Hermetic Bazel adapter packaging, license inclusion, signing and bundle payload integration.
2. Worker-bin resolution and packaged initialize/version smoke tests without a production login.

Likely changed files:

- `tools/boss/codex-agent-acp/BUILD.bazel` (new)
- `tools/boss/codex-agent-acp/repositories.bzl` (new)
- `tools/boss/codex-agent-acp/source.BUILD` (new)
- `tools/boss/codex-agent-acp/adapter_test.sh` (new)
- `tools/boss/codex-agent-acp/README.md` (new)
- `tools/boss/codex-agent-acp/LICENSE` (new)
- `MODULE.bazel`
- `MODULE.bazel.lock`
- `tools/boss/engine/worker-bin/src/lib.rs`
- `tools/boss/engine/worker-bin/BUILD.bazel`
- `tools/boss/app-macos/BUILD.bazel`
- `tools/boss/installer/BUILD.bazel`
- `tools/boss/installer/boss_pkg_payload_contains_engine_binary_test.sh`

Estimated size: ~13 files / ~850 changed lines

Effort: medium

Dependencies: Qualify Codex ACP coordinator contracts

Scope: in-scope

### Render coordinator instructions and permissions for Codex

Extend the real session renderer and fixture consumer to produce Codex instructions and a qualified coordinator permission profile from shared policy content. Keep Claude output stable, explicitly load the existing memory index, and verify the runtime receives the complete prompt. Production selection remains unavailable until runtime integration lands.

Major deliverables:

1. Provider-specific prompt wording and artifacts with shared guidance/handoff invariants and memory reference.
2. Permission profile generation and hook attestation reuse where required, tested through the qualified runtime for allowed and denied operations.

Likely changed files:

- `tools/boss/app-macos/Sources/Ghostty/BossPaneModel.swift`
- `tools/boss/app-macos/Sources/Ghostty/CoordinatorInstructions.swift` (new)
- `tools/boss/app-macos/Tests/BossTests/CoordinatorInstructionsTests.swift` (new)
- `tools/boss/app-macos/BUILD.bazel`
- `tools/boss/engine/core/src/coordinator_tmux/codex_policy.rs` (new)
- `tools/boss/engine/core/src/coordinator_tmux.rs`
- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/codex-hook-trust/src/lib.rs`
- `tools/boss/engine/codex-hook-trust/src/tests.rs`
- `tools/boss/acp_client/src/bin/probe/codex_coordinator.rs`

Estimated size: ~10 files / ~1100 changed lines

Effort: large

Dependencies: Qualify Codex ACP coordinator contracts

Scope: in-scope

### Integrate Codex into the engine chat lifecycle

Launch the packaged adapter through the existing host and chat service with driver-aware initialization, identity, event interpretation and recovery. Introduce the default-off engine flag and internal driver selection exercised by real isolated fixtures; owner-facing switching is a later consumer. Preserve Claude behavior and keep unsupported Codex capability failures local to the optional route.

Major deliverables:

1. Driver-aware launch/adoption, isolated runtime home/auth, active metadata and instruction nudges under `coordinator_codex`.
2. Codex event projection into existing chat/permission/image/agent items with replay and turn-boundary tests.
3. Root-authorized handoff delivery and correct provider health/version handling through the genuine host path.

Likely changed files:

- `tools/boss/engine/core/src/coordinator_tmux.rs`
- `tools/boss/engine/core/src/coordinator_tmux/chat_backend.rs`
- `tools/boss/engine/core/src/coordinator_tmux/codex_backend.rs` (new)
- `tools/boss/engine/core/src/coordinator_tmux/codex_backend_tests.rs` (new)
- `tools/boss/engine/core/src/coordinator_tmux/session_start.rs`
- `tools/boss/engine/core/src/coordinator_tmux/prompt_nudge.rs`
- `tools/boss/engine/core/src/coordinator_handoff.rs`
- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/coordinator-chat/src/reducer.rs`
- `tools/boss/engine/coordinator-chat/src/reducer/codex.rs` (new)
- `tools/boss/engine/coordinator-chat/src/reducer/agents.rs`
- `tools/boss/engine/coordinator-chat/src/reducer_tests.rs`
- `tools/boss/engine/coordinator-chat/BUILD.bazel`
- `tools/boss/engine/feature-flags/src/lib.rs`
- `tools/boss/engine/feature-flags/src/flags/coordinator_codex.rs` (new)
- `tools/boss/engine/work-db/src/coordinator_tmux.rs`
- `tools/boss/engine/app/src/app/coordinator_state.rs`
- `tools/boss/engine/app/src/app/coordinator_auto_upgrade.rs`
- `tools/boss/engine/app/src/app/coordinator_handoff.rs`
- `tools/boss/engine/app/src/app/tests/coordinator_handoff.rs`
- `tools/boss/engine/app/BUILD.bazel`

Estimated size: ~21 files / ~1450 changed lines

Effort: large

Dependencies: Package the qualified Codex ACP runtime; Render coordinator instructions and permissions for Codex

Scope: in-scope

### Attribute coordinator usage to the active provider

Extend the existing coordinator usage pipeline to read Codex sources without double-counting ACP and rollout data. Keep the existing Token Usage UI and live context presentation accurate for both drivers, including unknown usage and context limits.

Major deliverables:

1. Provider-aware transcript discovery and idempotent token accounting using existing Codex normalization.
2. App-visible provider/model/context values and regression coverage for replay and reconnect.

Likely changed files:

- `tools/boss/engine/core/src/coordinator_usage.rs`
- `tools/boss/engine/core/src/coordinator_usage_codex.rs` (new)
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/core/src/coordinator_usage_context_tests.rs`
- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/app/src/app/coordinator_state.rs`
- `tools/boss/engine/coordinator-chat/src/reducer/usage_tests.rs`
- `tools/boss/engine/coordinator-chat/src/reducer/codex.rs`
- `tools/boss/app-macos/Sources/CoordinatorChat/CoordinatorChatModel.swift`
- `tools/boss/app-macos/Tests/BossTests/CoordinatorChatModelTests.swift`

Estimated size: ~10 files / ~850 changed lines

Effort: medium

Dependencies: Integrate Codex into the engine chat lifecycle

Scope: in-scope

### Add owner-controlled switching with quota-safe continuity

Expose the driver and provider-specific model preferences in existing coordinator settings, and extend the current reset flow to apply a staged selection. Preserve handoff/history, drafts and attachments; support an explicit no-source-model-call switch when quota is exhausted. Keep the pane layout and rendering unchanged and gate all new routing on the engine flag.

Major deliverables:

1. Settings selection and active-versus-desired identity with Claude defaults, validation and runtime kill-switch behavior.
2. Preflight, fresh-handoff normal switch and explicit forced recovery path with sanitized prior conversation and generation fencing.
3. Integration tests and actual UI captures for both directions, failed target startup, stale handoff and pending attachments.

Likely changed files:

- `tools/boss/engine/settings/src/lib.rs`
- `tools/boss/engine/settings/src/coordinator_driver.rs` (new)
- `tools/boss/engine/app/src/app/sessions.rs`
- `tools/boss/engine/app/src/app/coordinator_state.rs`
- `tools/boss/engine/app/src/app/coordinator_conversation.rs`
- `tools/boss/engine/app/src/app/coordinator_chat.rs`
- `tools/boss/engine/app/src/app/tests/coordinator_reset.rs`
- `tools/boss/engine/app/src/app/tests/coordinator_reset/codex_switch.rs` (new)
- `tools/boss/engine/core/src/coordinator_tmux/reset_handoff.rs`
- `tools/boss/engine/core/src/coordinator_tmux/session_start.rs`
- `tools/boss/engine/core/src/coordinator_handoff.rs`
- `tools/boss/engine/coordinator-chat/src/conversation.rs`
- `tools/boss/engine/coordinator-chat/src/service.rs`
- `tools/boss/app-macos/Sources/Settings/CoordinatorModelSettingsView.swift`
- `tools/boss/app-macos/Sources/ChatViewModel+BossSession.swift`
- `tools/boss/app-macos/Sources/ChatViewModel+CoordinatorChat.swift`
- `tools/boss/app-macos/Sources/CoordinatorChat/CoordinatorChatModel.swift`
- `tools/boss/app-macos/Tests/BossTests/CoordinatorSettingsTests.swift`
- `tools/boss/app-macos/Tests/BossTests/CoordinatorChatSendStateTests.swift`
- `tools/boss/app-macos/Tests/BossTests/CoordinatorChatAttachmentTests.swift`
- `tools/boss/docs/coordinator-session-handoff.md`
- `tools/boss/docs/runbooks/coordinator-driver-switch.md` (new)

Estimated size: ~22 files / ~1450 changed lines

Effort: large

Dependencies: Attribute coordinator usage to the active provider

Scope: in-scope

### Verify the integrated coordinator and publish comparison evidence

Run the genuine isolated app/engine/host/adapter path for both drivers and the quota-escape matrix, using reusable scenarios in the repository. Record acceptance and qualitative comparison evidence before enabling the owner opt-in; leave the default-off flag unchanged. This is the integration acceptance campaign, not a substitute for tests in earlier PRs.

Major deliverables:

1. Bazel end-to-end scenarios for switching, background responsiveness, permissions, images, recovery and credential isolation.
2. Repo acceptance ledger with pinned versions, command results, screenshot captions, observed continuity limits and qualitative comparison rubric.

Likely changed files:

- `tools/boss/engine/core/tests/coordinator_codex_live.rs` (new)
- `tools/boss/engine/core/tests/coordinator_chat_handoff_live.rs`
- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/app-macos/Sources/BossCoordinatorChatCapture.swift`
- `tools/boss/app-macos/Tests/BossTests/CoordinatorChatTurnReplayTests.swift`
- `tools/boss/app-macos/BUILD.bazel`
- `tools/boss/docs/designs/codex-coordinator-acceptance-ledger.md` (new)
- `tools/boss/docs/runbooks/coordinator-driver-switch.md`

Estimated size: ~8 files / ~1000 changed lines

Effort: large

Dependencies: Add owner-controlled switching with quota-safe continuity

Scope: in-scope
