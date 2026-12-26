# Engine as a Service: networked engine API with a remote coordinator chat

Today Boss users must sit at the same Mac that runs the engine to talk to the coordinator or check active work, because every client connects only over a local Unix socket. This design exposes the engine through focused, streaming-capable gRPC services over Tailscale alongside a native iOS coordinator chat and lightweight read-only work views. When implemented, users can steer work from an iPhone anywhere on their tailnet and later move the engine to a dedicated Mac Studio.

## Scope vs. the ask

1. **What was asked** — "Let Boss clients reach the engine over the network through a set of focused, streaming-capable services, starting with a native iOS coordinator chat over Tailscale." Specifically: inventory today's 100%-local app/CLI/engine surface; compare gRPC, REST, and GraphQL (including whether to serve a browser protocol now or later); define a focused service map with snapshot/delta/cursor resume; specify remote coordinator conversation, driver hosting, memory sharing, handoff, and multi-instance concurrency; serve the new definitions locally and over Tailscale TCP+TLS with pairing and revocation; define client/engine version-skew compatibility; confirm independence from hub/spoke; and lay out a phased plan fitting the repository's 45-file PR limit.

2. **What this design solves** — Defines an independent `boss.client.v1` gRPC service suite served identically over a local Unix domain socket and a Tailscale-confined TLS listener configured via `settings.toml`, moves coordinator prompt bootstrap into the engine with a shared-memory multi-instance ACP coordinator registry, and specifies the v1 native iOS app (including physical-iPhone signing and installation) across thirteen PR-sized implementation tasks.

3. **Scope changes** —
   1. **Decision S1 (Companion local gRPC socket `engine.grpc.sock` beside untouched `engine.sock`):** The ask calls for serving the new service definitions over the local socket and over TCP so CLIs and agents stay local while the macOS app migrates service by service. Because `engine.sock` is server-speaks-first NDJSON (`FrontendEvent::Hello` is written immediately on `accept()`, pinned by existing socket tests) whereas HTTP/2 cleartext (`h2c`) is client-speaks-first (`PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n`), the engine binds a deterministic sibling Unix socket `engine.grpc.sock` in the same `0700` state directory (preserving `LOCAL_PEERPID` kernel peer credentials) while keeping `engine.sock` untouched until every local consumer has migrated.
   2. **Decision S2 (Dedicated per-device remote ACP coordinator instance by default, with shared memory, CAS handoff, and optional `main` attachment):** Remote paired devices default to their own engine-hosted headless ACP coordinator instance (`device:<device_id>`) so mobile chat is never blocked behind a multi-minute desktop turn or a `Terminal`-backend desktop session, while sharing Claude/Codex project memory, `BOSS_COORDINATOR.md`, perpetual `WorkDb` history, and optimistic compare-and-swap `coordinator.handoff` state with `main` (and allowing the iOS user to inspect or attach to `main` on demand).
   3. **Decision S3 (Unary + server-streaming gRPC over pinned-CA TLS now; defer `tonic-web` HTTP/1.1 wrapper until the browser project):** Every client-facing RPC in `boss.client.v1` is restricted to unary or server-streaming so the exact `.proto` definitions and `tonic` handlers are 100% compatible with gRPC-Web, while omitting `tonic-web` (`GrpcWebLayer`) and CORS in v1 so no unused HTTP/1.1 cross-origin surface ships dark without a browser consumer.
   4. **Decision S4 (Phase 1 executable plan vs. five named follow-on projects):** This document designs the full multi-service target architecture and phased roadmap, while scoping the executable project plan (the final task-breakdown section below) strictly to Phase 1 (v1 engine services + physical-iPhone native iOS app, 13 in-scope tasks) and splitting Phase 2+ (`app-macos` service-by-service migration and Mac Studio move, remote terminals/files, APNs push notifications, public-internet exposure, and the browser client) into separate follow-on projects.

4. **Not delivered** — This design run delivers only this specification and its validated task breakdown, with zero production code edits. Phase 1 (v1) deliberately excludes full macOS app parity on iOS, board mutations/merge triggers on iOS, work-item screenshot attachment galleries (`GetAttachmentBlob`), thread-management bars and standalone thought-disclosure chrome on iOS, remote worker/coordinator terminal PTY streaming, public-internet exposure, multi-user tenancy, APNs push notifications, and the browser client.

Success for v1 is measured both by hermetic Swift-to-Rust CI integration tests and by **running the signed `BossIOS` app on a physical iPhone over Tailscale** against the `Boss.app`-launched laptop engine: pairing via a one-time QR invite, holding a multi-turn streaming conversation (including tool activity, permission cards, photo attachments, and cursor catch-up across a dropped connection) with an engine-hosted coordinator instance that shares memory with `main` while `app-macos` is connected concurrently, viewing live `Working` (in-progress) and `Ready` (ready-to-merge) tasks, and losing all stream and unary access immediately when revoked via `bossctl devices revoke` — none of which is possible today.

## Design context

