import Foundation

extension ChatViewModel {
    func refreshAttentionHealth(now: Date = Date()) {
        attentionHealthReport = nil
        attentionHealthRequestID = nil
        attentionHealthError = nil
        guard isConnected,
              let requestID = engine.sendGetAttentionReport(sinceEpochS: attentionHealthWindow.since(now: now))
        else {
            attentionHealthError = "Connect to the engine to load attention health."
            return
        }
        attentionHealthRequestID = requestID
        attentionHealthRequests.insert(requestID)
    }

    func applyAttentionReport(_ report: AttentionReport, requestID: String?) {
        guard let requestID, attentionHealthRequests.remove(requestID) != nil,
              requestID == attentionHealthRequestID else { return }
        attentionHealthRequestID = nil
        attentionHealthError = nil
        attentionHealthReport = report
    }

    func settleAttentionHealthError(message: String, requestID: String?) -> Bool {
        guard let requestID, attentionHealthRequests.remove(requestID) != nil else { return false }
        if requestID == attentionHealthRequestID {
            attentionHealthRequestID = nil
            attentionHealthError = message
        }
        return true
    }

    func attentionHealthDisconnected() {
        attentionHealthRequests.removeAll()
        attentionHealthRequestID = nil
        if isAttentionHealthVisible {
            attentionHealthError = "Connection lost. Attention health will refresh when the engine reconnects."
        }
    }
}
