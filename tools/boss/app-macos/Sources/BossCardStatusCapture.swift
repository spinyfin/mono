import AppKit
import SwiftUI

/// Real card views with deterministic wire-state fixtures, isolated from live work.
@MainActor
enum BossCardStatusCapture {
    private static var window: NSWindow?

    static func snapshot(_ index: Int, liveStatus: String = "Running the app tests", workerHung: Bool = false) -> WorkCardSnapshot {
        let names = ["No PR yet", "CI running", "CI failed", "AI findings",
                     "Conflict deferred", "Conflict needs attention", "Worker active", "Revision in flight", "In merge queue", "Merge requested waiting", "Dequeued",
                     "New head: CI recovered", "Current queue failure", "Human revision fixing CI"]
        var task = WorkTask(
            id: "card-status-\(index)", productID: "fixture", projectID: "project", kind: "task",
            name: names[index], description: "", status: index == 0 ? "todo" : "in_review",
            priority: "medium", ordinal: index,
            prURL: index == 0 ? nil : "https://github.com/spinyfin/mono/pull/\(4160 + index)",
            deletedAt: nil, createdAt: "2026-12-03T12:00:00Z", updatedAt: "2026-12-03T12:00:00Z"
        )
        task.shortID = 40 + index
        if index > 0 {
            task.ciRequiredState = "success"
            task.prMergeableState = "mergeable"
            task.aiReviewState = "reviewed_all_clear"
            task.aiReviewBadge = AIReviewBadgePresentation(
                label: "AI review: clean", systemImage: "checkmark.shield", tooltip: "Current head reviewed clean"
            )
        }
        if index == 1 { task.ciRequiredState = "in_progress" }
        if index == 2 {
            task.blockedReason = "ci_failure_exhausted"
            task.ciRequiredState = "fail"
            task.ciRequiredDetail = #"[{"name":"mac-app-build","conclusion":"FAILURE"}]"#
        }
        if index == 3 {
            task.aiReviewState = "reviewed_with_findings"
            task.aiReviewBadge = AIReviewBadgePresentation(
                label: "AI review: findings", systemImage: "exclamationmark.bubble",
                tooltip: "Review found issues in the current head", findingsMarkdown: "Check the error handling."
            )
        }
        if index == 4 || index == 5 {
            task.prMergeableState = "conflicting"
            task.conflictResolutionDeferred = index == 4
            task.mergeBlockingState = WorkMergeBlockingState(
                kind: MergeBlockingKind.conflict, badgeLabel: "Conflict",
                statusLine: index == 4 ? "Resolution waits for a merge request" : "Automatic conflict resolution failed",
                tooltip: index == 4 ? "Conflicts resolve when merge is requested" : "Conflict needs attention"
            )
        }
        if index == 8 {
            task.mergeQueueState = "queued"
            task.mergeQueueDetail = #"{"position":1,"state":"AWAITING_CHECKS"}"#
        }
        if index == 9 { task.mergeIntent = WorkMergeIntent(status: "active", detail: "Waiting for review") }
        if index == 10 {
            task.mergeBlockingState = WorkMergeBlockingState(kind: MergeBlockingKind.queueRejected,
                badgeLabel: "Rejected", statusLine: "Removed by queue policy", tooltip: "Queue policy rejected the request")
        }
        if index == 7 { task.hasInProgressRevision = true }
        let worker: WorkerLiveState? = index == 6 ? WorkerLiveState(
            name: "Spock", slotId: 1, runId: "capture-worker", model: "gpt-6",
            shellPid: 0, lastEventAt: nil, currentTool: "bazel", lastToolEndedAt: nil,
            activity: .working, liveStatus: liveStatus, liveStatusAt: nil,
            recoveryStatus: nil, tmuxHosted: true, hungSince: workerHung ? "2026-12-03T12:00:00Z" : nil
        ) : nil
        if index == 6 { task.status = "active" }
        var context = WorkCardSnapshotContext(
            column: index == 6 ? .doing : index == 0 ? .backlog : .review,
            projectName: "Boss", liveState: worker, liveStatus: worker?.liveStatus,
            showsTerminalButton: index > 0, showsMergeWhenReady: index > 0 && index != 6
        )
        if index == 10 {
            task.name = "Ready with every footer action"
            task.mergeBlockingState = nil
            task.hasAttachments = true
            task.reviewGuideLifecycle = "generating"
            task.reviewGuideReadableVersionId = "previous-guide"
            context.designDocPresentation = ProjectDesignDocAffordancePresentation(
                systemImage: "doc.text", tooltip: "Design doc",
                accessibilityLabel: "Open design doc", kind: .resolved
            )
            context.deferredScopeItems = [DeferredScopeAttention(
                item: WorkAttentionItem(
                    id: "attention", executionID: "fixture", workItemID: nil,
                    kind: "deferred_scope", status: "open", title: "Scope decision",
                    bodyMarkdown: "", createdAt: "", resolvedAt: nil, convertedTaskID: nil
                ), sourceWorkItemID: task.id
            )]
        }
        if index >= 11 {
            context.ciRepairStatus = "abandoned"
            if index >= 12 {
                task.ciRequiredState = "fail"
                task.ciRequiredDetail = #"[{"name":"buildkite/mono/checks","state":"passed","status_label":"passed","target_url":"https://buildkite.com/spinyfin/mono/builds/1"},{"name":"merge-group","conclusion":"FAILURE","target_url":"https://buildkite.com/spinyfin/mono/builds/2","surface":"merge_queue","pr_head_ci_state":"success"}]"#
                task.mergeBlockingState = WorkMergeBlockingState(kind: MergeBlockingKind.queueRejectedCi,
                    badgeLabel: "CI", statusLine: "Current head failed in queue", tooltip: "Required merge-group checks failed")
            }
            task.hasInProgressRevision = index == 13
            task.hasInProgressCiFixRevision = index == 13
        }
        return WorkCardSnapshot.build(task: task, context: context)
    }

