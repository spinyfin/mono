import SwiftUI

/// Keep layout-driven position updates local to the scroll view so a composer
/// resize does not reevaluate the transcript owner or its message builders.
struct CoordinatorChatScrollFollowing: ViewModifier {
    @Environment(\.coordinatorChatRenderProbe) private var renderProbe
    @State private var pendingMessageTarget: String?
    @State private var position = ScrollPosition(idType: String.self)
    @State private var followsMeasuredEdge = false
    @State private var pendingEdgeCatchUp = false
    @State private var catchUpAtMeasuredEdge = false
    @State private var alternateBottomAnchor = false
    @State private var latestContentVersion: UInt64 = 0
    @State private var latestSendVersion: UInt64 = 0

    let follow: CoordinatorChatFollowState
    let bottomTarget: String
    let appendedMessageTarget: String?
    let contentVersion: UInt64
    let sendVersion: UInt64
    var pendingJump: CoordinatorChatScrollJump?
    var canJumpToEntry: (String) -> Bool = { _ in true }
    var onJumpConsumed: @MainActor () -> Void = {}
    var onNearTop: @MainActor () -> Void = {}
    var onFollowStateChanged: @MainActor (Bool) -> Void = { _ in }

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
                latestContentVersion = contentVersion
                latestSendVersion = sendVersion
                follow.onNearTop = onNearTop
                follow.layoutChanged = {
                    if catchUpAtMeasuredEdge {
                        catchUpAtMeasuredEdge = false
                        followsMeasuredEdge = true
                    }
                    requestTarget(trigger: "layout")
                }
                follow.renderProbe = renderProbe
                renderProbe?.isFollowing = { follow.isFollowing }
                renderProbe?.scrollToEdge = { edge in
                    follow.trace("probe anchor=\(edge)")
                    position.scrollTo(edge: edge)
                }
                onFollowStateChanged(follow.isFollowing)
                if let pendingJump {
                    applyJump(pendingJump)
                }
            }
            .onDisappear {
                follow.onNearTop = nil
                follow.layoutChanged = nil
                follow.renderProbe = nil
                renderProbe?.isFollowing = nil
                renderProbe?.scrollToEdge = nil
            }
            .onScrollPhaseChange { _, phase, context in
                renderProbe?.noteScrollPhase(phase)
                let beginsUserScroll = (phase == .interacting || phase == .decelerating)
                    && !follow.isUserScrolling
                follow.trace("phase=\(phase) clearAnchor=\(beginsUserScroll)")
                if beginsUserScroll {
                    follow.clearPrependAnchor?()
                    pendingMessageTarget = nil
                    pendingEdgeCatchUp = false
                    followsMeasuredEdge = false
                    catchUpAtMeasuredEdge = false
                    position = ScrollPosition(idType: String.self)
                }
                let wasUserScrolling = follow.isUserScrolling
                follow.phaseChanged(phase, geometry: CoordinatorChatScrollGeometry(context.geometry))
                // A lazy marker can retain its old position after traversing
                // rows. Resume at the measured edge when the gesture ends.
                if phase == .idle, wasUserScrolling, follow.shouldFollowLayout {
                    followsMeasuredEdge = true
                    requestTarget(trigger: "idle")
                }
            }
            .onScrollTargetVisibilityChange(idType: String.self, threshold: 0.05) { ids in
                follow.noteVisibleTargets(ids)
            }
            .onChange(of: follow.isFollowing) { _, isFollowing in
                onFollowStateChanged(isFollowing)
            }
            .onChange(of: contentVersion, initial: true) { _, next in
                latestContentVersion = next
                if let pendingJump {
                    applyJump(pendingJump)
                    return
                }
                pendingMessageTarget = appendedMessageTarget
                requestTarget(trigger: "content", resetToTarget: true)
            }
            .onChange(of: sendVersion) { _, next in
                latestSendVersion = next
                // Sending is an append, not an explicit jump out of history.
                requestTarget(trigger: "send", resetToTarget: true)
            }
            .onChange(of: follow.pinVersion) { _, _ in
                pendingEdgeCatchUp = follow.repinnedFromUnpinned
                requestTarget(trigger: "pin", resetToTarget: true)
            }
            .onChange(of: position) { _, next in
                follow.trace("positionChanged viewID=\(next.viewID(type: String.self) ?? "nil") edge=\(String(describing: next.edge)) byUser=\(next.isPositionedByUser)")
            }
            .onChange(of: pendingJump) { _, jump in
                guard let jump else { return }
                applyJump(jump)
            }
    }

    private func applyJump(_ jump: CoordinatorChatScrollJump) {
        follow.trace("jump \(String(describing: jump))")
        switch jump {
        case .pinToBottom:
            follow.pinToBottom()
            pendingMessageTarget = nil
            requestTarget(trigger: "filter-pin", resetToTarget: true)
            onJumpConsumed()
        case let .entry(id):
            guard canJumpToEntry(id) else {
                follow.pauseFollowing()
                return
            }
            follow.pauseFollowing()
            pendingMessageTarget = nil
            followsMeasuredEdge = false
            catchUpAtMeasuredEdge = false
            follow.scheduleExplicitJump(
                scroll: {
                    renderProbe?.scrollCommands += 1
                    position.scrollTo(id: id, anchor: .center)
                },
                onApplied: {
                    onJumpConsumed()
                }
            )
        }
    }

    private func requestTarget(trigger: String, resetToTarget: Bool = false) {
        follow.trace("request caller=ScrollFollowing trigger=\(trigger) version=\(latestContentVersion) send=\(latestSendVersion)")
        if resetToTarget {
            followsMeasuredEdge = false
            catchUpAtMeasuredEdge = false
        }
        follow.scheduleCatchUpIfNeeded {
            renderProbe?.scrollCommands += 1
            if let messageTarget = pendingMessageTarget {
                // Realize a completed reply before following the marker outside
                // its lazy run. Reaching that marker alone can leave the viewport
                // empty while the run still uses estimated row heights.
                pendingMessageTarget = nil
                follow.trace("scroll caller=ScrollFollowing trigger=\(trigger) version=\(latestContentVersion) anchor=message:\(messageTarget)")
                position.scrollTo(id: messageTarget, anchor: .bottom)
            } else if followsMeasuredEdge {
                follow.trace("scroll caller=ScrollFollowing trigger=\(trigger) version=\(latestContentVersion) anchor=edge")
                position.scrollTo(edge: .bottom)
            } else {
                // ScrollPosition dedups equal targets; alternate the anchor so
                // every catch-up request is a distinct value and is not lost.
                alternateBottomAnchor.toggle()
                let anchorName = alternateBottomAnchor ? "bottom" : "bottomLeading"
                follow.trace("scroll caller=ScrollFollowing trigger=\(trigger) version=\(latestContentVersion) anchor=marker:\(bottomTarget):\(anchorName)")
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
