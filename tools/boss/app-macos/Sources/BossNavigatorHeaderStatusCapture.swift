import AppKit
import SwiftUI
import UpdateCore

/// Quiet, isolated fixture: `--capture-reveal-state=navigator-header-status --capture-to`.
///
/// Renders Navigator with:
/// - non-red rows (Ready / Working) showing no extra status icons,
/// - red-state rows (CI exhausted, merge conflict, AI review failed, hung worker,
///   blocked revision) showing compact red icons trailing before the task id,
/// - a detail header showing the shared kanban status row, PR link, effort/INV/priority
///   chips, and collapsible revision list.
@MainActor
enum BossNavigatorHeaderStatusCapture {
    private static var window: NSWindow?

    static func start(path: String, updateModel: UpdateModel) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        let model = makeModel()
        let args = BossCaptureArgs.shared
        args.applyAppearanceIfRequested()
        let size = args.captureSize ?? CGSize(width: 1280, height: 820)
        let captureWindow = NSWindow(
            contentRect: NSRect(origin: .zero, size: size),
            styleMask: [.titled, .closable, .resizable],
            backing: .buffered,
            defer: false
        )
        captureWindow.title = "Boss [agent capture]"
        if let appearance = args.nsAppearance {
            captureWindow.appearance = appearance
        }
        captureWindow.contentView = NSHostingView(
            rootView: WorkNavigatorView(model: model)
                .environmentObject(model)
                .environmentObject(updateModel)
                .frame(width: size.width, height: size.height)
        )
        window = captureWindow
        captureWindow.contentView?.layoutSubtreeIfNeeded()
        DispatchQueue.main.asyncAfter(deadline: .now() + max(args.captureAfter, 0.8)) {
            captureWindow.contentView?.layoutSubtreeIfNeeded()
            do {
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("navigator header status capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }

    private static func makeModel() -> ChatViewModel {
        let model = ChatViewModel(paths: BossEnginePaths.production())
        let product = WorkProduct(
            id: "nav-status", name: "Mono", slug: "mono", description: "",
            repoRemoteURL: "https://github.com/spinyfin/mono", status: "active",
            createdAt: "2026-12-01T00:00:00Z", updatedAt: "2026-12-09T00:00:00Z"
        )
        let project = WorkProject(
            id: "gha", productID: product.id, name: "checkleft end-to-end GHA test framework",
            slug: "gha", description: "", goal: "", status: "active", priority: "medium",
            createdAt: "2026-12-01T00:00:00Z", updatedAt: "2026-12-09T00:00:00Z"
        )

        // 1. Clean Ready row — non-red states only (must show NO extra row icons).
        var ready = task(
            id: "ready-clean", projectID: project.id, shortID: 4410,
            name: "Clean PR ready to merge", status: "in_review",
            prURL: "https://github.com/spinyfin/mono/pull/4410",
            section: "ready", order: "0", reasonLabel: "Ready"
        )
        ready.ciRequiredState = "success"
        ready.prMergeableState = "mergeable"
        ready.aiReviewState = "reviewed_all_clear"

        // 2. Working row with non-red amber/blue states — must show NO extra row icons.
        var working = task(
            id: "working-amber", projectID: project.id, shortID: 4425,
            name: "Deferred conflict and CI running", status: "in_review",
            prURL: "https://github.com/spinyfin/mono/pull/4425",
            section: "working", order: "0", reasonLabel: "CI running"
        )
        working.ciRequiredState = "in_progress"
        working.prMergeableState = "conflicting"
        working.conflictResolutionDeferred = true
        working.aiReviewState = "reviewed_with_findings"

        // 3. Selected needs-attention row: red merge conflict + effort/INV/priority + 5 revisions.
        var selected = task(
            id: "selected-root", projectID: project.id, shortID: 4480,
            name: "Add end-to-end GHA fixture runner for checkleft", status: "in_review",
            prURL: "https://github.com/spinyfin/mono/pull/4480",
            section: "needs_attention", order: "0", reasonLabel: "Needs attention",
            revisionsOpen: 1, revisionsTotal: 5, currentRevID: "rev-5"
        )
        selected.priority = "high"
        selected.effortLevel = "medium"
        selected.reasoning = "investigation"
        selected.ciRequiredState = "success"
        selected.aiReviewState = "reviewed_with_findings"
        selected.aiReviewBadge = AIReviewBadgePresentation(
            label: "AI review: findings", systemImage: "exclamationmark.shield",
            tooltip: "8 findings reported on previous head", findingCount: 8
        )
        selected.prMergeableState = "conflicting"
        selected.hasInProgressRevision = true

        // 4. Red CI exhausted + red AI review failure row.
        var ciAndReview = task(
            id: "ci-review-red", projectID: project.id, shortID: 4482,
            name: "Repair Bazel cache invalidation on Linux", status: "in_review",
            prURL: "https://github.com/spinyfin/mono/pull/4482",
            section: "needs_attention", order: "1", reasonLabel: "CI repair exhausted"
        )
        ciAndReview.ciRequiredState = "fail"
        ciAndReview.blockedReason = "ci_failure_exhausted"
        ciAndReview.aiReviewState = "not_reviewed"
        ciAndReview.reviewBlockedCategory = "review_gave_up"

        // 5. Red hung worker + red blocked revision row.
        var workerAndRev = task(
            id: "worker-rev-red", projectID: project.id, shortID: 4485,
            name: "Migrate merge queue telemetry schema", status: "active",
            prURL: "https://github.com/spinyfin/mono/pull/4485",
            section: "needs_attention", order: "2", reasonLabel: "Worker hung"
        )
        workerAndRev.ciRequiredState = "success"
        workerAndRev.hasInProgressRevision = true
        workerAndRev.inProgressRevisionStatus = StatusReasonSummary(
            tone: "attention", summary: "needs attention", detail: "Revision blocked on human decision"
        )

        // Five revisions on the selected task (collapsed beyond 3 with "Show all (5)").
        let revisionSpecs: [(Int, String, String, String?)] = [
            (1, "PR #4480 review: 8 finding(s)", "done", nil),
            (2, "Cut PR down to the process-scan and fixture harness", "done", nil),
            (3, "Address flaky temp-dir cleanup in GHA runner", "in_review", nil),
            (4, "Fix Windows path normalization in checkleft fixture", "in_review", nil),
            (5, "Resolve conflict with main CHECKS.yaml update", "blocked", "human"),
        ]
        let revisions = revisionSpecs.map { seq, name, status, blockedReason -> WorkTask in
            var rev = WorkTask(
                id: "rev-\(seq)", productID: product.id, projectID: project.id, kind: "revision",
                name: name, description: "Revision R\(seq): \(name)", status: status, priority: "medium",
                ordinal: seq, prURL: nil, deletedAt: nil,
                createdAt: "2026-12-09T10:0\(seq):00Z", updatedAt: "2026-12-09T10:0\(seq):00Z"
            )
            rev.parentTaskId = selected.id
            rev.revisionSeq = seq
            rev.revisionParentPrUrl = selected.prURL
            rev.blockedReason = blockedReason
            rev.navigator = NavigatorProjection.parse(["version": 1, "root_task_id": selected.id])
            return rev
        }

        let runtime = WorkTaskRuntime(
            workItemID: workerAndRev.id, executionStatus: "running", runStatus: "running",
            executionID: "exec-hung", dispatchRetryAt: nil, dispatchWaitReason: nil, dispatchWaitSince: nil
        )
        let hungWorker = WorkerLiveState(
            name: "Spock", slotId: 2, runId: "exec-hung", model: "claude-opus",
            shellPid: 0, lastEventAt: "2026-12-09T10:00:00Z", currentTool: "bazel",
            lastToolEndedAt: nil, activity: .working, liveStatus: "Waiting on test run",
            liveStatusAt: nil, recoveryStatus: nil, tmuxHosted: true,
            hungSince: "2026-12-09T10:05:00Z", workItemId: workerAndRev.id
        )

        model.products = [product]
        model.selectWorkProduct(product.id)
        model.isConnected = true
        model.applyWorkTree(
            product: product, projects: [project],
            tasks: [ready, working, selected, ciAndReview, workerAndRev] + revisions,
            chores: [], taskRuntimes: [runtime], dependencies: [], ideas: [],
            attentionItems: [], attentionGroups: [], attentionMembers: []
        )
        model.liveWorkerStates.update(states: [hungWorker])
        model.presentationUpdates.flush()
        model.setWorkViewMode(.navigator)
        model.selectWorkCard(selected.id)
        model.selectNavigatorRoot(selected.id)
        model.navigator.tab = .activity
        model.presentationUpdates.flush()
        return model
    }

    private static func task(
        id: String,
        projectID: String,
        shortID: Int,
        name: String,
        status: String,
        prURL: String?,
        section: String,
        order: String,
        reasonLabel: String,
        revisionsOpen: Int = 0,
        revisionsTotal: Int = 0,
        currentRevID: String? = nil
    ) -> WorkTask {
        var task = WorkTask(
            id: id, productID: "nav-status", projectID: projectID, kind: "task",
            name: name, description: "Brief for \(name).", status: status, priority: "medium",
            ordinal: shortID, prURL: prURL, deletedAt: nil,
            createdAt: "2026-12-09T09:00:00Z", updatedAt: "2026-12-09T10:00:00Z"
        )
        task.shortID = shortID
        var revObj: [String: Any] = ["open": revisionsOpen, "total": revisionsTotal]
        if let currentRevID { revObj["current_task_id"] = currentRevID }
        task.navigator = NavigatorProjection.parse([
            "version": 1, "root_task_id": id, "root": [
                "section": section, "sort_key": order, "default_detail": "activity",
                "reason": ["type": "active"], "reason_label": reasonLabel,
                "revisions": revObj,
            ] as [String: Any],
        ])
        return task
    }
}
