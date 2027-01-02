import SwiftUI

@MainActor
private final class AnchorScrollRequestState {
    var generation: UInt64 = 0
}

/// Keep layout-driven position updates local to the scroll view so a composer
/// resize does not reevaluate the transcript owner or its message builders.
struct CoordinatorChatScrollFollowing: ViewModifier {
    @Environment(\.coordinatorChatRenderProbe) private var renderProbe
    @State private var anchorRequestState = AnchorScrollRequestState()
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
                follow.isUserScrollInProgress ? CoordinatorChatScrollGeometry($0) : nil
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
                follow.positionReadingAnchorRow = { rowID, anchor, offsetY in
                    anchorRequestState.generation &+= 1
                    if follow.isInViewOrLayoutPass?() == true {
                        let gen = anchorRequestState.generation
                        DispatchQueue.main.async {
                            guard anchorRequestState.generation == gen else { return }
                            wakeLazyAnchorRow(rowID, anchor: anchor, offsetY: offsetY)
                        }
                    } else {
                        wakeLazyAnchorRow(rowID, anchor: anchor, offsetY: offsetY)
                    }
                }
                follow.releaseRealizedAnchorRow = {
                    anchorRequestState.generation &+= 1
                    let empty = ScrollPosition(idType: String.self)
                    if follow.isInViewOrLayoutPass?() == true {
                        let gen = anchorRequestState.generation
                        DispatchQueue.main.async {
                            guard anchorRequestState.generation == gen else { return }
                            if position != empty {
                                position = empty
                            }
                        }
                    } else if position != empty {
                        position = empty
                    }
                }
                follow.onContentVersionChanged = { next, nextAppendedTarget, nextJump in
                    latestContentVersion = next
                    if let nextJump {
                        applyJump(nextJump)
                        return
                    }
                    guard follow.shouldFollowLayout else { return }
                    pendingMessageTarget = nextAppendedTarget
                    requestTarget(trigger: "content", resetToTarget: true)
                }
                follow.onSendVersionChanged = { next in
                    latestSendVersion = next
                    requestTarget(trigger: "send", resetToTarget: true)
                }
                follow.onPendingJumpChanged = { jump in
                    guard let jump else { return }
                    applyJump(jump)
                }
                follow.rowFramesDidUpdate?()
                follow.renderProbe = renderProbe
                renderProbe?.isFollowing = { follow.isFollowing }
                renderProbe?.scrollToEdge = { edge in
                    follow.trace("probe anchor=\(edge)")
                    position.scrollTo(edge: edge)
                }
                onFollowStateChanged(follow.isFollowing)
                if let pendingJump {
                    applyJump(pendingJump)
                } else if follow.needsRemountScrollRestore {
                    follow.needsRemountScrollRestore = false
                    if follow.shouldFollowLayout {
                        // Position synchronously on panel remount so the scroll
                        // view never flashes minY = 0 while waiting for async catch-up.
                        position.scrollTo(id: bottomTarget, anchor: .bottom)
                    } else if let anchor = follow.savedReadingAnchor {
                        let viewportH = follow.lastViewportHeight ?? 0
                        let travel = anchor.rowHeightAtCapture - viewportH
                        if viewportH > 0, abs(travel) > 0.5 {
                            position.scrollTo(
                                id: anchor.rowID,
                                anchor: UnitPoint(x: 0, y: anchor.offsetFromRowTop / travel)
                            )
                        } else if let y = follow.savedDetachedOffsetY {
                            position.scrollTo(y: y)
                        } else {
                            position.scrollTo(id: anchor.rowID, anchor: .top)
                        }
                    } else if let y = follow.savedDetachedOffsetY {
                        position.scrollTo(y: y)
                    }
                } else if follow.shouldFollowLayout {
                    pendingMessageTarget = appendedMessageTarget
                    requestTarget(trigger: "appear", resetToTarget: true)
                }
            }
            .onDisappear {
                follow.onNearTop = nil
                follow.layoutChanged = nil
                follow.positionReadingAnchorRow = nil
                follow.releaseRealizedAnchorRow = nil
                follow.onContentVersionChanged = nil
                follow.onSendVersionChanged = nil
                follow.onPendingJumpChanged = nil
                follow.renderProbe = nil
                renderProbe?.isFollowing = nil
                renderProbe?.scrollToEdge = nil
            }
            .onScrollPhaseChange { _, phase, context in
                renderProbe?.noteScrollPhase(phase)
                if follow.isCollapseRestoreActive, !follow.isUserScrollInProgress, phase != .interacting {
                    return
                }
                let beginsUserScroll = (phase == .interacting || phase == .decelerating)
                    && !follow.isUserScrollInProgress
                follow.trace("phase=\(phase) clearAnchor=\(beginsUserScroll)")
                if beginsUserScroll {
                    follow.pendingTailRealizationID = nil
                    follow.clearPrependAnchor?()
                    follow.clearPendingCollapseRestore?()
                    pendingMessageTarget = nil
                    pendingEdgeCatchUp = false
                    followsMeasuredEdge = false
                    catchUpAtMeasuredEdge = false
                    position = ScrollPosition(idType: String.self)
                }
                let wasUserScrolling = follow.isUserScrollInProgress
                follow.phaseChanged(phase, geometry: CoordinatorChatScrollGeometry(context.geometry))
                // A lazy marker can retain its old position after traversing
                // rows. Resume at the measured edge when the gesture ends.
                if phase == .idle, wasUserScrolling, follow.shouldFollowLayout {
                    followsMeasuredEdge = true
                    requestTarget(trigger: "idle")
                }
            }
            .onChange(of: follow.isFollowing) { _, isFollowing in
                if !isFollowing {
                    pendingMessageTarget = nil
                    pendingEdgeCatchUp = false
                    followsMeasuredEdge = false
                    catchUpAtMeasuredEdge = false
                    position = ScrollPosition(idType: String.self)
                }
                onFollowStateChanged(isFollowing)
            }
            .onChange(of: contentVersion) { _, next in
                latestContentVersion = next
                if let pendingJump {
                    applyJump(pendingJump)
                    return
                }
                guard follow.shouldFollowLayout else { return }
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
        case let .entry(id, alignTop):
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
                    position.scrollTo(id: id, anchor: alignTop ? .top : .center)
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
            follow.onFollowCatchUpScroll?()
            renderProbe?.scrollCommands += 1
            if let messageTarget = pendingMessageTarget {
                // Realize an initial or completed reply before following the
                // marker outside its lazy run. Measured anchors stabilize the
                // run's height, but a marker-only initial scroll can still leave
                // lazy markdown unselectable during scrollback.
                pendingMessageTarget = nil
                follow.pendingTailRealizationID = messageTarget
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

    private func wakeLazyAnchorRow(_ rowID: String, anchor: UnitPoint?, offsetY: CGFloat) {
        guard !follow.isFollowing, pendingJump == nil else { return }
        if let anchor { position.scrollTo(id: rowID, anchor: anchor) }
        else { position.scrollTo(y: offsetY) }
    }
}
