import Foundation
import PaneLayout

/// One worker attached to a kanban card. The worker popover repeats the
/// single-worker block (avatar, "Worker: Name", model/liveness/activity,
/// View agent) for each entry.
struct WorkCardAttachedWorker: Equatable, Identifiable {
    var id: String { runId }
    let runId: String
    let displayName: String
    var persona: String?
    let role: String
    let activity: String
    let model: String?
    let progress: String?
    let needsAttention: Bool
    var timestampTooltip: String? = nil

    var headline: String { "Worker: \(displayName) (\(role))" }

    var detailText: String {
        [model, activity, progress]
            .compactMap { $0 }
            .filter { !$0.isEmpty }
            .joined(separator: "\n")
    }

    var detailHelpText: String {
        [detailText.isEmpty ? nil : detailText, timestampTooltip]
            .compactMap { $0 }
            .joined(separator: "\n")
    }
}

/// The workers a kanban card treats as attached: the row's own execution,
/// in-progress revision workers, and review-batch members for the same PR.
enum WorkCardAttachedWorkers {
    static func merge(
        liveState: WorkerLiveState?,
        reviewers: [WorkerLiveState],
        revisionWorkers: [WorkerLiveState] = []
    ) -> [WorkerLiveState] {
        var seen = Set<String>()
        var result: [WorkerLiveState] = []
        func add(_ state: WorkerLiveState) {
            guard state.activity != .terminated else { return }
            guard seen.insert(state.runId).inserted else { return }
            result.append(state)
        }
        if let liveState { add(liveState) }
        for worker in revisionWorkers { add(worker) }
        for worker in reviewers { add(worker) }
        result.sort { $0.slotId < $1.slotId }
        return result
    }

    static func present(
        _ live: WorkerLiveState,
        resolvingConflict: Bool
    ) -> WorkCardAttachedWorker {
        WorkCardAttachedWorker(
            runId: live.runId,
            displayName: live.displayName,
            persona: live.name.flatMap { $0.isEmpty ? nil : $0 },
            role: role(for: live, resolvingConflict: resolvingConflict),
            activity: AgentActivityState(runtime: nil, liveState: live).tooltip,
            model: live.model.isEmpty ? nil : live.model,
            progress: [live.recoveryStatus, live.liveStatus, live.currentTool]
                .compactMap { $0 }
                .first { !$0.isEmpty },
            needsAttention: live.needsAttention,
            timestampTooltip: AgentActivityState.waitTimestampTooltip(live)
        )
    }

    static func role(for live: WorkerLiveState, resolvingConflict: Bool) -> String {
        if resolvingConflict && live.executionKind != "pr_review" {
            return "Resolving conflict"
        }
        // reviewStage comes from the durable review-batch member role.
        // Older snapshots may identify a review only by its attributed pool.
        if live.executionKind == "pr_review" || (live.executionKind == nil && live.pool == "review") {
            return live.reviewStage == AgentReviewStage.consolidation ? "Supervising review" : "Reviewing"
        }
        switch live.executionKind {
        case "chore_implementation", "task_implementation": return "Implementing"
        case "revision_implementation": return "Revising"
        case "ci_remediation": return "Fixing CI"
        case "conflict_resolution": return "Resolving conflict"
        case "product_design", "project_design": return "Designing"
        case "pr_review_guide": return "Writing review guide"
        case "investigation_implementation": return "Investigating"
        case "answer_agent": return "Answering questions"
        case "automation_triage": return "Triaging automation"
        case "progression": return "Unblocking work"
        default: return "Working"
        }
    }
}
