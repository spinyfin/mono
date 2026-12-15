import AppKit
import SwiftUI

/// Quiet, isolated `--capture-to` fixture for the Gatekeeper Digest
/// coordinator-pane titlebar button, summary popover, and full singleton window.
///
/// Usage:
/// ```sh
/// BOSS_SOCKET_PATH=/tmp/boss-shot-$(uuidgen).sock BOSS_ENGINE_AUTOSTART=0 \
///   bazel run //tools/boss/app-macos:Boss -- \
///   --capture-gatekeeper-digest \
///   --capture-gatekeeper-digest-scene=window \
///   --capture-to /tmp/gatekeeper-window.png
/// ```
/// Scenes: `resolutions` (plan review, push back, re-brief, and answer inspectors),
/// `attention-health`, `attention-single`, `attention-empty`, `attention-error`,
/// `attention-loading` (the health pane with representative report states),
/// `window` (default, full window with expanded before/after event),
/// `window-collapsed` (full window with every event card collapsed),
/// `popover` (titlebar button + summary popover), `degraded` (orange
/// degraded-passthrough titlebar button + popover),
/// `titlebar-pending` (coordinator titlebar with a non-zero owner-pending
/// badge), `titlebar-clear` (resolved activity only), and `titlebar-states`
/// (expanded and collapsed panes with zero, single, multiple, large, and unhealthy counts).
@MainActor
enum BossGatekeeperDigestCapture {
    enum Scene: String {
        case window
        case attentionHealth = "attention-health"
        case attentionSingle = "attention-single"
        case attentionEmpty = "attention-empty"
        case attentionError = "attention-error"
        case attentionLoading = "attention-loading"
        case resolutions
        case windowCollapsed = "window-collapsed"
        case popover
        case degraded
        case titlebarPending = "titlebar-pending"
        case titlebarClear = "titlebar-clear"
        case titlebarStates = "titlebar-states"
    }

    private static var window: NSWindow?

    static var enabled: Bool {
        BossCaptureArgs.shared.isCaptureMode
            && CommandLine.arguments.contains("--capture-gatekeeper-digest")
    }

    static var scene: Scene {
        parseScene(from: CommandLine.arguments) ?? .window
    }

    nonisolated static func parseScene(from arguments: [String]) -> Scene? {
        var index = 1
        while index < arguments.count {
            let arg = arguments[index]
            if arg == "--capture-gatekeeper-digest-scene", index + 1 < arguments.count {
                return Scene(rawValue: arguments[index + 1])
            }
            if arg.hasPrefix("--capture-gatekeeper-digest-scene=") {
                let raw = String(arg.dropFirst("--capture-gatekeeper-digest-scene=".count))
                return Scene(rawValue: raw)
            }
            index += 1
        }
        return nil
    }

