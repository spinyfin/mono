import AppKit
import SwiftUI

/// Real card rendering with representative engine-projected Review payloads.
@MainActor
enum BossReviewSectionCapture {
    private static var window: NSWindow?

    static func fixtures() -> [WorkTask] {
        let examples: [(String, ReviewSection, String?)] = [
            ("Conflict fix awaits owner review", .ready, "Review the conflict fix before merging"),
            ("Owner review and failing CI", .ready, "Review the conflict fix before merging\nCI failing on mac-app-build — CI-fix budget used; grant another attempt or fix"),
            ("CI failed", .blocked, "CI failing on mac-app-build — CI-fix budget used; grant another attempt or fix"),
            ("Merge queue rejected the change", .blocked, "Merge queue rejected due to a merge conflict — request merge so Boss can retry the conflict fix"),
            ("Revision cannot continue", .blocked, "All open revisions are blocked — unblock the revision to continue"),
            ("Waiting without a known blocker", .pending, nil),
            ("Worker needs a decision", .needsAttention, "Answer to continue: Proceed with the split?"),
        ]
        return examples.enumerated().map { index, example in
            var task = WorkTask(
                id: "review-section-\(index)", productID: "fixture", projectID: nil, kind: "chore",
                name: example.0, description: "", status: "in_review", priority: "medium",
                ordinal: index, prURL: "https://github.com/example/repo/pull/\(index + 1)",
                deletedAt: nil, createdAt: "", updatedAt: ""
            )
            task.reviewSection = example.1
            task.reviewSectionReported = true
            task.reviewBlockedReason = example.2
            task.reviewCardSummary = [
                "Review before merging: changes need your review",
                "Review before merging: changes need your review",
                "CI failing: action needed",
                "Merge blocked: action needed",
                "Revision blocked: action needed",
                nil,
                "Answer needed to continue",
            ][index]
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
                    statusLine: "Merge queue rejected due to a merge conflict", tooltip: "Request merge to retry the conflict fix"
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

    static func view() -> some View {
        let sections = ChatViewModel.reviewSections(items: fixtures())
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

    static func longReasonTask() -> WorkTask {
        var task = fixtures()[0]
        task.name = "Pace each driver to its short-window quota"
        let files = ["protocol/src/wire/requests.rs", "engine/core/src/driver.rs", "engine/core/src/quota.rs", "engine/work-db/src/limits.rs", "app-macos/Sources/Driver.swift"]
        let explanation = "Review before merging: The AFTER patch contains changes beyond mechanical conflict resolution:\n" + files.map {
            "In tools/boss/\($0), existing request handling and documentation changed. Compare the repaired behavior with the approved patch before merging."
        }.joined(separator: "\n\n")
        task.reviewBlockedReason = explanation
        task.reviewCardSummary = "Review before merging: check changes in 5 files"
        task.mergeIntent = WorkMergeIntent(status: "needs_review", detail: explanation)
        task.mergePopoverStatus = WorkMergePopoverStatus(
            repairReview: WorkMergeRepairReview(summary: task.reviewCardSummary!,
                items: files.map { .init(file: "tools/boss/\($0)", description: "Request handling and documentation changed") },
                detail: explanation, primaryConcern: "The conflict fix changed behavior beyond mechanical resolution."),
            summary: "Merge: review needed", detail: explanation, tone: "attention"
        )
        return task
    }

    static func reasonCard() -> some View {
        WorkBoardCardView(
            snapshot: WorkCardSnapshot.build(task: longReasonTask(), context: WorkCardSnapshotContext(column: .review)),
            onFocusAgent: { _ in }, onOpenTerminal: {}
        ).frame(width: 340).padding(24)
    }

    static func reasonStates() -> some View {
        VStack(alignment: .leading, spacing: 16) {
            ForEach(fixtures()) { task in
                WorkBoardCardView(
                    snapshot: WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(column: .review)),
                    onFocusAgent: { _ in }, onOpenTerminal: {}
                )
            }
        }.frame(width: 340).padding(24)
    }

    static func blockedReasonStates() -> some View {
        let examples = [
            ("CI retry", "Blocked: CI re-run after flaky failure", "Blocked: CI re-run after flaky failure"),
            ("Worker failed", "Blocked: worker failed", "Blocked: worker failed"),
            ("Missing prerequisite", "Waiting for missing dependency (missing)", "Waiting on prerequisites"),
            ("One prerequisite", "Waiting for Add parser support (todo, dependency)", "Waiting on prerequisites"),
            ("Several prerequisites", "Waiting for Add parser support and 2 other dependencies", "Waiting on prerequisites"),
            ("Custom label", "Blocked: " + String(repeating: "An extended custom label. ", count: 12), "Blocked: " + String(repeating: "An extended custom label. ", count: 3) + "…"),
            ("Conflict repair running", "Merge conflict: action needed", "Merge conflict: repair running"),
            ("CI repair while checks pending", "CI failing: action needed", "CI failing: repair running"),
            ("CI repair budget exhausted", "Review before merging: changes need your review", "CI failing: repair budget exhausted")
        ]
        return VStack(alignment: .leading, spacing: 12) {
            ForEach(examples.indices, id: \.self) { index in
                let example = examples[index]
                var task = longReasonTask()
                let _ = {
                    task.name = example.0
                    task.status = "blocked"
                    task.reviewBlockedReason = index >= 6 ? example.1 : nil
                    task.reviewCardSummary = index >= 6 && CommandLine.arguments.contains("--capture-before-summary") ? example.1 : example.2
                    task.blockedStatusSummary = StatusReasonSummary(tone: "pending", summary: example.1, detail: "The complete engine explanation remains available here.")
                }()
                WorkBoardCardView(snapshot: WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(column: index >= 6 ? .review : .backlog)),
                    onFocusAgent: { _ in }, onOpenTerminal: {})
            }
        }.frame(width: 340).padding(24)
    }

    /// Exercise question placement alongside ordinary Doing cards, using the
    /// same section builders and card views as the board.
    static func questionView(phase: String) -> some View {
        var questions: [WorkTask] = []
        if phase != "Empty" {
            var question = fixtures()[6]
            question.status = "blocked"
            question.blockedReason = "awaiting_operator_answer"
            question.prURL = nil
            questions.append(question)
            if phase == "Multiple" {
                var second = fixtures()[0]
                second.operatorQuestion = question.operatorQuestion
                second.reviewSection = question.reviewSection
                second.reviewBlockedReason = question.reviewBlockedReason
                second.mergeIntent = nil
                second.name = "Active task needs a decision"
                second.status = "active"
                questions.append(second)
            }
        }
        var failed = fixtures()[5]
        failed.name = "Worker could not start"
        failed.status = "active"
        failed.reviewSection = nil
        failed.reviewBlockedReason = nil
        failed.blockedReason = nil
        failed.dispatchFailedReason = "pane_spawn_failed"
        failed.prURL = nil
        let items = questions + [failed]
        return HStack(alignment: .top, spacing: 20) {
            ForEach([WorkBoardColumnKey.review, .doing], id: \.self) { column in
                let rows = items.filter { $0.boardColumn == column }
                let sections = column == .review
                    ? ChatViewModel.reviewSections(items: rows)
                    : ChatViewModel.doingSections(items: rows, membership: [:])
                VStack(alignment: .leading, spacing: 12) {
                    Text(column == .review ? "Review" : "Doing").font(.title2.bold())
                    ForEach(sections) { section in
                        Text("\(section.title) (\(section.items.count))").font(.headline)
                        ForEach(section.items) { task in
                            WorkBoardCardView(
                                snapshot: WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(
                                    column: column,
                                    operatorAnswerError: phase == "Answer error" ? "Answer could not be saved. Try again." : nil
                                )),
                                onFocusAgent: { _ in }, onOpenTerminal: {}
                            )
                        }
                    }
                    Spacer(minLength: 0)
                }.frame(width: 340, alignment: .topLeading)
            }
        }
        .padding(24)
        .frame(width: 748, height: 1000, alignment: .topLeading)
        .background(Color(nsColor: .windowBackgroundColor))
    }
    static func start(path: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        let captureWindow = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1280, height: 850),
                                     styleMask: [.titled], backing: .buffered, defer: false)
        if CommandLine.arguments.contains("--capture-blocked-reasons") {
            let host = NSHostingView(rootView: blockedReasonStates())
            captureWindow.setContentSize(host.fittingSize)
            captureWindow.contentView = host
        } else if CommandLine.arguments.contains("--capture-short-reason-details") {
            let host = NSHostingView(rootView: WorkCardReasonDetails(text: "Waiting for Add parser support"))
            captureWindow.setContentSize(host.fittingSize)
            captureWindow.contentView = host
        } else if CommandLine.arguments.contains("--capture-card-reason-details") {
            captureWindow.setContentSize(NSSize(width: 540, height: 520))
            captureWindow.contentView = NSHostingView(rootView: WorkCardReasonDetails(text: longReasonTask().reviewBlockedReason!))
        } else if CommandLine.arguments.contains("--capture-card-reason") {
            captureWindow.setContentSize(NSSize(width: 388, height: 1100))
            captureWindow.contentView = NSHostingView(rootView: reasonCard().frame(height: 1100, alignment: .top))
        } else if CommandLine.arguments.contains("--capture-card-reasons") {
            let host = NSHostingView(rootView: reasonStates())
            captureWindow.setContentSize(host.fittingSize)
            captureWindow.contentView = host
        } else {
            captureWindow.contentView = NSHostingView(rootView: view())
        }
        window = captureWindow
        captureWindow.contentView?.layoutSubtreeIfNeeded()
        DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
            do {
                captureWindow.contentView?.layoutSubtreeIfNeeded()
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("Review section capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }
}
