import AppKit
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
    /// What each row's text tracking was told, oldest first, by row id.
    var rowTextVisibility: [String: [String]] = [:]
    let nativeRows = CoordinatorChatNativeRowGeometry()
    var willDraw: (() -> Void)?

    func nativeRowFrame(_ id: String, in document: NSView) -> CGRect? {
        nativeRows.frame(id, in: document)
    }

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

/// Records where each transcript row is placed in the transcript content's
/// coordinate space, feeding both optional test probes and unpinned reading
/// anchor preservation across width reflows and collapsible row toggles.
///
/// Because the coordinate space moves with the transcript document, scrolling
/// does not alter row frames and streaming at the tail does not alter completed
/// rows above it.
struct CoordinatorChatRowFrameProbe: ViewModifier {
    nonisolated static let coordinateSpace = "coordinator-chat-transcript-content"

    @Environment(\.coordinatorChatRenderProbe) private var renderProbe
    @Environment(\.coordinatorChatTailFollowControl) private var tailFollowControl
    let id: String
    /// False for enclosing lazy-segment containers and the bottom marker so
    /// reading-anchor lookup considers only individual transcript rows.
    var tracksScrollAnchor = true

    func body(content: Content) -> some View {
        let tracksSegment = !tracksScrollAnchor && id.hasPrefix("lazy-")
        if renderProbe != nil {
            content
                .onGeometryChange(for: CGRect.self) { proxy in
                    proxy.frame(in: .named(Self.coordinateSpace))
                } action: { frame in
                    renderProbe?.rowFrames[id] = frame
                    if tracksScrollAnchor {
                        tailFollowControl?.noteRowFrame(id, frame: frame)
                    } else if tracksSegment {
                        tailFollowControl?.noteSegmentFrame(id, frame: frame)
                    }
                }
                .background {
                    if tracksScrollAnchor || tracksSegment {
                        CoordinatorChatNativeRowProbe(
                            id: id,
                            isSegment: tracksSegment,
                            probe: renderProbe,
                            tailControl: tailFollowControl
                        )
                        .allowsHitTesting(false)
                        .accessibilityHidden(true)
                    }
                }
                .onDisappear {
                    renderProbe?.rowFrames[id] = nil
                    if tracksScrollAnchor {
                        tailFollowControl?.noteRowFrame(id, frame: nil)
                    } else if tracksSegment {
                        tailFollowControl?.noteSegmentFrame(id, frame: nil)
                    }
                }
        } else if (tracksScrollAnchor || tracksSegment) && tailFollowControl != nil {
            content
                .background {
                    CoordinatorChatNativeRowProbe(
                        id: id,
                        isSegment: tracksSegment,
                        probe: nil,
                        tailControl: tailFollowControl
                    )
                    .allowsHitTesting(false)
                    .accessibilityHidden(true)
                }
        } else {
            content
        }
    }
}