    static func schedule(to path: String, after delay: TimeInterval) {
        guard BossEnginePaths.isIsolatedInstance else {
            fputs("gatekeeper-digest capture requires an isolated socket\n", stderr)
            exit(1)
        }
        let captureScene = Self.scene
        let now = Date(timeIntervalSince1970: 1_796_400_000)
        let model = makeFixtureModel(scene: captureScene, now: now)

        DispatchQueue.main.asyncAfter(deadline: .now() + delay) {
            let (rect, rootView): (NSRect, AnyView)
            switch captureScene {
            case .attentionHealth, .attentionSingle, .attentionEmpty, .attentionError, .attentionLoading:
                BossAttentionHealthCapture.configure(model, scene: captureScene)
                rect = captureScene == .attentionHealth
                    ? NSRect(x: 0, y: 0, width: 1020, height: 1050)
                    : NSRect(x: 0, y: 0, width: 720, height: 460)
                rootView = AnyView(
                    GatekeeperDigestWindow(initialPane: .attentionHealth, now: now, skipLifecycleFetch: true)
                        .environmentObject(model)
                )
            case .window, .windowCollapsed:
                let expandedIDs: Set<String> = captureScene == .windowCollapsed
                    ? []
                    : ["gk_plan_review_1", "gk_forwarded_1", "gk_answered_1", "gk_pushback_1"]
                rect = NSRect(x: 0, y: 0, width: 1020, height: captureScene == .windowCollapsed ? 1100 : 1500)
                rootView = AnyView(
                    GatekeeperDigestWindow(
                        initialWindow: .hours24,
                        initialExpandedEventIDs: expandedIDs,
                        initialNotesExpanded: true,
                        now: now,
                        skipLifecycleFetch: true
                    )
                    .environmentObject(model)
                )
            case .resolutions:
                rect = NSRect(x: 0, y: 0, width: 680, height: 800)
                rootView = AnyView(resolutionsScene(model: model, now: now))
            case .popover, .degraded:
                rect = NSRect(x: 0, y: 0, width: 520, height: captureScene == .degraded ? 580 : 560)
                rootView = AnyView(popoverScene(
                    caption: captureScene == .degraded
                        ? "Coordinator titlebar button (degraded passthrough)"
                        : "Coordinator titlebar button (healthy)",
                    model: model,
                    now: now
                ))
            case .titlebarStates:
                rect = NSRect(x: 0, y: 0, width: 620, height: 800)
                rootView = AnyView(titlebarStatesScene(now: now))
            case .titlebarPending, .titlebarClear:
                rect = NSRect(x: 0, y: 0, width: 460, height: 200)
                rootView = AnyView(titlebarScene(
                    caption: captureScene == .titlebarPending
                        ? "Coordinator titlebar (2 items need the owner)"
                        : "Coordinator titlebar (nothing pending; no badge)",
                    model: model,
                    now: now
                ))
            }

            let captureWindow = NSWindow(
                contentRect: rect,
                styleMask: [.titled, .closable, .resizable],
                backing: .buffered,
                defer: false
            )
            captureWindow.title = "Gatekeeper Digest [agent capture]"
            captureWindow.appearance = NSApp.appearance ?? NSAppearance(named: .aqua)
            captureWindow.contentView = NSHostingView(rootView: rootView)
            window = captureWindow
            captureWindow.contentView?.layoutSubtreeIfNeeded()

            Task { @MainActor in
                try? await Task.sleep(nanoseconds: 250_000_000)
                do {
                    try BossWindowCapture.captureWindow(captureWindow, to: path)
                    NSApp.terminate(nil)
                } catch {
                    fputs("gatekeeper-digest capture failed: \(error)\n", stderr)
                    exit(1)
                }
            }
        }
    }

    private static func resolutionsScene(model: ChatViewModel, now: Date) -> some View {
        let event = model.gatekeeperDigest.events[0].event
        let resolutions = [
            #"{"verdict":"approve"}"#,
            #"{"resolution":{"outcome":"push_back","feedback":"Split the shared badge primitive into a prerequisite PR."}}"#,
            #"{"resolution":{"outcome":"re_brief","description":"Use the driver coverage figures already included in the brief."}}"#,
            #"{"resolution":{"outcome":"answer","answer":{"value":"Use the shared component"}}}"#,
        ]
        return VStack(alignment: .leading, spacing: 24) {
            ForEach(Array(resolutions.enumerated()), id: \.offset) { index, resolution in
                let detailJSON = String(resolution.dropLast()) + #", "summary":"Raw decision summary", "outcome":{"situation":"The worker needs guidance.","decision":"Proceed with the reviewed approach.","reason":"The path is clear.","actions":["Reviewed the request."]}}"#
                let action = GatekeeperAction(
                    id: "capture_resolution", gatekeeperEventID: event.id,
                    actionKind: .resolveEvent, createdAt: event.createdAt,
                    detailJSON: detailJSON, targetID: event.workItemID
                )
                Text(["Plan review", "Push back", "Re-brief", "Answer"][index]).font(.headline)
                GatekeeperBeforeAfterInspector(
                    detail: GatekeeperEventDetail(event: event, actions: [action]),
                    workerInput: .parse(payloadJSON: "{}", triggerKind: .operatorQuestion),
                    isLoadingDetail: false, detailError: nil, now: now,
                    targetLabel: { _ in "Reviewed work" }, onRevealWorkItem: { _ in }
                )
            }
        }
        .padding(20)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .background(Color(nsColor: .windowBackgroundColor))
    }

