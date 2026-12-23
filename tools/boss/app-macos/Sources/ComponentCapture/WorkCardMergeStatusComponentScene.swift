import SwiftUI

/// A Review card beside its merge and CI popovers, so a change to what the
/// card says about merging is visible on both surfaces at once.
@MainActor
enum WorkCardMergeStatusComponentScene {
    static let scene = ComponentCaptureScene(
        name: "work-card-merge-status",
        summary: "Kanban card with its merge and CI status popovers",
        defaultSize: CGSize(width: 1060, height: 400),
        states: [
            "resolving-conflict", "ci-fix", "stopped-fix", "not-requested",
            "unreported-conflict", "bounce-human-handback", "bounce-automatic-fixes-changed",
            "waiting-checks", "updating-base", "updated-base", "no-status", "fixture",
        ],
        makeView: { context in
            AnyView(try makeView(state: context.state ?? "resolving-conflict", fixtureFile: context.fixtureFile))
        }
    )

    private static func makeTask(state: String) -> WorkTask {
        var task = WorkTask(
            id: "merge-status-fixture", productID: "fixture", projectID: nil, kind: "chore",
            name: "Improve keyboard routing", description: "",
            status: "in_review", priority: "medium", ordinal: 0,
            prURL: "https://github.com/spinyfin/mono/pull/4879", deletedAt: nil,
            createdAt: "2026-12-03T12:00:00Z", updatedAt: "2026-12-03T12:00:00Z"
        )
        task.shortID = 42
        task.ciRequiredState = "success"
        task.reviewRequiredState = "approved"
        switch state {
        case "resolving-conflict":
            task.status = "blocked"
            task.blockedReason = "merge_conflict"
            task.prMergeableState = "conflicting"
            task.mergeIntent = WorkMergeIntent(status: "active")
            task.mergeBlockingState = WorkMergeBlockingState(
                kind: MergeBlockingKind.conflict, badgeLabel: "conflicts",
                statusLine: "Conflicts with the base branch", tooltip: "Boss is fixing the merge conflict.",
                nextActor: "boss"
            )
            task.mergePopoverStatus = WorkMergePopoverStatus(
                summary: "Merge: resolving conflicts",
                detail: "Boss is fixing the merge conflict.",
                tone: "progress", nextActor: "boss", nextStep: "Waiting on Boss. Nothing is needed from you."
            )
        case "ci-fix":
            task.prMergeableState = "mergeable"
            task.ciRequiredState = "fail"
            task.hasInProgressRevision = true
            task.ciRequiredDetail = """
            [{"surface":"merge_queue","name":"Merge-group build","conclusion":"FAILURE",\
            "target_url":"https://buildkite.com/example/builds/1","pr_head_ci_state":"success"}]
            """
            task.mergeIntent = WorkMergeIntent(status: "active")
            task.mergeBlockingState = WorkMergeBlockingState(
                kind: MergeBlockingKind.queueRejectedCi, badgeLabel: "queue rejected",
                statusLine: "Rejected by the merge queue: checks failed",
                tooltip: "The merge queue rejected this pull request.", nextActor: "boss"
            )
            task.mergePopoverStatus = WorkMergePopoverStatus(
                summary: "Merge: repairing checks",
                detail: "Boss is repairing the failing checks. Your merge request remains active and you do not need to do anything.",
                tone: "progress", nextActor: "boss", nextStep: "Waiting on Boss. Nothing is needed from you."
            )
        case "stopped-fix":
            task.status = "blocked"
            task.blockedReason = "merge_conflict"
            task.prMergeableState = "conflicting"
            task.mergeIntent = WorkMergeIntent(status: "active")
            task.mergeBlockingState = WorkMergeBlockingState(
                kind: MergeBlockingKind.conflict, badgeLabel: "conflicts",
                statusLine: "Conflict fix failed", tooltip: "Automatic conflict fix failed.", nextActor: "human"
            )
            task.mergePopoverStatus = WorkMergePopoverStatus(
                summary: "Merge: conflict fix failed",
                detail: "Automatic conflict fix failed.\nRequest merge to retry the conflict fix.",
                tone: "attention", nextActor: "human", nextStep: "Waiting on you.", action: "request_merge",
                retryConflictFix: true
            )
        case "not-requested":
            task.prMergeableState = "mergeable"
            task.mergePopoverStatus = WorkMergePopoverStatus(
                requestMerge: true,
                summary: "Merge: no conflicts",
                detail: "Request the merge when you are ready.",
                tone: "good", nextActor: "human", nextStep: "Waiting on you.", action: "request_merge"
            )
        case "unreported-conflict":
            // Raw conflict signals with no engine merge status.
            task.status = "blocked"
            task.blockedReason = "merge_conflict"
            task.prMergeableState = "conflicting"
            task.mergeIntent = WorkMergeIntent(status: "active")
            task.mergeBlockingState = WorkMergeBlockingState(
                kind: MergeBlockingKind.conflict, badgeLabel: "conflicts",
                statusLine: "Conflicts with the base branch", tooltip: "Boss is fixing the merge conflict.",
                nextActor: "boss"
            )
        case "bounce-human-handback":
            task.prMergeableState = "mergeable"
            task.mergeIntent = WorkMergeIntent(
                status: "needs_review",
                approvedHeadSha: "aaaaaaaa11111111111111111111111111111111",
                decidedHeadSha: "bbbbbbbb22222222222222222222222222222222",
                reason: "changed_outside_remediation",
                detail: "The pull request changed from approved head aaaaaaaa to bbbbbbbb. Human changes or changes with unknown authorship are not covered by the automatic-fix record.\nDecide whether these changes should be included, then request the merge again."
            )
            task.mergePopoverStatus = WorkMergePopoverStatus(
                requestMerge: true,
                summary: "Merge: review needed",
                detail: "The pull request changed from approved head aaaaaaaa to bbbbbbbb. Human changes or changes with unknown authorship are not covered by the automatic-fix record.\nDecide whether these changes should be included, then request the merge again.",
                tone: "attention", nextActor: "human", nextStep: "Waiting on you.", action: "request_merge"
            )
        case "bounce-automatic-fixes-changed":
            task.prMergeableState = "mergeable"
            task.mergeIntent = WorkMergeIntent(
                status: "active",
                approvedHeadSha: "aaaaaaaa11111111111111111111111111111111",
                decidedHeadSha: "bbbbbbbb22222222222222222222222222222222",
                reason: "awaiting_delta_review"
            )
            task.mergePopoverStatus = WorkMergePopoverStatus(
                summary: "Merge: reviewing automatic fix",
                detail: "Automatic fixes changed the reviewed head. Approval covered aaaaaaaa; the current head is bbbbbbbb.\nBoss is running an automatic AI review on the automatic fix before continuing the merge. You do not need to do anything yet.",
                tone: "progress", nextActor: "boss", nextStep: "Waiting on Boss. Nothing is needed from you."
            )
        case "waiting-checks":
            // The ordinary wait, for comparison with the base-update states.
            task.prMergeableState = "mergeable"
            task.ciRequiredState = "in_progress"
            task.mergeIntent = WorkMergeIntent(status: "active")
            task.mergePopoverStatus = WorkMergePopoverStatus(
                summary: "Merge: waiting for checks",
                detail: "Required checks are running. The merge will continue when its requirements are met.",
                tone: "progress", nextActor: "external",
                nextStep: "Waiting on required checks. Nothing is needed from you."
            )
        case "updating-base", "updated-base":
            // The engine's sentences while a requested merge updates an old base.
            let updating = state == "updating-base"
            let detail = updating
                ? "Updating to the latest main before queueing (base was 11 hours old)"
                : "Updated to the latest main before queueing (base was 11 hours old); waiting for checks"
            task.prMergeableState = "mergeable"
            task.ciRequiredState = updating ? "success" : "in_progress"
            task.mergeIntent = WorkMergeIntent(status: "active", detail: detail)
            task.mergePopoverStatus = WorkMergePopoverStatus(
                summary: updating ? "Merge: updating the pull request" : "Merge: waiting for checks",
                detail: detail,
                tone: "progress", nextActor: updating ? "boss" : "external",
                nextStep: updating
                    ? "Waiting on Boss. Nothing is needed from you."
                    : "Waiting on required checks. Nothing is needed from you."
            )
        default:
            // A finished card: the engine sends no merge status for it.
            task.status = "done"
            task.prMergeableState = "conflicting"
        }
        return task
    }