- **Date:** 2026-12-22
- **Status:** Proposed design for review
- **Scope:** `tools/boss/protocol-client` (new), `tools/boss/engine/client-auth` (new), `tools/boss/engine/client-grpc` (new), `tools/boss/engine/coordinator-prompt` (new), `tools/boss/app-ios` (new, including shared `tools/boss/app-ios/ClientKit`), `tools/boss/docs/runbooks/ios-tailscale-setup-and-device-install.md` (new), plus thin wiring in `tools/boss/engine/{settings,work-db,core,app,coordinator-chat,board-projection,feature-flags}` and `tools/boss/bossctl`
- **Source baseline:** `spinyfin/mono` `5b303f18` on `main`
- **Related designs:** [Native SwiftUI coordinator chat panel](native-swiftui-coordinator-chat-panel.md), [Coordinator Threads](coordinator-threads-auto-managed-product-scoped-threads-that-tag-and-filter-the-coordinator-chat.md), [Navigator Work view](navigator-work-view.md), [Tmux-only local worker panes](make-tmux-the-only-pane-hosting-mode.md), [Hub-and-spoke distributed engine](hub-and-spoke-distributed-engine.md), [Retire the coordinator's memory](retire-the-coordinator-s-memory-make-the-defaults-teach-the-right-thing.md)
- **Related operational contracts:** [Coordinator session handoff](../coordinator-session-handoff.md), [Per-product coordinator guidance](../coordinator-product-guidance.md), [Boss.app code signing](../boss-app-signing.md), [Optional spoke hub listener](../spoke-hub-listener.md), [Attention lifecycle](../attention-lifecycle.md), [Change file-count protocol](../change-file-count-protocol.md)

## Verdict

Expose Boss's client surface as an independent suite of focused `boss.client.v1` gRPC services (`SessionService`, `CoordinatorService`, and minimal read-only `BoardService` in v1; `WorkCatalogService`, `AttentionService`, `RunsService`, `MergeReviewService`, and `SettingsService` as `app-macos` migrates in Phase 2), built with the repository's existing hermetic `proto_library` + `//third_party/prost:prost_toolchain` (`prost 0.13.5`, `tonic 0.12.3`, `tokio-rustls 0.26.4`) and gated by checkleft's `proto/breaking` check, with zero dependency on `protocol-spoke` or `spoke-hub`.

Serve the exact same `tonic` router over a companion local Unix socket (`engine.grpc.sock`, authenticated by `LOCAL_PEERPID`) and an opt-in Tailscale-only TCP+TLS listener configured persistently in `<state_root>/settings.toml` (`client_api.listen`, so LaunchServices-started `Boss.app` enables it on the laptop without shell environment variables, with `BOSS_CLIENT_LISTEN` for CLI/test overrides), confined to `100.64.0.0/10` and `fd7a:115c:a1e0::/48`, rooted in an engine-generated ECDSA P-256 CA pinned during `bossctl devices pair`, and authenticated with revocable 256-bit Keychain bearer tokens. Gate every risky runtime behavior behind five default-on kill switches in `bossctl flags` (`client_network_api`, `engine_coordinator_prompt_render`, `remote_coordinator_instances`, `coordinator_handoff_cas`, and `client_api_limits`), calibrate all custom transport, delta-ring, and idle-reap bounds from measured traffic before enforcing them, and ship the v1 native iOS app (`tools/boss/app-ios`) with a repeatable physical-iPhone signing and `devicectl` install path.

## Goals

- Decouple client location from engine location by replacing the single-client, local-socket-only app boundary with focused, domain-scoped network services served identically over local Unix domain sockets and Tailscale TCP+TLS.
- Support multiple concurrent clients (for example `app-macos` on the laptop and the iOS app on a physical iPhone simultaneously) at low concurrency without singleton session lockouts.
- Deliver a responsive v1 native iOS app running on a physical iPhone over Tailscale, centered on full-power coordinator conversation (streaming markdown replies, collapsible tool/subagent activity, inline permission cards, photo attachments, cross-session history, and lossless cursor resume after mobile disconnects) plus lightweight read-only **In Progress** (`NavigatorSection::Working`) and **Ready to Merge** (`NavigatorSection::Ready`) views.
- Provide persistent Tailscale listener configuration (`client_api.listen` in `<state_root>/settings.toml`) for the `Boss.app`-spawned laptop engine alongside a repeatable local Apple Developer signing and `xcrun devicectl` physical-device install workflow and runbook.
- Ensure remote coordinator conversations have identical CLI/RPC authority (`PeerClass::Coordinator`) and shared operator memory/world-state continuity with the `main` coordinator instance, with explicit concurrency rules when two instances act simultaneously.
- Authenticate and encrypt v1 Tailscale traffic using pinned-CA TLS and low-friction device pairing (`bossctl devices enable-listener | pair | list | revoke`) whose revocation cuts off both new requests and open streams immediately.
- Keep `engine.sock` and `events.sock` intact so `boss`, `bossctl`, worker proposals, and `boss-event` hooks stay local and `app-macos` can migrate service by service before the engine relocates to a dedicated Mac Studio.
- Remain 100% independent of the stalled hub/spoke worker-host subsystem (`protocol-spoke`, `spoke-credentials`, `spoke-hub`), measure real traffic before setting any custom limits or timeouts, and guard every risky new behavior behind a runtime kill switch in `bossctl flags`.

## Non-goals

- **Full macOS app feature parity on iOS.** Kanban drag-and-drop, board/catalog mutations, merge-when-ready triggers, full multi-file syntax-highlighted diff inspection, CI/conflict remediation controls, cost analytics charts, and settings administration are out of scope for the v1 iOS client.
- **Polish beyond lightweight v1 views on iOS.** Work-item screenshot attachment blob galleries (`GetAttachmentBlob`), thread-management filter/mutation bars (`ListThreads`, `SetThreadState`, `MarkThreadSeen`), and standalone thought-block disclosure chrome are omitted from v1 and deferred to Phase 2 when `app-macos` migrates those surfaces onto gRPC.
- **Remote worker or coordinator terminal PTY streaming in v1.** Local workers already run in engine-owned detached tmux sessions (`make-tmux-the-only-pane-hosting-mode.md`), and remote coordinator chat runs headless over ACP (`ChatService`), so remote clients need no terminal emulator in v1.
- **Public-internet exposure in v1.** Listeners refuse non-Tailscale interfaces and peer addresses; edge ingress, OIDC/Passkeys, and public DDoS/rate-limiting belong to a dedicated follow-on project.
- **Multi-user accounts or role-based tenancy.** Boss remains single-owner; paired devices represent multiple devices belonging to that owner (`Operator` role).
- **APNs push notifications in v1.** Background wakeups and push relay infrastructure are a follow-on project once v1 foreground streaming and cursor catch-up are proven.
- **A browser client or HTTP/1.1 gRPC-Web listener in v1.** The `.proto` contracts are constrained so `tonic-web` drops in cleanly later without schema rework, but neither `GrpcWebLayer` nor web UI ships in v1.
- **Migrating `app-macos` or existing `bossctl` verbs off `engine.sock` inside Phase 1.** Phase 1 proves the services and shared `BossClientKit` SDK (`//tools/boss/app-ios/ClientKit/...`) with the iOS client while leaving `app-macos` stable on `engine.sock`.

## Inventory of today's app and engine surface

### Wire envelopes, topics, and reverse callbacks

Today every non-spoke interaction with the engine runs over two local Unix domain sockets under `~/Library/Application Support/Boss/` (`tools/boss/engine/app/src/app/server/engine_paths.rs:12-65`, `tools/boss/engine/app/src/app/server.rs:483-532`):

1. **Frontend socket (`BOSS_SOCKET_PATH`, default `engine.sock`):** Speaks newline-delimited UTF-8 JSON (`FrontendRequestEnvelope` in, `FrontendEventEnvelope` out; `tools/boss/protocol/src/wire/envelope.rs:30-45`). Immediately on `accept()`, `frontend_connection.rs:94-103` enqueues an unsolicited `FrontendEvent::Hello { session_id }`. When `app-macos` sends `RegisterCapabilities { capabilities: ["interleaved_frames_v1"] }`, outbound framing switches to custom 1-byte lane prefixes (`{` whole ordered frame, `+` 64 KiB fragment, `=` final fragment, `!` overtaking priority/interactive frame) plus inbound `~hold` / `~release` bulk flow-control lines (`tools/boss/engine/frame-lanes/src/wire.rs:1-191`) backed by three per-session queues (`priority`, `interactive`, `items`), topic coalescing, and `__resync__` burst degradation (`tools/boss/engine/rpc-session-queue/src/session_queue.rs:80-282,375-473`).
2. **Worker hook socket (`BOSS_EVENTS_SOCKET`, default `events.sock`, mode `0600`):** Accepts one short-lived connection per worker lifecycle hook from `boss-event` (`tools/boss/event-shim/src/main.rs:157-195,505-585`), capped at 256 KiB (`tools/boss/engine/core/src/events_socket.rs:39-125`), delimited by write-half EOF, and acknowledged with `BOSS-EVENT-RECORDED` / `REJECTED` / `RETRY` (spooling locally on failure and already forwarded over SSH `-R` for remote SSH workers at `server.rs:2284-2304`).

Across `tools/boss/protocol/src/`, the frontend socket carries:

- **288 `FrontendRequest` variants** across `tools/boss/protocol/src/wire/requests.rs:11-2201` (201 variants) and `tools/boss/protocol/src/wire/requests_tail.rs:1-1044` (87 variants), each assigned a compile-time 5-tuple `(ReplayContract, AdmissionLane, WorkerAccess, ProgressionAccess, CoordinatorAccess)` in `tools/boss/protocol/src/request_contract.rs:212-858`.
- **261 `FrontendEvent` variants** in `tools/boss/protocol/src/wire/events.rs:13-2082` (carrying `#[derive(WorkerProjection)]` to strip operator-only fields on worker connections at `session_writer.rs:73-77`).
- **15 subscription topics** (`tools/boss/protocol/src/wire/topics.rs:3-85` and `session_queue.rs:7,33`): 9 static topics (`work.products`, `github.auth`, `engine.health`, `driver.traffic_split`, `review.drivers`, `coordinator.chat`, `token.usage`, `worker.live_states`, `work.decisions`), 6 parameterized topics (`work.product.<id>`, `executions.<id>`, `probes.<run_id>`, `comments.artifact.<kind>:<id>`, `editorial_actions.<id>`, `pane_capture.<run_id>`), plus synthetic `__resync__`.
- **7 reverse `EngineToAppRequest` callbacks** (`tools/boss/protocol/src/engine_app.rs:285-296`) sent only to the single registered `app_session` (`tools/boss/engine/app/src/app/app_session.rs:17-22,313-325`): `AttachWorkerPane`, `AttachCoordinatorPane`, `DetachWorkerPane`, `ListHostedPanes`, `FocusWorkerPane`, `RevealWorkItem`, and `OpenDocument`.

### Complete RPC family classification (288 requests, 261 events)

| #   | Family (`requests.rs` / `requests_tail.rs` / `events.rs`)                                                                                                                                                                                                                                                                                                                                                                                                           | Req / Evt | Current callers                                            | Classification                                             | Notes & exact non-remotable verbs                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| :-- | :------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | :-------: | :--------------------------------------------------------- | :--------------------------------------------------------- | :----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 1   | **Handshake, Subscriptions & Pane/UI Bridge** (`RegisterAppSession`, `RegisterCapabilities`, `Subscribe`, `Unsubscribe`, `EngineResponse`, `RequestWorkerPaneAttach`, `FocusWorkerPane`, `InterruptWorkerPane`, `SendInputToWorker`, `RetirePane`, `ListHostedPaneStatuses`, `ListTmuxWorkerStatuses`, `OpenReviewTerminal`, `ReleaseReviewTerminal`, `OpenLiveWorkspaceTerminal`, `OpenDocument`, `RevealWorkItem`, `GetSelectedProduct`, `ReportSelectedProduct`) |  19 / 23  | `app-macos`, `bossctl`                                     | **Mixed: 5 remotable, 5 local-pane-only, 9 need redesign** | `InterruptWorkerPane`, `SendInputToWorker`, `RetirePane`, `ListTmuxWorkerStatuses` are pure engine-tmux RPCs (remotable as-is). `RequestWorkerPaneAttach`, `FocusWorkerPane`, `ListHostedPaneStatuses`, `OpenReviewTerminal`, `ReleaseReviewTerminal`, `OpenLiveWorkspaceTerminal` assume local Ghostty/`tmux -S` or local `workspace_path`. `RegisterAppSession`, `EngineResponse`, `OpenDocument`, `RevealWorkItem`, `GetSelectedProduct`, `ReportSelectedProduct` assume singleton `app_session` or local file paths. |
| 2   | **Work Catalog CRUD, Dependencies, Project Planner & Design Docs** (`CreateProduct`..`SetProductMergeMechanism` [5], `CreateProject`..`StartProjectPostmortem` [8], `SetProjectDesignDoc`..`SetTaskDocPointer` [5], `CreateTask`..`RepairMisfiledItem` [18], `AddDependency`..`ListDependenciesDetailed` [4])                                                                                                                                                       |  40 / 29  | `app-macos`, `boss`, `bossctl`, coordinator                | **38 remotable as-is, 2 need minor redesign**              | Pure data CRUD/queries over `WorkDb` and GitHub (`ListProductDesignDocs` and `GetProductDesignDoc` already return markdown bytes over RPC). Only `ResolveProjectDesignDoc` (`requests_tail.rs:284`) and `SnapshotProject.resolved_design_doc` (`snapshot_wire.rs:17-62`) leak an engine-local `workspace_path` that `boss project lint-design-docs` probes on client disk (`cli/src/output.rs:848-850`).                                                                                                                 |
| 3   | **Ideas, Candidates, Decisions & Automations** (`CreateIdea`..`GraduateIdea` [6], `ListCandidates`..`RestoreCandidate` [4], `CreateDecision`..`RevokeDecision` [5], `CreateAutomation`..`SetAutomationPaused` [15])                                                                                                                                                                                                                                                 |  30 / 25  | `app-macos`, `boss`, `bossctl`, coordinator                | **Remotable as-is (30 / 30)**                              | Pure `WorkDb` data projections and state transitions; `work.decisions` topic pushes `OperatorDecisionSnapshot`.                                                                                                                                                                                                                                                                                                                                                                                                          |
| 4   | **Board & Navigator Snapshots, Patches & History** (`GetWorkTree`, `MoveWorkItemOnBoard`, `GetTaskRuntime`, `GetWorkRuntimePatch`, `GetDoneHistory`, `GetWorkItemHistory`, `ListTaskFieldAudit`)                                                                                                                                                                                                                                                                    |   7 / 8   | `app-macos`                                                | **Remotable as-is (7 / 7)**                                | `WorkTree` already embeds engine-computed `NavigatorProjection` (`types/navigator.rs:23-71`, sections `Ready`, `Working`, `NeedsAttention`, `Backlog`, `Landed`) and incremental invalidations on `work.product.<id>`.                                                                                                                                                                                                                                                                                                   |
| 5   | **Coordinator Chat, Lifecycle, Handoff & Gatekeeper** (`CoordinatorChat` [9 ops in `wire/coordinator_chat.rs:21-86`], `GetCoordinatorConversation`, `ReportCoordinatorDraftState`, `RecreateCoordinator`, `ListCoordinatorGuidance`, `GetCoordinatorHandoff`, `SetCoordinatorHandoff`, `VerifyCoordinatorResetRequest`, plus 6 `Gatekeeper*` verbs)                                                                                                                 |  14 / 13  | `app-macos`, `boss` (coordinator & bg-coordinator)         | **3 remotable, 9 local-agent-only, 2 need redesign**       | `GetCoordinatorHandoff`, `SetCoordinatorHandoff`, `VerifyCoordinatorResetRequest` (3) and `Gatekeeper*` (6) are local coordinator/gatekeeper self-service verbs. `CoordinatorChat` + `TOPIC_COORDINATOR_CHAT` and `RecreateCoordinator` need redesign to drop the singleton `app_session` check (`app/coordinator_chat.rs:584`), accept multiple instances, and replace local image paths (`CoordinatorChatSendAttachment { path }`) with byte uploads/fetches.                                                          |
| 6   | **Runs, Executions, Agents, Probes, Pools & Live-Status** (`CreateExecution`..`ExecutionTranscript` [9], `CreateRun`..`TailRunTranscript` [11], `ProbeRun`, `ProbeStatus`, `ListWorkerLiveStates`, `WorkerPoolSummary`, `WorkspacePoolSummary`, `GetEnginePoolConfig`, `DebugLiveStatusPipeline`, `ListLiveStatusDisabledSlots`, `SetLiveStatusEnabled`)                                                                                                            |  29 / 34  | `app-macos`, `boss`, `bossctl`                             | **Remotable as-is (29 / 29)**                              | Both `ExecutionTranscript` (`requests.rs:592`) and `TailRunTranscript` (`requests_tail.rs:915`) already serialize structured transcript segments over RPC (`ChatViewModel+Transcripts.swift:62-82`, `bossctl/src/agents.rs:1738-1850`) without client disk reads.                                                                                                                                                                                                                                                        |
| 7   | **Worker Self-Service, Proposals & Evidence Attachments** (`GetWorkerContext`, `SubmitProposal`, `ListProposals`, `SubmitAttachment`, `ListAttachments`, `ListAttachmentsForWorkItem`, `GetPrStatus`, `GetPrBody`, `GetPrChecks`, `GetConflictRules`, `RecordEffortEscalation`, `RecordProducerSideConflict`)                                                                                                                                                       |  12 / 12  | `boss` (inside worker runs), `app-macos` (attachment list) | **2 remotable, 9 local-worker-only, 1 Phase-2 redesign**   | `ListProposals` (operator view) and `ListAttachmentsForWorkItem` metadata are pure data, while `Models+Attachments.swift:126-135` reads `<stateRoot>/attachments/...` blobs off local disk (Phase 2 adds `GetAttachmentBlob` when `app-macos` migrates). The 9 worker self-service verbs stay local on `engine.sock` (attributed via `proposals::attribute_caller` `LOCAL_PEERPID`, `app/proposals.rs:278-305`, or spoke gateway).                                                                                       |
| 8   | **Attention, Operator Questions, Priority Gates & Comments** (`CreateAttention`..`CreateTaskFromDeferredScopeAttention` [16], `ListOperatorQuestions`..`ListAnswerAgentRuns` [4], `RequestCriticalPriority`..`ListCriticalPriorityRequests` [3], `CommentsCreate`..`CommentsRecordGuideOutcome` [15])                                                                                                                                                               |  38 / 26  | `app-macos`, `boss`, `bossctl`                             | **Remotable as-is (38 / 38)**                              | Pure structured payloads and `comments.artifact.<kind>:<id>` topic invalidations; multi-client concurrency only requires explicit idempotent/single-winner status guards on `AnswerOperatorQuestion` / `AnswerAttention`.                                                                                                                                                                                                                                                                                                |
| 9   | **Merge, PR Review, CI/Conflict Remediation, Editorial & Tracker Sync** (`MergeWhenReady`..`GetPrFileContents` [6], `TriggerPrReview`..`GetReviewGuideContent` [8], `ListCiRemediations`..`RetryCiJob` [14], `ListConflictResolutions`..`ListEngineAttempts` [7], `SetProductEditorialRules`..`ListEditorialActions` [3], `GitHubAuthStatus`..`TrunkSetToken` [10])                                                                                                 |  48 / 54  | `app-macos`, `boss`, `bossctl`                             | **47 remotable as-is, 1 needs companion RPC**              | `GetPrDiff`, `GetPrFileContents`, `GetReviewGuideContent`, and `ReadCiJobLog` already carry full content over RPC. Only `GetMergeClickHistory` (`requests.rs:941`) relies on `app-macos` having appended JSONL lines directly to local `<stateRoot>/diagnostics/merge-clicks-*.jsonl` (`MergeClickLog.swift:64-92`, `server.rs:141`).                                                                                                                                                                                    |
| 10  | **Dispatch Control, Traffic/Quota, Experiments, Cost & Metrics** (`GetDispatchState`..`EvaluateDispatchAdmission` [7], `GetDriverTrafficSplit`..`GetExperimentOutcomes` [12], `GetTokenUsageRows`..`MetricsReset` [12])                                                                                                                                                                                                                                             |  31 / 22  | `app-macos`, `boss`, `bossctl`                             | **Remotable as-is (31 / 31)**                              | Pure structured snapshots, reports, and topics (`driver.traffic_split`, `token.usage`).                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| 11  | **Settings, Feature Flags, Hosts, Health & Shutdown** (`GetSettings`..`SetOffsiteBackup` [4], `ListFeatureFlags`..`FeatureFlagCleanup` [4], `AddHost`..`RemoveHostTag` [7], `GetEngineHealth`, `GetEngineVersion`, `GetConditions`, `SpawnCapabilityRestored`, `Shutdown`)                                                                                                                                                                                          |  20 / 15  | `app-macos`, `boss`, `bossctl`                             | **18 remotable as-is, 1 local-only, 1 needs redesign**     | `SpawnCapabilityRestored` is a local macOS Ghostty callback (local-only). `Shutdown { token }` (`requests_tail.rs:766`) requires reading mode-`0600` `<stateRoot>/engine-control.token` off local disk and needs authenticated remote operator authorization in Phase 2.                                                                                                                                                                                                                                                 |

### Local-machine assumptions across clients and CLIs

Beyond individual request payloads, auditing `app-macos`, `boss-client`, `boss`, and `bossctl` surfaced **eleven concrete co-location dependencies**:

| #   | Co-location assumption                                                                                                     | Exact source locations                                                                                                                                                                               | Classification                                               | Disposition in this design                                                                                                                                                                                                                                                                                                                                                                                           |
| :-- | :------------------------------------------------------------------------------------------------------------------------- | :--------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | :----------------------------------------------------------- | :------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| L1  | **Unix-socket-only client transport & local engine autostart/upgrade supervision**                                         | `client/src/lib.rs:34,113-168,738-780,1059-1088`; `app-macos/Sources/EngineClient.swift:415`; `EngineProcessController.swift:591-698,1068`; `EngineHandoffMarker.swift:32-119`                       | **Local-only (CLIs/workers) / Needs redesign (remote apps)** | Local CLIs and workers stay on `engine.sock` with local autostart. Remote clients (`app-ios` in v1, `app-macos` remote profile in Phase 2) connect via `BossClientKit` over TLS with zero local PID/binary/`flock` probing; `<state_root>/settings.toml` (`client_api.listen`) configures the Tailscale listener on the `Boss.app`-spawned laptop engine without needing LaunchServices shell env vars.              |
| L2  | **Kernel `LOCAL_PEERPID` / `SO_PEERCRED` process-tree authorization**                                                      | `engine/utils/src/host.rs:52-123`; `engine/app/src/app/trust.rs:172-286,367-399`; `sessions.rs:57-153`                                                                                               | **Needs redesign (v1)**                                      | `authorize_rpc` currently fails closed (`false`) whenever `peer_pid == None` and `app_pid` or `boss_pid` is set (`trust.rs:193-199`). Generalize caller identity to `CallerIdentity::{LocalUnix(PeerCred), RemotePairedDevice(PairedDeviceId)}` so `engine.grpc.sock` preserves PID tiering while TCP+TLS authenticates bearer tokens.                                                                               |
| L3  | **Singleton `app_session` lockout**                                                                                        | `engine/app/src/app/app_session.rs:17-22,213,313`; `sessions.rs:88-96`; `subscriptions.rs:23-35`; `app/coordinator_chat.rs:584`                                                                      | **Needs redesign (v1)**                                      | Today a second live app is rejected and only the single `app_session` may call `CoordinatorChat` or subscribe to `coordinator.chat`. `CoordinatorService` and `BoardService` support N concurrent authenticated client streams cleanly; local Ghostty viewer callbacks (`AttachWorkerPane`) stay bound to the local desktop session.                                                                                 |
| L4  | **`app-macos` writes `boss-session/{CLAUDE.md,AGENTS.md,.claude/settings.local.json}` and reads `settings.toml` off disk** | `app-macos/Sources/Ghostty/BossPaneModel.swift:42,160-213`; `CoordinatorInstructions.swift:28-76,489`; `BOSS_COORDINATOR.md:3`; `engine/core/src/coordinator_tmux/session_start.rs:51-56`            | **Needs redesign (v1 blocker)**                              | `start_new` bails if `working_directory` is not already prepared on disk by `app-macos`. Move prompt and permission-policy rendering into `tools/boss/engine/coordinator-prompt` behind the default-on `engine_coordinator_prompt_render` kill switch (retaining byte-verified Swift fallback in `CoordinatorInstructions.swift` and updating `BOSS_COORDINATOR.md` and operational docs).                           |
| L5  | **Coordinator chat outbound & inbound image file paths**                                                                   | `protocol/src/wire/coordinator_chat.rs:91-93`; `engine/coordinator-chat/src/images.rs:78,125`; `app-macos/Sources/CoordinatorChat/CoordinatorChatAttachments.swift:85-150,258-308`                   | **Needs redesign (v1)**                                      | Outbound `Send` passes an app-local temp file `path`, and inbound UI reads `<stateRoot>/coordinator-chat/<gen>/images/...` directly off disk. Add byte-upload ingestion on `CoordinatorService.SendMessage` / `UploadChatImage` and byte fetching via `CoordinatorService.GetChatImage`.                                                                                                                             |
| L6  | **Work-item screenshot attachment blobs on disk & `127.0.0.1:8419` evidence gallery**                                      | `app-macos/Sources/Models+Attachments.swift:126-135`; `engine/attachments/src/http.rs:48,96,193-204`; `cli/src/attach.rs:68-145`                                                                     | **Phase 2 redesign**                                         | Workers run on engine/spoke hosts so `boss attach <path>` stays local, while `127.0.0.1:8419` rejects non-loopback `Host` headers. v1 iOS omits work-item screenshot galleries; Phase 2 adds `BoardService.GetAttachmentBlob` when `app-macos` migrates off local disk reads.                                                                                                                                        |
| L7  | **Ghostty `tmux -S` terminal attachments & local workspace shells**                                                        | `protocol/src/engine_app.rs:64-143`; `BossPaneModel.swift:90-98`; `WorkersWorkspaceModel.swift:320-346`; `ReviewTerminalView.swift:93-102`; `bossctl/src/agents.rs:885-938`                          | **Local-only in v1 / Phase 3 redesign**                      | Local workers run in detached engine tmux sessions (`make-tmux-the-only-pane-hosting-mode.md`), so remote clients do not need worker terminals to run work. Note existing remote precedent: for SSH workers, `app-macos` already uses `RemotePaneViewerModel` (`pane_capture.<run_id>` + `SendInputToWorker`, `ChatViewModel+RemotePane.swift:6-13`). Full remote PTY/tmux streaming is a Phase 3 follow-on project. |
| L8  | **`bossctl open <path>`, `OpenDocument`, `open-design`, and `lint-design-docs` local file reads**                          | `requests.rs:2041`; `engine_app.rs:230-232`; `DesignRendererView.swift:71-81`; `ChatViewModel+DesignDocs.swift:196-239`; `GitHubContentFetcher.swift:166-206`; `cli/src/output.rs:848-850,1108-1117` | **Phase 2/3 redesign**                                       | `GetProductDesignDoc` is already pure RPC; Phase 2 replaces `OpenDocument { path }` disk reads and client-side `gh api` subprocesses with engine-served document bytes and moves `lint-design-docs` existence checks engine-side.                                                                                                                                                                                    |
| L9  | **Direct local JSONL log viewers & split-brain `merge-clicks-*.jsonl` writes**                                             | `LogViewer.swift:101-114,475-505`; `DispatchEventsData.swift:93-124`; `MergeClickLog.swift:64-92`; `PopulationTimingLog.swift:226-254`; `IpcLog.swift:35-115`; `server.rs:141`                       | **Phase 2/3 redesign**                                       | `IpcLog` and `PopulationTimingLog` are client-local telemetry and stay on the client device; `engine-trace.jsonl`/`dispatch.jsonl` gain a streaming log RPC and `MergeClickLog` becomes an engine-recorded audit event on `MergeWhenReady` before `app-macos` moves off-host.                                                                                                                                        |
| L10 | **App-injected `ANTHROPIC_API_KEY`, `bedrock-bearer-token`, and `engine-control.token`**                                   | `app-macos/Sources/Settings/APIKeyStore.swift:85-89,231-238`; `BossEnginePaths.swift:432`; `requests_tail.rs:766`                                                                                    | **Phase 2 redesign**                                         | When the engine moves to the Mac Studio, provider credentials live in the engine host's credential store (`tools/boss/credential-store`) managed via authenticated `SettingsService` RPCs (following `TrunkSetToken`), not child-process env inheritance from `app-macos`.                                                                                                                                           |
| L11 | **Direct-SQLite & direct-state-root `bossctl` subcommands**                                                                | `bossctl/src/lib.rs:1260-1375,1750-1914,2249-2785`; `logs.rs`; `doctor.rs`; `hosts.rs`; `enrollment.rs`                                                                                              | **Local-only (`--offline` forensics) / Phase 2 RPC routing** | `bossctl` stays local on the engine host in v1. Offline recovery (`logs --state-root`, `dispatch diagnose`, `doctor tmux`) remains local-only by nature; online `hosts`/`metrics`/`review` verbs route over RPC when remote `bossctl` is added later.                                                                                                                                                                |

### Unrecorded decisions surfaced by the audit

Treating silence in the codebase as an unmade decision rather than hidden intent highlights three facts that directly shape v1:

1. **No decision ever chose `app-macos` as the permanent owner of coordinator prompt files.** `native-swiftui-coordinator-chat-panel.md` explicitly left `renderCoordinatorSessionDirectory` in Swift to limit initial blast radius, noting that a restarted coordinator while the app is closed reuses stale files from the last app launch. On a fresh Mac Studio or a new per-device coordinator directory, "last app launch" never happened and `start_new` fails outright (`session_start.rs:51`). Engine-owned prompt preparation (with a runtime kill switch back to Swift preparation) is therefore a v1 foundation item, not Phase 2 polish.
2. **No product rule ever said only one human client may view or talk to Boss at once.** The singleton `app_session` check (`sessions.rs:88-96`) exists solely because `LOCAL_PEERPID` trust re-pinning on `engine.sock` had to stop a second local process from stealing `EngineToAppRequest` Ghostty pane-attach callbacks from a live `Boss.app`. Separating multi-client data/chat streams from local-desktop Ghostty viewer attachment removes that constraint cleanly.
3. **Local workers are already decoupled from `app-macos` process hosting.** `make-tmux-the-only-pane-hosting-mode.md` (enforced by `//tools/boss/engine/core:tmux_only_surface_test`) eliminated app-hosted worker PTYs: every local worker runs in an engine-created tmux session and every remote SSH worker runs detached. Consequently, the engine already dispatches, supervises, reviews, and merges work autonomously with zero GUI client attached.

## Alternatives considered

### Wire protocol: gRPC over HTTP/2 vs. REST + SSE/WebSockets vs. GraphQL

1. **REST (OpenAPI JSON over HTTP/1.1 or HTTP/2) + Server-Sent Events (SSE) or WebSockets — Rejected.**
   - _Where Boss already uses plain HTTP and why that precedent does not extend:_ `tools/boss/engine/attachments/src/http.rs` serves static evidence images over a hand-rolled loopback HTTP/1.1 socket. That precedent fits unauthenticated loopback `GET` blobs, not a bidirectional control plane with concurrent live state projections, binary uploads, and strict mobile reconnect semantics.
   - _Checkable failure modes:_ Over HTTP/1.1, SSE lacks binary framing (inflating image transfers ~33% with base64) and has no per-stream application flow control independent of the underlying TCP connection unless upgraded to HTTP/2 anyway. WebSockets provide raw framing but discard standard RPC request/response correlation, cancellation, per-method deadlines, and typed status codes — which would force Boss to re-implement `FrontendRequestEnvelope` + custom lane prioritization (`tools/boss/engine/frame-lanes`, built specifically to stop multi-megabyte `WorkTree` payloads from head-of-line-blocking interactive replies over a single stream!) in both Rust and Swift. Finally, OpenAPI tooling in Swift does not generate unified Swift 6 strict-concurrency client stubs covering both unary calls and server-sent event streams from one contract.

2. **GraphQL (Queries, Mutations, and Subscriptions over `graphql-transport-ws`) — Rejected.**
   - _Checkable failure modes:_ GraphQL's core value — letting clients select arbitrary field subsets across an entity graph — works against Boss's architecture. `NavigatorRoot` (`tools/boss/protocol/src/types/navigator.rs:34-71`), `Projection` (`tools/boss/engine/board-projection/src/lib.rs:19-36`), and `ConversationReducer` (`tools/boss/engine/coordinator-chat/src/reducer.rs`) are deterministic state-machine projections maintained at monotonic sequence/revision numbers; partial field selection either breaks client reducer invariants or degenerates into fetching fixed whole-fragment shapes while paying GraphQL parsing, resolver, and N+1 overhead. Neither a Rust GraphQL server (`async-graphql` / `juniper`) nor an iOS GraphQL client/codegen toolchain (`Apollo iOS`) exists in `spinyfin/mono`, and GraphQL has no native binary framing for chat image blobs, requiring a parallel HTTP multipart/blob API anyway.

3. **gRPC (Protobuf v3 over HTTP/2 with TLS and UDS) — Chosen.**
   - _Multiplexed streaming and native flow control:_ HTTP/2 multiplexes concurrent long-lived server streams (`WatchConversation`, `WatchNavigator`, `WatchEngineStatus`) alongside unary mutations (`SendMessage`, `AnswerPermission`) and chunked binary transfers (`GetChatImage`) over **one TLS connection**, with per-stream HTTP/2 `WINDOW_UPDATE` backpressure and built-in `RST_STREAM` cancellation — eliminating head-of-line blocking without custom fragment interleaving.
   - _First-class iOS and macOS support:_ `grpc-swift-2` (`GRPCCore` + `GRPCProtobuf` + `GRPCNIOTransportHTTP2`) is native Swift 6 (`async`/`await`, `AsyncSequence`, `Sendable`), supports pinned-CA TLS 1.3 with HTTP/2 `PING` keepalives across mobile Wi-Fi/cellular Tailscale transitions, and speaks HTTP/2 over Unix domain sockets on macOS.
   - _Proven hermetic repo toolchain:_ `spinyfin/mono` already pins `protobuf 34.0.bcr.1`, `rules_proto 7.1.0`, `//third_party/prost:prost_toolchain` (`prost 0.13.5`, `tonic 0.12.3`), `tokio-rustls 0.26.4`, and checkleft's WASM `proto/breaking` gate (`CHECKS.yaml:138-143`), already exercised independently of hub/spoke by `//tools/capture-service/protocol`.

### Browser protocol strategy: pure HTTP/2 gRPC now + `tonic-web` later vs. Connect or gRPC-Web in v1

Browsers cannot issue raw HTTP/2 gRPC requests with HTTP/2 trailers from `fetch()`. Two mechanisms can expose `.proto`-defined services to a future browser client without duplicating handlers:

- **Connect protocol in Rust today — Rejected.** While Connect offers idiomatic JSON/Protobuf HTTP `POST` semantics for browsers, `Cargo.toml` and `Cargo.lock` contain zero Connect crates, and the Rust ecosystem has no first-party or production-mature `tonic 0.12` Tower layer implementing the Connect wire specification. Adopting Connect on the server would require maintaining a bespoke Tower codec translating Connect unary and streaming envelopes into `tonic` frames.
- **Enabling `tonic-web` (`GrpcWebLayer`) in v1 before a browser client exists — Rejected.** `tonic-web = "0.12.3"` wraps any `tonic` router in ~30 lines of Tower middleware to serve `application/grpc-web+proto` over HTTP/1.1 and HTTP/2 (consumable in TypeScript via `@connectrpc/connect-web`'s `createGrpcWebTransport`). However, enabling it in v1 widens TLS ALPN from strict `["h2"]` to `["h2", "http/1.1"]`, pulls new HTTP/1.1 + CORS dependencies into the engine binary, and opens a browser cross-origin attack surface (requiring Origin/CSRF hardening) with **zero browser consumer testing it**.
- **Chosen — Design `boss.client.v1` `.proto` services to be gRPC-Web-compatible now (unary + server-streaming only; zero client-streaming or bidi-streaming), and attach `tonic_web::GrpcWebLayer` + explicit CORS policy when the browser-client project starts.**
  - _Cost now:_ Zero extra crates, zero dark HTTP/1.1 surface, and a cleaner RPC shape (`SendMessage` unary + `WatchConversation` server stream is strictly easier to make idempotent and cursor-resumable on flaky mobile networks than a stateful bidi stream).
  - _Cost later:_ Adding one `tonic-web` crate dependency and one Tower layer around the existing `tonic` router, with **zero** `.proto` changes and **zero** service-handler rewrites.

### Local socket coexistence: companion `engine.grpc.sock` vs. byte-sniffing on `engine.sock`

- **Protocol byte-sniffing on `engine.sock` (`PRI ` vs. `{`) — Rejected.** On `accept()`, `tools/boss/engine/app/src/app/frontend_connection.rs:94-103` immediately enqueues `FrontendEvent::Hello { session_id }` **before reading any client bytes**, and existing socket tests (such as `tools/boss/engine/app/src/app/tests/worker_tier.rs:792,892`) block reading that `hello` frame before writing. HTTP/2 cleartext (`h2c`), by contrast, is client-speaks-first (`PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n`) and fails framing if the server writes JSON bytes ahead of HTTP/2 `SETTINGS`. Waiting to peek client bytes deadlocks passive `Hello`-first readers; timing out and emitting `Hello` corrupts slow `h2c` handshakes.
- **Chosen — Deterministic sibling Unix socket `engine.grpc.sock` beside `engine.sock`.** Derived automatically from `--socket-path` / `BOSS_SOCKET_PATH` in the same mode-`0700` directory (`engine.sock` → `engine.grpc.sock`, mode `0600`, 66 bytes in production — well under macOS's 103-byte `sun_path` limit). `tonic 0.12.3` serves `UnixListenerStream` natively, capturing `LOCAL_PEERPID` / `getpeereid` on accept, while `engine.sock` remains 100% unmodified for `boss`, `bossctl`, worker proposals, and unmigrated `app-macos` views.

### Coordinator instance topology: per-device ACP instance + shared memory vs. single shared `main` instance

- **Force all local and remote clients onto the single `main` coordinator instance — Rejected as the sole mode.**
  1. `ChatService` (`tools/boss/engine/coordinator-chat/src/queue.rs`) is strictly single-flight (`TurnQueue`): when the desktop `main` session is mid-way through a multi-minute investigation turn or paused on a desktop permission dialog, an iPhone user asking a quick status question or filing an item would sit queued behind the desktop turn.
  2. While `app-macos` still supports `CoordinatorBackend::Terminal` (`coordinator_native_chat` off), `main` has no `ChatService` at all (`CoordinatorChatOutcome::BackendNotRunning`), which would lock out remote iOS chat completely.
- **Completely isolated per-client instances with separate memory and no shared handoff — Rejected.** Violates the owner's requirement that a remote coordinator instance have the same powers and share memory with `main`; operator preferences taught on desktop would be missing on mobile and world-state prohibitions (`"greyarea CI host is down"`) would diverge.
- **Chosen — Multi-instance `CoordinatorRegistry` hosting `main` plus lazy per-device ACP instances (`device:<device_id>`), sharing project memory, `BOSS_COORDINATOR.md`, perpetual `WorkDb` history, and optimistic-CAS `coordinator.handoff` (with optional client switching to `main`).** Each paired remote device defaults to its own responsive headless ACP instance (`CoordinatorBackend::Chat` unconditionally) while sharing the canonical Claude/Codex memory store and world-state handoff, and any client can also inspect or attach to `main` (for example to answer a pending permission prompt on `main`).

### Coordinator driver seam: engine-owned ACP via `boss-agent-host` vs. direct `stream-json` CLI vs. raw Messages API

- **Raw Anthropic/OpenAI HTTP API loop (`tools/boss/claude_client`) — Rejected.** Forces Boss to execute tools on the model's behalf (violating `main.md`), bills API keys rather than subscription logins, and loses Claude Code / Codex subagents, auto-mode classifiers, compaction, and native memory.
- **Direct `claude -p --input-format stream-json` without ACP — Rejected as primary.** Previously evaluated in [native-swiftui-coordinator-chat-panel.md](native-swiftui-coordinator-chat-panel.md): requires maintaining custom undocumented input framing and an MCP `--permission-prompt-tool` server, and would duplicate the already-shipped dual-driver (`claude-agent-acp` + `codex-agent-acp`) engine chat stack.
- **Chosen — Reuse Boss's shipped headless ACP architecture (`boss-agent-host` in tmux + `claude-agent-acp` / `codex-agent-acp` + `boss_engine_coordinator_chat::ChatService`).** Already proven in production for both Claude and Codex with engine-restart survival (`wire.jsonl` + `intent.jsonl`), credential redaction (`StreamingRedactor`), typed tool/subagent/permission items, and `WorkDb` archival.

### Tailscale TLS and client auth: engine-pinned ECDSA CA + bearer tokens vs. `tailscale cert` ACME vs. client-cert mTLS

- **`tailscale cert` Let's Encrypt certificates alone — Rejected as default.** Requires enabling MagicDNS HTTPS in the Tailscale admin console, publishes internal machine names to public Certificate Transparency logs, depends on periodic external ACME renewal on a laptop that sleeps, and cannot run in hermetic offline Bazel integration tests. (Operator-supplied PEM cert/key overrides remain supported via `BOSS_CLIENT_TLS_CERT` / `BOSS_CLIENT_TLS_KEY`.)
- **Client-certificate mTLS on iOS (reusing `spoke-credentials`) — Rejected.** Hub/spoke uses mTLS because unattended worker daemons renew host identities (`urn:boss:host:<id>`) autonomously. On iOS, importing and rotating client certificates across `SecIdentity` / NIOSSL adds keychain/PKCS#12 friction without improving security over a 256-bit random token stored in iOS Keychain (`ThisDeviceOnly`) and transmitted solely inside a CA-pinned TLS 1.3 tunnel, and would couple Engine as a Service to `spoke-credentials`.
- **Chosen — Engine-generated ECDSA P-256 Root CA pinned during `boss-pair://v1` device pairing + 256-bit revocable bearer tokens stored in Keychain.** Works identically on the laptop, on the future Mac Studio, and in hermetic Bazel tests, leaks nothing to public CT logs, and supports instant server-side single-device revocation (`bossctl devices revoke`).

## Chosen approach

### Architecture and load-bearing invariants

```mermaid
flowchart TD
    IOS["Native iOS App on iPhone (tools/boss/app-ios)<br/>Coordinator Chat + Read-Only Working & Ready Views"]
    MAC["macOS App (tools/boss/app-macos)<br/>engine.sock today -> engine.grpc.sock -> Tailscale TLS"]
    CLI["Local CLIs & Workers (boss, bossctl, boss-event)<br/>Local engine.sock / events.sock / engine.grpc.sock"]

    subgraph Engine["Boss Engine Process"]
        TLS["Tailscale TCP+TLS Listener (settings.toml client_api.listen)<br/>100.64.0.0/10 & fd7a:115c:a1e0::/48 guard + client_network_api flag"]
        UDSG["Companion Local gRPC Socket (engine.grpc.sock)<br/>Mode 0600 + LOCAL_PEERPID peer classification"]
        UDSL["Legacy Frontend & Event Sockets (engine.sock, events.sock)<br/>Untouched NDJSON & hook ingress"]

        AUTH["Auth & Capability Layer (engine/client-auth)<br/>Pinned ECDSA CA + Bearer Token Store + Per-Device Revocation Watch"]
        SVC["tonic Service Router (engine/client-grpc)<br/>SessionService | CoordinatorService | BoardService (+ Phase 2 services)"]

        REG["CoordinatorRegistry & Engine Prompt Renderer<br/>main + lazy device:&lt;id&gt; ChatService instances"]
        PROJ["Board & Navigator Projection<br/>Measured N_ring delta ring (Working & Ready)"]
        DB[("WorkDb (state.db) & settings.toml<br/>paired_clients + coordinator_history_* + work items")]
    end

    subgraph Tmux["Engine-Owned Durable tmux Server"]
        HOST1["boss-coordinator (main)<br/>boss-agent-host -> claude/codex ACP"]
        HOST2["boss-coordinator-dev_&lt;id&gt; (remote)<br/>boss-agent-host -> claude/codex ACP"]
        MEM[("Shared Claude/Codex Memory<br/>~/.claude/projects/&lt;encoded-main&gt;/memory")]
    end

    IOS <-->|"HTTP/2 gRPC over Pinned TLS 1.3"| TLS
    MAC <-->|"Local UDS in Phase 2; TLS on Mac Studio"| UDSG
    MAC <-->|"Current views"| UDSL
    CLI <--> UDSL
    CLI <-->|"bossctl devices"| UDSG

    TLS --> AUTH --> SVC
    UDSG --> AUTH
    SVC --> REG
    SVC --> PROJ
    SVC --> DB
    REG <--> HOST1
    REG <--> HOST2
    REG --> DB
    HOST1 <--> MEM
    HOST2 <-->|"Symlink / AGENTS.md pointer"| MEM
```

Load-bearing invariants (stated at the property level rather than the container):

1. **No client outside the owner's tailnet and paired-device set can establish or retain an authenticated RPC or stream.** Enforced by three independent checks: bind-time and accept-time Tailscale IP verification (`100.64.0.0/10` / `fd7a:115c:a1e0::/48`, plus `127.0.0.1` in isolated test fixtures only), TLS 1.3 server authentication against the engine-pinned CA, and constant-time SHA-256 bearer-token lookup combined with a live per-device revocation `watch` channel that aborts in-flight streams immediately on revocation or when `client_network_api` flips off.
2. **The engine starts, supervises, and rotates every coordinator instance with zero dependency on any GUI client having ever run on that machine, while retaining an instant runtime switch back to app-side prompt writing.** `tools/boss/engine/coordinator-prompt` renders `CLAUDE.md`, `AGENTS.md`, and merged `.claude/settings.local.json` inside `coordinator_tmux::start_new` when `engine_coordinator_prompt_render` is on, falling back to `CoordinatorInstructions.swift` if turned off.
3. **Every interactive coordinator instance (`main` and `device:<id>`) possesses identical engine authority and shares durable operator memory and world-state prohibitions, while never blocking another instance's live turn or corrupting its wire journal.** Each instance owns an isolated working directory, private `*.coordinator-input` home, `boss-agent-host` socket, tmux session, and `GenerationStore`, while resolving operator memory to the single canonical `main` memory store and synchronizing `coordinator.handoff` through compare-and-swap `write_id` checks (gated by `coordinator_handoff_cas`) and cross-instance turn-start deltas.
4. **A dropped or lagged network stream never causes silent state loss, duplicate message submission, or partial projection corruption.** Outbound chat sends carry client-generated `client_message_id` idempotency keys persisted to `IntentLog` before acknowledgement; every server stream (`WatchConversation`, `WatchNavigator`) carries `(epoch_id, seq)` cursors that either replay exact missing deltas or emit a full atomic `SNAPSHOT` reset when a cursor crosses an epoch change or falls behind the measured retention ring `N_ring`.
5. **Local worker and CLI execution continues unperturbed whether the network listener is active, disabled by kill switch, or unconfigured.** `engine.sock` and `events.sock` retain their exact wire framing and `LOCAL_PEERPID` tier checks; `client_api.listen` defaults to empty (off).
6. **Handoff write credentials and device bearer tokens never cross into chat items, historical transcripts, or diagnostic logs.** Every `CoordinatorRegistry` instance configures `ChatService`'s `StreamingRedactor` and `DefaultConversationRedactor` with its own generation write credential, and `WorkDb` stores only `SHA-256` digests of pairing invites and bearer tokens.

### Service map and snapshot/delta/cursor contract

Instead of porting the 288-variant `FrontendRequest` monolith into one protobuf `oneof`, `tools/boss/protocol-client/proto/boss/client/v1/` partitions the client surface into **eight focused gRPC services**, each in its own `.proto` file with single-domain ownership. Minimal v1 slices of three services ship in **Phase 1**; the remaining operations and five additional services land incrementally in **Phase 2** as `app-macos` migrates off `engine.sock`:

| Service (`boss.client.v1.*`)                    |                                        Phase                                        | Domain ownership                                                                                                                                                                       | Unary RPCs                                                                                                                                                                                                                     | Server-streaming RPCs                                                                                                         | Maps today's `FrontendRequest` / topics                                                                                                                                                                                                                     |
| :---------------------------------------------- | :---------------------------------------------------------------------------------: | :------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | :----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | :---------------------------------------------------------------------------------------------------------------------------- | :---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **`SessionService`** (`session.proto`)          |                                       **v1**                                        | Pairing exchange, wire-epoch & capability handshake, paired-device management, engine liveness & product catalog summary                                                               | `RedeemPairingToken`, `Handshake`, `ListPairedDevices`, `RevokePairedDevice`                                                                                                                                                   | `WatchEngineStatus` (health, active products, dispatch pause state)                                                           | `RegisterCapabilities`, `GetEngineVersion`, `GetEngineHealth`, `GetConditions`, `ListProducts`, `TOPIC_PRODUCTS`, `TOPIC_ENGINE_HEALTH` (replaces singleton `RegisterAppSession`)                                                                           |
| **`CoordinatorService`** (`coordinator.proto`)  |                 **v1 (core chat)** / Phase 2 (threads & draft sync)                 | Coordinator instance discovery/lifecycle, prompt submission, byte-uploaded chat images, permission answers, perpetual `WorkDb` history, and Phase 2 product threads                    | `ListInstances`, `EnsureInstance`, `SendMessage`, `UploadChatImage`, `AnswerPermission`, `CancelTurn`, `RecreateInstance`, `ListHistory` (v1); `ListThreads`, `SetThreadState`, `MarkThreadSeen`, `ReportDraftState` (Phase 2) | `WatchConversation`, `GetChatImage` (chunked chat image bytes)                                                                | `CoordinatorChat` (9 `CoordinatorChatOperation` variants), `TOPIC_COORDINATOR_CHAT`, `RecreateCoordinator`, `GetCoordinatorConversation`, `ListCoordinatorGuidance`, `ReportCoordinatorDraftState`                                                          |
| **`BoardService`** (`board.proto`)              | **v1 (`Working` & `Ready` read-only)** / Phase 2 (attachments, gestures, full tree) | Engine-computed `NavigatorProjection` (`Ready`, `Working`, `NeedsAttention`, `Backlog`, `Landed`), card detail, review-guide body fetch, and Phase 2 attachment blobs & board gestures | `GetWorkItem`, `GetReviewGuide` (v1); `GetDoneHistory`, `GetWorkItemHistory`, `MoveWorkItemOnBoard` (Phase 2)                                                                                                                  | `WatchNavigator` (v1); `GetReviewGuideStream` (chunked review-guide markdown); `GetAttachmentBlob`, `WatchWorkTree` (Phase 2) | Family 4 (7 board/history verbs + `work.product.<id>`) and `ListAttachmentsForWorkItem` + Phase 2 blob streaming; `GetReviewGuide` / `GetReviewGuideStream` (review-guide body; shipped on BoardService because a moved RPC would break the proto contract) |
| **`WorkCatalogService`** (`work_catalog.proto`) |                                       Phase 2                                       | Products, projects, auto-populate planner, tasks/chores/revisions CRUD, dependency edges, design docs, ideas, candidates, decisions, automations                                       | All CRUD, dependency, planner, design-doc content (`GetProductDesignDoc`), idea, candidate, decision, and automation mutations/queries                                                                                         | `WatchDecisions`                                                                                                              | Family 2 (40 work-catalog/planner/design-doc verbs, moving `lint-design-docs` check engine-side) + Family 3 (30 ideas/candidates/decisions/automations verbs + `work.decisions`)                                                                            |
| **`AttentionService`** (`attention.proto`)      |       Phase 2 _(v1 cards surface via `CoordinatorService` & `BoardService`)_        | Operator questions, attention groups, deferred-scope triage, critical-priority gates, artifact/review-guide comments                                                                   | `ListOpenQuestions`, `AnswerQuestion`, `DismissQuestion`, `ListAttentionGroups`, `ActionAttentionGroup`, `Comments*`                                                                                                           | `WatchOpenQuestions`, `WatchArtifactComments`                                                                                 | Family 8 (38 attention, operator-question, priority-gate, and comment verbs + `comments.artifact.*`)                                                                                                                                                        |
| **`RunsService`** (`runs.proto`)                |         Phase 2 _(v1 active-run pills ride on `NavigatorRoot.activities`)_          | Executions, worker runs, live worker status deltas, probes, structured transcripts, worker/workspace pool summaries                                                                    | `GetExecution`, `ListExecutions`, `CancelExecution`, `StopRun`, `HoldRun`, `ReleaseHoldRun`, `ProbeRun`, `GetExecutionTranscript`, `GetPoolSummaries`                                                                          | `WatchLiveWorkers`, `WatchRunTranscript`, `WatchProbe`                                                                        | Family 6 (29 execution, run, probe, pool, transcript, and live-status verbs + `worker.live_states`, `executions.*`, `probes.*`)                                                                                                                             |
| **`MergeReviewService`** (`merge_review.proto`) |         Phase 2 _(v1 PR/CI/merge readiness badges ride on `NavigatorRoot`)_         | `MergeWhenReady` (recording merge clicks engine-side), PR diffs & file contents, remaining review-guide mutations, CI & conflict remediations, editorial rules, GitHub/Trunk status    | `MergeWhenReady`, `GetPrDiff`, `GetPrFileContents`, `TriggerPrReview`, `RetryCiRemediation`, `RetryConflictResolution`, `ReadCiJobLog`, `GitHubAuth*`, `Trunk*`                                                                | `WatchPrStatus`                                                                                                               | Family 9 (48 merge, diff, review, CI/conflict remediation, editorial, GitHub, and Trunk verbs + `github.auth`, `review.drivers`, `editorial_actions.*`). `GetReviewGuide` shipped on `BoardService` instead.                                                |
| **`SettingsService`** (`settings.proto`)        |                                       Phase 2                                       | Installation settings, runtime feature flags, provider API credentials, dispatch concurrency/focus/pacing, driver quota & token cost reports, remote hosts, engine logs & shutdown     | `GetSettings`, `SetSetting`, `ListFeatureFlags`, `SetFeatureFlag`, `SetProviderCredential`, `SetDispatchPaused`, `GetCostReport`, `ManageHost`, `Shutdown`                                                                     | `WatchUsageAndQuota`, `TailEngineLog`                                                                                         | Family 10 (31 dispatch/quota/cost/metrics verbs) + Family 11 (19 settings/flags/hosts/shutdown verbs + `driver.traffic_split`, `token.usage`)                                                                                                               |

_(The remaining 18 local-only verbs — 9 worker self-service/proposal verbs in Family 7, 3 local coordinator-handoff CLI verbs and 6 background-gatekeeper verbs in Family 5, plus local Ghostty `AttachWorkerPane`/`SpawnCapabilityRestored` — intentionally stay local on `engine.sock`.)_

#### Uniform snapshot, delta, and resume-from-cursor mechanics

Every server-streaming projection RPC (`CoordinatorService.WatchConversation`, `BoardService.WatchNavigator`, and Phase 2 `Watch*` streams) obeys one state-machine contract so mobile disconnects across Wi-Fi/cellular handoffs recover without data loss or unnecessary full-snapshot downloads:

1. **Two-part cursor `(epoch_id, seq)`:**
   - On `WatchConversation`, `epoch_id` is the `ChatService` `generation_id` and `seq` is the monotonic `boss-agent-host` wire journal sequence (`u64`).
   - On `WatchNavigator`, `epoch_id` is `projection_epoch` (a random UUID minted per engine process start) and `seq` is the product's monotonic board `revision` (`u64`, `tools/boss/engine/board-projection/src/lib.rs:20`). Including `projection_epoch` guarantees a client reconnecting across an engine restart never mistakes revision `N` of the new process for revision `N` of the old one.
2. **Cold start (`resume_cursor` omitted):**
   - Server immediately emits a `SNAPSHOT` frame carrying `(epoch_id, watermark_seq)` and the complete initial state (for chat: all current-generation `CoordinatorChatItem`s, connection `state`, and any `in_progress` redacted streaming message; for navigator: all `NavigatorRootCard` rows matching the requested product/section filter), followed by `CAUGHT_UP` and live `DELTA` frames with strictly increasing `seq`.
3. **Resume after a dropped connection (`resume_cursor = { epoch_id, last_seen_seq }`):**
   - **Fast delta catch-up:** If `epoch_id` matches the active epoch and `last_seen_seq` lies within the server's retained window — for `WatchConversation`, `ChatService::fetch(last_seen_seq)` returns every item with `updated_seq > last_seen_seq` plus current `state` and `in_progress` snapshot (`tools/boss/protocol/src/wire/coordinator_chat.rs:36-44`); for `WatchNavigator`, `BoardService` retains a bounded `N_ring`-entry ring buffer of revision diffs `(base_rev -> rev, upserted_cards, removed_root_ids)` per product (where `N_ring` is calibrated from measured board invalidation rates in Entry 8 before `BoardService` lands) — the server replays only the missing deltas, sends `CAUGHT_UP`, and continues live streaming.
   - **Authoritative snapshot fallback (never partial apply):** If `epoch_id` changed (engine restarted or coordinator generation rotated/reset) or `last_seen_seq` fell behind the `N_ring` retention window (`Recovery::RevisionGap` / `TooManyAffected`, `board-projection/src/lib.rs:14-18`), the server immediately emits a fresh `SNAPSHOT` frame annotated with `reset_reason = EPOCH_CHANGED | CURSOR_EXPIRED`. The client's `BossClientKit` stream store atomically replaces its cached projection at the new `(epoch_id, watermark_seq)` without surfacing an error banner.
4. **In-progress text delta healing:** Streaming assistant text frames (`CoordinatorChatMessageDelta`) carry `item_id`, `seq`, and the UTF-8 byte `offset` into the accumulated redacted message (`types/coordinator_chat.rs:248-259`). If a delta arrives whose `offset` does not match the client's local byte length, the client re-opens `WatchConversation` from its last durable `item.updated_seq` cursor and heals immediately from `in_progress`.

### Coordinator conversation, shared memory, and concurrency rules

#### Driving the coordinator and moving prompt bootstrap behind a runtime kill switch

Remote coordinator chat builds directly on Boss's shipped headless ACP stack (`boss-agent-host` running in tmux over `@agentclientprotocol/claude-agent-acp` or `codex-agent-acp`, reduced by `boss_engine_coordinator_chat::ChatService`).

To remove assumption **L4** (`BossPaneModel.swift:160-213` and `CoordinatorInstructions.swift:28-76`) safely, a new focused Rust crate `tools/boss/engine/coordinator-prompt` becomes the canonical home of the generic coordinator prompt (`CLAUDE.md` and `AGENTS.md`) and `.claude/settings.local.json` allowlist merger (sharing `tools/boss/engine/core/src/bg_coordinator/classification_rules.md`), gated at runtime by the default-on `engine_coordinator_prompt_render` kill switch:

- When `engine_coordinator_prompt_render` is **ON** (default), `coordinator_tmux::start_new` (`tools/boss/engine/core/src/coordinator_tmux/session_start.rs:51`) prepares `<session_dir>` directly from `SettingsStore` (`direct_developer_mode`) before preflight, and `BossPaneModel` skips clobbering `boss-session/` on app startup.
- While the kill switch exists, `CoordinatorInstructions.swift` retains its fallback renderer verified byte-identical by `tools/boss/engine/coordinator-prompt/tests/parity.rs`: flipping `bossctl flags set engine_coordinator_prompt_render off` immediately stops engine-side prompt writes and restores legacy `app-macos` directory preparation with no restart. `BOSS_COORDINATOR.md`, `tools/boss/docs/coordinator-product-guidance.md`, `tools/boss/docs/coordinator-session-handoff.md`, and the prompt's own "Durable lessons" self-pointer update in the same PR.

#### Multi-instance `CoordinatorRegistry`: `main` plus per-device remote instances

`ServerState`'s singleton `CoordinatorChatSlot` (`tools/boss/engine/app/src/app/coordinator_chat.rs:26-49`) becomes a `CoordinatorRegistry` keyed by `instance_id`:

- **`main` (`tmux` session `boss-coordinator`, working directory `<state_root>/boss-session`):** The primary desktop instance, preserving 100% of today's behavior (including optional `Terminal` backend fallback on macOS).
- **`device:<device_id>` (`tmux` session `boss-coordinator-dev_<short>`, working directory `<state_root>/coordinator-instances/dev_<short>/session`):** Spawned lazily on the first `CoordinatorService.EnsureInstance` or `SendMessage` from a paired remote device, gated by the default-on `remote_coordinator_instances` kill switch (when turned off, no `device:<id>` sessions are spawned and remote chat routes to `main` if `main` is on `CoordinatorBackend::Chat`, or returns `FAILED_PRECONDITION`).
- **Lifecycle & measured idle reaping:** Every `device:<id>` instance runs unconditionally on `CoordinatorBackend::Chat` using the engine's configured interactive coordinator driver/model/effort, gets its own per-generation `BOSS_SPAWN_TOKEN` and handoff write credential, and registers its pane PID in `ServerState` so `classify_peer` (`trust.rs:267-286`) grants its `boss` and `bossctl` invocations full `PeerClass::Coordinator` authority. Entry 6 ships **without** an unmeasured idle-reap timer; Entry 8 enables idle reaping after `T_idle` of inactivity (with no open turn, background subagent, or open `WatchConversation`) behind `client_api_limits`, with the quiet session writing its handoff before teardown. All reduced turns remain in `WorkDb` (`coordinator_history_*`) and shared memory on disk; the next `SendMessage` or `EnsureInstance` respawns the session with that fresh handoff brief. A `WatchConversation` opened while the instance is reaped serves an idle state without spawning, so simply foregrounding a client does not start a session.
- **Cross-instance visibility:** `CoordinatorService.ListInstances` returns all active instances (`main` and any `device:<id>`, with busy/waiting-permission status and active model). An iOS client defaults to its own `device:<device_id>` instance so it never waits behind desktop turns, while offering a header switcher to view or answer `main` directly.

```mermaid
sequenceDiagram
    participant iOS as "iOS App (BossClientKit)"
    participant gRPC as "CoordinatorService (client-grpc)"
    participant Reg as "CoordinatorRegistry & ChatService"
    participant Host as "boss-agent-host (tmux)"
    participant DB as "WorkDb (state.db)"

    iOS->>gRPC: EnsureInstance(instance_id="device:dev_a1b2")
    gRPC->>Reg: Ensure prepared session dir + memory symlink + ACP session
    Reg-->>gRPC: InstanceStatus(generation_id="gen_09", phase=IDLE)
    gRPC-->>iOS: InstanceStatus

    iOS->>gRPC: WatchConversation(instance_id="device:dev_a1b2", after_seq=140)
    gRPC->>Reg: Subscribe + fetch(after_seq=140)
    gRPC-->>iOS: StreamFrame(CATCH_UP items 141..144, state=IDLE, CAUGHT_UP)

    iOS->>gRPC: SendMessage(client_message_id="msg_77", text="What is ready to merge?", image_bytes=[...])
    gRPC->>Reg: Validate & store image bytes -> append IntentLog -> enqueue TurnQueue
    Reg-->>gRPC: Sent(client_message_id="msg_77", item_seq=145)
    gRPC-->>iOS: SendMessageResponse(accepted_seq=145)

    Reg->>Host: ACP session/prompt
    Host-->>Reg: wire.jsonl deltas & tool_call frames
    Reg-->>iOS: StreamFrame(ITEM user msg, DELTA assistant offset=0.., ITEM tool_call)
    Host-->>Reg: ACP permission_request(req_id="perm_1")
    Reg-->>iOS: StreamFrame(ITEM PermissionRequest, STATE WaitingForPermission)
    iOS->>gRPC: AnswerPermission(instance_id="device:dev_a1b2", req_id="perm_1", option_id="allow_once")
    gRPC->>Reg: Resolve pending permission oneshot (first writer wins)
    Reg->>Host: ACP permission response
    Host-->>Reg: Turn complete
    Reg->>DB: LiveHistoryArchiver persists redacted turn (instance_id="device:dev_a1b2")
    Reg-->>iOS: StreamFrame(ITEM finalized assistant msg, STATE Idle)
```

#### How instances share memory, history, and session handoff

1. **Shared Claude and Codex operator memory (`MEMORY.md` and note files):**
   - Claude Code locates auto-memory at `<claudeHome>/projects/<encoded_cwd>/memory/`, where `encode_claude_project_dir_name` replaces non-alphanumeric bytes of `working_directory` with `-` (`tools/boss/engine/utils/src/lib.rs:50`, `CoordinatorInstructions.swift:83-99`).
   - Because each `device:<id>` instance uses its own `working_directory` (`<state_root>/coordinator-instances/dev_<short>/session`) to isolate `.claude/handoff-brief.txt`, sibling `session.coordinator-input/`, `host.sock`, `GenerationStore`, and per-session `*.jsonl` usage transcripts (`tools/boss/engine/coordinator-usage/src/coordinator_usage.rs:1911`), `CoordinatorRegistry` ensures `<claudeHome>/projects/<encoded-main-boss-session>/memory/` exists and creates `<claudeHome>/projects/<encoded-device-session>/memory` as a **directory symlink** pointing to that canonical `main` memory directory before launching the adapter.
   - For Codex (`CoordinatorDriver::Codex`), `tools/boss/engine/coordinator-prompt` renders the exact canonical `<claudeHome>/projects/<encoded-main-boss-session>/memory` path into `<session_dir>/AGENTS.md` (matching `CoordinatorInstructions.swift:52-60`).
   - Following [retire-the-coordinator-s-memory-make-the-defaults-teach-the-right-thing.md](retire-the-coordinator-s-memory-make-the-defaults-teach-the-right-thing.md), this store holds only ~18 small Category-D operator-preference files written atomically by filename.
2. **Shared product guidance and perpetual `WorkDb` conversation history:**
   - Every fresh instance loads `BOSS_COORDINATOR.md` across all active products through the shared `coordinator_guidance` cache (`session_start.rs:94-99`).
   - An independent `WorkDb` migration adds `instance_id TEXT NOT NULL DEFAULT 'main'` to `coordinator_history_sessions`. `LiveHistoryArchiver` archives redacted turns from every instance into `WorkDb`, so `ListHistory` (filterable by `instance_id` or unified across all instances for a product) and work-item completion notices (`ChatService::append_notice`) preserve cross-device continuity.
3. **Shared rolling world-state handoff (`coordinator.handoff`) with CAS + delta sync behind `coordinator_handoff_cas`:**
   - `metadata["coordinator.handoff"]` remains the single shared world-state brief (`{ body, written_at, writer_spawn_token, writer_instance_id, write_id }`), injected into every instance's session-start brief.
   - When the default-on `coordinator_handoff_cas` kill switch is active, advancing `write_id` queues a `[Boss handoff update write_id=<id> from=<instance_id>]` delta summary ahead of the next turn on every _other_ live interactive instance (reusing the `last_delivered_handoff_write_id` delta pattern `BgCoordinatorDispatcher` uses at `tools/boss/engine/core/src/bg_coordinator/dispatcher.rs`) and checks `--expected-write-id` on write. Flipping `bossctl flags set coordinator_handoff_cas off` restores unconditional single-writer handoff writes immediately at runtime.

#### Explicit concurrency rules when two instances (or two clients) act at once

Concurrency is low (one human using a phone and a Mac), so the engine enforces **five simple, deterministic rules** at the `WorkDb` `BEGIN IMMEDIATE` transaction boundary without distributed locks:

1. **Engine `WorkDb` is the sole state authority:** Coordinator instances never touch `state.db` directly (`BOSS_COORDINATOR.md`); every mutation goes through engine RPCs serialized by SQLite `Immediate` transactions (`CHECKS.yaml:7-19`).
2. **Filing the same work item from two instances (existing `WorkDb` guard — zero new protocol variants needed):** `check_recent_duplicate` (`tools/boss/engine/work-db/src/insert_helpers.rs:114-143`) queries `tasks` globally across `WorkDb` by `(product_id, trim(name))` inside the write transaction, independent of which caller or coordinator instance created the item, and `duplicate_or_work_error` (`tools/boss/engine/app/src/app/handler_helpers.rs:747-758`) maps `DuplicateTaskError` to `FrontendEvent::WorkItemDuplicateBlocked { existing_id, existing_short_id, name, age_secs }` (`events.rs:1958`), alongside the CLI's active-decision overlap stderr check (`tools/boss/cli/src/work_cmds.rs`). A second coordinator instance filing the same item within `DUPLICATE_GUARD_WINDOW_SECS` therefore already receives the existing item's `existing_id` and `existing_short_id` and cites it instead of creating a duplicate, with no new cross-instance digest or response variant required.
3. **Answering the same question/attention card or in-chat permission prompt (existing `WorkDb` transaction guards + Entry 7 `ChatService` gate):**
   - _Engine `OperatorQuestion` (existing):_ `WorkDb::answer_operator_question_with_flags` (`tools/boss/engine/work-db/src/pr_flow/operator_questions.rs:512-559`) runs inside `TransactionBehavior::Immediate`. When `question.status != OperatorQuestionStatus::Open`, an identical repeat answer (`question.status == Answered && question.answer == Some(answer)`) already returns idempotent `Ok(OperatorAnswerOutcome::unchanged(...))` with zero duplicate side effects, while a differing answer (or dismissed/withdrawn state) returns `Err(OperatorQuestionError::Conflict { state, answer })` (`FrontendEvent::OperatorQuestionError`) naming the current state and winning answer.
   - _Engine `AttentionGroup` (existing):_ `WorkDb::set_member_answer_state` and `action_attention_group_as_actor_with_provenance` (`tools/boss/engine/work-db/src/attentions.rs:786-806,1948-1990`) run inside `TransactionBehavior::Immediate`, and `handle_answer_attention` (`tools/boss/engine/app/src/app/attentions.rs:438-458`) auto-actions the group once its last open member is answered; a concurrent second caller against an already-actioned/dismissed group hits `group_is_terminal` (`attentions.rs:799-806`) and receives a clean `WorkError` refusal without double-creating downstream revisions or tasks.
   - _In-chat ACP `PermissionRequest` (wired in Entry 7):_ Owned by the single `ChatService` actor for `(instance_id, generation_id)`. If two clients watch `main` simultaneously and both tap an option on `request_id`, the actor consumes the pending entry on the first `AnswerPermission` RPC and returns `ALREADY_EXISTS` (`PermissionAlreadyResolved`) to the second.
4. **Concurrent work-item lifecycle transitions (`ParkWorkItem`, `RequestExecution`, `MergeWhenReady`):** Idempotent target-state mutations (`ParkWorkItem`, `SetDispatchPaused`) succeed harmlessly; exclusive transitions (`RequestExecution` when another instance already started an execution, or starting a task that already bound a PR) fail cleanly with the existing typed precondition refusal (`BoundPr`, `DispatchRefused`).
5. **Concurrent `boss handoff write` across two interactive instances:** When `coordinator_handoff_cas` is enabled, `SetCoordinatorHandoff` verifies `--expected-write-id` (defaulting to the latest `write_id` delivered to the calling `spawn_token`). If another instance advanced `write_id` in the meantime, the engine refuses the stale overwrite with `HandoffWriteConflict { current_write_id, current_body }`, prompting the losing coordinator to merge its new world-state bullet into `current_body` and retry.

### Transport, Tailscale confinement, pairing, and revocation

#### Dual listener architecture, laptop `settings.toml` config, and runtime kill switches

`tools/boss/engine/client-grpc` builds a single `tonic::transport::Server` router and mounts it on two listeners:

1. **Always-on local companion socket (`<state_root>/engine.grpc.sock`, mode `0600`):** Accepts `UnixStream` connections, extracts `PeerCred` (`uid`, `pid`) synchronously via `unix_peer_cred` (`tools/boss/engine/utils/src/host.rs:52-123`), maps the PID through `ServerState::classify_peer`, and injects `CallerIdentity::LocalUnix { pid, peer_class }`. Workers are denied on `client-grpc` unconditionally.
2. **Opt-in Tailscale TCP+TLS listener (`client_api.listen` in `<state_root>/settings.toml`, overridden by `BOSS_CLIENT_LISTEN`):**
   - **How the `Boss.app`-launched engine on the laptop gets configured:** Because `Boss.app` launched via macOS LaunchServices (Dock/Finder/Spotlight) does not inherit interactive shell environment variables, configuring the listener only through an env var would fail on the laptop. Instead, `tools/boss/engine/settings/src/lib.rs` registers a validated string setting `client_api.listen` (default `""` [off], accepting `"tailscale:<port>"` — which auto-resolves the host's active `100.64.0.0/10` Tailscale address — or an explicit `"<tailscale-ip>:<port>"`). Running `bossctl devices enable-listener --port 9443` writes `client_api.listen = "tailscale:9443"` into `~/Library/Application Support/Boss/settings.toml` via `SetSetting` and starts (or hot-binds) the listener across every subsequent `Boss.app` launch and self-update; `BOSS_CLIENT_LISTEN` remains an optional process-env override for standalone daemon/test launches.
   - **Startup & accept-time Tailscale confinement:** Listener binding fails closed if the resolved IP is wildcard (`0.0.0.0`, `[::]`) or outside Tailscale CGNAT IPv4 (`100.64.0.0/10`) and Tailscale ULA IPv6 (`fd7a:115c:a1e0::/48`), except `127.0.0.1` / `[::1]` when `isolate_for_fixture` is active in tests (`hub.rs:133-184`). On every `accept()`, the TCP peer IP is checked against the same Tailscale prefixes before starting the TLS handshake; non-tailnet peers are dropped immediately and audited.

Every risky new runtime behavior ships behind an independent default-ON kill switch in `tools/boss/engine/feature-flags/src/flags/*.rs` (`bossctl flags`), taking effect immediately with no restart or database edit:

| Kill switch (`bossctl flags`)      | Default | Behavior gated when ON                                                                                                                | Immediate fallback when flipped OFF                                                                                                                             |
| :--------------------------------- | :-----: | :------------------------------------------------------------------------------------------------------------------------------------ | :-------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `client_network_api`               | `true`  | Accepts Tailscale TCP+TLS connections and serves authenticated remote RPCs/streams                                                    | Refuses new remote TCP connections and closes active remote streams with `Code::Unavailable`; local `engine.sock` and `engine.grpc.sock` continue uninterrupted |
| `engine_coordinator_prompt_render` | `true`  | Engine renders `CLAUDE.md`, `AGENTS.md`, and `.claude/settings.local.json` in `coordinator_tmux::start_new`                           | Stops engine-side directory writes and restores legacy `app-macos` (`BossPaneModel` / `CoordinatorInstructions.swift`) prompt preparation                       |
| `remote_coordinator_instances`     | `true`  | `CoordinatorRegistry` lazily spawns and routes `device:<device_id>` headless ACP instances                                            | Stops spawning `device:<id>` instances and routes remote chat requests to `main` (when `main` is on `Chat`)                                                     |
| `coordinator_handoff_cas`          | `true`  | Enforces `expected_write_id` compare-and-swap on `SetCoordinatorHandoff` and injects cross-instance `[Boss handoff update]` deltas    | Restores unconditional single-writer `SetCoordinatorHandoff` overwrites with no CAS conflict refusal or sibling delta injection                                 |
| `client_api_limits`                | `true`  | Enforces the empirically calibrated `(M_frame, B_stream, T_keepalive, T_idle)` transport bounds and idle-instance reaper from Entry 8 | Reverts to `tonic`/`hyper` library transport defaults and disables automatic idle-instance reaping                                                              |

#### TLS bootstrap, `boss-pair://v1` device pairing, and instant revocation

1. **Pinned-CA TLS 1.3 (`tools/boss/engine/client-auth/src/tls.rs`):**
   - When `client_api.listen` (or `BOSS_CLIENT_LISTEN`) is active and no custom `BOSS_CLIENT_TLS_CERT` / `BOSS_CLIENT_TLS_KEY` override is supplied, the engine loads or generates an ECDSA P-256 Root CA (`ca.pem`, `ca-key.pem`, 10-year validity) and leaf server certificate (`server.pem`, `server-key.pem`, 397-day validity, auto-rotated on startup 30 days before expiry while keeping the CA stable) in mode-`0700` `<state_root>/client-api-tls/` using `rcgen 0.14.10` and `tokio-rustls 0.26.4` (ALPN `["h2"]`). Server SANs include the host's Tailscale IPv4/IPv6 addresses and optional MagicDNS hostname (`<host>.<tailnet>.ts.net`).
2. **Low-friction device pairing (`bossctl devices pair --name "<label>"`):**
   - Runs locally over `engine.grpc.sock` (`CallerIdentity::LocalUnix` operator check).
   - Engine generates a 256-bit random single-use `invite_secret`, stores only `SHA-256(invite_secret)` in `WorkDb` table `paired_client_invites` (`invite_id`, `label`, `secret_sha256`, `expires_at = now + 600s`, `redeemed_at`, `failed_attempts`), and returns a `boss-pair://v1?endpoint=<host:port>&ca=<base64url-der>&invite=<base64url-secret>&name=<engine-host>` URI rendered both as an ANSI QR code in the terminal and as a copy-pasteable string.
   - Repeated failed `RedeemPairingToken` attempts trigger automatic invite lockout and audit `client_pairing_lockout` in `engine-audit.log`.
   - The iOS app scans the QR code (or pastes the URI over Universal Clipboard), connects over TLS pinning the embedded CA certificate DER in its `NIOSSL` trust roots, and calls `SessionService.RedeemPairingToken { invite_secret, device_name, platform: "ios", client_version }`.
   - The engine atomically marks the invite redeemed, mints a 256-bit bearer token (`boss_dev_<base64url>`), stores `SHA-256(token)` in `paired_clients` (`device_id`, `device_name`, `platform`, `token_sha256`, `created_at`, `last_seen_at`, `last_client_version`, `revoked_at`), audits `client_device_paired`, and returns `{ device_id, bearer_token }`. iOS stores `(endpoint, ca_der, device_id, bearer_token)` in iOS Keychain (`kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly`).
3. **Per-RPC verification and immediate stream revocation (`bossctl devices list | revoke <device_id>`):**
   - Every gRPC call over TCP+TLS (except `RedeemPairingToken`) passes through `ClientAuthInterceptor`, which hashes `authorization: Bearer <token>` with SHA-256 and compares against non-revoked active entries in `ClientAuthStore` in constant time, attaching `(device_id, revocation_watch_rx)` to request extensions and updating `last_seen_at` asynchronously.
   - Every server stream (`WatchConversation`, `WatchNavigator`, `WatchEngineStatus`) `tokio::select!`s on `revocation_watch_rx.changed()` alongside `client_network_api` flag changes. Running `bossctl devices revoke <device_id>` marks `revoked_at` in `WorkDb`, drops the token from `ClientAuthStore`, fires `revocation_watch_tx` to close all open streams for that device within milliseconds with `Code::Unauthenticated` (landed in Entry 3), notifies `CoordinatorRegistry` to tear down `device:<device_id>`'s remote coordinator tmux/ACP instance immediately (wired and integration-tested in Entry 7 once both `SessionService` and `CoordinatorRegistry` exist), and audits `client_device_revoked`.

#### Measuring traffic before setting limits, and caller retry semantics

Per `BOSS_COORDINATOR.md` ("Limits, throttles and timeouts"), **no limit, ring depth, keepalive deadline, or idle-reap timeout is chosen before measuring real traffic**:

1. **Library defaults until measurement lands:** Entries 3 (`grpc-listener-and-session`), 6 (`multi-instance-coordinator-registry`), and 7 (`grpc-coordinator-service`) ship using **`tonic` and `hyper` library defaults only** and **no automatic idle-instance reaper**.
2. **Empirical calibration ahead of custom limits and `BoardService` (Entry 8):** Entry 8 exercises the live `engine.grpc.sock` / TLS server across worst-case normal workloads — cold app connect + initial `Navigator` and `CoordinatorChat` snapshots, reconnect catch-up after a 5-minute offline gap, full-board invalidation bursts on an active product, multi-subagent coordinator turns with photo attachments, and multi-instance coordinator process RSS / inter-turn idle gaps — records observed peaks in `tools/boss/docs/investigations/client-grpc-traffic-limits-calibration.md`, and sets five parameters as **outputs** of those measurements with generous headroom (4–10× above observed normal peaks), gated behind `client_api_limits`:
   - `M_frame`: maximum inbound/outbound gRPC message bytes (governed by cold-start snapshot + photo-upload peak).
   - `B_stream`: per-stream outbound `mpsc` queue capacity before slow-stream drop (governed by streaming chat delta + subagent tool burst rate).
   - `T_keepalive` / `T_keepalive_timeout`: HTTP/2 `PING` interval and timeout (governed by Tailscale idle NAT and Wi-Fi/cellular handoff detection latency).
   - `N_ring`: per-product `WatchNavigator` delta-ring revision capacity consumed by Entry 9 (`BoardService`) (governed by peak board revisions per minute across a 10–15 minute mobile tunnel/offline drop).
   - `T_idle`: inactivity duration before a quiet `device:<id>` coordinator session writes a handoff and reaps its tmux process (governed by typical mobile inter-turn gaps vs. per-instance idle RSS).
3. **Mandatory caller retry and healing behavior when any limit fires (never modal error dialogs):**
   - _Transient backpressure or disconnect (`Code::ResourceExhausted`, `Code::Unavailable`, or stream drop when `B_stream` / `T_keepalive` trips):_ Every caller (`BossClientKit` and `bossctl devices`) retries unary calls automatically with exponential backoff + full jitter and re-opens server streams from its saved `(epoch_id, last_seen_seq)` cursor, **never** surfacing a modal error dialog (preventing repeats of the 2026-10-11 read-admission alert storm).
   - _Navigator cursor older than `N_ring`:_ Never fails the stream; `BoardService` emits an authoritative `SNAPSHOT` (`reset_reason = CURSOR_EXPIRED`) inline on the stream so `NavigatorStreamStore` heals silently.
   - _Idle `device:<id>` instance reaped after `T_idle`:_ The reaper first asks the quiet session to write a fresh handoff, then stops it. Archived history remains visible in `WorkDb`, and the next `SendMessage` / `EnsureInstance` lazily respawns the ACP session with shared memory and that handoff. An open `WatchConversation` prevents reaping; one opened after a reap serves an idle state and does not spawn until `SendMessage` / `EnsureInstance`.
   - _Non-retryable oversized attachment (`Code::InvalidArgument` exceeding `M_frame`):_ Surfaced inline on the offending composer attachment chip with the allowed byte ceiling, leaving text composition and the channel intact.

#### What the later Public-Internet project must add

Exposing the engine beyond a private Tailscale tailnet is an explicit non-goal for v1. A future public-internet project must add:

1. **Public WebPKI / ingress TLS & network edge:** TLS termination via ACME (`Let's Encrypt`) or an authenticated Zero-Trust ingress proxy (e.g. Cloudflare Tunnel) so untrusted internet traffic never hits the host OS directly without pre-auth DDoS/SYN/connection-rate protection.
2. **User identity & short-lived token rotation:** OAuth 2.1 / OIDC or WebAuthn/Passkey login issuing short-lived access tokens (e.g. 15-minute TTL) plus sender-constrained rotating refresh tokens, replacing long-lived paired-device bearer tokens.
3. **Strict pre-auth rate limiting, IP/anomaly auditing, and payload redaction review:** Edge rate limits on handshake/auth endpoints, CORS/CSRF enforcement (when combined with the browser client), and an explicit security audit of source code, diff, env, and repo-metadata exposure outside the private tailnet.

### Versioning and client/engine skew compatibility policy

Once `BossIOS` is installed on a physical iPhone while the engine self-updates daily on the laptop or Mac Studio, client and engine versions skew continuously:

1. **CI-enforced backward-compatible `.proto` evolution (`proto/breaking`):**
   - Root `CHECKS.yaml` adds `tools/boss/protocol-client/proto/**/*.proto` to checkleft's WASM `proto/breaking` check (`CHECKS.yaml:138-143`). Any PR that renumbers, renames, changes type/cardinality, deletes an RPC/message, or removes a field/enum value without `reserved` (both number and name) fails pre-push `bin/checkleft run`.
   - Every protobuf enum starts at `*_UNSPECIFIED = 0`. Both Rust (`prost`) and Swift (`SwiftProtobuf` `.UNRECOGNIZED(Int)`) map unknown enum values and unknown `oneof` item variants to non-fatal fallback UI rows (for example `"Unsupported chat activity — update Boss iOS to view details"`, matching `CoordinatorChatItemKind::Unknown` at `types/coordinator_chat.rs:241`), never dropping the stream or crashing decode.
2. **Wire-epoch and capability handshake (`SessionService.Handshake`):**
   - On channel connect, `BossClientKit` calls `SessionService.Handshake { min_wire_epoch: 1, max_wire_epoch: 1, client_platform, client_version, client_capabilities }` and sends `x-boss-wire-epoch: 1` in request metadata.
   - **Epoch stability & N±k window:** Wire epoch stays at `1` across all additive changes. Within epoch `1`, both **older iOS client → newer engine** and **newer iOS client → older engine** remain supported across arbitrary additive releases:
     - _Newer engine → older client:_ Unknown protobuf fields are ignored by `SwiftProtobuf`; new item/wait variants render via `.UNRECOGNIZED` fallback cards; deprecated fields stay populated until `bossctl devices list` (`last_client_version`) confirms no active paired device still runs an older build.
     - _Newer client → older engine:_ `HandshakeResponse` returns `engine_version` and `server_capabilities` (for example `["coordinator-multi-instance/1", "chat-images/1", "navigator-watch/1"]`). The iOS UI gates new optional affordances on `server_capabilities` rather than failing at tap time with `UNIMPLEMENTED`.
   - **Incompatible epoch escape hatch:** `HandshakeRequest` and `HandshakeResponse` (including `HandshakeReject { min_supported_epoch, max_supported_epoch, engine_version, upgrade_message }`) freeze field numbers `1..15` permanently so a future epoch-2 peer always receives a human-readable upgrade banner instead of a decode error.

### Independence from hub/spoke

Engine as a Service has **zero runtime, wire-schema, database, credential/CA, or rollout dependency** on the stalled hub/spoke worker-host subsystem:

| Layer                                | Stalled Hub/Spoke (`tools/boss/*spoke*`)                                                                          | Engine as a Service (`tools/boss/*client*`)                                                                               | Shared?                                                                                                                         |
| :----------------------------------- | :---------------------------------------------------------------------------------------------------------------- | :------------------------------------------------------------------------------------------------------------------------ | :------------------------------------------------------------------------------------------------------------------------------ |
| **Bazel proto/Rust build toolchain** | `@rules_proto` + `//third_party/prost:prost_toolchain` + `CHECKS.yaml` `proto/breaking`                           | `@rules_proto` + `//third_party/prost:prost_toolchain` + `CHECKS.yaml` `proto/breaking`                                   | **Yes — build toolchain & `@mono_crates_rs` crates only** (same independent reuse proven by `//tools/capture-service/protocol`) |
| **Protobuf package & crate**         | `boss.spoke.v1` in `tools/boss/protocol-spoke` (spoke-initiated mTLS worker execution & journal)                  | `boss.client.v1.*` in `tools/boss/protocol-client` (client-facing chat, board, and control services)                      | **No — zero imports in either direction**                                                                                       |
| **Listener & config**                | `BOSS_HUB_LISTEN` (`tools/boss/engine/core/src/hub.rs`, `tools/boss/engine/spoke-hub`)                            | `settings.toml` `client_api.listen` / `BOSS_CLIENT_LISTEN` + `engine.grpc.sock` (`tools/boss/engine/client-grpc`)         | **No — distinct sockets, ports, settings, and kill switches**                                                                   |
| **TLS & authentication**             | `BOSS_HUB_CREDENTIALS_DIR` host-enrollment mTLS CA (`urn:boss:host:<id>`, `spoke-credentials`, `host-enrollment`) | `<state_root>/client-api-tls/` pinned server CA + `WorkDb` `paired_clients` Keychain bearer tokens (`engine/client-auth`) | **No — separate trust roots and auth models running side-by-side cleanly**                                                      |

Hub/spoke can remain disabled, resume active development later, or be removed altogether without touching a single line of `protocol-client`, `client-auth`, `client-grpc`, or `app-ios`.

### Native iOS v1 client, Bazel/Swift build, and physical-iPhone deployment

1. **Shared Swift 6 client SDK (`tools/boss/app-ios/ClientKit` — `BossClientKit`):**
   - `MODULE.bazel` adds `apple/swift-protobuf` (`SwiftProtobuf` + `protoc-gen-swift`) and `grpc/grpc-swift-2` (`GRPCCore`, `GRPCProtobuf`, `GRPCNIOTransportHTTP2` + `protoc-gen-grpc-swift-2`), keeping external archives decoupled from `tools/boss/app-macos/Package.swift` (following the `@swift_tree_sitter` precedent in `MODULE.bazel:862-881`).
   - Placing `BossClientKit` under `tools/boss/app-ios/ClientKit/` (as its own modular Bazel package `//tools/boss/app-ios/ClientKit:boss_client_kit`, visible to `//tools/boss/app-macos/...` in Phase 2) means **only one subtree (`//tools/boss/app-ios/...`)** needs to be added to `.buildkite/steps/bazel-build-test.sh`, `.buildkite/steps/mac-app-build.sh`, `.buildkite/steps/mac_app_build_decision.py`, `.buildkite/steps/tests/clippy_gate_test.py`, and `CHECKS.yaml` (`bazel/swift-warnings-as-errors`: `ios_application`, `ios_unit_test`), performed once in Entry 10 with zero duplicate CI edits in later iOS UI PRs.
   - **Fast hermetic testing without Simulator flake:** `BossClientKit` and iOS view-model tests run as `macos_unit_test` targets using `runner = "//tools/test-sandbox:macos_direct_test_runner"` (`tools/boss/app-macos/BUILD.bazel:315-323`), exercising real TLS + HTTP/2 streaming against the compiled Rust `engine` binary in ~1–2 seconds inside `hermetic_test_wrapper.sh`'s Seatbelt sandbox.
2. **Focused native iOS app (`tools/boss/app-ios` — `//tools/boss/app-ios:BossIOS`):**
   - Built with `@build_bazel_rules_apple//apple:ios.bzl` (`rules_apple 4.5.1`) against the pinned Xcode 27.2.0 iOS SDK (`.bazelrc:141-142`), split cleanly across three single-PR layers (Entry 11 app shell + QR pairing + device signing, Entry 12 streaming chat UI, Entry 13 read-only work views + end-to-end verification):
     - **Chat (primary tab):** Product selector + coordinator instance pill (`Mobile` dedicated instance by default, one-tap switch to `Main`), streaming markdown assistant replies, compact collapsible tool-call and subagent activity rows, interactive permission cards (`AnswerPermission`), photo/screenshot upload and preview (`SendMessage` / `GetChatImage`), and infinite scroll-back (`ListHistory`). Standalone thought-disclosure chrome and thread-filter bars are intentionally omitted in v1. All dates use a shared local-timezone `FriendlyDate` formatter.
     - **In Progress (`Working`):** Lightweight read-only list of `NavigatorSection::Working` root cards (short ID, title, product badge, active agent activity kind, elapsed time) and compact detail sheet (`GetWorkItem` brief, status/reason, Safari PR link, and one-tap **"Ask Coordinator"** shortcut).
     - **Ready to Merge (`Ready`):** Lightweight read-only list of `NavigatorSection::Ready` root cards (PR title/number, `reason_label`, CI/review summary) and the same compact read-only detail sheet.
3. **Physical iPhone signing and `devicectl` installation (`tools/boss/app-ios/scripts/install-on-iphone.sh`):**
   - CI builds `//tools/boss/app-ios:BossIOS` unsigned/ad-hoc (`--ios_multi_cpus=arm64`) with zero secrets on build agents (and skips full bundle assembly on PRs when `assemble_app=0`, matching `-//tools/boss/app-macos:Boss` in `mac-app-build.sh:60`).
   - For deploying onto the owner's physical iPhone, Entry 11 ships `tools/boss/app-ios/entitlements/BossIOS.entitlements`, `tools/boss/app-ios/scripts/install-on-iphone.sh` (which builds `//tools/boss/app-ios:BossIOS --remote_download_outputs=toplevel` with the local Apple Developer team signing identity and local provisioning profile path outside the repo, verifies the signature with `codesign -dv`, and installs onto a USB/Wi-Fi-paired iPhone via `xcrun devicectl device install app`), and the operator runbook `tools/boss/docs/runbooks/ios-tailscale-setup-and-device-install.md`.

### Phased roadmap and follow-on projects

#### Phase 1 (v1 — this project, 13 PR-sized tasks)

Delivers `protocol-client`, `client-auth` + `settings.toml` `client_api.listen`, `client-grpc` (`engine.grpc.sock` + Tailscale TCP+TLS + `SessionService`), unbundled `bossctl devices`, `coordinator-prompt` behind `engine_coordinator_prompt_render`, multi-instance `CoordinatorRegistry` behind `remote_coordinator_instances` and `coordinator_handoff_cas`, `CoordinatorService`, empirical traffic measurement & `client_api_limits` calibration, read-only `BoardService`, `BossClientKit`, and the unbundled native iOS shell/pairing/physical-device signing, streaming chat UI, and read-only `Working`/`Ready` views. Every entry touches 10–23 files (well below the 40-file planning target and 45-file `change/file-count` limit).

#### Proposed follow-on projects (separate future projects, each decomposed under the 45-file limit)

Per the project brief, post-v1 phases are distinct multi-PR initiatives and should be filed as **five separate follow-on projects** rather than appended into one oversized task list:

1. **Follow-on Project A — Migrate `app-macos` to gRPC Client Services & Move Engine to Dedicated Mac Studio (~8 PR-sized tasks, ~14–28 files each):**
   - _Row A1:_ Link `//tools/boss/app-ios/ClientKit:boss_client_kit` into `app-macos`, connect to local `engine.grpc.sock` (with remote Tailscale endpoint profile setting), and migrate handshake/health/products to `SessionService` (~16 files).
   - _Row A2:_ Add `ListThreads`, `SetThreadState`, `MarkThreadSeen`, and `ReportDraftState` to `CoordinatorService` and migrate `app-macos` `CoordinatorChatPanel` onto `CoordinatorService`, retiring `FrontendRequest::CoordinatorChat` (~20 files).
   - _Row A3:_ Add `GetAttachmentBlob`, `WatchWorkTree`, `MoveWorkItemOnBoard`, and `WorkCatalogService` (including engine-side `lint-design-docs`) and migrate `app-macos` Board/Navigator/Catalog/Attachment views (~28 files across 2 PRs: Rust service PR + Swift adoption PR).
   - _Row A4:_ Define & implement `AttentionService` and migrate `app-macos` Needs Attention cards, operator questions, and markdown/review-guide comments (~24 files across 2 PRs).
   - _Row A5:_ Define & implement `RunsService` + `MergeReviewService` (recording merge clicks engine-side on `MergeWhenReady`) and migrate `app-macos` Agents, Transcripts, Diffs, Review Guides, and CI/Conflict panels (~28 files across 2 PRs).
   - _Row A6:_ Define & implement `SettingsService` (including `SetProviderCredential` into engine `credential-store` and `TailEngineLog` replacing local `engine-trace.jsonl`/`dispatch.jsonl` disk reads), decouple `EngineProcessController` local process supervision when a remote Tailscale engine profile is active, and stand up the engine `launchd` service on the cluster Mac Studio (~24 files).
2. **Follow-on Project B — Remote Worker/Workspace Terminals and Remote `bossctl open`:** Add authenticated PTY/tmux byte streaming RPCs (`TerminalService`) so `app-macos` (on laptop) and iPadOS/iOS can attach interactive Ghostty/SwiftTerm views to tmux sessions running on the Mac Studio or CI worker hosts, and carry markdown/file bytes over RPC for `bossctl open`.
3. **Follow-on Project C — iOS Push Notifications (APNs):** Engine event watcher + lightweight APNs relay delivering push notifications for `NeedsAttention` questions, backgrounded coordinator turn completions, and `Ready` merge-ready transitions.
4. **Follow-on Project D — Public-Internet Exposure & User Authentication:** Zero-Trust/ACME TLS ingress, OIDC/Passkey user auth with short-lived rotating tokens, pre-auth edge rate limiting, and external payload-exposure audit.
5. **Follow-on Project E — Browser Client over `tonic-web` (gRPC-Web):** Wrap the `client-grpc` router in `tonic_web::GrpcWebLayer` + strict CORS policy and build the TypeScript web client (`@connectrpc/connect-web`) consuming the exact `boss.client.v1` `.proto` schemas.

## Risks / open questions

- **iOS background suspension and Tailscale radio transitions:** iOS suspends background sockets within ~5–30 seconds of screen lock, and roaming between Wi-Fi and cellular inside the tailnet can stall stale TCP flows until HTTP/2 `PING` deadlines fire. Mitigation: `BossClientKit` explicitly tears down and resumes `WatchConversation` / `WatchNavigator` from its saved `(epoch_id, seq)` cursor on `scenePhase == .active` and `NWPathMonitor` changes, and Entry 8 calibrates HTTP/2 `PING` keepalive intervals on real Tailscale transitions.
- **Provider subscription usage and concurrent interactive coordinator instances:** Running a secondary `device:<device_id>` Claude Code or Codex ACP session alongside `main` consumes prompt-cache warmups against the owner's 5-hour / 7-day subscription windows when both are actively used. Mitigation: `device:<id>` instances spawn **lazily** (zero tokens until the user messages from iOS), reap after the Entry 8 calibrated `T_idle` inactivity window, attribute their transcripts cleanly in `coordinator-usage`, and can be disabled instantly via `bossctl flags set remote_coordinator_instances off` (or bypassed per session by switching the iOS instance picker to `main`).
- **Hermetic Swift test execution (`macos_direct_test_runner` vs. iOS Simulator):** `spinyfin/mono`'s Seatbelt test wrapper (`tools/test-sandbox/hermetic_test_wrapper.sh`) denies writes under `~/Library/Developer/CoreSimulator`, while `macos_direct_test_runner` executes `xctest` directly in-process with ~1 s startup. Mitigation: keep networking, Keychain/URI parsing, and view-model/stream-reducer logic in `BossClientKit` and SwiftUI view-model targets tested via `macos_unit_test` + `macos_direct_test_runner` (including live Rust `engine` TLS tests), while `ios_application` compiles all UIKit/iOS-SDK views on every macOS CI build and Entry 11 + Entry 13 verify physical-iPhone execution via `install-on-iphone.sh`.
- **Local file references in mobile coordinator prompts:** Photos attached in the iOS composer upload as bytes via `SendMessage`, whereas typing a laptop filesystem path after the engine moves to the Mac Studio in Phase 2 will refer to a file the Mac Studio does not have. In v1 (engine still on the laptop) laptop paths remain readable; before the Mac Studio move, the coordinator prompt will explicitly record its host machine hostname so it never confuses engine-host disk with client-device disk.

## Proposed implementation task breakdown

Breakdown size: 13 entries (13 in-scope, 0 deferred) — Phase 1 (v1) touches seven concrete capability seams across Rust, Bazel, and Swift — the boss.client.v1 protobuf contract crate (Entry 1), WorkDb paired-device storage plus settings.toml Tailscale listener config and pinned-CA TLS/token auth (Entry 2), the dual UDS/Tailscale tonic server and SessionService using library transport defaults (Entry 3), the unbundled bossctl devices operator CLI consumer (Entry 4), engine-owned coordinator prompt rendering and the shared-memory multi-instance CoordinatorRegistry with runtime kill switches (Entries 5-6), CoordinatorService streaming chat with library defaults (Entry 7), empirical traffic measurement calibrating custom transport/delta-ring/idle-reap bounds behind a kill switch before BoardService consumes the measured delta-ring depth (Entries 8-9), the Bazel Swift protobuf/gRPC BossClientKit SDK under tools/boss/app-ios/ClientKit owning the single CI target-filter update (Entry 10), and the unbundled native iOS app shell/QR pairing/physical-iPhone signing, trimmed streaming coordinator chat UI, and lightweight read-only Working/Ready views (Entries 11-13) — yielding 13 single-PR entries (10-23 files each, all well under the 40-file planning target and 45-file repo limit), while Phase 2+ initiatives (app-macos migration including work-item attachment blobs and thread-management RPCs, remote terminals/files, APNs, public internet, browser client) are scoped as separate follow-on projects. Success is measured both by hermetic Swift-to-Rust CI tests and by installing the signed BossIOS app onto a physical iPhone over Tailscale against the Boss.app-launched laptop engine, pairing via QR code, holding a multi-turn streaming coordinator conversation (tool activity, permission answers, photo upload, cursor catch-up across a network drop) with a shared-memory coordinator instance while app-macos is connected concurrently, viewing live Working and Ready tasks, and observing immediate stream cutoff upon bossctl devices revoke.

### Define boss.client.v1 gRPC protocol crate for session, coordinator, and board services

Create the standalone `tools/boss/protocol-client` crate defining the v1 `boss.client.v1` protobuf contracts for `SessionService` (pairing redemption, wire-epoch handshake, device listing/revocation, engine status stream), `CoordinatorService` (instance discovery, `WatchConversation` cursor catch-up and live streaming deltas/items/permissions, idempotent `SendMessage` with inline/uploaded chat image bytes, `GetChatImage`, `AnswerPermission`, `CancelTurn`, `RecreateInstance`, `ListHistory`), and lightweight read-only `BoardService` (`WatchNavigator` snapshot/delta stream for `Working` and `Ready` sections and `GetWorkItem`, leaving work-item screenshot attachment blobs and thread-mutation RPCs for Phase 2). Keep all RPCs unary or server-streaming for future gRPC-Web compatibility and gate `tools/boss/protocol-client/proto/**/*.proto` under `proto/breaking` in root `CHECKS.yaml` to deliver "a set of focused, streaming-capable services".

Task kind: project_task

Major deliverables:

1. Define unary and server-streaming protobuf schemas under `tools/boss/protocol-client/proto/boss/client/v1/` for `SessionService`, core v1 `CoordinatorService` (instances, streaming conversation, message/image send, image fetch, permissions, cancel, recreate, history), and minimal read-only `BoardService` (`WatchNavigator` and `GetWorkItem`).
2. Build the `boss-protocol-client` Rust crate via `proto_library` and `rust_prost_library` against `//third_party/prost:prost_toolchain`, with wire-epoch negotiation and request validation.
3. Enable checkleft `proto/breaking` on `tools/boss/protocol-client/proto/**/*.proto` and add schema-rule and forward/backward wire-compatibility tests.

Likely changed files:

- `CHECKS.yaml`
- `Cargo.toml`
- `Cargo.lock`
- `tools/boss/protocol-client/BUILD.bazel`
- `tools/boss/protocol-client/Cargo.toml`
- `tools/boss/protocol-client/README.md`
- `tools/boss/protocol-client/proto/boss/client/v1/common.proto`
- `tools/boss/protocol-client/proto/boss/client/v1/session.proto`
- `tools/boss/protocol-client/proto/boss/client/v1/coordinator.proto`
- `tools/boss/protocol-client/proto/boss/client/v1/board.proto`
- `tools/boss/protocol-client/src/lib.rs`
- `tools/boss/protocol-client/src/negotiate.rs`
- `tools/boss/protocol-client/src/validate.rs`
- `tools/boss/protocol-client/tests/compat.rs`
- `tools/boss/protocol-client/tests/schema_rules.rs`

Estimated size: ~15 files / ~920 changed lines

Reasoning: Delivers the minimal v1 wire contract for "a set of focused, streaming-capable services" in its own leaf crate with zero dependency on `protocol-spoke`, omitting Phase-2 work-item attachment blobs and thread-management RPCs.

Scope: in-scope

Effort: medium

Dependencies: none

### Add paired-device storage, settings.toml listener config, pinned-CA TLS, and token auth crate

Land the storage migration, `client_api.listen` installation setting (`STRING_REGISTRY` in `tools/boss/engine/settings/src/lib.rs`, default empty/off, accepting `tailscale:<port>` or `<tailscale-ip>:<port>` so LaunchServices-started `Boss.app` configures its child `engine` without shell environment variables), and `tools/boss/engine/client-auth` crate to safely "Let Boss clients reach the engine over the network ... over Tailscale". Persist only SHA-256 hashes of one-time pairing secrets and device bearer tokens in `WorkDb`, bootstrap an engine-owned ECDSA P-256 root CA and leaf certificate under `<state_root>/client-api-tls/` (with optional `BOSS_CLIENT_TLS_CERT`/`BOSS_CLIENT_TLS_KEY` and `BOSS_CLIENT_LISTEN` overrides and `isolate_for_fixture` loopback confinement), encode `boss-pair://v1` URIs, and expose `ClientAuthStore` with live per-device revocation `watch` channels.

Task kind: project_task

Major deliverables:

1. Add an independent `WorkDb` migration creating `paired_client_invites` and `paired_clients` tables storing SHA-256 digests and revocation timestamps, plus a validated `client_api.listen` setting in `tools/boss/engine/settings` so `Boss.app`-launched laptop engines configure the Tailscale listener via `<state_root>/settings.toml`.
2. Create `tools/boss/engine/client-auth` generating a persistent ECDSA P-256 CA and server certificate (with Tailscale IP/DNS SANs and fixture isolation), `boss-pair://v1` pairing URIs, and single-use pairing invites with failed-attempt lockout.
3. Implement constant-time bearer-token verification and per-device `watch` cancellation channels so revocation terminates open streams immediately.

Likely changed files:

- `Cargo.toml`
- `Cargo.lock`
- `tools/boss/engine/settings/src/lib.rs`
- `tools/boss/engine/work-db/BUILD.bazel`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/work-db/src/schema_init.rs`
- `tools/boss/engine/work-db/src/schema_migration_registry.rs`
- `tools/boss/engine/work-db/src/migrations/*.rs` (~1 files)
- `tools/boss/engine/work-db/src/paired_clients.rs`
- `tools/boss/engine/client-auth/BUILD.bazel`
- `tools/boss/engine/client-auth/Cargo.toml`
- `tools/boss/engine/client-auth/src/lib.rs`
- `tools/boss/engine/client-auth/src/tls.rs`
- `tools/boss/engine/client-auth/src/pairing.rs`
- `tools/boss/engine/client-auth/src/store.rs`

Estimated size: ~16 files / ~1020 changed lines

Reasoning: Provides persistent `<state_root>/settings.toml` listener configuration for the app-spawned laptop engine, pinned-CA TLS identity, pairing invites, and instant token revocation required to "Let Boss clients reach the engine over the network ... over Tailscale".

Scope: in-scope

Effort: medium

Dependencies: none

### Serve SessionService over local engine.grpc.sock and Tailscale TCP/TLS

Create `tools/boss/engine/client-grpc` and wire it into engine startup so one `tonic` service router runs over companion local Unix socket `engine.grpc.sock` (preserving `LOCAL_PEERPID` classification while leaving `engine.sock` untouched) and over the Tailscale TCP+TLS listener configured by `client_api.listen` in `settings.toml` or `BOSS_CLIENT_LISTEN` (refusing bind and peer IPs outside `100.64.0.0/10` and `fd7a:115c:a1e0::/48`, except loopback in isolated test fixtures), advancing "Let Boss clients reach the engine over the network through a set of focused, streaming-capable services, starting with a native iOS coordinator chat over Tailscale". Use `tonic` and `hyper` library transport defaults with no unmeasured custom caps, gate remote traffic behind default-on `client_network_api`, and implement `SessionService`.

Task kind: project_task

Major deliverables:

1. Create `tools/boss/engine/client-grpc` serving one `tonic` router (using `tonic`/`hyper` library transport defaults) over both companion Unix socket `engine.grpc.sock` (capturing `LOCAL_PEERPID`) and the `client_api.listen` / `BOSS_CLIENT_LISTEN` Tailscale-IP-verified TCP+TLS listener.
2. Gate remote TCP acceptance, unary requests, and active streams behind the default-on `client_network_api` runtime kill switch in `bossctl flags`.
3. Implement `SessionService` (`RedeemPairingToken`, `Handshake`, `ListPairedDevices`, `RevokePairedDevice`, `WatchEngineStatus`) with auth interceptors and immediate stream teardown on revocation or kill-switch disable.

Likely changed files:

- `Cargo.toml`
- `Cargo.lock`
- `tools/boss/engine/feature-flags/BUILD.bazel`
- `tools/boss/engine/feature-flags/src/flags/client_network_api.rs`
- `tools/boss/engine/client-grpc/BUILD.bazel`
- `tools/boss/engine/client-grpc/Cargo.toml`
- `tools/boss/engine/client-grpc/src/lib.rs`
- `tools/boss/engine/client-grpc/src/tailscale.rs`
- `tools/boss/engine/client-grpc/src/auth_interceptor.rs`
- `tools/boss/engine/client-grpc/src/session_service.rs`
- `tools/boss/engine/client-grpc/tests/session_and_revocation_test.rs`
- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/app/Cargo.toml`
- `tools/boss/engine/app/src/app/server.rs`
- `tools/boss/engine/app/src/app/server/engine_paths.rs`

Estimated size: ~16 files / ~980 changed lines

Reasoning: Brings up the dual local-UDS and Tailscale TCP/TLS gRPC server, `SessionService`, and `client_network_api` kill switch (using library transport defaults until traffic is measured) to "Let Boss clients reach the engine over the network ... over Tailscale".

Scope: in-scope

Effort: medium

Dependencies: Add paired-device storage, settings.toml listener config, pinned-CA TLS, and token auth crate, Define boss.client.v1 gRPC protocol crate for session, coordinator, and board services

### Add bossctl devices CLI for laptop Tailscale listener setup, QR pairing, and revocation

Implement the local CLI consumer (`bossctl devices`) along the repository's consumer split seam so the repo owner can configure `client_api.listen` in `<state_root>/settings.toml` for the `Boss.app`-spawned laptop engine (`bossctl devices enable-listener --port 9443`), mint single-use `boss-pair://v1` QR codes (`bossctl devices pair --name ...`), inspect connected versions (`bossctl devices list`), and revoke devices (`bossctl devices revoke <id>`) over local `engine.grpc.sock`, supporting "Let Boss clients reach the engine over the network through a set of focused, streaming-capable services, starting with a native iOS coordinator chat over Tailscale". Retry transient `Unavailable`/`ResourceExhausted` statuses with jittered backoff, and document laptop setup in `tools/boss/docs/runbooks/ios-tailscale-setup-and-device-install.md`.

Task kind: project_task

Major deliverables:

1. Promote already-locked `tower` and `hyper-util` to `[workspace.dependencies]` so Rust clients can dial `engine.grpc.sock` over `UnixStream`.
2. Add `bossctl devices` (`enable-listener`, `disable-listener`, `pair`, `list`, `revoke`) talking over local `engine.grpc.sock` and `SetSetting` (`client_api.listen`), rendering terminal QR codes and `boss-pair://v1` URIs and retrying transient `Unavailable`/`ResourceExhausted` responses.
3. Author the engine Tailscale listener and device-pairing procedures in `tools/boss/docs/runbooks/ios-tailscale-setup-and-device-install.md`.

Likely changed files:

- `Cargo.toml`
- `Cargo.lock`
- `tools/boss/bossctl/BUILD.bazel`
- `tools/boss/bossctl/Cargo.toml`
- `tools/boss/bossctl/src/lib.rs`
- `tools/boss/bossctl/src/command_types.rs`
- `tools/boss/bossctl/src/devices.rs`
- `tools/boss/bossctl/src/devices_tests.rs`
- `tools/boss/docs/runbooks/ios-tailscale-setup-and-device-install.md`

Estimated size: ~10 files / ~650 changed lines

Reasoning: Provides the unbundled local CLI consumer and runbook that configure the laptop engine's Tailscale listener, mint pairing QR codes, and revoke paired devices to "Let Boss clients reach the engine over the network ... starting with a native iOS coordinator chat over Tailscale".

Scope: in-scope

Effort: small

Dependencies: Serve SessionService over local engine.grpc.sock and Tailscale TCP/TLS

### Move coordinator session-directory and prompt rendering into the engine behind a kill switch

Extract coordinator session-directory rendering (`CLAUDE.md`, `AGENTS.md` with canonical Claude project-memory path, and non-clobbering merge of `.claude/settings.local.json`) into `tools/boss/engine/coordinator-prompt` and invoke it inside `coordinator_tmux::start_new` behind the default-on `engine_coordinator_prompt_render` runtime kill switch (`bossctl flags`), closing the bootstrap prerequisite for "starting with a native iOS coordinator chat over Tailscale" and later headless Mac Studio deployment. Retain the byte-verified Swift renderer fallback in `CoordinatorInstructions.swift` / `BossPaneModel.swift` so turning `engine_coordinator_prompt_render` off restores legacy app-written directory preparation immediately, and update `BOSS_COORDINATOR.md` and operational docs to point to the new canonical prompt crate.

Task kind: project_task

Major deliverables:

1. Create `tools/boss/engine/coordinator-prompt` owning the canonical Claude (`CLAUDE.md`), Codex (`AGENTS.md`), and merged `.claude/settings.local.json` coordinator templates and permission-policy generation.
2. Gate engine-side session-directory preparation in `coordinator_tmux::start_new` behind the default-on `engine_coordinator_prompt_render` runtime kill switch so flipping it off restores legacy `app-macos`-written `boss-session/` preparation with no restart.
3. Update `CoordinatorInstructions.swift`, `BossPaneModel.swift`, `BOSS_COORDINATOR.md`, `coordinator-product-guidance.md`, and `coordinator-session-handoff.md` to name the new prompt source, enforced by Rust/Swift parity tests.

Likely changed files:

- `BOSS_COORDINATOR.md`
- `Cargo.toml`
- `Cargo.lock`
- `tools/boss/docs/coordinator-product-guidance.md`
- `tools/boss/docs/coordinator-session-handoff.md`
- `tools/boss/engine/feature-flags/BUILD.bazel`
- `tools/boss/engine/feature-flags/src/flags/engine_coordinator_prompt_render.rs`
- `tools/boss/engine/coordinator-prompt/BUILD.bazel`
- `tools/boss/engine/coordinator-prompt/Cargo.toml`
- `tools/boss/engine/coordinator-prompt/src/lib.rs`
- `tools/boss/engine/coordinator-prompt/src/instructions.rs`
- `tools/boss/engine/coordinator-prompt/src/permissions.rs`
- `tools/boss/engine/coordinator-prompt/tests/parity.rs`
- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/core/Cargo.toml`
- `tools/boss/engine/core/src/coordinator_handoff.rs`
- `tools/boss/engine/core/src/coordinator_tmux/prompt_nudge.rs`
- `tools/boss/engine/core/src/coordinator_tmux/session_start.rs`
- `tools/boss/app-macos/BUILD.bazel`
- `tools/boss/app-macos/Sources/Ghostty/BossPaneModel.swift`
- `tools/boss/app-macos/Sources/Ghostty/CoordinatorInstructions.swift`
- `tools/boss/app-macos/Tests/BossTests/CoordinatorInstructionsTests.swift`
- `tools/boss/app-macos/Tests/BossTests/CoordinatorSystemPromptTests.swift`

Estimated size: ~23 files / ~1250 changed lines

Reasoning: Eliminates the local-filesystem requirement that `app-macos` write `boss-session/CLAUDE.md` before the engine starts a coordinator — with an instant runtime kill switch back to app-side rendering — enabling on-demand remote coordinator sessions for "a native iOS coordinator chat over Tailscale".

Scope: in-scope

Effort: medium

Dependencies: none

### Add multi-instance ACP coordinator registry with shared memory, CAS handoff, and kill switches

Replace the single `CoordinatorChatSlot` assumption with a `CoordinatorRegistry` supporting `main` (`boss-coordinator`) alongside lazy remote ACP instances (`device:<device_id>` under `<state_root>/coordinator-instances/<id>/session`, gated by default-on `remote_coordinator_instances`, with no unmeasured idle-reap timer yet) to power "starting with a native iOS coordinator chat over Tailscale". Register every live instance's pane PID under `PeerClass::Coordinator`, link each secondary instance's Claude/Codex memory path to the canonical `main` memory directory, add `instance_id` to `coordinator_history_sessions`, and add `expected_write_id` compare-and-swap plus sibling `[Boss handoff update]` deltas on `SetCoordinatorHandoff` gated by default-on `coordinator_handoff_cas` (which restores unconditional single-writer handoff writes immediately if turned off).

Task kind: project_task

Major deliverables:

1. Generalize the singleton `CoordinatorChatSlot` into a `CoordinatorRegistry` managing `main` plus lazy per-device `device:<device_id>` ACP instances behind the default-on `remote_coordinator_instances` kill switch (with no automatic idle reaper until traffic/RSS is measured).
2. Share operator memory across instances by symlinking each secondary instance's Claude project-memory directory (and pointing Codex `AGENTS.md`) to the canonical `main` `boss-session` memory store while isolating per-instance tmux sessions, wire journals, private input homes, and usage transcripts.
3. Stamp `instance_id` on `coordinator_history_sessions` and enforce `expected_write_id` compare-and-swap plus sibling delta notices on `SetCoordinatorHandoff` behind the default-on `coordinator_handoff_cas` runtime kill switch.

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/remote_coordinator_instances.rs`
- `tools/boss/engine/feature-flags/src/flags/coordinator_handoff_cas.rs`
- `tools/boss/engine/work-db/src/schema_init.rs`
- `tools/boss/engine/work-db/src/schema_migration_registry.rs`
- `tools/boss/engine/work-db/src/migrations/*.rs` (~1 files)
- `tools/boss/engine/work-db/src/coordinator_tmux.rs`
- `tools/boss/engine/work-db/src/coordinator_history.rs`
- `tools/boss/engine/core/src/coordinator_tmux.rs`
- `tools/boss/engine/core/src/coordinator_tmux/chat_backend.rs`
- `tools/boss/engine/core/src/coordinator_tmux/session_start.rs`
- `tools/boss/engine/core/src/coordinator_handoff.rs`
- `tools/boss/engine/app/src/app/coordinator_state.rs`
- `tools/boss/engine/app/src/app/coordinator_chat.rs`
- `tools/boss/engine/app/src/app/coordinator_history.rs`
- `tools/boss/engine/app/src/app/coordinator_handoff.rs`
- `tools/boss/engine/app/src/app/trust.rs`
- `tools/boss/protocol/src/types/coordinator_handoff.rs`
- `tools/boss/cli/src/handoff.rs`

Estimated size: ~21 files / ~1280 changed lines

Reasoning: Lets a remote client talk to a dedicated headless ACP coordinator instance with full `PeerClass::Coordinator` powers and shared memory/handoff with `main` — protected by independent runtime kill switches on both secondary instances and handoff CAS — directly enabling "a native iOS coordinator chat over Tailscale".

Scope: in-scope

Effort: large

Dependencies: Move coordinator session-directory and prompt rendering into the engine behind a kill switch

### Implement CoordinatorService gRPC streaming chat, byte-uploaded images, and history

Implement `boss.client.v1.coordinator.CoordinatorService` in `tools/boss/engine/client-grpc` on both `engine.grpc.sock` and the Tailscale TCP+TLS listener (retaining `tonic` library transport defaults until Entry 8 calibrates custom limits) to deliver the core networked chat service for "Let Boss clients reach the engine over the network through a set of focused, streaming-capable services, starting with a native iOS coordinator chat over Tailscale". Add byte-slice image ingestion alongside local-path ingestion in `boss-engine-coordinator-chat`, support multiple concurrent `WatchConversation` subscribers across `main` and `device:<id>` instances with lossless `(generation_id, after_seq)` replay, expose `ListHistory`, enforce atomic first-responder semantics on `AnswerPermission`, and wire `RevokePairedDevice` to tear down `device:<device_id>`'s `CoordinatorRegistry` tmux/ACP instance immediately (tested in `coordinator_stream_test.rs`).

Task kind: project_task

Major deliverables:

1. Implement `CoordinatorService` over `CoordinatorRegistry` and `WorkDb` (using `tonic` library transport defaults): `ListInstances`, `EnsureInstance`, `WatchConversation` (cursor catch-up from `(generation_id, after_seq)` plus live `Item`, offset-tracked `Delta`, and `State` frames), `AnswerPermission`, `CancelTurn`, and `RecreateInstance`.
2. Support remote chat image attachments via byte-carrying `SendMessage` / `UploadChatImage` ingestion and authenticated `GetChatImage` streaming without local filesystem paths, plus cross-session `ListHistory` pagination.
3. Wire `RevokePairedDevice` notifications from `SessionService` / `ClientAuthStore` to `CoordinatorRegistry` so revoking a paired device immediately tears down its `device:<device_id>` coordinator tmux/ACP instance, verified by integration test.

Likely changed files:

- `tools/boss/engine/coordinator-chat/BUILD.bazel`
- `tools/boss/engine/coordinator-chat/src/images.rs`
- `tools/boss/engine/coordinator-chat/src/service.rs`
- `tools/boss/engine/client-grpc/BUILD.bazel`
- `tools/boss/engine/client-grpc/Cargo.toml`
- `tools/boss/engine/client-grpc/src/lib.rs`
- `tools/boss/engine/client-grpc/src/session_service.rs`
- `tools/boss/engine/client-grpc/src/coordinator_service.rs`
- `tools/boss/engine/client-grpc/src/coordinator_mapping.rs`
- `tools/boss/engine/client-grpc/tests/coordinator_stream_test.rs`
- `tools/boss/engine/app/src/app/server.rs`
- `tools/boss/engine/app/src/app/coordinator_chat.rs`

Estimated size: ~14 files / ~1080 changed lines

Reasoning: Exposes the core v1 coordinator conversation, tool activity, permission cards, byte-uploaded images, cursor resume, perpetual history, and revocation-triggered device-instance teardown over the network to deliver "focused, streaming-capable services, starting with a native iOS coordinator chat over Tailscale".

Scope: in-scope

Effort: large

Dependencies: Add multi-instance ACP coordinator registry with shared memory, CAS handoff, and kill switches, Serve SessionService over local engine.grpc.sock and Tailscale TCP/TLS

### Measure client traffic and calibrate transport, delta-ring, and idle-instance bounds

Measure real engine workloads across worst-case normal moments (cold connect, reconnect after a drop, full-board invalidation bursts, multi-image streaming chat turns, and multi-instance coordinator memory/turn gaps) and publish `tools/boss/docs/investigations/client-grpc-traffic-limits-calibration.md` before configuring any custom bound for "Let Boss clients reach the engine over the network through a set of focused, streaming-capable services, starting with a native iOS coordinator chat over Tailscale". Derive `M_frame`, `B_stream`, `T_keepalive`, Navigator `N_ring`, and secondary-instance `T_idle` as outputs of those measurements, apply the transport and idle-reap limits behind default-on `client_api_limits` (`bossctl flags`, restoring library defaults and no idle reap when turned off), and verify cold start and reconnect never trip them.

Task kind: project_task

Major deliverables:

1. Measure real cold-start snapshots, 5-minute reconnect catch-up bursts, active-product board invalidation rates, multi-subagent/image coordinator turns, and secondary-coordinator RSS/inter-turn idle gaps, recording observed peaks and chosen margins in `tools/boss/docs/investigations/client-grpc-traffic-limits-calibration.md`.
2. Derive max gRPC message bytes (`M_frame`), per-stream outbound buffer depth (`B_stream`), HTTP/2 keepalive interval/timeout (`T_keepalive`), Navigator delta-ring capacity (`N_ring`), and secondary-coordinator idle-reap window (`T_idle`) from those measurements with generous headroom.
3. Enforce the calibrated transport bounds and idle-instance reaper behind the default-on `client_api_limits` runtime kill switch, proving normal cold start and reconnect never trip any limit.

Likely changed files:

- `tools/boss/docs/investigations/client-grpc-traffic-limits-calibration.md`
- `tools/boss/engine/feature-flags/src/flags/client_api_limits.rs`
- `tools/boss/engine/client-grpc/src/lib.rs`
- `tools/boss/engine/client-grpc/src/limits.rs`
- `tools/boss/engine/client-grpc/src/coordinator_service.rs`
- `tools/boss/engine/client-grpc/tests/limits_calibration_test.rs`
- `tools/boss/engine/core/src/coordinator_tmux.rs`
- `tools/boss/engine/app/src/app/coordinator_state.rs`
- `tools/boss/engine/app/src/app/server.rs`

Estimated size: ~11 files / ~780 changed lines

Reasoning: Measures real engine and chat workloads before setting any custom transport limit, Navigator delta-ring capacity, or secondary-coordinator idle-reap timeout — and gates enforcement behind `client_api_limits` — so "focused, streaming-capable services ... over Tailscale" never suffer unmeasured cold-start or reconnect rejections.

Scope: in-scope

Effort: medium

Dependencies: Implement CoordinatorService gRPC streaming chat, byte-uploaded images, and history

### Implement read-only BoardService Navigator streaming using calibrated delta-ring bounds

Implement the v1 read-only `boss.client.v1.board.BoardService` (`WatchNavigator` and `GetWorkItem`, with `GetAttachmentBlob` deferred to Phase 2) in `tools/boss/engine/client-grpc` to power remote **In Progress** (`Working`) and **Ready to Merge** (`Ready`) views, advancing "Let Boss clients reach the engine over the network through a set of focused, streaming-capable services". Use the measured `N_ring` delta-ring capacity calibrated in Entry 8 to serve `(projection_epoch, revision)` delta catch-up after brief mobile drops, falling back transparently on the stream to a full `SNAPSHOT` (`CURSOR_EXPIRED` or `EPOCH_CHANGED`) whenever a client reconnects past `N_ring`.

Task kind: project_task

Major deliverables:

1. Implement read-only `BoardService` RPCs (`WatchNavigator` and `GetWorkItem`) projecting `NavigatorSection::Working` (in progress) and `NavigatorSection::Ready` (ready to merge) without re-deriving section membership on clients.
2. Maintain a per-product Navigator delta ring buffer sized to the measured `N_ring` capacity from Entry 8, keyed by `(projection_epoch, revision)` with automatic `SNAPSHOT` reset on `RevisionGap` or epoch change.
3. Add integration tests covering multi-client `WatchNavigator` streaming, fast delta catch-up across brief disconnects, and seamless `SNAPSHOT` fallback when a cursor exceeds `N_ring` or crosses an engine restart.

Likely changed files:

- `tools/boss/engine/board-projection/BUILD.bazel`
- `tools/boss/engine/board-projection/src/lib.rs`
- `tools/boss/engine/client-grpc/BUILD.bazel`
- `tools/boss/engine/client-grpc/Cargo.toml`
- `tools/boss/engine/client-grpc/src/lib.rs`
- `tools/boss/engine/client-grpc/src/board_service.rs`
- `tools/boss/engine/client-grpc/tests/board_stream_test.rs`
- `tools/boss/engine/app/src/app/server.rs`

Estimated size: ~10 files / ~780 changed lines

Reasoning: Delivers the focused streaming read-only service for tasks in progress (`Working`) and tasks ready to merge (`Ready`) using the empirically calibrated delta-ring depth, fulfilling "Let Boss clients reach the engine over the network through a set of focused, streaming-capable services".

Scope: in-scope

Effort: medium

Dependencies: Measure client traffic and calibrate transport, delta-ring, and idle-instance bounds

### Add Bazel swift-protobuf/grpc-swift-2 toolchain and BossClientKit Swift SDK

Wire `apple/swift-protobuf` and `grpc/grpc-swift-2` into Bazel so `//tools/boss/protocol-client` generates Swift 6 strict-concurrency protobuf messages and gRPC stubs, and build `tools/boss/app-ios/ClientKit` (`BossClientKit`, reusable by `app-macos` in Phase 2) to support "Let Boss clients reach the engine over the network through a set of focused, streaming-capable services, starting with a native iOS coordinator chat over Tailscale". Implement `boss-pair://v1` parsing, Keychain credential/CA persistence, automatic jittered-backoff retries on `Code.unavailable` and `Code.resourceExhausted` (never surfacing transient throttling or disconnects as error alerts), and `(epoch, seq)` snapshot/delta reducers. Perform the single `.buildkite` and `CHECKS.yaml` registration for `//tools/boss/app-ios/...` here so downstream iOS UI PRs need zero CI-script edits.

Task kind: project_task

Major deliverables:

1. Pin `swift-protobuf` and `grpc-swift-2` in `MODULE.bazel` and generate Swift 6 strict-concurrency protobuf types and gRPC client stubs from `tools/boss/protocol-client`.
2. Build `tools/boss/app-ios/ClientKit` (`BossClientKit`) providing `boss-pair://v1` parsing, Keychain token and pinned-CA storage, pinned-TLS channel management with jittered-backoff retry on `Unavailable`/`ResourceExhausted`, and `(epoch, seq)` cursor-resume stream stores.
3. Update the four `.buildkite` CI target-filter files and `CHECKS.yaml` once for `//tools/boss/app-ios/...`, and validate `BossClientKit` in hermetic `macos_unit_test` targets via `macos_direct_test_runner`.

Likely changed files:

- `MODULE.bazel`
- `MODULE.bazel.lock`
- `CHECKS.yaml`
- `.buildkite/steps/bazel-build-test.sh`
- `.buildkite/steps/mac-app-build.sh`
- `.buildkite/steps/mac_app_build_decision.py`
- `.buildkite/steps/tests/clippy_gate_test.py`
- `third_party/swift_grpc/BUILD.bazel`
- `tools/boss/protocol-client/BUILD.bazel`
- `tools/boss/app-ios/ClientKit/BUILD.bazel`
- `tools/boss/app-ios/ClientKit/Sources/BossClientKit/PairingURI.swift`
- `tools/boss/app-ios/ClientKit/Sources/BossClientKit/KeychainCredentialsStore.swift`
- `tools/boss/app-ios/ClientKit/Sources/BossClientKit/BossChannelManager.swift`
- `tools/boss/app-ios/ClientKit/Sources/BossClientKit/CoordinatorStreamStore.swift`
- `tools/boss/app-ios/ClientKit/Sources/BossClientKit/NavigatorStreamStore.swift`
- `tools/boss/app-ios/ClientKit/Tests/BossClientKitTests/PairingAndReducerTests.swift`

Estimated size: ~18 files / ~1180 changed lines

Reasoning: Provides the Swift 6 gRPC transport, pinned-CA TLS client, non-modal transient retry policy, and cursor-resuming stream stores under `//tools/boss/app-ios/...` (updating CI target filters in one place) to support "starting with a native iOS coordinator chat over Tailscale".

Scope: in-scope

Effort: large

Dependencies: Define boss.client.v1 gRPC protocol crate for session, coordinator, and board services

### Build native iOS app shell, Tailscale QR pairing, and physical iPhone signing/install

Create `//tools/boss/app-ios:BossIOS` (`ios_application`, Swift 6 strict concurrency) with its root navigation shell, `WatchEngineStatus` connection banner, and Tailscale device pairing (`boss-pair://v1` paste and camera QR scan -> `SessionService.RedeemPairingToken` -> Keychain) to deliver the deployable client foundation for "starting with a native iOS coordinator chat over Tailscale". Ship `entitlements/BossIOS.entitlements`, `scripts/install-on-iphone.sh` (building with local Apple Developer team signing outside CI and installing onto a connected iPhone via `xcrun devicectl device install app`), and step-by-step physical-iPhone signing/install instructions in `tools/boss/docs/runbooks/ios-tailscale-setup-and-device-install.md`.

Task kind: project_task

Major deliverables:

1. Create the Bazel `//tools/boss/app-ios:BossIOS` `ios_application` target (`Info.plist`, `BossIOS.entitlements`), root `TabView` navigation shell, live engine connection banner, and unpair/revocation state handling.
2. Build the onboarding pairing flow (`boss-pair://v1` Universal Clipboard paste and `AVCaptureSession` camera QR scanner) redeeming invites against `SessionService` and storing credentials in iOS Keychain.
3. Add `tools/boss/app-ios/scripts/install-on-iphone.sh` (local Apple Developer team signing + `xcrun devicectl device install app`) and complete the physical-device signing and install procedure in `tools/boss/docs/runbooks/ios-tailscale-setup-and-device-install.md`.

Likely changed files:

- `tools/boss/docs/runbooks/ios-tailscale-setup-and-device-install.md`
- `tools/boss/app-ios/BUILD.bazel`
- `tools/boss/app-ios/Info.plist`
- `tools/boss/app-ios/entitlements/BossIOS.entitlements`
- `tools/boss/app-ios/scripts/install-on-iphone.sh`
- `tools/boss/app-ios/Sources/BossIOSApp.swift`
- `tools/boss/app-ios/Sources/AppModel.swift`
- `tools/boss/app-ios/Sources/FriendlyDate.swift`
- `tools/boss/app-ios/Sources/Connection/ConnectionBannerView.swift`
- `tools/boss/app-ios/Sources/Pairing/PairingView.swift`
- `tools/boss/app-ios/Sources/Pairing/QRScannerView.swift`
- `tools/boss/app-ios/Sources/Settings/DeviceSessionSheet.swift`
- `tools/boss/app-ios/Tests/AppPairingModelTests.swift`

Estimated size: ~15 files / ~1080 changed lines

Reasoning: Establishes the `BossIOS` app bundle, Tailscale QR pairing UX, and physical-iPhone code-signing and `devicectl` install path so the owner can install and pair the app on a real phone to deliver "starting with a native iOS coordinator chat over Tailscale".

Scope: in-scope

Effort: medium

Dependencies: Add Bazel swift-protobuf/grpc-swift-2 toolchain and BossClientKit Swift SDK, Add bossctl devices CLI for laptop Tailscale listener setup, QR pairing, and revocation

### Add native iOS streaming coordinator chat UI

Build the focused v1 coordinator chat tab in `tools/boss/app-ios` over `BossClientKit.CoordinatorStreamStore` to deliver "starting with a native iOS coordinator chat over Tailscale". Render streaming assistant markdown messages, compact collapsible tool-call and background-subagent rows, tappable permission cards (`AnswerPermission`), photo/screenshot upload and full-screen preview (`SendMessage` / `GetChatImage`), cursor-paginated `WorkDb` history scroll-back (`ListHistory`), `scenePhase` foreground cursor catch-up, and a header switcher between the phone's dedicated ACP coordinator instance and `main` (omitting thread-filter management bars and separate thought-block chrome in v1).

Task kind: project_task

Major deliverables:

1. Build the native SwiftUI iOS coordinator chat tab (`IOSCoordinatorChatView`) rendering streaming assistant markdown replies, collapsible tool-call and subagent activity rows, and inline `PermissionCardView` prompts (`AnswerPermission`).
2. Implement the mobile message composer with idempotent `client_message_id` outbox state, photo/screenshot attachment upload (`PhotosPicker` -> `SendMessage`), inline image preview, and inline chip feedback on oversize rejections.
3. Support cursor-paginated cross-session history scroll-back (`ListHistory`), product scoping, and a header picker switching between the device's dedicated coordinator instance and `main`.

Likely changed files:

- `tools/boss/app-ios/BUILD.bazel`
- `tools/boss/app-ios/Sources/AppModel.swift`
- `tools/boss/app-ios/Sources/Chat/CoordinatorChatViewModel.swift`
- `tools/boss/app-ios/Sources/Chat/IOSCoordinatorChatView.swift`
- `tools/boss/app-ios/Sources/Chat/ChatTimelineRowView.swift`
- `tools/boss/app-ios/Sources/Chat/ToolAndAgentRowView.swift`
- `tools/boss/app-ios/Sources/Chat/PermissionCardView.swift`
- `tools/boss/app-ios/Sources/Chat/ChatComposerView.swift`
- `tools/boss/app-ios/Sources/Chat/ChatImagePreviewSheet.swift`
- `tools/boss/app-ios/Sources/Chat/InstancePickerMenu.swift`
- `tools/boss/app-ios/Tests/CoordinatorChatViewModelTests.swift`

Estimated size: ~13 files / ~1180 changed lines

Reasoning: Delivers the core mobile conversation experience — unbundled from app shell/pairing and trimmed of non-v1 thread-management and thought-disclosure chrome — fulfilling "starting with a native iOS coordinator chat over Tailscale".

Scope: in-scope

Effort: large

Dependencies: Build native iOS app shell, Tailscale QR pairing, and physical iPhone signing/install, Implement CoordinatorService gRPC streaming chat, byte-uploaded images, and history

### Add iOS read-only In Progress and Ready to Merge views and end-to-end verification

Complete v1 of `tools/boss/app-ios` with lightweight read-only **In Progress** (`Working`) and **Ready to Merge** (`Ready`) tabs driven by `BoardService.WatchNavigator` and a compact read-only work-item detail sheet (`GetWorkItem` + Safari PR link + one-tap "Ask Coordinator" shortcut, leaving work-item screenshot attachment galleries to Phase 2), and add `LiveEngineGrpcIntegrationTests` exercising a real `engine` binary over pinned-CA TLS alongside the physical-iPhone Tailscale acceptance checklist in `tools/boss/docs/runbooks/ios-tailscale-setup-and-device-install.md` to verify "Let Boss clients reach the engine over the network through a set of focused, streaming-capable services, starting with a native iOS coordinator chat over Tailscale".

Task kind: project_task

Major deliverables:

1. Add lightweight read-only **In Progress** (`NavigatorSection.working`) and **Ready to Merge** (`NavigatorSection.ready`) tabs plus a compact work-item detail sheet (`GetWorkItem` brief, status/reason, PR link, CI/review summary, and one-tap "Ask Coordinator" composer link).
2. Add a hermetic Swift-to-Rust end-to-end integration test (`LiveEngineGrpcIntegrationTests`) exercising TLS pairing, concurrent multi-client chat and Navigator streaming, disconnect cursor-resume, kill-switch shutoff, and immediate stream termination on device revocation against a real `engine` binary.
3. Add the physical-iPhone-over-Tailscale end-to-end verification checklist to `tools/boss/docs/runbooks/ios-tailscale-setup-and-device-install.md`.

Likely changed files:

- `tools/boss/docs/runbooks/ios-tailscale-setup-and-device-install.md`
- `tools/boss/app-ios/BUILD.bazel`
- `tools/boss/app-ios/Sources/BossIOSApp.swift`
- `tools/boss/app-ios/Sources/AppModel.swift`
- `tools/boss/app-ios/Sources/Work/InProgressListView.swift`
- `tools/boss/app-ios/Sources/Work/ReadyToMergeListView.swift`
- `tools/boss/app-ios/Sources/Work/WorkCardRowView.swift`
- `tools/boss/app-ios/Sources/Work/WorkItemDetailSheet.swift`
- `tools/boss/app-ios/Tests/WorkViewPresentationTests.swift`
- `tools/boss/app-ios/ClientKit/BUILD.bazel`
- `tools/boss/app-ios/ClientKit/Tests/BossClientIntegrationTests/LiveEngineGrpcIntegrationTests.swift`

Estimated size: ~11 files / ~920 changed lines

Reasoning: Completes the lightweight read-only iOS work tabs (without attachment-gallery scope creep) and proves the genuine end-to-end Swift-to-Rust network path for "Let Boss clients reach the engine over the network through a set of focused, streaming-capable services, starting with a native iOS coordinator chat over Tailscale".

Scope: in-scope

Effort: medium

Dependencies: Add native iOS streaming coordinator chat UI, Implement read-only BoardService Navigator streaming using calibrated delta-ring bounds

Non-blocking merge-order hints:

- Add paired-device storage, settings.toml listener config, pinned-CA TLS, and token auth crate / Add multi-instance ACP coordinator registry with shared memory, CAS handoff, and kill switches: Both entries add independent UTC schema migrations to tools/boss/engine/work-db/src/schema_migration_registry.rs and schema_init.rs; whichever merges second must preserve both registry entries and table definitions.
- Add bossctl devices CLI for laptop Tailscale listener setup, QR pairing, and revocation / Move coordinator session-directory and prompt rendering into the engine behind a kill switch: Both entries update root Cargo.toml and Cargo.lock; whichever rebases second regenerates Cargo.lock with the hermetic Cargo wrapper preserving both workspace edits.
