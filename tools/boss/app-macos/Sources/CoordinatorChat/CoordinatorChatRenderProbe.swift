import SwiftUI

/// Optional hosting-test instrumentation. No production observer is installed.
@MainActor
final class CoordinatorChatRenderProbe {
    var messageEvaluations = 0
    var panelEvaluations = 0
    var followStateUpdates = 0
    var scrollCommands = 0
    var scrollPhase: ScrollPhase = .idle
    var isFollowing: (() -> Bool)?
    var scrollToEdge: ((Edge) -> Void)?
    /// Count of phase callbacks that were not `.idle`. Settle helpers wait
    /// for a non-idle observation before treating the gesture as finished.
    var nonIdleScrollPhases = 0

    func noteScrollPhase(_ phase: ScrollPhase) {
        scrollPhase = phase
        if phase != .idle { nonIdleScrollPhases += 1 }
    }
}

private struct CoordinatorChatRenderProbeKey: EnvironmentKey {
    static var defaultValue: CoordinatorChatRenderProbe? { nil }
}

extension EnvironmentValues {
    var coordinatorChatRenderProbe: CoordinatorChatRenderProbe? {
        get { self[CoordinatorChatRenderProbeKey.self] }
        set { self[CoordinatorChatRenderProbeKey.self] = newValue }
    }
}