    private static func makeView(state: String, fixtureFile: String?) throws -> some View {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        let task: WorkTask
        if let fixtureFile {
            let data = try Data(contentsOf: URL(fileURLWithPath: fixtureFile))
            guard let payload = try JSONSerialization.jsonObject(with: data) as? [String: Any],
                  let parsed = model.engine.parseTask(payload)
            else { throw NSError(domain: "MergeStatusFixture", code: 1) }
            task = parsed
        } else {
            task = makeTask(state: state)
        }
        let column: WorkBoardColumnKey = task.status == "done" ? .done : .review
        let snapshot = WorkCardSnapshot.build(
            task: task, context: WorkCardSnapshotContext(column: column, projectName: "Boss")
        )
        return HStack(alignment: .top, spacing: 16) {
            WorkBoardCardItem(
                task: task, column: column, snapshot: snapshot, model: model,
                revisionHighlight: WorkBoardRevisionHighlightState(taskID: task.id, isHighlighted: false)
            )
            .frame(width: 320)
            popover("Merge popover", snapshot.statuses.first { $0.id == .merge && !$0.summary.isEmpty })
            popover("CI popover", snapshot.statuses.first { $0.id == .ci })
        }
        .padding(20)
        .frame(maxHeight: .infinity, alignment: .top)
    }

    private static func popover(_ title: String, _ status: WorkCardStatus?) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(title).font(.caption.bold())
            if let status {
                WorkCardStatusPopoverContent(status: status)
                    .background(.background)
                    .border(.separator)
            } else {
                Text("No merge status to open").font(.caption).foregroundStyle(.secondary)
            }
        }
        .frame(width: 320, alignment: .leading)
    }
}