    static func ciPopoverStatus(_ variant: Int) -> WorkCardStatus {
        var task = WorkTask(
            id: "ci-popover-\(variant)", productID: "fixture", projectID: "project", kind: "task",
            name: "PR checks", description: "", status: "in_review", priority: "medium", ordinal: variant,
            prURL: "https://github.com/spinyfin/mono/pull/4181", deletedAt: nil,
            createdAt: "2026-12-03T12:00:00Z", updatedAt: "2026-12-03T12:00:00Z"
        )
        var context = WorkCardSnapshotContext(column: .review)
        switch variant {
        case 0:
            task.ciRequiredState = "success"
            task.prMergeableState = "conflicting"
            task.mergeBlockingState = WorkMergeBlockingState(
                kind: MergeBlockingKind.conflict, badgeLabel: "Conflict",
                statusLine: "Pull request has merge conflicts",
                tooltip: "This pull request has merge conflicts with its base branch."
            )
            task.ciRequiredDetail = #"""
            [
                {"name":"buildkite/mono/bazel-build-test","state":"passed","status_label":"passed","target_url":"https://buildkite.com/spinyfin/mono/builds/101"},
                {"name":"buildkite/mono/checks","state":"passed","status_label":"passed","target_url":"https://buildkite.com/spinyfin/mono/builds/102"},
                {"name":"buildkite/mono/mac-app-build","state":"passed","status_label":"passed","target_url":"https://buildkite.com/spinyfin/mono/builds/103"}
            ]
            """#
        case 1:
            task.ciRequiredState = "in_progress"
            context.prCheck = .checking
            task.ciRequiredDetail = #"""
            [
                {"name":"buildkite/mono/checks","state":"passed","status_label":"passed","target_url":"https://buildkite.com/spinyfin/mono/builds/104"},
                {"name":"buildkite/mono/bazel-build-test","state":"pending","status_label":"running","target_url":"https://buildkite.com/spinyfin/mono/builds/105"},
                {"name":"buildkite/mono/mac-app-build","state":"pending","status_label":"queued","target_url":"https://buildkite.com/spinyfin/mono/builds/106"}
            ]
            """#
        default:
            task.ciRequiredState = "fail"
            task.mergeBlockingState = WorkMergeBlockingState(
                kind: MergeBlockingKind.queueRejectedCi, badgeLabel: "Queue rejected: CI",
                statusLine: "Merge queue rejected due to failing checks",
                tooltip: "The merge queue evicted this pull request because required checks failed."
            )
            task.ciRequiredDetail = #"""
            [
                {"name":"buildkite/mono/bazel-build-test","state":"passed","status_label":"passed","target_url":"https://buildkite.com/spinyfin/mono/builds/107"},
                {"name":"buildkite/mono/checks","state":"passed","status_label":"passed","target_url":"https://buildkite.com/spinyfin/mono/builds/108"},
                {"name":"buildkite/mono/bazel-build-test (merge queue)","conclusion":"FAILURE","target_url":"https://buildkite.com/spinyfin/mono/builds/109","surface":"merge_queue","pr_head_ci_state":"success"}
            ]
            """#
        }
        return WorkCardStatus.build(task: task, context: context).first { $0.id == .ci }!
    }

    static func workerCheckStatus(_ phase: Int) -> WorkCardStatus {
        var status = snapshot(6, liveStatus: "Exploring codebase with grep and read", workerHung: phase < 2)
            .statuses.first { $0.id == .worker }!
        if phase == 1 { status.workerCheck = .checking }
        return status
    }

    static func start(path: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        let view = VStack(alignment: .leading, spacing: 20) {
            Text("Kanban card states").font(.title2.bold())
            ForEach(0..<4) { row in
                HStack(alignment: .top, spacing: 16) {
                    ForEach(0..<4) { column in
                        if row * 4 + column < 14 {
                        WorkBoardCardView(snapshot: snapshot(row * 4 + column), onFocusAgent: {}, onOpenTerminal: {})
                            .frame(width: 280)
                        }
                    }
                }
            }
            HStack(alignment: .top, spacing: 20) {
                ForEach(0..<3) { phase in
                    WorkCardStatusDetail(status: workerCheckStatus(phase))
                        .padding(14)
                        .frame(width: 320, alignment: .leading)
                        .background(.background, in: RoundedRectangle(cornerRadius: 8))
                }
            }
            HStack(alignment: .top, spacing: 20) {
                ForEach(0..<3) { variant in
                    WorkCardStatusPopoverContent(status: ciPopoverStatus(variant))
                        .background(.background, in: RoundedRectangle(cornerRadius: 8))
                }
            }
            Spacer(minLength: 0)
        }
        .padding(24)
        .frame(width: 1216, height: 1360, alignment: .topLeading)
        .background(Color(nsColor: .windowBackgroundColor))
        let captureWindow = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 1216, height: 1360),
            styleMask: [.titled], backing: .buffered, defer: false
        )
        captureWindow.contentView = NSHostingView(rootView: view)
        window = captureWindow
        DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
            do {
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("Card status capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }

    private static func mergePopoverFixtures() -> [(String, WorkCardSnapshot)] {
        func baseTask(id: String, name: String, number: Int) -> WorkTask {
            var task = WorkTask(
                id: id, productID: "fixture", projectID: "project", kind: "task",
                name: name, description: "", status: "in_review",
                priority: "medium", ordinal: number,
                prURL: "https://github.com/spinyfin/mono/pull/\(number)",
                deletedAt: nil, createdAt: "2026-12-03T12:00:00Z", updatedAt: "2026-12-03T12:00:00Z"
            )
            task.shortID = number
            task.ciRequiredState = "success"
            task.prMergeableState = "mergeable"
            task.reviewRequiredState = "unknown"
            return task
        }

        // 1. Dequeued on conflict with 6 findings addressed by R1 and clean approved head (#4215 shape).
        var addressed = baseTask(id: "mp-1", name: "Dequeued after conflict with R1 finished", number: 4215)
        addressed.prMergeableState = "conflicting"
        addressed.aiReviewState = "reviewed_clean_pending"
        addressed.aiReviewBadge = AIReviewBadgePresentation(
            label: "AI review: clean", systemImage: "checkmark.seal.fill",
            tooltip: "AI review passed for the current PR head."
        )
        addressed.mergeIntent = WorkMergeIntent(status: "active", approvedHeadSha: "a1b2c3d4e5f6")
        addressed.mergeBlockingState = WorkMergeBlockingState(
            kind: MergeBlockingKind.queueRejectedConflict, badgeLabel: "Queue rejected: conflict",
            statusLine: "Removed from merge queue: conflict", tooltip: "Evicted from merge queue due to a merge conflict"
        )
        let addressedContext = WorkCardSnapshotContext(
            column: .review, projectName: "Boss",
            inReviewRevisions: [
                WorkCardRevisionRollup(
                    id: "rev-1", revisionSeq: 1, name: "PR #4215 review: 6 finding(s)",
                    revisionParentPrUrl: addressed.prURL
                ),
            ],
            showsTerminalButton: true, showsMergeWhenReady: true
        )

        // 2. Clean review on current head.
        var clean = baseTask(id: "mp-2", name: "Clean review on current head", number: 4216)
        clean.aiReviewState = "reviewed_all_clear"
        clean.aiReviewBadge = AIReviewBadgePresentation(
            label: "AI review: clean", systemImage: "checkmark.seal.fill",
            tooltip: "AI review passed for the current PR head."
        )
        clean.mergeIntent = WorkMergeIntent(status: "active", approvedHeadSha: "f0e1d2c3b4a5")

        // 3. Stale review (older head).
        var stale = baseTask(id: "mp-3", name: "Stale review on older head", number: 4217)
        stale.aiReviewState = "not_reviewed"
        stale.lastReviewedSha = "9876543abcdef"
        stale.mergeIntent = WorkMergeIntent(status: "needs_review", approvedHeadSha: "9876543abcdef",
                                            decidedHeadSha: "112233445566", detail: "New commits pushed after approval.")

        // 4. No review signal on PR (unknown fallback).
        var unknown = baseTask(id: "mp-4", name: "No review signal reported", number: 4218)
        unknown.aiReviewState = nil

        let defaultContext = WorkCardSnapshotContext(
            column: .review, projectName: "Boss", showsTerminalButton: true, showsMergeWhenReady: true
        )
        return [
            ("1. Findings addressed by R1 (clean head)", WorkCardSnapshot.build(task: addressed, context: addressedContext)),
            ("2. Clean review on current head", WorkCardSnapshot.build(task: clean, context: defaultContext)),
            ("3. Stale review (older head)", WorkCardSnapshot.build(task: stale, context: defaultContext)),
            ("4. No review signal (unknown)", WorkCardSnapshot.build(task: unknown, context: defaultContext)),
        ]
    }

    static func startMergePopover(path: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        let items = mergePopoverFixtures()
        let view = VStack(alignment: .leading, spacing: 18) {
            Text("Kanban card & Merge status popover review states").font(.title2.bold())
            ForEach(Array(items.enumerated()), id: \.offset) { _, pair in
                let (heading, snap) = pair
                let mergeStatus = snap.statuses.first { $0.id == .merge }!
                HStack(alignment: .top, spacing: 20) {
                    VStack(alignment: .leading, spacing: 6) {
                        Text(heading).font(.caption.weight(.semibold)).foregroundStyle(.secondary)
                        WorkBoardCardView(snapshot: snap, onOpenTerminal: {}, onMergeWhenReady: {})
                            .frame(width: 310)
                    }
                    WorkCardStatusPopoverContent(status: mergeStatus)
                        .background(
                            RoundedRectangle(cornerRadius: 10, style: .continuous)
                                .fill(Color(nsColor: .controlBackgroundColor))
                                .overlay(
                                    RoundedRectangle(cornerRadius: 10, style: .continuous)
                                        .strokeBorder(Color(nsColor: .separatorColor), lineWidth: 1)
                                )
                        )
                        .padding(.top, 20)
                }
            }
            Spacer(minLength: 0)
        }
        .padding(24)
        .frame(width: 760, height: 920, alignment: .topLeading)
        .background(Color(nsColor: .windowBackgroundColor))
        let captureWindow = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 760, height: 920),
            styleMask: [.titled], backing: .buffered, defer: false
        )
        captureWindow.contentView = NSHostingView(rootView: view)
        window = captureWindow
        DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
            do {
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("Merge popover capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }
}
