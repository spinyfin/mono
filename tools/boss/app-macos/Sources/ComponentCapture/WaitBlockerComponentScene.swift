import SwiftUI

/// A revision popover (and the parent's merge popover) waiting on another
/// item's PR: the extra-change case, CI running, merge queue, two
/// prerequisites, and a chain of waits.
@MainActor
enum WaitBlockerComponentScene {
    static let scene = ComponentCaptureScene(
        name: "wait-blocker-popover",
        summary: "Revision and merge popovers waiting on another item's PR",
        defaultSize: CGSize(width: 720, height: 460),
        states: ["extra-change", "ci-running", "merge-queue", "multiple", "chain"],
        makeView: { context in
            AnyView(makeView(state: context.state ?? "extra-change", size: context.size))
        }
    )

    private static let extraChangeTitle =
        "Gatekeeper cannot bind an owner-approved CI re-run to a worker multiple-choice card that offers a retry_ci option"
    private static let extraChangeState =
        "its merge request ended: an automatic fix also changed 1 file outside its scope"

    private static func makeView(state: String, size: CGSize) -> some View {
        let (heading, task) = fixture(for: state)
        let statuses = WorkCardStatus.build(
            task: task,
            context: WorkCardSnapshotContext(column: .review, projectName: "Boss", showsTerminalButton: true)
        )
        let revStatus = statuses.first { $0.id == .revision }!
        let mergeStatus = statuses.first { $0.id == .merge }
        return VStack(alignment: .leading, spacing: 12) {
            Text(heading)
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)
            HStack(alignment: .top, spacing: 16) {
                popoverBox {
                    WorkCardStatusPopoverContent(
                        status: revStatus,
                        onRevealRevision: {},
                        onRevealWaitBlocker: { _ in }
                    )
                }
                if let mergeStatus, !mergeStatus.isAbsent {
                    popoverBox {
                        WorkCardStatusPopoverContent(
                            status: mergeStatus,
                            onRevealWaitBlocker: { _ in },
                            mergeActions: WorkMergeActionHandlers(openRevision: {})
                        )
                    }
                }
            }
            Spacer(minLength: 0)
        }
        .padding(20)
        .frame(width: size.width, height: size.height, alignment: .topLeading)
        .background(Color(nsColor: .windowBackgroundColor))
    }

    private static func popoverBox<Content: View>(@ViewBuilder _ content: () -> Content) -> some View {
        content()
            .background(
                RoundedRectangle(cornerRadius: 10, style: .continuous)
                    .fill(Color(nsColor: .controlBackgroundColor))
                    .overlay(
                        RoundedRectangle(cornerRadius: 10, style: .continuous)
                            .strokeBorder(Color(nsColor: .separatorColor), lineWidth: 1)
                    )
            )
    }

    private static func baseTask(number: Int, name: String) -> WorkTask {
        var task = WorkTask(
            id: "wait-fixture-\(number)", productID: "fixture", projectID: "project", kind: "chore",
            name: name, description: "", status: "in_review",
            priority: "medium", ordinal: 0,
            prURL: "https://github.com/spinyfin/mono/pull/\(number)",
            deletedAt: nil, createdAt: "2026-12-24T12:00:00Z", updatedAt: "2026-12-24T12:00:00Z"
        )
        task.shortID = number
        task.ciRequiredState = "success"
        task.prMergeableState = "mergeable"
        task.aiReviewState = "reviewed_all_clear"
        task.hasInProgressRevision = true
        task.inRevisionBlockedOnly = true
        return task
    }

    private static func fixture(for state: String) -> (String, WorkTask) {
        switch state {
        case "ci-running":
            var task = baseTask(number: 5481, name: "Waiting on CI running")
            let blocker = WaitBlockerRef(
                workItemID: "task_ci_5437", productID: "fixture", shortID: 5437,
                title: "Tighten merge retry backoff", status: "in_review",
                prURL: "https://github.com/spinyfin/mono/pull/5437", prLabel: "mono#5437",
                stateLabel: "CI running", nextActor: "external"
            )
            task.inProgressRevisionStatus = StatusReasonSummary(
                tone: "pending",
                summary: "Waiting for mono#5437 to merge",
                nextStep: "Nothing is needed from you.",
                detail: "Via: Fix review findings",
                blockers: [blocker],
                nextActor: "external"
            )
            task.mergePopoverStatus = WorkMergePopoverStatus(
                summary: "Merge: waiting on another change",
                detail: "Waiting for mono#5437 to merge\nVia: Fix review findings",
                tone: "attention", nextActor: "human", nextStep: "Nothing is needed from you.", action: "open_revision",
                blockers: [blocker]
            )
            return ("Waiting on another PR (CI running)", task)

        case "merge-queue":
            var task = baseTask(number: 5482, name: "Waiting on merge queue")
            let blocker = WaitBlockerRef(
                workItemID: "task_mq_5438", productID: "fixture", shortID: 5438,
                title: "Consolidate queue retry state", status: "in_review",
                prURL: "https://github.com/spinyfin/mono/pull/5438", prLabel: "mono#5438",
                stateLabel: "in merge queue, position 3", nextActor: "external"
            )
            task.inProgressRevisionStatus = StatusReasonSummary(
                tone: "pending",
                summary: "Waiting for mono#5438 to merge",
                nextStep: "Nothing is needed from you.",
                detail: "Via: Fix review findings",
                blockers: [blocker],
                nextActor: "external"
            )
            task.mergePopoverStatus = WorkMergePopoverStatus(
                summary: "Merge: waiting on another change",
                detail: "Waiting for mono#5438 to merge\nVia: Fix review findings",
                tone: "attention", nextActor: "human", nextStep: "Nothing is needed from you.", action: "open_revision",
                blockers: [blocker]
            )
            return ("Waiting on another PR (in merge queue)", task)

        case "multiple":
            var task = baseTask(number: 5483, name: "Waiting on two prerequisites")
            let first = WaitBlockerRef(
                workItemID: "task_m_4339", productID: "fixture", shortID: 4339,
                title: "Add parser support", status: "in_review",
                prURL: "https://github.com/spinyfin/mono/pull/4339", prLabel: "mono#4339",
                stateLabel: "ready to merge", nextActor: "human"
            )
            let second = WaitBlockerRef(
                workItemID: "task_m_4340", productID: "fixture", shortID: 4340,
                title: "Add type checker", status: "in_review",
                prURL: "https://github.com/spinyfin/mono/pull/4340", prLabel: "mono#4340",
                stateLabel: "CI running", nextActor: "external"
            )
            task.inProgressRevisionStatus = StatusReasonSummary(
                tone: "pending",
                summary: "Waiting for mono#4339 and mono#4340 to merge",
                nextStep: "Your move, on mono#4339: press Merge.",
                detail: "Via: Fix review findings",
                blockers: [first, second],
                nextActor: "human"
            )
            task.mergePopoverStatus = WorkMergePopoverStatus(
                summary: "Merge: changes need attention",
                detail: "Waiting for mono#4339 and mono#4340 to merge\nYour move, on mono#4339: press Merge.\nVia: Fix review findings",
                tone: "attention", nextActor: "human", nextStep: "Waiting on you.", action: "open_revision",
                blockers: [first, second]
            )
            return ("Waiting on two prerequisites", task)

        case "chain":
            var task = baseTask(number: 5484, name: "Waiting on a chain")
            let mid = WaitBlockerRef(
                workItemID: "task_rev_mid", productID: "fixture",
                title: "Fix review findings", status: "blocked",
                stateLabel: "waiting on dependency"
            )
            let root = WaitBlockerRef(
                workItemID: "task_root_4339", productID: "fixture", shortID: 4339,
                title: "Check design_investigation_model in effort compatibility test", status: "in_review",
                prURL: "https://github.com/spinyfin/mono/pull/4339", prLabel: "mono#4339",
                stateLabel: "ready to merge", nextActor: "human"
            )
            task.inProgressRevisionStatus = StatusReasonSummary(
                tone: "pending",
                summary: "Waiting for mono#4339 to merge",
                nextStep: "Your move, on that card: press Merge.",
                detail: "Via: Fix review findings",
                blockers: [root],
                waitChain: [mid, root],
                nextActor: "human"
            )
            task.mergePopoverStatus = WorkMergePopoverStatus(
                summary: "Merge: changes need attention",
                detail: "Waiting for mono#4339 to merge\nYour move, on that card: press Merge.\nVia: Fix review findings",
                tone: "attention", nextActor: "human", nextStep: "Waiting on you.", action: "open_revision",
                blockers: [root]
            )
            return ("Waiting on a chain of waits", task)

        default:
            var task = baseTask(number: 5480, name: "Waiting on extra-change PR")
            let blocker = WaitBlockerRef(
                workItemID: "task_5436", productID: "fixture", shortID: 5436,
                title: extraChangeTitle, status: "in_review",
                prURL: "https://github.com/spinyfin/mono/pull/5436", prLabel: "mono#5436",
                stateLabel: extraChangeState, nextActor: "human"
            )
            task.inProgressRevisionStatus = StatusReasonSummary(
                tone: "pending",
                summary: "Waiting for mono#5436 to merge",
                nextStep: "Your move, on that card: review its extra change and press Merge again.",
                detail: "Via: Fix review findings",
                blockers: [blocker],
                nextActor: "human"
            )
            task.mergePopoverStatus = WorkMergePopoverStatus(
                summary: "Merge: changes need attention",
                detail: "Waiting for mono#5436 to merge\nYour move, on that card: review its extra change and press Merge again.\nVia: Fix review findings",
                tone: "attention", nextActor: "human", nextStep: "Waiting on you.", action: "open_revision",
                blockers: [blocker]
            )
            return ("Waiting on mono#5436 (extra change outside scope)", task)
        }
    }
}
