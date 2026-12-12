import AppKit
import SwiftUI

/// Real card rendering with representative engine-projected Review payloads.
@MainActor
enum BossReviewSectionCapture {
    private static var window: NSWindow?

    static func fixtures(previousProjection: Bool = false) -> [WorkTask] {
        let examples: [(String, ReviewSection, String?)] = [
            ("Conflict fix awaits owner review", .ready, "Review the conflict fix before merging"),
            ("Owner review and failing CI", .ready, "Review the conflict fix before merging\nCI failing on mac-app-build — CI-fix budget used; grant another attempt or fix"),
            ("CI failed", .blocked, "CI failing on mac-app-build — CI-fix budget used; grant another attempt or fix"),
            ("Merge queue rejected the change", .blocked, "Merge queue rejected due to a merge conflict — resolve the conflict, then merge again"),
            ("Revision cannot continue", .blocked, "All open revisions are blocked — unblock the revision to continue"),
            ("Waiting without a known blocker", .pending, nil),
            ("Worker needs a decision", .review, "Answer to continue: Proceed with the split?"),
        ]
        return examples.enumerated().map { index, example in
            var task = WorkTask(
                id: "review-section-\(index)", productID: "fixture", projectID: nil, kind: "chore",
                name: example.0, description: "", status: "in_review", priority: "medium",
                ordinal: index, prURL: "https://github.com/example/repo/pull/\(index + 1)",
                deletedAt: nil, createdAt: "", updatedAt: ""
            )
            // Previous projections placed review-only in Pending and every
            // other example in Blocked, without a visible card explanation.
            task.reviewSection = previousProjection && index < 2 ? .review : example.1
            task.reviewSectionReported = true
            task.reviewBlockedReason = example.2
            task.ciRequiredState = index == 1 || index == 2 ? "fail" : "success"
            if index == 1 || index == 2 {
                task.ciRequiredDetail = #"[{"name":"mac-app-build","conclusion":"FAILURE"}]"#
            }
            task.prMergeableState = "mergeable"
            task.aiReviewState = "not_reviewed"
            if index < 2 {
                task.mergeIntent = WorkMergeIntent(status: "needs_review", detail: "Review the conflict fix before merging")
            }
            if index == 6 {
                task.operatorQuestion = OperatorQuestion(
                    id: "oq_split", text: "Proceed with the split?", answerType: .yesNo,
                    explanation: "Need a decision.", askedAt: "1", executionID: "exec_split"
                )
            }
            if index == 2 { task.blockedReason = "ci_failure_exhausted" }
            if index == 3 {
                task.mergeBlockingState = WorkMergeBlockingState(
                    kind: MergeBlockingKind.queueRejectedConflict, badgeLabel: "Queue rejected: conflict",
                    statusLine: "Merge queue rejected due to a merge conflict", tooltip: "Resolve the conflict, then merge again"
                )
            }
            if index == 4 {
                task.hasInProgressRevision = true
                task.inRevisionBlockedOnly = true
            }
            if index == 5 { task.blockedReason = "unrecognized_code" }
            return task
        }
    }

    static func view(previousProjection: Bool = false) -> some View {
        let sections = ChatViewModel.reviewSections(items: fixtures(previousProjection: previousProjection))
        return VStack(alignment: .leading, spacing: 16) {
            Text("Review lane").font(.title2.bold())
            HStack(alignment: .top, spacing: 20) {
                ForEach(sections) { section in
                    VStack(alignment: .leading, spacing: 12) {
                        Text(section.title).font(.headline)
                        ForEach(section.items) { task in
                            WorkBoardCardView(
                                snapshot: WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(column: .review)),
                                onFocusAgent: { _ in }, onOpenTerminal: {}
                            )
                        }
                    }
                    .frame(width: 300, alignment: .topLeading)
                }
            }
            Spacer(minLength: 0)
        }
        .padding(24)
        .frame(width: 1280, height: 850, alignment: .topLeading)
        .background(Color(nsColor: .windowBackgroundColor))
    }

    /// Lifecycle payloads from the engine's shared Review-section classifier.
    static func revisionView() -> some View {
        HStack(alignment: .top, spacing: 20) {
            ForEach(["Revision running", "Revision finished", "Empty"], id: \.self) { phase in
                VStack(alignment: .leading, spacing: 12) {
                    Text(phase).font(.title2.bold())
                    ForEach(ChatViewModel.reviewSections(items: revisionFixtures(phase: phase))) { section in
                        Text("\(section.title) (\(section.items.count))").font(.headline)
                        ForEach(section.items) { task in
                            WorkBoardCardView(
                                snapshot: WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(column: .review)),
                                onFocusAgent: { _ in }, onOpenTerminal: {}
                            )
                        }
                    }
                    Spacer(minLength: 0)
                }.frame(width: 300, alignment: .topLeading)
            }
        }
        .padding(24)
        .frame(width: 988, height: 1000, alignment: .topLeading)
        .background(Color(nsColor: .windowBackgroundColor))
    }

    static func revisionFixtures(phase: String) -> [WorkTask] {
        guard phase != "Empty" else { return [] }
        var owner = fixtures()[0]
        owner.name = "Conflict fix needs owner review"
        owner.hasInProgressRevision = phase == "Revision running"
        owner.reviewSection = owner.hasInProgressRevision ? .inRevision : .ready
        var ready = fixtures()[5]
        ready.name = "Ready to merge"
        ready.reviewSection = .ready
        ready.reviewBlockedReason = nil
        ready.mergeIntent = nil
        ready.hasInProgressRevision = false
        var second = fixtures()[1]
        second.hasInProgressRevision = owner.hasInProgressRevision
        second.reviewSection = owner.reviewSection
        second.name = "CI fix needs owner review"
        return [owner, ready, second]
    }

    static func start(path: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        let captureWindow = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1280, height: 850),
                                     styleMask: [.titled], backing: .buffered, defer: false)
        captureWindow.contentView = NSHostingView(rootView: view())
        window = captureWindow
        DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
            do {
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("Review section capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }
}
