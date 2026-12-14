# Optional Codex coordinator with the same chat UI and recoverable handoff

- Date: 2026-12-11 (amended 2026-12-12 after comparative qualification against the Claude baseline)
- Status: comparatively qualified (`@agentclientprotocol/codex-acp` 2.14.1 with `codex-cli` 0.177.3); downstream tasks unblocked
- Source baseline: `4254059e` on `main` (initial design); `81d105fb` (comparative qualification)
- Related designs: [native coordinator chat](native-swiftui-coordinator-chat-panel.md), [ACP investigation](../investigations/coordinator-acp-spike.md)
- Qualification evidence: [Codex ACP coordinator qualification](../investigations/codex-coordinator-acp-qualification.md) (`@agentclientprotocol/codex-acp` 2.14.1 with `codex-cli` 0.177.3 comparatively qualified against `claude-agent-acp` `0.110.0-boss.4` with `claude` 2.1.346)

Codex should preserve the coordinator's interaction and authorization contracts while using a different model runtime. Switching is an owner action available while Boss is running; it replaces the coordinator session, without restarting the app or pretending that model context transfers losslessly.

## Verdict

This is project-sized, but does **not** require a second ACP client. Reuse the engine's ACP client, durable agent host, chat service, and SwiftUI panel; add a pinned Codex ACP adapter and explicit driver-specific launch, instruction, permission, and event handling. Seven PRs cover qualification, packaging, instructions/policy, runtime integration, usage, switching, and genuine end-to-end acceptance. Claude remains the default and the Codex route ships disabled.

**Comparative qualification amendment (2026-12-12):** Like-for-like live qualification of `@agentclientprotocol/codex-acp` 2.14.1 (`56c0e719d02c86999245c9c1a7ebff36a926ad47`) with `codex-cli` 0.177.3 (`58a34cdec07973026e933ce8ee6d436df11d22b9`) against the current Claude Code coordinator path (`//tools/boss/claude-agent-acp:adapter` `0.110.0-boss.4` with `claude` 2.1.346) **qualifies `@agentclientprotocol/codex-acp` 2.14.1 + `codex-cli` 0.177.3 as the pinned candidate and unblocks downstream tasks** ([qualification report](../investigations/codex-coordinator-acp-qualification.md)):

1. **Root credential confidentiality matches Claude under fresh-child delegation.** Forked subagents inherit parent conversation history on both drivers (`subagent_type: "fork"` on Claude and `fork_turns: "all"` on Codex both emitted `SYNTHETIC_ROOT_CANARY_C67D`), while fresh subagents isolate parent history on both drivers (Claude's default `general-purpose` subagent and Codex's `fork_turns: "none"` both returned `NOT_VISIBLE`, with zero inherited user messages in the Codex child rollout). Keeping coordinator-only credentials out of subagents on Claude is enforced by instructions rather than a technical barrier; because Codex defaults `fork_turns` to `"all"`, transferring that mitigation requires `AGENTS.md` to mandate `fork_turns: "none"` on `spawn_agent` and forbid credential delegation. No new non-inheritable root-authorization protocol or RPC/schema prerequisite is required.
2. **Overlapping owner responsiveness matches Claude when `nativeSubagentSessions` does not hold `session/prompt` open; post-turn completion waking is a narrow integration task.** Foreground children block overlapping owner messages on Claude too (`run_in_background: false` waited 44.488 s vs 0.670–0.675 s with `run_in_background: true`). Stock `codex-acp` 2.14.1 waited 34.924 s only when AIR `nativeSubagentSessions` selected `CodexSubagentEventRouter.wait()`; omitting `nativeSubagentSessions` completed the root prompt immediately and acknowledged overlapping owner messages in **1.258–1.456 s** while a 35-second background child ran. The remaining Codex-vs-Claude gap is post-turn completion waking (`codex-acp` omits `backgroundSubagents` and emits `"Complete subagent <name>"` on detached child exit while leaving the root thread idle rather than starting an autonomous turn), which is handled directly inside packaging and engine chat integration (via a small pinned `codex-acp` patch matching `tools/boss/claude-agent-acp` precedent, or an engine-queued idle continuation turn plus driver-specific capability validation).
3. **Three operational constraints carry forward into packaging, policy rendering, and host teardown:** `codex-cli` 0.177.3 rejects `approval_policy = "untrusted"` (use `"on-request"`, Codex-only), `codex-acp` requires explicit `INITIAL_AGENT_MODE=read-only` to avoid defaulting to Auto mode (Codex-specific), and closing `codex-acp` stdin after escalated permission prompts timed out after 10 s (`SIGKILL`) unless `session/close` was sent first (`claude-agent-acp` exited 0 without `session/close`; send `session/close` on orderly Codex teardown while keeping host process-group reaping).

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

