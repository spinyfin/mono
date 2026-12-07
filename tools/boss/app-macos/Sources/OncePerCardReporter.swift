import Foundation
import os

/// Report-once diagnostics keyed by card id and PR URL.
/// Shared by merge, revision, and AI-review popover diagnostics.
struct OncePerCardReporter<Record: Sendable>: Sendable {
    private struct Key: Hashable, Sendable {
        let taskID: String
        let prURL: String
    }

    private let reportedKeys = OSAllocatedUnfairLock(initialState: Set<Key>())
    private let observer = OSAllocatedUnfairLock<(@Sendable (Record) -> Void)?>(initialState: nil)

    func setObserverForTesting(_ handler: (@Sendable (Record) -> Void)?) {
        observer.withLock { $0 = handler }
    }

    func resetForTesting() {
        reportedKeys.withLock { $0.removeAll() }
    }

    /// Records `record` and runs `log` the first time this card is reported.
    func report(taskID: String, prURL: String, record: Record, log: () -> Void) {
        let key = Key(taskID: taskID, prURL: prURL)
        let isFirstReport = reportedKeys.withLock { keys in
            if keys.count >= 2048 { keys.removeAll() }
            return keys.insert(key).inserted
        }
        guard isFirstReport else { return }
        observer.withLock { $0 }?(record)
        log()
    }
}
