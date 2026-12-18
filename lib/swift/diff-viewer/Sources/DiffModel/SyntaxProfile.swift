import Foundation
import os

/// Opt-in phase timings for the demo. Ordinary viewers never enable this.
package enum SyntaxProfile {
    private struct State {
        var enabled = false
        var milliseconds: [String: Double] = [:]
    }
    private static let state = OSAllocatedUnfairLock(initialState: State())

    package static func start() {
        state.withLock { $0 = State(enabled: true) }
    }

    package static var milliseconds: [String: Double] {
        state.withLock { $0.milliseconds }
    }

    package static func measure<T>(_ phase: String, _ body: () throws -> T) rethrows -> T {
        guard state.withLock({ $0.enabled }) else { return try body() }
        let start = ContinuousClock.now
        defer {
            let elapsed = (ContinuousClock.now - start) / .milliseconds(1)
            state.withLock { $0.milliseconds[phase, default: 0] += elapsed }
        }
        return try body()
    }
}