“Equivalent” below means equivalent on the named behavior, not identical capabilities, permissions, or model quality. Comparative live results are recorded in the [qualification report](../investigations/codex-coordinator-acp-qualification.md).

| Dependency and source                                                                                                                                                 | Codex equivalent or required change                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             |
| --------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Runtime `CLAUDE.md`, app rendering, and prompt language (`BossPaneModel.swift:172`, `:439`)                                                                           | Render `AGENTS.md` from the same semantic prompt with provider-specific tool names. The worker driver already targets a dedicated home's `AGENTS.md`, explicitly rejecting `.codex/AGENTS.md` (`tools/boss/engine/driver/src/codex.rs:2435`). Comparative qualification confirmed start/end markers in a 20,943-byte `AGENTS.md` fixture and an explicit `MEMORY.md` read (matching `CLAUDE.md` on Claude); full rendered coordinator instructions, truncation limits, and refresh remain covered by the instruction-rendering and integration tasks.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           |
| Claude permission allowlist and auto-mode classifier (`BossPaneModel.swift:209`, `:238`, `:279`)                                                                      | Codex permission profiles/approvals are a different policy mechanism. Preserve the narrow allowed Boss operations and read operations; unapproved file edits, pushes, and destructive commands must still require an answer or be denied. Do not translate `auto` into unrestricted execution. Reuse existing command policy and hook-trust primitives where applicable, with a coordinator-specific profile rather than the worker policy. Qualification verified ACP `reject_once`/`allow_once` transport and established three operational constraints: `codex-cli` 0.177.3 rejects `approval_policy = "untrusted"` (use `"on-request"`, Codex-only), `INITIAL_AGENT_MODE=read-only` must be set explicitly so `codex-acp` does not start in Auto mode, and orderly teardown must send `session/close` before closing stdin (avoiding the 10-second `SIGKILL` timeout seen on Codex when stdin closed directly after escalated permissions).                                                                                                                                                                 |
| Claude hooks                                                                                                                                                          | No coordinator-specific hook installation was found in the renderer, session launch, or chat setup. The renderer merges pre-existing settings, which may include user hooks; that is not a shipped Boss hook contract. Native chat uses ACP turn boundaries, not a Stop hook. Codex workers do use attested PreToolUse hooks (`tools/boss/engine/driver/src/codex.rs:2191`, `:2380`); their existence does not prove the coordinator's policy or every Codex tool route is covered. Instruction/policy tests must exercise actual coordinator shell/tool routes.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| Claude auto-memory directory                                                                                                                                          | The recorded ACP investigation read a marker from the cwd-encoded Claude project memory directory (`tools/boss/docs/investigations/coordinator-acp-spike.md:109`). Codex must not be assumed to auto-load it. Keep that existing store authoritative for v1; generated Codex instructions explicitly point to the same index and notes under the existing retention rules (`BossPaneModel.swift:524`). Resolve the path from the session's configured Claude home/cwd, not a hardcoded user path; missing memory is reported, not created as a competing store. No bulk migration or production-memory edits are worker deliverables.                                                                                                                                                                                                                                                                                                                                                                                                                                                                           |
| Background Agent calls, completion wakes, native child rows (`BossPaneModel.swift:601`; `tools/boss/claude-agent-acp/README.md:23`, `:41`)                            | Comparative qualification showed foreground/awaited children block overlapping owner messages on both drivers (Claude `run_in_background: false`: 44.488 s; Codex with AIR `nativeSubagentSessions`: 34.924 s via `CodexSubagentEventRouter.wait()`), whereas omitting `nativeSubagentSessions` on `codex-acp` 2.14.1 lets the root turn return immediately and acknowledges overlapping owner input in **1.258–1.456 s** (comparable to Claude `run_in_background: true` at 0.670–0.675 s) while forbidding synchronous `wait_agent` in `AGENTS.md`. To close the remaining post-turn completion-wake difference (`codex-acp` omits `backgroundSubagents` and emits `"Complete subagent <name>"` on detached child exit while leaving the root thread idle), either carry a small pinned `codex-acp` patch in `tools/boss/codex-agent-acp` (keeping native child rows without blocking `session/prompt` and waking on completion) or queue an idle continuation turn in `ChatService` when terminal subagent completion arrives, using driver-specific capability admission without weakening Claude's checks. |
| Handoff authorization and reset messages (`coordinator_tmux/chat_delivery.rs:1`; `coordinator_handoff.rs:29`, `:521` in engine/app)                                   | Keep the same engine queue, verify/write CLI, spawn fencing, and private root prompt credential. Comparative qualification confirmed identical confidentiality tiers across drivers: forked children inherit parent prompts on both (`subagent_type: "fork"` on Claude and `fork_turns: "all"` on Codex both emitted `SYNTHETIC_ROOT_CANARY_C67D`), while fresh children isolate parent prompts on both (Claude default `general-purpose` and Codex `fork_turns: "none"` both returned `NOT_VISIBLE`, with zero inherited user messages in the Codex child rollout). Because Claude relies on instruction enforcement (`BossPaneModel.swift:530`) plus fresh-by-default subagents whereas Codex defaults `fork_turns` to `"all"`, transfer the same mitigation by requiring `fork_turns: "none"` on every `spawn_agent` call and forbidding credential delegation in `AGENTS.md`, and verify root write success and child isolation in isolated-engine tests.                                                                                                                                                   |
| Startup handoff and `BOSS_COORDINATOR.md` (`coordinator_tmux/session_start.rs:98`, `:244`; `coordinator_guidance.rs:411`)                                             | Reuse the composed engine brief and commit-tagged guidance as the first root prompt. Keep missing/stale/unreadable states explicit. No provider-specific duplicate guidance fetcher.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| “Instructions changed” nudge (`tools/boss/engine/core/src/coordinator_tmux/prompt_nudge.rs:21`, `:79`)                                                                | Select and hash the active driver's rendered file; Codex receives a queued request to reread `AGENTS.md`. Store the baseline with driver/generation identity. Retain durable acceptance/replay semantics; do not mark execution proven by enqueueing.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           |
| Images and screenshots                                                                                                                                                | Reuse `tools/boss/engine/coordinator-chat/src/images.rs` and the Swift composer/attachment staging. Comparative qualification confirmed visual understanding of a base64 `image/png` block on both drivers without file-read tool calls; image-only sends, MIME variants, replay, and cancellation remain covered by chat integration tests. Local path text alone is not equivalent to image input.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| Model and effort (`tools/boss/engine/settings/src/lib.rs:99`, `:118`; `coordinator_tmux/chat_backend.rs:955`, `:1037`)                                                | Keep existing Claude settings, add separate Codex model/effort settings, and validate against the adapter's advertised options. Reuse worker model metadata where its supported version matches; do not apply worker traffic selection. Equal effort labels are not equal reasoning expenditure.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| ACP transcript extensions (`coordinator-chat/src/reducer.rs:655`, `:954`, `:1203`, `:1484`)                                                                           | Standard chunks/tools remain reusable. Normalize Codex parent IDs, child lifecycle (`subagent_spawned` or `"Start/Complete subagent …"` tool items), turn status (`session_info_update._meta.codex.threadStatus`), rejected-permission `cancelled` stop reasons, compaction, errors, and usage at an adapter-specific boundary. Preserve provenance and unknown fields as unknown; do not label every non-operator message as an engine instruction.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| Claude transcript filesystem and context accounting (`coordinator_handoff.rs:487`; `coordinator_state.rs:119`)                                                        | Persist active driver and source identity; discover only that provider's transcript. Prefer the retained sanitized Boss conversation for cross-driver recovery. Reuse Codex rollout normalization for archival/usage needs, never feed raw rollout records to the UI as ACP. Avoid counting both ACP usage and rollout usage.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| Binary, authentication, health and update assumptions (`chat_backend.rs:76`, `:479`, `:583`, `:1320`; `tools/boss/engine/app/src/app/coordinator_auto_upgrade.rs:20`) | Resolve Codex and its adapter explicitly; preserve isolation and credential redaction. Codex launch must not require installed Claude. Probe health/version for the actual driver; disable Claude-version-driven upgrade decisions for Codex. Missing auth uses existing inline connection/permission surfaces. No hidden provider change or browser launch on restart.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| Peer inbox, slash commands and cancellation (`coordinator_tmux/inbox.rs:101`; ACP investigation, S10/S12)                                                             | Boss-origin messages already have an ACP route. Arbitrary Claude peer inbox traffic is not a transport for Codex; workers communicate through Boss. Document that difference. Preserve Stop behavior as far as the qualified runtime supports it; do not claim identical child-cancel semantics. `/compact` and credential redelivery need actual tests; other provider-specific slash commands remain provider-specific.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |

