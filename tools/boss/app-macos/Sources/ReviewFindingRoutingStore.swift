import Combine
import Foundation

/// Keeps request correlation and selection outside the board's frequently updated model.
@MainActor
final class ReviewFindingRoutingStore: ObservableObject {
    struct Session {
        let workItemId: String
        let productId: String
        var snapshot: ReviewFindingsSnapshot?
        var recordedMarkdown: String?
        var selected: Set<String> = []
        var requestId: String?
        var error: String?
        var automaticAction: ReviewFindingAction?
        var isMutation = false
        var needsRefresh = false
        var busy: Bool { requestId != nil }
        var eligibleIds: Set<String> {
            Set(snapshot?.findings.filter { $0.route == nil }.map(\.id) ?? [])
        }
        var canRoute: Bool {
            snapshot?.routingEnabled == true && !busy && !needsRefresh && !selected.isEmpty
                && selected.isSubset(of: eligibleIds)
        }
    }

    @Published var presentedItemId: String?
    @Published var sessions: [String: Session] = [:]

    func open(task: WorkTask, action: ReviewFindingAction?, engine: EngineClient) {
        presentedItemId = task.id
        guard sessions[task.id]?.busy != true else { return }
        sessions[task.id] = Session(workItemId: task.id, productId: task.productID,
                                   recordedMarkdown: task.aiReviewBadge?.findingsMarkdown, automaticAction: action)
        reload(task.id, verdictId: task.aiReviewBadge?.nonBlockingRouting?.verdictId, engine: engine)
    }

    func reload(_ id: String, verdictId: String? = nil, engine: EngineClient) {
        guard var session = sessions[id], !session.busy else { return }
        session.error = nil
        session.isMutation = false
        session.needsRefresh = true
        let requestId = UUID().uuidString
        session.requestId = requestId
        sessions[id] = session
        var payload: [String: Any] = ["type": "get_non_blocking_review_findings", "work_item_id": id]
        if let verdictId { payload["verdict_id"] = verdictId }
        if engine.sendLine(payload, envelopeRequestId: requestId) == nil {
            _ = receiveError("Reconnect to Boss and reload the findings.", requestId: requestId)
        }
    }

    func route(_ id: String, action: ReviewFindingAction, engine: EngineClient) {
        guard var session = sessions[id], session.canRoute, let snapshot = session.snapshot else { return }
        let requestId = UUID().uuidString
        session.requestId = requestId
        session.isMutation = true
        session.error = nil
        sessions[id] = session
        // Always pin the mutation to the exact reviewed head and visible selection.
        let payload: [String: Any] = [
            "type": action.requestType, "work_item_id": id, "verdict_id": snapshot.verdictId,
            "head_sha": snapshot.headSha, "finding_ids": session.selected.sorted(),
        ]
        if engine.sendLine(payload, envelopeRequestId: requestId) == nil {
            _ = receiveError("The action could not be sent. Reconnect and reload the findings before trying again.", requestId: requestId)
        }
    }

    func receive(_ reply: ReviewFindingReply, requestId: String?, engine: EngineClient) {
        let id = reply.workItemId
        guard let requestId, var session = sessions[id], session.requestId == requestId else { return }
        session.requestId = nil
        switch reply {
        case .snapshot(let snapshot):
            guard !session.isMutation else { return }
            session.snapshot = snapshot
            session.needsRefresh = false
            session.selected = session.eligibleIds
            let action = session.automaticAction
            session.automaticAction = nil
            sessions[id] = session
            if let action, presentedItemId == id { route(id, action: action, engine: engine) }
        case .routed(let routed):
            guard session.isMutation, session.snapshot?.verdictId == routed.verdictId,
                  session.snapshot?.headSha == routed.headSha else { return }
            let destinations = routed.summary.destinations ?? []
            session.snapshot?.destinations = destinations
            if var findings = session.snapshot?.findings {
                for index in findings.indices {
                    if let destination = destinations.first(where: { $0.findingIds.contains(findings[index].id) }) {
                        findings[index].route = .init(destinationTaskId: destination.workItemId, action: destination.action,
                                                     destinationStatus: destination.status, destinationTitle: destination.title)
                    }
                }
                session.snapshot?.findings = findings
            }
            session.selected.formIntersection(session.eligibleIds)
            session.isMutation = false
            sessions[id] = session
        case .rejected(_, let message):
            session.error = message
            session.automaticAction = nil
            session.needsRefresh = true
            sessions[id] = session
        }
    }

    @discardableResult
    func receiveError(_ message: String, requestId: String?) -> Bool {
        guard let requestId, let id = sessions.first(where: { $0.value.requestId == requestId })?.key else { return false }
        sessions[id]?.requestId = nil
        sessions[id]?.automaticAction = nil
        sessions[id]?.error = message
        sessions[id]?.needsRefresh = true
        return true
    }

    func disconnect() {
        for id in Array(sessions.keys) {
            if let requestId = sessions[id]?.requestId {
                receiveError("Connection lost. Reload to check whether the findings were routed before trying again.", requestId: requestId)
            }
        }
    }
}
