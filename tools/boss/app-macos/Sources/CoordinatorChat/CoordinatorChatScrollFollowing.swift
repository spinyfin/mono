import SwiftUI

/// Keep layout-driven position updates local to the scroll view so a composer
/// resize does not reevaluate the transcript owner or its message builders.
struct CoordinatorChatScrollFollowing: ViewModifier {
    @Environment(\.coordinatorChatRenderProbe) private var renderProbe
    @State private var position = ScrollPosition(idType: String.self)
    @State private var followsMeasuredEdge = false
    @State private var pendingEdgeCatchUp = false
    @State private var catchUpAtMeasuredEdge = false
    @State private var alternateBottomAnchor = false

    let follow: CoordinatorChatFollowState
    let bottomTarget: String
    let contentVersion: UInt64
    let sendVersion: UInt64

    func body(content: Content) -> some View {
        content
            // The initial content-version request below scrolls after layout.
            // An automatic initial bottom offset can leave a long lazy stack
            // with no realized rows until another message or resize arrives.
            .scrollPosition($position)
            .onScrollGeometryChange(for: CoordinatorChatScrollGeometry?.self) {
                follow.isUserScrolling ? CoordinatorChatScrollGeometry($0) : nil
            } action: { _, geometry in
                if let geometry { follow.geometryChanged(geometry) }
            }
            .onAppear {
                follow.layoutChanged = {
                    if catchUpAtMeasuredEdge {
                        catchUpAtMeasuredEdge = false
                        followsMeasuredEdge = true
                    }
                    requestTarget()
                }
                follow.renderProbe = renderProbe
                renderProbe?.isFollowing = { follow.isFollowing }
                renderProbe?.scrollToEdge = { position.scrollTo(edge: $0) }
            }
            .onDisappear {
                follow.layoutChanged = nil
                follow.renderProbe = nil
                renderProbe?.isFollowing = nil
                renderProbe?.scrollToEdge = nil
            }
            .onScrollPhaseChange { _, phase, context in
                renderProbe?.noteScrollPhase(phase)
                let beginsUserScroll = (phase == .interacting || phase == .decelerating)
                    && !follow.isUserScrolling
                if beginsUserScroll { position = ScrollPosition(idType: String.self) }
                let wasUserScrolling = follow.isUserScrolling
                follow.phaseChanged(phase, geometry: CoordinatorChatScrollGeometry(context.geometry))
                // A lazy marker can retain its old position after traversing
                // rows. Resume at the measured edge when the gesture ends.
                if phase == .idle, wasUserScrolling, follow.shouldFollowLayout {
                    followsMeasuredEdge = true
                    requestTarget()
                }
            }
            .onChange(of: contentVersion, initial: true) { _, _ in requestTarget(resetToTarget: true) }
            .onChange(of: sendVersion) { _, _ in
                follow.pinToBottom()
                pendingEdgeCatchUp = follow.repinnedFromUnpinned
                requestTarget(resetToTarget: true)
            }
            .onChange(of: follow.pinVersion) { _, _ in
                pendingEdgeCatchUp = follow.repinnedFromUnpinned
                requestTarget(resetToTarget: true)
            }
    }

    private func requestTarget(resetToTarget: Bool = false) {
        if resetToTarget {
            followsMeasuredEdge = false
            catchUpAtMeasuredEdge = false
        }
        follow.scheduleCatchUpIfNeeded {
            renderProbe?.scrollCommands += 1
            if followsMeasuredEdge {
                position.scrollTo(edge: .bottom)
            } else {
                // ScrollPosition dedups equal targets; alternate the anchor so
                // every catch-up request is a distinct value and is not lost.
                alternateBottomAnchor.toggle()
                position.scrollTo(
                    id: bottomTarget,
                    anchor: alternateBottomAnchor ? .bottom : .bottomLeading
                )
                if pendingEdgeCatchUp {
                    pendingEdgeCatchUp = false
                    catchUpAtMeasuredEdge = true
                }
            }
        }
    }
}