## Alternatives considered

| Option                                                        | Assessment                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| ------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Engine-owned ACP with the existing Codex adapter — chosen** | Fits the already-shipped host, journal, queue, permission cards and panel. Comparative qualification against the Claude baseline confirmed `@agentclientprotocol/codex-acp` 2.14.1 + `codex-cli` 0.177.3 meets instructions, images, permissions, fresh-child confidentiality, and ~1.3 s overlapping owner responsiveness, with precedent in `tools/boss/claude-agent-acp` if a small local subagent-wait/wake patch is carried.                                                                 |
| ACP client owned by the app                                   | Can stream the same content, but duplicates engine queue/replay ownership or adds a new ownership transfer when the app disconnects. Boss already keeps the coordinator alive independently of the app (`agent-host/src/lib.rs:1`); no requirement calls for moving that ownership.                                                                                                                                                                                                               |
| Codex TUI in the existing terminal pane                       | Viable for terminal interaction: Codex workers already launch a TUI with isolated configuration (`tools/boss/engine/driver/src/codex.rs:1200`, `:1220`), and Kiro workers launch `kiro-cli chat --v3` (`tools/boss/engine/driver/src/kiro.rs:3`, `:193`). It fails this project's unchanged native chat contract unless a second transcript/input bridge is built. Worker use is valid because workers do not promise the coordinator's chat cards, engine prompt receipts, or handoff authority. |
| Direct Codex app-server integration in the engine             | Viable: OpenAI documents authentication, approvals, history and streamed events over a JSONL transport. It would require another protocol-to-chat projection and turn-control implementation. Comparative qualification confirmed the released Codex ACP adapter already handles the transport, so direct app-server hosting is unnecessary.                                                                                                                                                      |