    private static func popoverScene(caption: String, model: ChatViewModel, now: Date) -> some View {
        VStack(alignment: .trailing, spacing: 14) {
            titlebarChrome(model: model, now: now)
                .frame(width: 380)
            Text(caption)
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)
            GatekeeperDigestPopover(
                model: model,
                now: now,
                onOpenFullDigest: {},
                onRevealWorkItem: { _, _ in }
            )
            .background(RoundedRectangle(cornerRadius: 10).fill(Color(nsColor: .windowBackgroundColor)))
            .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(Color(nsColor: .separatorColor), lineWidth: 1))
        }
        .padding(20)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .top)
        .background(Color(nsColor: .underPageBackgroundColor))
    }

    private static func titlebarStatesScene(now: Date) -> some View {
        VStack(alignment: .leading, spacing: 18) {
            ForEach([0, 1, 2, 105], id: \.self) { count in
                HStack(alignment: .top, spacing: 20) {
                    VStack(alignment: .leading) {
                        Text("Healthy, \(count) pending")
                        CoordinatorPaneTitlebar(model: stateModel(count: count, unhealthy: false, now: now),
                            isCollapsed: false, now: now, onToggleCollapsed: {})
                            .frame(width: 380)
                    }
                    CoordinatorPaneTitlebar(model: stateModel(count: count, unhealthy: false, now: now),
                        isCollapsed: true, now: now, onToggleCollapsed: {})
                        .frame(width: 88)
                }
            }
            HStack(alignment: .top, spacing: 20) {
                VStack(alignment: .leading) {
                    Text("Unhealthy, 0 pending")
                    CoordinatorPaneTitlebar(model: stateModel(count: 0, unhealthy: true, now: now),
                        isCollapsed: false, now: now, onToggleCollapsed: {})
                        .frame(width: 380)
                }
                CoordinatorPaneTitlebar(model: stateModel(count: 0, unhealthy: true, now: now),
                    isCollapsed: true, now: now, onToggleCollapsed: {})
                    .frame(width: 88)
            }
        }
        .padding(20)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .background(Color(nsColor: .windowBackgroundColor))
    }

    private static func stateModel(count: Int, unhealthy: Bool, now: Date) -> ChatViewModel {
        let model = makeFixtureModel(scene: unhealthy ? .degraded : .titlebarClear, now: now)
        model.gatekeeperDigest = GatekeeperDigest(events: [], notes: "", ownerPendingCount: count)
        return model
    }

    private static func titlebarScene(caption: String, model: ChatViewModel, now: Date) -> some View {
        VStack(alignment: .leading, spacing: 10) {
            Text(caption)
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)
            VStack(spacing: 0) {
                titlebarChrome(model: model, now: now)
                Color(nsColor: .textBackgroundColor)
                    .frame(height: 88)
            }
            .frame(width: 380)
            .clipShape(RoundedRectangle(cornerRadius: 6, style: .continuous))
            .overlay(
                RoundedRectangle(cornerRadius: 6, style: .continuous)
                    .strokeBorder(Color(nsColor: .separatorColor), lineWidth: 1)
            )
        }
        .padding(20)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .background(Color(nsColor: .underPageBackgroundColor))
    }

    private static func titlebarChrome(model: ChatViewModel, now: Date) -> some View {
        CoordinatorPaneTitlebar(
            model: model,
            isCollapsed: false,
            now: now,
            onToggleCollapsed: {}
        )
    }

    static func makeFixtureModel(scene: Scene, now: Date) -> ChatViewModel {
        let model = ChatViewModel(socketPath: "/tmp/boss-gk-capture-\(UUID().uuidString).sock")
        let prodBoss = WorkProduct(
            id: "prod_boss",
            name: "Boss",
            slug: "boss",
            description: "Boss monorepo product",
            repoRemoteURL: "https://github.com/spinyfin/mono.git",
            status: "active",
            createdAt: "1796000000",
            updatedAt: "1796000000"
        )
        let prodCheckleft = WorkProduct(
            id: "prod_checkleft",
            name: "Checkleft",
            slug: "checkleft",
            description: "Checkleft linter",
            repoRemoteURL: "https://github.com/spinyfin/mono.git",
            status: "active",
            createdAt: "1796000000",
            updatedAt: "1796000000"
        )
        model.products = [prodBoss, prodCheckleft]
        model.choresByProductID["prod_boss"] = [
            WorkTask(
                id: "task_rewritten",
                productID: "prod_boss",
                projectID: nil,
                kind: "task",
                name: "Enable remote cache compression for Swift builds",
                description: "",
                status: "blocked",
                priority: "medium",
                ordinal: 1,
                prURL: nil,
                deletedAt: nil,
                createdAt: "1796300000",
                updatedAt: "1796390000",
                shortID: 42
            ),
            WorkTask(
                id: "task_brief_repaired",
                productID: "prod_boss",
                projectID: nil,
                kind: "chore",
                name: "Measure per-driver coverage from recent run history",
                description: "",
                status: "active",
                priority: "medium",
                ordinal: 2,
                prURL: nil,
                deletedAt: nil,
                createdAt: "1796300000",
                updatedAt: "1796392000",
                shortID: 43
            ),
            WorkTask(
                id: "task_prereq",
                productID: "prod_boss",
                projectID: nil,
                kind: "chore",
                name: "Fix macOS Swift toolchain macro path in BUILD rules",
                description: "",
                status: "todo",
                priority: "medium",
                ordinal: 3,
                prURL: nil,
                deletedAt: nil,
                createdAt: "1796380000",
                updatedAt: "1796393000",
                shortID: 44
            ),
            WorkTask(
                id: "task_pushed_back",
                productID: "prod_boss",
                projectID: nil,
                kind: "task",
                name: "Refactor toolbar badge layout into shared component",
                description: "",
                status: "active",
                priority: "medium",
                ordinal: 4,
                prURL: nil,
                deletedAt: nil,
                createdAt: "1796310000",
                updatedAt: "1796394000",
                shortID: 45
            ),
            WorkTask(
                id: "task_plan_review",
                productID: "prod_boss",
                projectID: nil,
                kind: "design",
                name: "Design opencode-on-Bedrock worker integration",
                description: "",
                status: "in_review",
                priority: "high",
                ordinal: 5,
                prURL: "https://github.com/spinyfin/mono/pull/4915",
                deletedAt: nil,
                createdAt: "1796310000",
                updatedAt: "1796395000",
                shortID: 46
            ),
        ]
        model.choresByProductID["prod_checkleft"] = [
            WorkTask(
                id: "task_passthrough",
                productID: "prod_checkleft",
                projectID: nil,
                kind: "chore",
                name: "Audit checkleft bypass directives on nested configs",
                description: "",
                status: "blocked",
                priority: "medium",
                ordinal: 1,
                prURL: nil,
                deletedAt: nil,
                createdAt: "1796320000",
                updatedAt: "1796396000",
                shortID: 19
            ),
        ]

        let epoch = Int(now.timeIntervalSince1970)
        let forwardedEvent = GatekeeperEventDetail(
            event: GatekeeperEvent(
                id: "gk_forwarded_1",
                workItemID: "task_rewritten",
                productID: "prod_boss",
                executionID: "exec_a1",
                createdAt: String(epoch - 900),
                originalPayloadJSON: """
                {"outcome":"blocked","summary":"Blocked checking remote cache zstd setting on production CI hosts.","question":{"text":"Should we turn on --experimental_remote_cache_compression for prod CI and update .ci.bazelrc?","explanation":"Context:\\nRemote build cache transfer times are high when SwiftPCM modules miss locally.\\nYes:\\nEnable zstd compression in .ci.bazelrc.\\nNo:\\nLeave uncompressed.\\nRecommendation:\\nYes.","answer_type":{"kind":"yes_no"}}}
                """,
                state: .resolved,
                taskDescriptionSHA256: "sha1",
                taskSnapshotUpdatedAt: String(epoch - 1000),
                triggerKind: .operatorQuestion,
                decisionSummary: "Rewrote into a plain-language cache rollout decision for the repo owner.",
                disposition: .forwarded,
                operatorQuestionID: "oq_1",
                proposalID: "prp_1",
                resolvedAt: String(epoch - 840),
                resultQuestionID: "oq_1",
                startedAt: String(epoch - 890),
                statusLabel: nil
            ),
            actions: [
                GatekeeperAction(
                    id: "gka_1",
                    gatekeeperEventID: "gk_forwarded_1",
                    actionKind: .forwardCard,
                    createdAt: String(epoch - 840),
                    detailJSON: """
                    {"disposition":"forwarded","summary":"Rewrote into a plain-language cache rollout decision for the repo owner.","resolution":{"outcome":"forward","text":"Turn on compressed remote cache uploads for CI builds?","explanation":"Context:\\nCI builds are spending extra time uploading uncompressed Swift build artifacts to the shared remote cache.\\nYes:\\nEnable compressed uploads in .ci.bazelrc so CI builds upload smaller cache entries.\\nNo:\\nKeep uploads uncompressed until the remote cache server is upgraded.\\nRecommendation:\\nI recommend Yes because the cache server already supports compressed uploads."}}
                    """,
                    targetID: "task_rewritten"
                ),
                GatekeeperAction(
                    id: "gka_1_notes",
                    gatekeeperEventID: "gk_forwarded_1",
                    actionKind: .writeNotes,
                    createdAt: String(epoch - 838),
                    detailJSON: """
                    {"body":"# Cache rollout\\n\\n## Pattern\\n\\n- Prefer compressed uploads via `.ci.bazelrc`\\n- Point workers at `ToolbarCountBadge` when the badge is the real miss"}
                    """,
                    targetID: "task_rewritten"
                ),
            ]
        )

        let answeredBriefEvent = GatekeeperEventDetail(
            event: GatekeeperEvent(
                id: "gk_answered_1",
                workItemID: "task_brief_repaired",
                productID: "prod_boss",
                executionID: "exec_a2",
                createdAt: String(epoch - 3200),
                originalPayloadJSON: """
                {"outcome":"blocked","summary":"Need redacted timing export from ~/Library/Application Support/Boss/ to compute driver coverage.","question":{"text":"Can you export the timing table from production state.db?","explanation":"Worker sandbox cannot read ~/Library/Application Support/Boss/.","answer_type":{"kind":"yes_no"}}}
                """,
                state: .resolved,
                taskDescriptionSHA256: "sha2",
                taskSnapshotUpdatedAt: String(epoch - 3300),
                triggerKind: .operatorQuestion,
                decisionSummary: "Queried boss cost locally, inlined driver coverage totals into the brief, and restarted the worker.",
                disposition: .reBriefed,
                operatorQuestionID: "oq_2",
                proposalID: "prp_2",
                resolvedAt: String(epoch - 3100),
                resultQuestionID: nil,
                startedAt: String(epoch - 3190),
                statusLabel: nil
            ),
            actions: [
                GatekeeperAction(
                    id: "gka_2a",
                    gatekeeperEventID: "gk_answered_1",
                    actionKind: .updateBrief,
                    createdAt: String(epoch - 3120),
                    detailJSON: """
                    {"type":"update_work_item","id":"task_brief_repaired","patch":{"description":"Inlined per-driver timing snapshot from boss cost (last 7d): claude 62%, codex 24%, agy 14%. Use these figures directly without reading local app state."}}
                    """,
                    targetID: "task_brief_repaired"
                ),
                GatekeeperAction(
                    id: "gka_2b",
                    gatekeeperEventID: "gk_answered_1",
                    actionKind: .restartWorker,
                    createdAt: String(epoch - 3105),
                    detailJSON: "{}",
                    targetID: "task_brief_repaired"
                ),
                GatekeeperAction(
                    id: "gka_2c",
                    gatekeeperEventID: "gk_answered_1",
                    actionKind: .resolveEvent,
                    createdAt: String(epoch - 3100),
                    detailJSON: """
                    {"disposition":"re_briefed","summary":"Queried boss cost locally, inlined driver coverage totals into the brief, and restarted the worker.","outcome":{"situation":"A worker could not read local app state to compute driver coverage.","decision":"Inlined the coverage figures into the brief and restarted the worker.","reason":"The figures come from boss cost, so the worker does not need the production state directory.","actions":["Updated the brief with the last 7 days of driver coverage."]},"resolution":{"outcome":"answer"}}
                    """,
                    targetID: "task_brief_repaired"
                ),
            ]
        )

        let pushedBackEvent = GatekeeperEventDetail(
            event: GatekeeperEvent(
                id: "gk_pushback_1",
                workItemID: "task_pushed_back",
                productID: "prod_boss",
                executionID: "exec_a3",
                createdAt: String(epoch - 7200),
                originalPayloadJSON: """
                {"reason":"Touching 34 files across app-macos exceeds the 30-file limit; should we ask for a bypass?"}
                """,
                state: .resolved,
                taskDescriptionSHA256: "sha3",
                taskSnapshotUpdatedAt: String(epoch - 7300),
                triggerKind: .liveBlocked,
                decisionSummary: "Pushed back with a concrete two-PR split along toolbar vs window boundaries and updated effort.",
                disposition: .pushedBack,
                operatorQuestionID: nil,
                proposalID: "prp_3",
                resolvedAt: String(epoch - 7110),
                resultQuestionID: nil,
                startedAt: String(epoch - 7190),
                statusLabel: nil
            ),
            actions: [
                GatekeeperAction(
                    id: "gka_3a",
                    gatekeeperEventID: "gk_pushback_1",
                    actionKind: .updateEffort,
                    createdAt: String(epoch - 7130),
                    detailJSON: """
                    {"type":"update_work_item","id":"task_pushed_back","patch":{"effort_level":"medium"}}
                    """,
                    targetID: "task_pushed_back"
                ),
                GatekeeperAction(
                    id: "gka_3b",
                    gatekeeperEventID: "gk_pushback_1",
                    actionKind: .createPrerequisite,
                    createdAt: String(epoch - 7120),
                    detailJSON: """
                    {"input":{"name":"Fix macOS Swift toolchain macro path in BUILD rules"}}
                    """,
                    targetID: "task_prereq"
                ),
                GatekeeperAction(
                    id: "gka_3c",
                    gatekeeperEventID: "gk_pushback_1",
                    actionKind: .resolveEvent,
                    createdAt: String(epoch - 7110),
                    detailJSON: """
                    {"disposition":"pushed_back","summary":"Pushed back with a concrete two-PR split along toolbar vs window boundaries and updated effort.","outcome":{"situation":"A worker wanted a file-count bypass for a 34-file toolbar and window change.","decision":"Pushed back with a two-PR split instead of approving a bypass.","reason":"The shared badge primitive can land first as a 6-file prerequisite, which keeps both PRs under the 30-file limit.","actions":["Lowered the effort estimate to medium.","Created a prerequisite for the macOS Swift toolchain macro path fix.","Returned the split plan to the worker as feedback."]},"resolution":{"outcome":"push_back","feedback":"Split the shared badge primitive into a 6-file prerequisite PR instead of requesting a file-count bypass."}}
                    """,
                    targetID: "task_pushed_back"
                ),
            ]
        )

        let planReviewEvent = GatekeeperEventDetail(
            event: GatekeeperEvent(
                id: "gk_plan_review_1",
                workItemID: "task_plan_review",
                productID: "prod_boss",
                executionID: "exec_plan_review",
                createdAt: String(epoch - 1020),
                originalPayloadJSON: "{\"design_task_id\":\"task_plan_review\",\"review_round\":1,\"max_rounds\":3}",
                state: .resolved,
                taskDescriptionSHA256: "sha_plan",
                taskSnapshotUpdatedAt: String(epoch - 1100),
                triggerKind: .projectPlanReview,
                decisionSummary: "Approved plan (round 1 of 3) — The rows and deliverables match the design, with every row landing in spinyfin/mono at about 18 files or fewer.\nSituation: The opencode-on-Bedrock design worker resubmitted the plan after addressing the prior findings.\nActions:\n- Checked the [latest commits](https://github.com/spinyfin/mono/pull/4915) and approved it.",
                disposition: .answered,
                operatorQuestionID: nil,
                proposalID: "prp_plan",
                resolvedAt: String(epoch - 960),
                resultQuestionID: nil,
                startedAt: String(epoch - 1010),
                statusLabel: nil
            ),
            actions: [
                GatekeeperAction(
                    id: "gka_plan_resolve",
                    gatekeeperEventID: "gk_plan_review_1",
                    actionKind: .resolveEvent,
                    createdAt: String(epoch - 960),
                    detailJSON: "{\"verdict\":\"approve\",\"review_status\":\"approved\",\"review_round\":1,\"max_rounds\":3,\"escalated\":false,\"cap_hit\":false,\"design_task_id\":\"task_plan_review\",\"target_work_item_id\":\"task_plan_review\",\"findings\":[],\"summary\":\"Approve the plan. — The rows and deliverables match the design, with every row landing in spinyfin/mono at about 18 files or fewer.\\nSituation: The opencode-on-Bedrock design worker resubmitted the plan after addressing the prior findings.\\nActions:\\n- Checked the [latest commits](https://github.com/spinyfin/mono/pull/4915) and approved it.\",\"outcome\":{\"situation\":\"The opencode-on-Bedrock design worker resubmitted the plan after addressing the prior findings.\",\"decision\":\"Approved plan (round 1 of 3)\",\"reason\":\"The rows and deliverables match the design, with every row landing in spinyfin/mono at about 18 files or fewer.\",\"actions\":[\"Checked the [latest commits](https://github.com/spinyfin/mono/pull/4915) and approved it.\"]},\"question_id\":null}",
                    targetID: "task_plan_review"
                ),
            ]
        )

        var events: [GatekeeperEventDetail] = [planReviewEvent, forwardedEvent, answeredBriefEvent, pushedBackEvent]

        if scene == .degraded {
            let passthroughEvent = GatekeeperEventDetail(
                event: GatekeeperEvent(
                    id: "gk_passthrough_1",
                    workItemID: "task_passthrough",
                    productID: "prod_checkleft",
                    executionID: "exec_a4",
                    createdAt: String(epoch - 420),
                    originalPayloadJSON: """
                    {"outcome":"blocked","summary":"Evaluation timed out after 300s.","question":{"text":"Should nested CHECKS.yaml inherit parent bypass directives?","explanation":"Context:\\nNested config rules currently ignore top-level bypasses.","answer_type":{"kind":"yes_no"}}}
                    """,
                    state: .passthrough,
                    taskDescriptionSHA256: "sha4",
                    taskSnapshotUpdatedAt: String(epoch - 500),
                    triggerKind: .operatorQuestion,
                    decisionSummary: nil,
                    disposition: .passthroughTimeout,
                    operatorQuestionID: "oq_4",
                    proposalID: "prp_4",
                    resolvedAt: String(epoch - 120),
                    resultQuestionID: "oq_4",
                    startedAt: String(epoch - 410),
                    statusLabel: nil
                ),
                actions: []
            )
            events.insert(passthroughEvent, at: 0)
            model.engineHealthIssues = [
                EngineHealthIssue(
                    kind: ChatViewModel.bgCoordinatorUnhealthyHealthKind,
                    severity: "warning",
                    title: "Background coordinator unhealthy",
                    body: "Recent worker questions failed open to Needs Attention."
                ),
            ]
        } else {
            // Fill out a realistic 24h count matching the design headline shape:
            // 12 questions (24h): 9 answered, 2 pushed back, 1 forwarded.
            for index in 2...9 {
                let offset = 7800 + index * 1200
                events.append(
                    GatekeeperEventDetail(
                        event: GatekeeperEvent(
                            id: "gk_answered_\(index)",
                            workItemID: "task_brief_repaired",
                            productID: "prod_boss",
                            executionID: "exec_b\(index)",
                            createdAt: String(epoch - offset),
                            originalPayloadJSON: """
                            {"diagnostic":"Missing Bazel target path in brief (#\(index))"}
                            """,
                            state: .resolved,
                            taskDescriptionSHA256: "sha_b\(index)",
                            taskSnapshotUpdatedAt: String(epoch - (offset + 100)),
                            triggerKind: .declaredBlocked,
                            decisionSummary: "Clarified Bazel target label in brief and resumed execution.",
                            disposition: .answered,
                            operatorQuestionID: nil,
                            proposalID: nil,
                            resolvedAt: String(epoch - (offset - 50)),
                            resultQuestionID: nil,
                            startedAt: String(epoch - (offset - 10)),
                            statusLabel: nil
                        ),
                        actions: [
                            GatekeeperAction(
                                id: "gka_b\(index)",
                                gatekeeperEventID: "gk_answered_\(index)",
                                actionKind: .updateBrief,
                                createdAt: String(epoch - (offset - 40)),
                                detailJSON: "{}",
                                targetID: "task_brief_repaired"
                            ),
                        ]
                    )
                )
            }
            events.append(
                GatekeeperEventDetail(
                    event: GatekeeperEvent(
                        id: "gk_pushback_2",
                        workItemID: "task_pushed_back",
                        productID: "prod_boss",
                        executionID: "exec_c2",
                        createdAt: String(epoch - 21_600),
                        originalPayloadJSON: """
                        {"requested_level":"high","reason":"Complex SwiftUI layout test."}
                        """,
                        state: .resolved,
                        taskDescriptionSHA256: "sha_c2",
                        taskSnapshotUpdatedAt: String(epoch - 21_700),
                        triggerKind: .effortEscalation,
                        decisionSummary: "Kept effort at medium and pointed worker to existing render test helper.",
                        disposition: .pushedBack,
                        operatorQuestionID: nil,
                        proposalID: nil,
                        resolvedAt: String(epoch - 21_550),
                        resultQuestionID: nil,
                        startedAt: String(epoch - 21_590),
                        statusLabel: nil
                    ),
                    actions: []
                )
            )
        }

        let ownerPendingCount: Int
        switch scene {
        case .titlebarClear:
            ownerPendingCount = 0
        case .degraded:
            ownerPendingCount = 1
        case .window, .windowCollapsed, .resolutions, .popover, .titlebarPending, .titlebarStates,
             .attentionHealth, .attentionSingle, .attentionEmpty, .attentionError, .attentionLoading:
            ownerPendingCount = 2
        }
        model.gatekeeperDigest = GatekeeperDigest(
            events: events,
            notes: """
            # Recurring patterns

            ## Toolbar

            - Workers on macOS toolbar tasks repeatedly missed `ToolbarCountBadge` in `ContentViewChrome.swift`
            - Pointing them at that type resolves the miss without escalating
            """,
            ownerPendingCount: ownerPendingCount
        )
        return model
    }
}
