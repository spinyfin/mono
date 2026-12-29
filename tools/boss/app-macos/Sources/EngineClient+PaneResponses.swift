import Foundation

// Split out of EngineClient.swift for file-size hygiene; behavior is
// unchanged from when these lived inline. Encodes each
// `EngineToAppResponse` variant's success/failure payload and writes
// it back to the engine — the reply half of the engine→app pane RPC
// EngineClient.swift's `engine_request` decode case handles on the
// way in.
extension EngineClient {
    func sendAttachWorkerPaneResponse(requestId: String, result: EngineAttachResult) {
        let resultPayload: [String: Any]
        switch result {
        case .success:
            resultPayload = ["Ok": [String: Any]()]
        case .failure(let error):
            resultPayload = ["Err": engineToAppErrorPayload(error)]
        }
        sendLine([
            "type": "engine_response",
            "request_id": requestId,
            "response": [
                "kind": "attach_worker_pane",
                "result": resultPayload,
            ],
        ])
    }

    func sendAttachCoordinatorPaneResponse(requestId: String, result: EngineCoordinatorAttachResult) {
        let resultPayload: [String: Any]
        switch result {
        case .success:
            resultPayload = ["Ok": [String: Any]()]
        case .failure(let error):
            resultPayload = ["Err": engineToAppErrorPayload(error)]
        }
        sendLine([
            "type": "engine_response",
            "request_id": requestId,
            "response": [
                "kind": "attach_coordinator_pane",
                "result": resultPayload,
            ],
        ])
    }

    func sendDetachWorkerPaneResponse(requestId: String, result: EngineReleaseResult) {
        let resultPayload: [String: Any]
        switch result {
        case .success:
            resultPayload = ["Ok": [String: Any]()]
        case .failure(let error):
            resultPayload = ["Err": releaseEngineToAppErrorPayload(error)]
        }
        sendLine([
            "type": "engine_response",
            "request_id": requestId,
            "response": [
                "kind": "detach_worker_pane",
                "result": resultPayload,
            ],
        ])
    }

    func sendFocusWorkerPaneResponse(requestId: String, result: EngineFocusResult) {
        let resultPayload: [String: Any]
        switch result {
        case .success:
            resultPayload = ["Ok": [String: Any]()]
        case .failure(let error):
            resultPayload = ["Err": focusEngineToAppErrorPayload(error)]
        }
        sendLine([
            "type": "engine_response",
            "request_id": requestId,
            "response": [
                "kind": "focus_worker_pane",
                "result": resultPayload,
            ],
        ])
    }

    func sendRevealWorkItemResponse(requestId: String, result: EngineRevealResult) {
        let resultPayload: [String: Any]
        switch result {
        case .success:
            resultPayload = ["Ok": [String: Any]()]
        case .failure(let error):
            resultPayload = ["Err": revealEngineToAppErrorPayload(error)]
        }
        sendLine([
            "type": "engine_response",
            "request_id": requestId,
            "response": [
                "kind": "reveal_work_item",
                "result": resultPayload,
            ],
        ])
    }

    func sendOpenDocumentResponse(requestId: String, result: EngineOpenDocumentResult) {
        let resultPayload: [String: Any]
        switch result {
        case .success:
            resultPayload = ["Ok": [String: Any]()]
        case .failure(let error):
            resultPayload = ["Err": openDocumentEngineToAppErrorPayload(error)]
        }
        sendLine([
            "type": "engine_response",
            "request_id": requestId,
            "response": [
                "kind": "open_document",
                "result": resultPayload,
            ],
        ])
    }

    /// Reply to `EngineRequestKind.listHostedPanes`. Always `Ok` — this
    /// is a read-only enumeration of whatever the app currently has;
    /// there is no app-side failure mode analogous to `.unknownSlot` /
    /// `.slotBusy` for a query with no target slot.
    func sendListHostedPanesResponse(requestId: String, panes: [EngineHostedPaneEntry]) {
        let paneDicts: [[String: Any]] = panes.map { pane in
            var dict: [String: Any] = [
                "slot_id": pane.slotId,
                "run_id": pane.runId,
            ]
            if let summary = pane.summary {
                dict["summary"] = summary
            }
            if let taskTitle = pane.taskTitle {
                dict["task_title"] = taskTitle
            }
            return dict
        }
        sendLine([
            "type": "engine_response",
            "request_id": requestId,
            "response": [
                "kind": "list_hosted_panes",
                "result": ["Ok": ["panes": paneDicts]],
            ],
        ])
    }

    func sendAppUpdateResponse(requestId: String, snapshot: EngineAppUpdateSnapshot) {
        var ok: [String: Any] = [
            "status": snapshot.status.rawValue,
            "app_version": snapshot.appVersion,
        ]
        if let from = snapshot.from { ok["from"] = from }
        if let to = snapshot.to { ok["to"] = to }
        if let attempt = snapshot.attempt { ok["attempt"] = attempt }
        if let reason = snapshot.reason { ok["reason"] = reason }
        sendLine([
            "type": "engine_response",
            "request_id": requestId,
            "response": [
                "kind": "app_update",
                "result": ["Ok": ok],
            ],
        ])
    }

    private func engineToAppErrorPayload(_ error: EngineSpawnError) -> [String: Any] {
        switch error {
        case .noAvailableSlot:
            return ["kind": "no_available_slot"]
        case .slotBusy(let occupyingRunId):
            var payload: [String: Any] = ["kind": "slot_busy"]
            if let occupyingRunId {
                payload["occupying_run_id"] = occupyingRunId
            }
            return payload
        case .internalFailure(let message):
            return ["kind": "internal", "message": message]
        }
    }

    private func releaseEngineToAppErrorPayload(_ error: EngineReleaseError) -> [String: Any] {
        switch error {
        case .unknownSlot:
            return ["kind": "unknown_slot"]
        case .internalFailure(let message):
            return ["kind": "internal", "message": message]
        }
    }

    private func focusEngineToAppErrorPayload(_ error: EngineFocusError) -> [String: Any] {
        switch error {
        case .unknownSlot:
            return ["kind": "unknown_slot"]
        case .internalFailure(let message):
            return ["kind": "internal", "message": message]
        }
    }

    private func revealEngineToAppErrorPayload(_ error: EngineRevealError) -> [String: Any] {
        switch error {
        case .internalFailure(let message):
            return ["kind": "internal", "message": message]
        }
    }

    private func openDocumentEngineToAppErrorPayload(_ error: EngineOpenDocumentError) -> [String: Any] {
        switch error {
        case .internalFailure(let message):
            return ["kind": "internal", "message": message]
        }
    }
}
