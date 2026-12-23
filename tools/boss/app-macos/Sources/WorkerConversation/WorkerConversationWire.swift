import Foundation

/// The engine's view of one worker's conversation, in the coordinator chat's
/// item and state types: a page of history, or a live update to merge into one.
struct WorkerConversationSnapshot: Equatable, Sendable {
    var items: [CoordinatorChatItem] = []
    var state: CoordinatorChatConnectionState = .initial
    /// Live updates only: discard the items held before merging these.
    var reset = false
    /// The message the worker is streaming now.
    var inProgress: CoordinatorChatInProgressMessage?
    /// History pages only: items older than the first one here exist.
    var hasOlder = false
    /// The run's execution status, such as `running` or `completed`.
    var runStatus: String?
    /// Why there is no conversation to show.
    var unavailable: String?
}

enum WorkerProbeOutcome: Equatable, Sendable {
    case delivered
    case queued
    case refused(reason: String)
}

/// Engine events a worker conversation pane acts on.
enum WorkerConversationEvent: Equatable, Sendable {
    /// The reply to a history request.
    case page(runId: String, snapshot: WorkerConversationSnapshot, requestId: String?)
    /// A push on the run's conversation topic.
    case update(runId: String, snapshot: WorkerConversationSnapshot)
    case probe(runId: String, outcome: WorkerProbeOutcome, requestId: String?)
    case interrupted(runId: String)
}

extension EngineClient {
    func parseWorkerConversationSnapshot(_ view: [String: Any]) -> WorkerConversationSnapshot? {
        guard let rawItems = view["items"] as? [[String: Any]] else { return nil }
        return WorkerConversationSnapshot(
            items: rawItems.compactMap(parseCoordinatorChatItem),
            state: (view["state"] as? [String: Any]).flatMap(parseCoordinatorChatConnectionState) ?? .initial,
            reset: view["reset"] as? Bool ?? false,
            inProgress: (view["in_progress"] as? [String: Any]).flatMap(parseCoordinatorChatInProgressMessage),
            hasOlder: view["has_older"] as? Bool ?? false,
            runStatus: view["run_status"] as? String,
            unavailable: view["unavailable"] as? String
        )
    }

    /// A history page, or the engine's answer to a message or interrupt.
    /// `nil` for any other reply type, or a malformed one.
    /// A push on `worker_conversation.<run_id>`.
    func parseWorkerConversationTopicEvent(_ event: [String: Any]) -> WorkerConversationEvent? {
        guard let runId = event["run_id"] as? String, let view = event["view"] as? [String: Any],
              let snapshot = parseWorkerConversationSnapshot(view)
        else { return nil }
        return .update(runId: runId, snapshot: snapshot)
    }

    func parseWorkerConversationReply(
        type: String, payload: [String: Any], requestId: String?
    ) -> WorkerConversationEvent? {
        guard let runId = payload["run_id"] as? String else { return nil }
        switch type {
        case "worker_conversation":
            return (payload["view"] as? [String: Any])
                .flatMap(parseWorkerConversationSnapshot)
                .map { .page(runId: runId, snapshot: $0, requestId: requestId) }
        case "probe_delivered":
            return .probe(runId: runId, outcome: .delivered, requestId: requestId)
        case "probe_queued":
            return .probe(runId: runId, outcome: .queued, requestId: requestId)
        case "probe_refused":
            let reason = payload["reason"] as? String ?? "The engine refused the message."
            return .probe(runId: runId, outcome: .refused(reason: reason), requestId: requestId)
        case "worker_pane_interrupted":
            return .interrupted(runId: runId)
        default:
            return nil
        }
    }
}
