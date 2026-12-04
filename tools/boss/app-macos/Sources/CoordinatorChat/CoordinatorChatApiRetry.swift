import Foundation

struct CoordinatorChatApiRetry: Equatable, Sendable {
    let attempt: UInt64
    let maxRetries: UInt64
    let retryDelayMs: UInt64
    let message: String

    var title: String { "Retrying (\(attempt)/\(maxRetries)): \(message)" }
}

extension CoordinatorChatModel {
    var apiRetryStatus: CoordinatorChatApiRetry? {
        guard isConnected else { return nil }
        switch connectionState.phase {
        case .idle, .working, .waitingForPermission:
            return connectionState.apiRetry
        default:
            return nil
        }
    }
}
