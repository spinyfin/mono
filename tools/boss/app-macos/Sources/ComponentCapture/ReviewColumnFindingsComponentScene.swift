import SwiftUI

/// Review column showing two settled `reviewed_with_findings` deferred-conflict
/// PR cards: `before` keeps them stranded under Pending with the old generic
/// wait text; `after` places the settled one in Ready and the one holding a
/// finding for the owner in Needs Attention with its question.
@MainActor
enum ReviewColumnFindingsComponentScene {
    static let scene = ComponentCaptureScene(
        name: "review-column-findings",
        summary: "Review column cards for settled review findings (before/after)",
        defaultSize: CGSize(width: 420, height: 760),
        states: ["before", "after"],
        makeView: { context in AnyView(makeView(state: context.state ?? "after")) }
    )

    private static func makeView(state: String) -> some View {
        let isBefore = state == "before"
        let items = fixtures(before: isBefore)
        let sections = ChatViewModel.reviewSections(items: items)
        return VStack(alignment: .leading, spacing: 14) {
            Text("Review")
                .font(.title3.bold())
            ForEach(sections) { section in
                VStack(alignment: .leading, spacing: 10) {
                    HStack(spacing: 6) {
                        Image(systemName: "chevron.down")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.secondary)
                        Text("\(section.title) (\(section.items.count))")
                            .font(.subheadline.weight(.semibold))
                            .foregroundStyle(.secondary)
                    }
                    ForEach(section.items) { task in
                        let taskRuntime = runtime(for: task, before: isBefore)
                        let liveStatus = WorkCardLiveStatus.resolveDetail(
                            task: task,
                            column: .review,
                            runtime: taskRuntime,
                            liveState: nil
                        )?.text
                        WorkBoardCardView(
                            snapshot: WorkCardSnapshot.build(
                                task: task,
                                context: WorkCardSnapshotContext(
                                    column: .review,
                                    projectName: "Boss",
                                    productRepoURL: "git@github.com:spinyfin/mono.git",
                                    runtime: taskRuntime,
                                    liveStatus: liveStatus
                                )
                            ),
                            onFocusAgent: { _ in },
                            onOpenTerminal: {}
                        )
                    }
                }
            }
            Spacer(minLength: 0)
        }
        .padding(20)
        .frame(width: 420, height: 760, alignment: .topLeading)
        .background(Color(nsColor: .windowBackgroundColor))
    }

    private static func fixtures(before: Bool) -> [WorkTask] {
        let specs: [(String, Int, String, Int)] = [
            ("findings-5214", 5214, "Tighten review batch recovery guard", 3),
            ("findings-4600", 4600, "Enforce deferred scope gate on pre-merge", 1),
        ]
        return specs.enumerated().map { index, spec in
            let (id, prNumber, title, findingCount) = spec
            var task = WorkTask(
                id: id,
                productID: "fixture",
                projectID: nil,
                kind: "chore",
                name: title,
                description: "",
                status: "in_review",
                priority: "medium",
                ordinal: index,
                prURL: "https://github.com/spinyfin/mono/pull/\(prNumber)",
                deletedAt: nil,
                createdAt: "2026-12-18T10:00:00Z",
                updatedAt: "2026-12-23T10:00:00Z"
            )
            task.shortID = prNumber
            let isHeld = prNumber == 4600
            task.reviewSection = before ? .pending : (isHeld ? .needsAttention : .ready)
            if isHeld && !before {
                task.operatorQuestion = OperatorQuestion(
                    id: "oq_held_finding",
                    text: "Should the review finding outside this PR's scope be fixed here?",
                    answerType: .yesNo,
                    explanation: "Review found work beyond what this pull request set out to do.",
                    askedAt: "1797600000",
                    executionID: "exec-findings-4600"
                )
            }
            task.reviewSectionReported = true
            task.ciRequiredState = "success"
            task.prMergeableState = "conflicting"
            task.conflictResolutionDeferred = true
            task.reviewRequiredState = "unknown"
            task.aiReviewState = "reviewed_with_findings"
            let countLabel = findingCount == 1 ? "1 finding" : "\(findingCount) findings"
            task.aiReviewBadge = AIReviewBadgePresentation(
                label: "AI review: \(countLabel)",
                systemImage: "exclamationmark.circle.fill",
                tooltip: "AI review found issues on the current PR head.\nNo separate findings revision is available from this card.",
                findingsMarkdown: "\(countLabel) recorded on this head.",
                findingCount: findingCount
            )
            task.mergeBlockingState = WorkMergeBlockingState(
                kind: MergeBlockingKind.conflict,
                badgeLabel: "Conflict",
                statusLine: "Pull request has merge conflicts; resolution waits for a merge request",
                tooltip: "This pull request has merge conflicts with its base branch. Resolution waits until someone asks to merge.",
                nextActor: "human",
                nextStep: "Your action: request a merge when you are ready for Boss to resolve conflicts."
            )
            task.mergePopoverStatus = WorkMergePopoverStatus(
                requestMerge: true,
                summary: "Merge: conflicts (deferred)",
                detail: "Resolution waits until someone asks to merge.",
                tone: "attention",
                nextActor: "human",
                nextStep: "Waiting on you.",
                action: "request_merge"
            )
            return task
        }
    }

    private static func runtime(for task: WorkTask, before: Bool) -> WorkTaskRuntime {
        let count = task.aiReviewBadge?.findingCount ?? 0
        let afterLabel = task.shortID == 4600
            ? "1 review finding held for your decision in Needs Attention"
            : "\(count) review findings to read before merging"
        return WorkTaskRuntime(
            workItemID: task.id,
            executionStatus: "completed",
            runStatus: "completed",
            executionID: "exec-\(task.id)",
            dispatchRetryAt: nil,
            dispatchWaitReason: "human_review",
            dispatchWaitSince: "1797600000",
            dispatchWaitLabel: before ? "waiting for a human review decision" : afterLabel,
            queuedDisplay: before ? nil : QueuedDisplay(["text": afterLabel]),
            nextActor: "human"
        )
    }
}
