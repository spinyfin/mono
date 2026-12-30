import Foundation

/// `criticalPriorityRequests` is `@Published`, and every write to a published
/// property publishes the whole model even when the value is unchanged. A
/// model publish rebuilds the navigator chrome and lays the window out, so the
/// poll below and the engine's reply to it write only when the list changes.
extension ChatViewModel {
    /// One tick of the connected window's five-second poll: drop requests that
    /// expired locally, then ask the engine for the current list.
    func pollCriticalPriorityRequests(now: Date = Date()) {
        replaceCriticalPriorityRequests(criticalPriorityRequests.filter { $0.expiresAt > now })
        engine.sendLine(["type": "list_critical_priority_requests"], reportIfDisconnected: false)
    }

    func replaceCriticalPriorityRequests(_ requests: [CriticalPriorityRequest]) {
        guard requests != criticalPriorityRequests else { return }
        criticalPriorityRequests = requests
    }
}
