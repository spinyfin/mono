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
    /// Placed frame of each mounted transcript row, keyed by row id, in the
    /// transcript content's coordinate space.
    var rowFrames: [String: CGRect] = [:]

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

/// Records where each transcript row was actually placed, for hosted layout
/// tests. Only rows mounted under a probe report frames; production installs
/// no probe, so this adds no geometry observation to the live app.
struct CoordinatorChatRowFrameProbe: ViewModifier {
    nonisolated static let coordinateSpace = "coordinator-chat-transcript-content"

    @Environment(\.coordinatorChatRenderProbe) private var renderProbe
    let id: String

    func body(content: Content) -> some View {
        if let renderProbe {
            content
                .onGeometryChange(for: CGRect.self) { proxy in
                    proxy.frame(in: .named(Self.coordinateSpace))
                } action: { frame in
                    renderProbe.rowFrames[id] = frame
                }
                .onDisappear { renderProbe.rowFrames[id] = nil }
        } else {
            content
        }
    }
}