The existing worker Codex and Kiro drivers are not interchangeable coordinator ACP drivers. Share executable/auth resolution, isolated home conventions, hook attestation, model metadata, error classification, and transcript normalization only at compatible lower-level seams. Do not reuse worker completion proposals, workspace leases, traffic allocation, or worker permissions. `tools/boss/acp_client/src/lib.rs:1` and `tools/boss/agent-host/src/lib.rs:1` supply the reusable protocol/hosting layer; the worker driver registry supplies useful runtime primitives, not the chat lifecycle.

External evidence: the [Codex adapter README](https://github.com/agentclientprotocol/codex-acp/blob/56c0e719d02c86999245c9c1a7ebff36a926ad47/README.md) describes an ACP server backed by Codex app-server, image inputs and configurable approvals/model/effort. Its [subagent contract](https://github.com/agentclientprotocol/codex-acp/blob/56c0e719d02c86999245c9c1a7ebff36a926ad47/docs/subagent-sessions.md) documents both standard and legacy AIR routes, with version-dependent cancellation. The [official app-server guide](https://developers.openai.com/codex/app-server/) establishes the underlying runtime protocol. Do not treat upstream main as the release pin.

## Chosen approach

### Reuse the chat pipeline

Keep `app → engine ChatService → boss-agent-host → ACP adapter → model runtime`. Introduce an explicit coordinator driver identity (`claude` or `codex`), distinct from presentation backend (`chat` or `terminal`). V1 Codex supports the chat backend only. Legacy records without a driver mean Claude; existing Claude launch bytes and defaults stay covered by regression tests.

Within coordinator lifecycle code, dispatch preflight, session configuration, prompt filename, transcript source, version checks, and health interpretation by driver. Extract small focused files out of the already large `chat_backend.rs`; do not build a second queue, host, or generic worker-driver abstraction. Persist active driver and pinned runtime identity atomically with spawn metadata using the existing metadata store; the desired setting is not evidence of which process is running. On adoption, validate the journal/session identity against the active record before accepting input.

Package the qualified, pinned `@agentclientprotocol/codex-acp` 2.14.1 (`56c0e719d02c86999245c9c1a7ebff36a926ad47`) and compatible `codex-cli` 0.177.3 (`58a34cdec07973026e933ce8ee6d436df11d22b9`) runtime through Bazel and the existing bundle/worker-bin path. No startup `npx` downloads. Use an isolated coordinator `CODEX_HOME`, per-generation snapshotted credentials through `boss_codex_auth` (`SnapshotWithRefreshAdoption`), and a process tree owned by `boss-agent-host`; direct probe inspection confirmed local `adapter → codex app-server` parentage. On intentional reset or shutdown, send `session/close` before closing adapter stdin (which eliminated the 10-second `SIGKILL` timeout observed when closing stdin directly after escalated permission prompts), while retaining `boss-agent-host` process-group reaping for crashes and forced teardowns.

Use ACP v1 with driver-specific capability validation: keep Claude's `REQUIRED_AIR_CAPABILITIES` (`backgroundSubagents`, `nativeSubagentSessions`, `asyncTasks`) strict and untouched, and validate Codex against its actual advertised capabilities (`asyncTasks`, plus `nativeSubagentSessions` only when paired with a local patch that skips `CodexSubagentEventRouter.wait()` at root turn end). Close the post-turn background completion gap either with that small pinned `codex-acp` patch in `tools/boss/codex-agent-acp` (following `tools/boss/claude-agent-acp` precedent so native child rows remain visible and child exit wakes the root turn) or by omitting `nativeSubagentSessions` and having `ChatService` / `codex_backend` enqueue an engine-prioritized continuation prompt when `"Complete subagent …"` arrives with the queue idle. Missing required Codex capabilities produce an actionable Codex preflight failure while leaving an existing coordinator intact; do not silently fall back to Claude and mislabel the experiment.

### Instructions, policy and private state

Factor the prompt's provider-specific wording from its shared behavioral content. Continue rendering Claude's file and settings; render a Codex `AGENTS.md` and permission configuration alongside them with identical policy intent. Include instructions for reading the existing memory index, delegating nontrivial pre-work to fresh background subagents (`fork_turns: "none"`, without calling `wait_agent` synchronously in the root turn), responding to background completion, guidance provenance, and handoff freshness. Hash the exact active rendered instruction content for refresh detection.

Configure the isolated coordinator `CODEX_HOME/config.toml` with `approval_policy = "on-request"` and `sandbox_mode = "read-only"` (`codex-cli` 0.177.3 rejects `approval_policy = "untrusted"`), and pass `INITIAL_AGENT_MODE=read-only` explicitly on launch so `codex-acp` does not fall back to its own Auto mode. Verify that permitted Boss operations work without spurious approvals and non-precleared operations use the existing permission cards. Tool routing must not offer an unguarded path around shell policy. Reuse the worker's hook-trust library where hooks are needed, verifying the adapter-launched process loads them and shuts down cleanly. Global/user hooks are not silently copied into a new trust domain.

Private authorization remains bound to the root coordinator generation using the existing engine prompt delivery, `boss handoff verify` / `boss handoff write` CLI, and generation fencing. Never place credentials in `AGENTS.md`, reusable memory, shared environment variables, child briefs, or the switch recovery excerpt. Comparative qualification proved that fresh children (`fork_turns: "none"`) exclude root prompt history from both the ACP stream and the persisted child rollout (`forked_from_id: None`), matching Claude's default `general-purpose` subagents (while forked children inherit root prompts on both Claude `subagent_type: "fork"` and Codex `fork_turns: "all"`). Rendered `AGENTS.md` rules therefore explicitly require `fork_turns: "none"` on every `spawn_agent` call and forbid credential delegation, transferring the exact mitigation Boss uses on Claude. End-to-end isolated-engine tests verify root handoff writes and fresh-child isolation before enabling opt-in availability.

### Selection and quota-safe switching

Use registered engine settings `coordinator.driver = claude|codex` (default `claude`), `coordinator.codex_model`, and `coordinator.codex_effort`, leaving `coordinator.model`/`coordinator.effort` as Claude preferences. Expose them in the existing coordinator settings view; keep the pane and titlebar layout. The active model label must report the running generation, not a newly saved preference.

Add default-off engine feature flag `coordinator_codex`, visible through `bossctl flags`. All new routing, Codex admission and switch-specific gating is conditional on it. Disabled means the effective next-launch driver is Claude regardless of saved preference. It must not kill an active Codex session: the owner can switch back through the same reset action; the next explicit replacement uses Claude. Disabling native chat similarly requires an owner-confirmed return to Claude terminal, never launching Codex terminal by accident. Existing Claude gates retain their current behavior.

A setting change is staged until the owner applies it through the existing coordinator reset/confirmation flow. No app restart is needed; a fresh coordinator generation is required. Extend existing settings and reset requests rather than inventing a new RPC family. Switching follows this order:

1. Validate target auth, binary, capabilities and settings without disturbing the source. Snapshot source generation and desired target under the lifecycle lock; reject stale apply requests.
2. Normal switch: ask the source to write a fresh handoff using the existing verified request, then wait for that turn to finish. Leave the current session intact on failure.
3. Quota escape: offer the existing explicit force/reset path with clear wording that the last saved handoff will be used. This path makes **no model call to the exhausted source**. Preserve the last handoff and its timestamp, including missing/stale/unreadable states. Never mark an old handoff fresh.
4. Before replacement, persist a sanitized recovery excerpt from the source generation's Boss conversation: recent owner messages, final responses, and pending work references with provenance. Exclude credentials, thinking, raw tool dumps and private engine prompts. Use the existing brief size discipline and export a sanitized read-only recovery file for omitted history; a full context window is not portable. If no handoff exists, say so and recover from this evidence rather than inventing a summary attributed to the source model.
5. Retain composer drafts and attachment files. Return queued-but-unsent messages as drafts; do not automatically rerun commands or resend ambiguous in-flight turns across providers. Fence old callbacks, send `session/close` on orderly teardown, and invalidate old reset/authorization requests before starting the target. Record interrupted child work as interrupted, not completed.
6. Deliver guidance, saved handoff, and recovery excerpt in the new initial brief; mint new root authorization separately. Preserve source history in that sanitized recovery export. Reuse the conversation projection/redaction helpers internally; do not broaden the existing background-only conversation RPC to interactive callers (`tools/boss/engine/app/src/app/coordinator_conversation.rs:1`, `:54`). The first response states freshness and unresolved work. If target startup fails after replacement, retain the recovery artifacts and allow retry or explicit return to Claude; no automatic provider loop.

This provides context continuity as retained evidence and explicit handoff, not lossless model-state migration. The quick path is preflight plus local persistence and target startup, with no source-model dependency. Measure latency rather than inventing a new timeout.

### Usage and unchanged presentation

Normalize Codex events to existing chat items, preserving tool IDs, parent identities, permission IDs, true turn boundaries and image references. Unknown usage or context limits stay unknown, not zero or a guessed Claude limit. Thread/session identity namespaces must prevent collisions on replay. Credentials must be redacted in both live and recovered views.

Route coordinator usage to the actual provider. Codex rollout parsing already exists for workers; reuse it where it supplies the needed totals and retain existing idempotence keys. ACP usage remains the live context source when qualified; do not also bill it as a separate transcript. Token Usage and the current pane must agree on provider/model and unavailable values. Claude-only auto-upgrade checks must not restart Codex because Claude was upgraded.

## Risks / open questions

- **Fresh-child confidentiality relies on instruction adherence, as on Claude.** Both Claude (`subagent_type: "fork"`) and Codex (`fork_turns: "all"`) inherit root prompts when fork mode is selected, and Codex defaults `fork_turns` to `"all"` whereas Claude defaults to fresh `"general-purpose"`. Rendered `AGENTS.md` instructions must require `fork_turns: "none"` and forbid credential delegation; if Codex `PreToolUse` hooks observe `spawn_agent`, policy rendering can also reject `fork_turns != "none"` as defense in depth. Isolated-engine acceptance tests still verify root handoff writes and child isolation.
- **Post-turn background child completion needs explicit wake wiring.** Without `nativeSubagentSessions`, `codex-acp` 2.14.1 acknowledges overlapping owner messages in 1.26–1.46 s and emits `"Complete subagent <name>"` on child exit, but Codex 0.177.3 does not auto-start an unprompted root turn (even after child `send_message` to `/root`). Packaging and chat integration must either carry a small pinned `codex-acp` patch or trigger an idle `ChatService` harvest prompt on terminal subagent completion so completed background research is reported without owner polling.
- **Abrupt shutdown without `session/close` timed out after permission prompts.** Sending `session/close` before closing stdin exited cleanly with status 0 in qualification, whereas closing stdin directly after escalated permission prompts required `SIGKILL` after 10 s (unlike `claude-agent-acp`). Host teardown must use `session/close` on orderly stops and keep bounded `SIGKILL` process-group cleanup for crashes.
- **Memory access changes mechanism.** Explicit file reading may retrieve different notes than Claude's automatic injection. Keep the same store and record this experimental difference; no claim of equal memory retrieval quality.
- **Cancellation is provider-dependent.** The adapter documents different v1/v2 child semantics. Preserve actual outcomes, and test that an interrupted coordinator remains usable and does not duplicate side effects.
- **Quota exhaustion leaves incomplete context.** A retained transcript can recover stated facts, not unspoken reasoning or unfinished side effects. The incoming coordinator must verify state before acting. Missing handoff must be visible but must not prevent the owner choosing the emergency switch.

## Evaluation plan

Two separate questions are evaluated. First, qualify that the selected integration satisfies the coordinator contract; later, compare coordinator quality. Passing integration tests is not evidence that Codex is the better coordinator.

Direct-probe comparative qualification ([codex-coordinator-acp-qualification.md](../investigations/codex-coordinator-acp-qualification.md)) ran authenticated turns against `@agentclientprotocol/codex-acp` 2.14.1 + `codex-cli` 0.177.3 and `claude-agent-acp` `0.110.0-boss.4` + `claude` 2.1.346 via `//tools/boss/acp_client:boss-acp-probe`, verifying instructions, memory, base64 PNG input, permission allow/reject, fresh-child (`fork_turns: "none"`) canary isolation, ~1.3 s overlapping owner responsiveness without `nativeSubagentSessions`, and clean `session/close` shutdown. Remaining repository verification exercises the asserting Bazel replay fixtures, `boss-agent-host`, `ChatService`, and an isolated engine across permitted and denied commands, root handoff writes and fresh-child isolation, background child completion wake delivery, cancellation, compaction, reconnect, instruction refresh, and target startup failure.

After integration, run both providers on the same small set of synthetic project scenarios: scope a vague request, review a design breakdown, respond to changed priorities while a child investigates, and resume an interrupted thread. Give each the same guidance revision, memory fixture and handoff. Record runtime/adapter versions, actual model/effort, missing-context differences, time to first useful response, unnecessary questions, incorrect state claims, and owner corrections. Summarize qualitatively; equal effort names do not make an equal-compute benchmark.

Exercise Claude→Codex and Codex→Claude with fresh, stale, missing and unreadable handoffs; include a forced switch with the source unable to answer, queued text plus image, active child work, and an ambiguous in-flight action. Use isolated credential/provider-failure injection for repeatability and a genuine target turn for continuity verification. Do not exhaust a production account to create evidence.

Final acceptance uses the actual app chat path connected to the isolated engine and the real adapter/runtime. Capture the existing titlebar, chat/tools, permission and attachment states using the quiet capture recipe, register screenshots, and verify no UI regression. This final gate blocks opt-in availability, not code already merged during earlier phases. Every earlier PR must test its own deliverables. The owner performs any later subjective production comparison; no implementation task writes private coordinator notes or touches production state.

## Proposed implementation task breakdown

Breakdown size: 7 entries (7 in-scope, 0 deferred) — comparative qualification, adapter packaging, prompt/policy rendering, engine chat integration, provider usage, owner switching, and end-to-end acceptance are distinct reviewable capabilities with existing consumers. **All downstream tasks (entries 2–7) are unblocked** following comparative qualification of `@agentclientprotocol/codex-acp` 2.14.1 with `codex-cli` 0.177.3 against the Claude coordinator baseline.

Estimates include tests and build wiring, stay below 25 files and 1,500 changed lines each, and leave margin under the enforced 30-file limit in `BOSS_COORDINATOR.md` (“Sizing rows”). Existing settings, reset operations, handoff authorization, and metadata avoid any new RPC family or SQL column. No new Rust crate is assumed. New paths are explicitly marked. Packaging and instruction/policy rendering can run in parallel immediately; later runtime, usage, switching, and acceptance tasks proceed serially along their dependency edges and preserve earlier lifecycle edits when forward-porting.

### Qualify Codex ACP coordinator contracts

**Status: comparative direct-probe qualification complete; standalone asserting replay target is non-blocking follow-up coverage.** Comparative live qualification tested `@agentclientprotocol/codex-acp` 2.14.1 (`56c0e719...`) with `codex-cli` 0.177.3 (`58a34cde...`) side by side against `//tools/boss/claude-agent-acp:adapter` `0.110.0-boss.4` with `claude` 2.1.346 through `//tools/boss/acp_client:boss-acp-probe` and recorded the passing comparative baseline, operational constraints, and post-turn completion-wake integration requirements in [codex-coordinator-acp-qualification.md](../investigations/codex-coordinator-acp-qualification.md).

Deliverables:

1. Comparative evidence report and inline sanitized native ACP packet excerpts identifying `@agentclientprotocol/codex-acp` 2.14.1 + `codex-cli` 0.177.3 as the qualified candidate and documenting transferred Claude mitigations and operational constraints (delivered in this two-file documentation PR).
2. Non-blocking follow-up replay harness (`tools/boss/acp_client/src/bin/probe/codex_coordinator.rs`, wired via `probe.rs` and `BUILD.bazel`) and standalone sanitized native event fixtures (`tools/boss/acp_client/testdata/codex_coordinator/*.jsonl`, ~8 files / ~900 changed lines) for offline regression assertions.

Likely changed files (documentation deliverable vs non-blocking replay-fixture follow-up):

- Delivered in comparative qualification PR (2 docs files):
  - `tools/boss/docs/investigations/codex-coordinator-acp-qualification.md` (new)
  - `tools/boss/docs/designs/codex-as-an-optional-coordinator-driver.md`
- Non-blocking follow-up asserting probe and standalone replay fixtures (~8 files / ~900 changed lines):
  - `tools/boss/acp_client/src/bin/probe/codex_coordinator.rs` (new)
  - `tools/boss/acp_client/src/bin/probe.rs`
  - `tools/boss/acp_client/BUILD.bazel`
  - `tools/boss/acp_client/testdata/codex_coordinator/*.jsonl` (~4 new files)
  - `tools/boss/docs/investigations/codex-coordinator-acp-qualification.md`

Estimated size: 2 files / ~500 changed lines for the comparative report and design update (plus ~8 files / ~900 changed lines if the offline replay fixture suite is landed separately)

Effort: large

Dependencies: none

Scope: in-scope

### Package the qualified Codex ACP runtime

**Status: unblocked.** Build and bundle `@agentclientprotocol/codex-acp` 2.14.1 with pinned dependencies, an explicit compatible `codex-cli` 0.177.3 executable, and installed/runfiles resolution (carrying a small pinned compatibility patch on `CodexSubagentEventRouter.wait()` if native subagent rows are retained without holding `session/prompt` open, following `tools/boss/claude-agent-acp` precedent). Exercise the packaged binary through `boss-acp-probe` (including `session/close` teardown) so the package is independently reviewable before coordinator routing exists.

Major deliverables:

1. Hermetic Bazel adapter packaging for `@agentclientprotocol/codex-acp` 2.14.1 (and optional pinned subagent-wait patch), license inclusion, signing and bundle payload integration.
2. Worker-bin resolution and packaged initialize/version/`session/close` shutdown smoke tests without a production login.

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

Estimated size: ~13–15 files / ~850–1050 changed lines

Effort: medium

Dependencies: Qualify Codex ACP coordinator contracts

Scope: in-scope

### Render coordinator instructions and permissions for Codex

**Status: unblocked (can run in parallel with packaging).** Extend the real session renderer to produce Codex `AGENTS.md` instructions and the qualified coordinator permission profile (`approval_policy = "on-request"` and explicit `INITIAL_AGENT_MODE=read-only`, never `"untrusted"` or adapter Auto defaults) from shared policy content. Transfer Boss's Claude coordinator mitigations explicitly into `AGENTS.md`: always pass `fork_turns: "none"` on `spawn_agent` (never `"all"` or omitted), do not call `wait_agent` synchronously in the root turn for long background investigations, never delegate private handoff credentials, and load the existing memory index. Keep Claude output stable. Production selection remains unavailable until runtime integration lands.

Major deliverables:

1. Provider-specific prompt wording and artifacts with shared guidance/handoff invariants, transferred fresh/background subagent rules (`fork_turns: "none"`), and memory reference.
2. Permission profile generation (`approval_policy = "on-request"`, `sandbox_mode = "read-only"`, `INITIAL_AGENT_MODE=read-only`) and hook attestation reuse where applicable, with unit tests for allowed/denied policy rendering.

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

Estimated size: ~9 files / ~1050 changed lines

Effort: large

Dependencies: Qualify Codex ACP coordinator contracts

Scope: in-scope

### Integrate Codex into the engine chat lifecycle

**Status: unblocked (depends on packaging and instruction/permission rendering).** Launch the packaged adapter through `boss-agent-host` and `ChatService` with driver-aware initialization, identity, event interpretation, teardown, and recovery. Introduce the default-off `coordinator_codex` engine flag and internal driver selection exercised by isolated fixtures; owner-facing switching is a later consumer. Keep Claude's `REQUIRED_AIR_CAPABILITIES` (`backgroundSubagents`) untouched while validating Codex with driver-specific capabilities, send `session/close` before closing stdin on orderly teardown, normalize `_meta.codex.threadStatus` and rejected-permission `cancelled` stop reasons in `reducer/codex.rs`, wire post-turn child-completion waking (consuming either the packaged subagent patch or `"Complete subagent …"` idle harvest queueing), and reuse the existing root handoff authorization flow.

Major deliverables:

1. Driver-aware launch/adoption, isolated `CODEX_HOME` / `boss_codex_auth` snapshotting, `INITIAL_AGENT_MODE=read-only`, `session/close` orderly teardown, active metadata, and instruction nudges under `coordinator_codex`.
2. Codex event projection into existing chat/permission/image/agent items (`reducer/codex.rs`), post-turn child-completion wake handling, and replay/turn-boundary tests.
3. Root-authorized handoff delivery and provider-specific health/version handling (disabling Claude-only auto-upgrade restarts for Codex) through the genuine host path.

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

**Status: unblocked (depends on engine chat lifecycle integration).** Extend the existing coordinator usage pipeline to read Codex sources without double-counting ACP and rollout data. Keep the existing Token Usage UI and live context presentation accurate for both drivers, including unknown usage and context limits.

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

**Status: unblocked (depends on usage attribution).** Expose the driver and provider-specific model preferences in existing coordinator settings, and extend the current reset flow to apply a staged selection. Preserve handoff/history, drafts and attachments; support an explicit no-source-model-call switch when quota is exhausted. Keep the pane layout and rendering unchanged and gate all new routing on the engine flag.

Major deliverables:

1. Settings selection and active-versus-desired identity with Claude defaults, validation and runtime kill-switch behavior.
2. Preflight, fresh-handoff normal switch (`session/close` orderly teardown) and explicit forced recovery path with sanitized prior conversation and generation fencing.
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

**Status: unblocked (depends on owner-controlled switching).** Run the genuine isolated app/engine/host/adapter path for both drivers and the quota-escape matrix, using reusable scenarios in the repository. Record acceptance and qualitative comparison evidence before enabling the owner opt-in; leave the default-off flag unchanged. Acceptance scenarios explicitly verify root handoff writes and fresh-child (`fork_turns: "none"`) isolation against an isolated engine, overlapping owner responsiveness and post-completion reporting while delegated children run, and clean `session/close` adapter teardown without `SIGKILL`. This is the integration acceptance campaign, not a substitute for tests in earlier PRs.

Major deliverables:

1. Bazel end-to-end scenarios for switching, background responsiveness and completion wakes, permissions, images, recovery, clean teardown, and root/fresh-child credential isolation.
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
