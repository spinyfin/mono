import AppKit
import Foundation
import SwiftUI
import UpdateCore

/// Repeatable real-view reveal validation in the existing quiet capture app.
/// Pass --capture-reveal-state=done (or another lifecycle state) alongside
/// --capture-to. Fixtures use the isolated socket and defaults only.
/// Add --capture-review-footer=with-revision (or without-revision) with
/// --capture-reveal-state=in_review to capture a single default-width Review card.
/// `--capture-reveal-state=review-wait-caption` paints a Review card whose
/// engine caption names a focus-held AI review.
///
/// Scroll-stability knobs, for checking that a revealed card stays in view
/// while the board changes under it (all optional):
/// - `--capture-reveal-rows=<n>` cards in the column (default 30) and
///   `--capture-reveal-target=<index>` which one to reveal (default: last).
/// - `--capture-reveal-variable-heights` gives every third card a wrapping
///   name so row heights vary.
/// - `--capture-reveal-settle=<seconds>` waits that long after the reveal is
///   confirmed before capturing (default 0.3).
/// - `--capture-reveal-refreshes=<n>` re-applies the work tree n times after
///   the reveal, 0.4s apart, like engine refreshes. Combine with
///   `--capture-reveal-refresh-touch` (bump activity on a few other cards),
///   `--capture-reveal-refresh-touch-target` (bump the revealed card, which
///   moves it to the top of Review ▸ Pending) or
///   `--capture-reveal-refresh-touch-index=<index>` (bump one chosen card).
/// - `--capture-reveal-collapsed` starts with collapsible sections closed;
///   fails if the target does not belong to a collapsible section.
/// - `--capture-dump-scroll` prints every scroll view's visible rect and
///   document size every half second and at capture time.
///
/// --capture-reveal-state=markdown-list-rhythm captures the markdown document
/// viewer with a wrapped-bullet list (`BossMarkdownListCapture`).
///
/// --capture-reveal-state=coordinator-chat and coordinator-chat-failed render
/// the native coordinator chat panel from fixture state
/// (`BossCoordinatorChatCapture`).
///
/// `--capture-reveal-state=feature-flags-filter` renders the Settings
/// Feature Flags pane with the `"ci fix"` text filter applied
/// (`BossFeatureFlagsCapture`).
@MainActor
enum BossRevealCapture {
    private static var window: NSWindow?
    static private(set) var viewportTargetID: String?
    static weak var targetViewport: NSView?
    static var state: String? {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return nil }
        return CommandLine.arguments.first { $0.hasPrefix("--capture-reveal-state=") }
            .map { String($0.dropFirst("--capture-reveal-state=".count)) }
    }

    /// Position of a fixture card in `rows`. Fixture variants trim the row
    /// list, so a card is found by id rather than by its original index.
    nonisolated static func index(ofCard id: String, in rows: [WorkTask]) -> Int? {
        rows.firstIndex { $0.id == id }
    }

    static func start(updateModel: UpdateModel) {
        guard let state, let path = BossCaptureArgs.shared.captureTo else { return }
        if state == "idle-performance" {
            BossIdleCapture.start(path: path)
            return
        }
        if state.hasPrefix("origin-") {
            BossProvenanceCapture.start(path: path, state: state)
            return
        }
        if state == "coordinator-chat-history" {
            BossCoordinatorChatHistoryCapture.start(path: path, updateModel: updateModel)
            return
        }
        if state.hasPrefix("history-") {
            BossHistoryCapture.start(path: path, state: state)
            return
        }
        if state == "coordinator-chat-live" {
            BossCoordinatorChatLiveCapture.start(path: path, updateModel: updateModel)
            return
        }
        if state == "coordinator-startup" {
            BossCoordinatorStartupCapture.start(path: path, updateModel: updateModel)
            return
        }
        if state == "board-load" {
            BossBoardLoadCapture.start(path: path, updateModel: updateModel)
            return
        }
        if state == "tooltip-churn" {
            BossTooltipCapture.start(path: path, updateModel: updateModel)
            return
        }
        if state == "merge-recovery" {
            BossMergeRecoveryCapture.start(path: path)
            return
        }
        if state == "work-item-cost" {
            BossWorkItemCostCapture.start(path: path)
            return
        }
        if state == "markdown-navigation" {
            BossMarkdownNavigationCapture.start(path: path)
            return
        }
        if state == "switcher-hidden" || state == "switcher-visible" {
            BossWorkSwitcherCapture.start(path: path, hidden: state == "switcher-hidden", updateModel: updateModel)
            return
        }
        if state.hasPrefix("work-search-") {
            BossWorkSearchCapture.start(path: path, state: state, updateModel: updateModel)
            return
        }
        if state == "revision-ai-review" || state == "revision-folded" {
            BossRevisionReviewCapture.start(path: path, folded: state == "revision-folded")
            return
        }
        if state == "parking-default" || state == "parking-shown" || state == "parking-sheet" {
            BossParkingCapture.start(path: path, state: state, updateModel: updateModel)
            return
        }
        if state == "revision-brief" {
            BossRevisionBriefCapture.start(path: path)
            return
        }
        if state == "agents-toolbar" {
            BossAgentsToolbarCapture.start(path: path)
            return
        }
        if state == "automations-sidebar" || state == "automations-sidebar-hidden" {
            BossAutomationsCapture.start(
                path: path,
                hidden: state == "automations-sidebar-hidden",
                updateModel: updateModel
            )
            return
        }
        if state == "board-loading" {
            BossBoardLoadingCapture.start(path: path, updateModel: updateModel)
            return
        }
        if state == "engine-launch-failure" || state == "engine-launch-gave-up" {
            BossEngineLaunchFailureCapture.start(
                path: path,
                gaveUp: state == "engine-launch-gave-up",
                updateModel: updateModel
            )
            return
        }
        if state == "exited-worker" {
            BossExitedWorkerCapture.start(path: path)
            return
        }
        if state == "card-pulse" {
            BossCardPulseCapture.start(path: path)
            return
        }
        if state == "light-review" {
            BossLightReviewCapture.start(path: path)
            return
        }
        if state == "card-status" {
            BossCardStatusCapture.start(path: path)
            return
        }
        if state == "kiro-throttle-wait" {
            BossCardStatusCapture.startKiroThrottleWait(path: path)
            return
        }
        if state == "review-sections" {
            BossReviewSectionCapture.start(path: path)
            return
        }
        if state == "owner-questions",
           let fixture = CommandLine.arguments.first(where: { $0.hasPrefix("--capture-card-json=") }) {
            BossOwnerQuestionsCapture.start(path: path, fixture: String(fixture.dropFirst("--capture-card-json=".count)))
            return
        }
        if state == "merge-repair" {
            BossMergeRepairCapture.start(path: path)
            return
        }
        if state == "conditions",
           let fixture = CommandLine.arguments.first(where: { $0.hasPrefix("--capture-card-json=") }) {
            BossConditionsCapture.start(path: path, fixture: String(fixture.dropFirst("--capture-card-json=".count)))
            return
        }
        if state == "merge-popover" {
            if let fixture = CommandLine.arguments.first(where: { $0.hasPrefix("--capture-card-json=") }) {
                BossEngineCardCapture.start(path: path, fixture: String(fixture.dropFirst("--capture-card-json=".count)))
                return
            }
            BossCardStatusCapture.startMergePopover(path: path)
            return
        }
        if state == "worker-popover" {
            BossCardStatusCapture.startWorkerPopover(path: path)
            return
        }
        if state == "wait-reasons" {
            BossCardStatusCapture.startWaitReasons(path: path)
            return
        }
        if state == "ci-exhausted-popover" {
            BossCardStatusCapture.startCiExhaustedPopover(path: path)
            return
        }
        if state == "automation-provenance" {
            BossBadgeWidthCapture.startAutomationProvenance(path: path)
            return
        }
        if state == "merge-review-wording" {
            BossMergeReviewWordingCapture.start(path: path)
            return
        }
        if state == "merge-focus-review-popover" {
            BossCardStatusCapture.startAIReviewCycleLimitPopover(path: path, focusMode: true)
            return
        }
        if state == "ai-review-cycle-limit-popover" {
            BossCardStatusCapture.startAIReviewCycleLimitPopover(path: path)
            return
        }
        if state == "review-head" {
            BossReviewHeadCapture.start(path: path)
            return
        }
        if state == "badge-width" {
            BossBadgeWidthCapture.start(path: path)
            return
        }
        if state == "operator-question" {
            BossOperatorQuestionCapture.start(path: path)
            return
        }
        if state == "major-deferred-scope" {
            BossOperatorQuestionCapture.startMajorDeferredScope(path: path)
            return
        }
        if state == "navigator-attention" {
            BossNavigatorAttentionCapture.start(path: path)
            return
        }
        if state.hasPrefix("navigator-sidebar-") {
            BossNavigatorSidebarCapture.start(path: path, state: state, updateModel: updateModel)
            return
        }
        if state == "queued-order" {
            BossQueuedOrderCapture.start(path: path, updateModel: updateModel)
            return
        }
        if state == "attachment-viewer" {
            BossAttachmentViewerCapture.start(path: path)
            return
        }
        if state == "attachment-sidebar" {
            BossAttachmentSidebarCapture.start(path: path)
            return
        }
        if state == "review-guide" {
            BossReviewGuideCapture.start(path: path)
            return
        }
        if state == "agent-pane-activity" {
            BossAgentPaneActivityCapture.start(path: path)
            return
        }
        if state == "navigator-header-status" {
            BossNavigatorHeaderStatusCapture.start(path: path, updateModel: updateModel)
            return
        }
        if state.hasPrefix("navigator-activity-") {
            BossNavigatorActivityCapture.start(path: path, state: state, updateModel: updateModel)
            return
        }
        if state.hasPrefix("pr-diff-") {
            BossPRDiffCapture.start(path: path, state: state, updateModel: updateModel)
            return
        }
        if state.hasPrefix("navigator-review-") {
            BossNavigatorReviewCapture.start(path: path, state: state, updateModel: updateModel)
            return
        }
        if state == "driver-quota" {
            BossDriverQuotaCapture.start(path: path)
            return
        }
        if state.hasPrefix("ci-health-") {
            BossCIHealthCapture.start(path: path, state: state, updateModel: updateModel)
            return
        }
        if state == "feature-flags-filter" {
            BossFeatureFlagsCapture.start(path: path)
            return
        }
        if state == "markdown-list-rhythm" {
            BossMarkdownListCapture.start(path: path)
            return
        }
        if state == "coordinator-large-message" {
            BossCoordinatorLargeMessageCapture.start(path: path)
            return
        }
        if state == "coordinator-chat-performance" {
            BossCoordinatorChatPerformanceCapture.start(path: path)
            return
        }
        if state == "markdown-layout-loops" {
            BossMarkdownLayoutCapture.start(path: path)
            return
        }
        if state == "coordinator-chat-resize" {
            BossCoordinatorChatResizeCapture.start(path: path)
            return
        }
        if state == "coordinator-chat-follow" || state == "coordinator-chat-scrolled-up" {
            BossCoordinatorChatFollowCapture.start(path: path, scrollUp: state == "coordinator-chat-scrolled-up")
            return
        }
        if state == BossCoordinatorChatCapture.conversationStateName {
            BossCoordinatorChatCapture.start(path: path, scenario: .conversation)
            return
        }
        if state == BossCoordinatorChatCapture.activityStateName {
            BossCoordinatorChatCapture.start(path: path, scenario: .activity)
            return
        }
        if state == BossCoordinatorChatCapture.failedStateName {
            BossCoordinatorChatCapture.start(path: path, scenario: .failed)
            return
        }
        if state == BossCoordinatorChatCapture.revealPickerStateName {
            BossCoordinatorChatCapture.start(path: path, scenario: .revealPicker)
            return
        }
        let model = ChatViewModel(paths: BossEnginePaths.production())
        let now = ISO8601DateFormatter().string(from: Date())
        let product = WorkProduct(
            id: "reveal-fixture", name: "Reveal verification", slug: "reveal-fixture",
            description: "", repoRemoteURL: nil, status: "active", createdAt: now, updatedAt: now
        )
        model.products = [product]
        model.selectWorkProduct(product.id)
        model.setNavigationMode(.work)
        let footerMode = CommandLine.arguments.first { $0.hasPrefix("--capture-review-footer=") }
            .map { String($0.dropFirst("--capture-review-footer=".count)) }
        if let footerMode {
            guard state == "in_review", ["with-revision", "without-revision"].contains(footerMode) else {
                fputs("review footer capture requires in_review and with-revision or without-revision\n", stderr)
                exit(1)
            }
        }
        let rowCount = state == "doing-sections" ? 3 : CommandLine.arguments.first { $0.hasPrefix("--capture-reveal-rows=") }
            .flatMap { Int(String($0.dropFirst("--capture-reveal-rows=".count))) } ?? 30
        let variableHeights = CommandLine.arguments.contains("--capture-reveal-variable-heights")
        let targetIndex = state == "doing-sections" ? 2 : (footerMode == nil
            ? (CommandLine.arguments.first { $0.hasPrefix("--capture-reveal-target=") }
                .flatMap { Int(String($0.dropFirst("--capture-reveal-target=".count))) } ?? rowCount - 1)
            : 0)
        let targetID = "reveal-row-\(targetIndex)"
        var rows = (0..<max(rowCount, targetIndex + 1)).map { index in
            WorkTask(
                id: "reveal-row-\(index)", productID: product.id, projectID: nil, kind: "chore",
                name: index == targetIndex ? "REVEAL TARGET — \(state)"
                    : variableHeights && index % 3 == 0
                        ? "Other card \(index) with a much longer name that wraps onto several lines so that card heights in this column vary a lot between rows"
                        : "Other card \(index)",
                description: "Reveal viewport fixture",
                status: state == "missing" || state == "review-wait-caption" ? "todo" : state,
                priority: "medium", ordinal: index,
                prURL: index == targetIndex ? "https://github.com/spinyfin/mono/pull/3065" : nil,
                deletedAt: nil, createdAt: now, updatedAt: now
            )
        }
        if let footerMode {
            rows[0].name = "Review card footer"
            rows[0].shortID = 1234
            rows[0].ciRequiredState = "in_progress"
            rows[0].prMergeableState = "conflicting"
            rows[0].hasInProgressRevision = footerMode == "with-revision"
        }
        if state == "missing" { rows.removeAll { $0.id == targetID } }
        var runtimes: [WorkTaskRuntime] = []
        if state == "review-wait-caption" {
            rows = [rows[targetIndex]]
            rows[0].status = "in_review"
            rows[0].name = "AI review held by focus"
            rows[0].prURL = "https://github.com/spinyfin/mono/pull/3065"
            rows[0].ciRequiredState = "in_progress"
            rows[0].reviewSection = .pending
            rows[0].reviewSectionReported = true
            let caption = "Waiting on focus — AI review held while focus is on Other Project"
            runtimes = [WorkTaskRuntime(
                workItemID: rows[0].id, executionStatus: "ready", runStatus: nil,
                executionID: "capture-review", dispatchRetryAt: nil,
                dispatchWaitReason: "focus_mode", dispatchWaitSince: nil,
                dispatchWaitLabel: caption
            )]
            runtimes[0].queuedDisplay = QueuedDisplay(["text": caption])
        }
        if state == "queued" || state == "queued-restart" {
            rows = Array(rows.suffix(2))
            rows[0].status = "active"
            rows[0].name = "Earlier review revision"
            rows[0].shortID = 41
            rows[1].status = "todo"
            rows[1].autostart = true
            rows[1].name = "Apply the next review findings"
            rows[1].shortID = 42
            runtimes = [WorkTaskRuntime(
                workItemID: rows[1].id, executionStatus: "waiting_dependency", runStatus: nil,
                executionID: "capture-pending", dispatchRetryAt: nil,
                dispatchWaitReason: "waiting_dependency", dispatchWaitSince: nil,
                dispatchWaitBlocker: DispatchWaitBlocker(
                    workItemID: rows[0].id, productID: product.id, shortID: rows[0].shortID
                ),
                dispatchWaitLabel: "waiting for T\(rows[0].shortID ?? 0)"
            )]
        }
        if state == "queued-restart" {
            rows[1].name = "Resume the interrupted implementation"
            runtimes[0].queuedDisplay = QueuedDisplay([
                "text": "Restarting after the previous run was orphaned 1 minute ago. Queued — Waiting for an available worker (11 working)",
                "tooltip_times": [["label": "Previous run was orphaned at", "epoch": 1_766_058_669]]
            ])
            runtimes[0].dispatchWaitBlocker = nil
        }
        if state == "doing-sections" {
            for index in rows.indices {
                rows[index].status = "active"
                rows[index].name = ["Implement the change", "Review the pull request", "Waiting for dispatch"][index]
                rows[index].prURL = nil
            }
            model.applyEventForTest(.workerLiveStatesList(
                states: [], doingSections: [rows[0].id: .coding, rows[1].id: .reviewing]
            ))
        }
        model.applyEventForTest(.workTree(
            product: product, projects: [], tasks: [], chores: rows,
            taskRuntimes: runtimes, dependencies: [], ideas: []
        ))
        viewportTargetID = targetID
        targetViewport = nil
        let collapsed = CommandLine.arguments.contains("--capture-reveal-collapsed")
        let sections = WorkBoardColumnKey.allCases.flatMap { model.workSections(in: $0) }
        if collapsed && !sections.contains(where: { $0.isCollapsible && $0.items.contains { $0.id == targetID } }) {
            fputs("collapsed reveal fixture requires a target in a collapsible section\n", stderr)
            exit(1)
        }
        for column in WorkBoardColumnKey.allCases {
            for section in model.workSections(in: column) where section.isCollapsible {
                BossDefaults.store.set(
                    state == "doing-sections" ? false : (collapsed ? section.defaultExpanded : false),
                    forKey: WorkBoardSectionCollapse.storageKey(sectionID: section.id)
                )
            }
        }
        // Command-line WindowGroup startup can produce no window on macOS.
        // Host the real ContentView explicitly for this opt-in capture only.
        let captureWindow = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 1060, height: 680),
            styleMask: [.titled, .closable, .resizable], backing: .buffered, defer: false
        )
        captureWindow.title = "Boss [agent capture]"
        captureWindow.contentView = NSHostingView(rootView: ContentView()
            .environmentObject(model).environmentObject(updateModel))
        window = captureWindow
        captureWindow.contentView?.layoutSubtreeIfNeeded()
        // Let the real board mount, including the optional collapsed target section.
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.5) {
            model.revealWorkCard(targetID, productID: product.id) { result in
                switch result {
                case .success:
                    guard model.revealHighlightID == targetID else {
                        fputs("reveal capture highlighted the wrong card\n", stderr)
                        exit(1)
                    }
                    print("revealed \(targetID) (\(state)); exact card visible and highlighted")
                    let settle = CommandLine.arguments.first { $0.hasPrefix("--capture-reveal-settle=") }
                        .flatMap { TimeInterval(String($0.dropFirst("--capture-reveal-settle=".count))) } ?? 0.3
                    let refreshes = CommandLine.arguments.first { $0.hasPrefix("--capture-reveal-refreshes=") }
                        .flatMap { Int(String($0.dropFirst("--capture-reveal-refreshes=".count))) } ?? 0
                    let touch = CommandLine.arguments.contains("--capture-reveal-refresh-touch")
                    let touchTarget = CommandLine.arguments.contains("--capture-reveal-refresh-touch-target")
                    for i in 0..<refreshes {
                        DispatchQueue.main.asyncAfter(deadline: .now() + 0.4 + Double(i) * 0.4) {
                            var refreshed = rows
                            let stamp = ISO8601DateFormatter().string(from: Date().addingTimeInterval(Double(i + 1)))
                            if touch && (!touchTarget || i > 0) {
                                // Mimic activity on a few other PRs so Pending's
                                // recency order changes around the target.
                                for j in stride(from: i, to: refreshed.count, by: 7) where refreshed[j].id != targetID {
                                    refreshed[j].updatedAt = stamp
                                }
                            }
                            if let touchIndex = CommandLine.arguments.first(where: { $0.hasPrefix("--capture-reveal-refresh-touch-index=") })
                                .flatMap({ Int(String($0.dropFirst("--capture-reveal-refresh-touch-index=".count))) }),
                               i == 0, refreshed.indices.contains(touchIndex) {
                                // Activity on one chosen card moves it to the top of Pending.
                                refreshed[touchIndex].updatedAt = stamp
                            }
                            if touchTarget, i == 0,
                               let index = Self.index(ofCard: targetID, in: refreshed) {
                                // Activity on the revealed card itself moves it to
                                // the top of Pending.
                                refreshed[index].updatedAt = stamp
                            }
                            rows = refreshed
                            print("applying simulated work-tree refresh \(i + 1) touch=\(touch)")
                            model.applyEventForTest(.workTree(
                                product: product, projects: [], tasks: [], chores: refreshed,
                                taskRuntimes: runtimes, dependencies: [], ideas: []
                            ))
                        }
                    }
                    // Wait for every refresh plus layout, even with the default settle argument.
                    let captureDelay = max(settle, Double(refreshes) * 0.4 + 0.5)
                    let t0 = Date()
                    @MainActor func tick() {
                        BossWindowCapture.dumpScrollOffsets(
                            in: captureWindow.contentView,
                            label: String(format: "t+%.1fs", Date().timeIntervalSince(t0)))
                        if Date().timeIntervalSince(t0) < captureDelay - 0.4 {
                            DispatchQueue.main.asyncAfter(deadline: .now() + 0.5) { tick() }
                        }
                    }
                    tick()
                    DispatchQueue.main.asyncAfter(deadline: .now() + captureDelay) {
                        captureWindow.contentView?.layoutSubtreeIfNeeded()
                        guard let probe = targetViewport,
                              RevealCardViewport.isVisible(view: probe, board: model.revealBoardViewport) else {
                            fputs("revealed card left the viewport after refreshes: \(targetID)\n", stderr)
                            exit(1)
                        }
                        print("verified \(targetID) remains visible after \(refreshes) refreshes")
                        do {
                            try BossWindowCapture.captureWindow(captureWindow, to: path)
                            NSApp.terminate(nil)
                        } catch {
                            fputs("fixture capture failed: \(error)\n", stderr)
                            exit(1)
                        }
                    }
                case .failure(.internalFailure(let reason)):
                    fputs("reveal failed: \(reason)\n", stderr)
                    exit(1)
                }
            }
        }
    }
}
