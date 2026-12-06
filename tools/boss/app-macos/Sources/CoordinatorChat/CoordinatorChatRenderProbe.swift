import SwiftUI

/// Optional hosting-test instrumentation. No production observer is installed.
@MainActor
final class CoordinatorChatRenderProbe {
    var messageEvaluations = 0
    var panelEvaluations = 0
    var scrollPhase: ScrollPhase = .idle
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
