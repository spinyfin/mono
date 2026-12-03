import SwiftUI

/// Keep scroll intent separate from distance to the bottom: streamed text,
/// lazy row measurement and composer resizing can all change that distance.
final class CoordinatorChatFollowState: ObservableObject {
    @Published private(set) var isFollowing = true
    @Published private(set) var isUserScrolling = false
    // Offset samples arrive every frame and must not invalidate the transcript.
    private var geometry: CoordinatorChatScrollGeometry?

    private let metrics: CoordinatorChatScrollMetrics?

    init(metrics: CoordinatorChatScrollMetrics? = nil) {
        self.metrics = metrics
    }

    var shouldFollowLayout: Bool { isFollowing && !isUserScrolling }

    func pinToBottom() {
        setFollowing(true)
        setUserScrolling(false)
        geometry = nil
    }

    func phaseChanged(_ phase: ScrollPhase, geometry: CoordinatorChatScrollGeometry) {
        // Sample the final movement before leaving a user-driven phase. This
        // also handles geometry and phase callbacks arriving in either order.
        let userScrolling = phase == .interacting || phase == .decelerating
        if userScrolling { setUserScrolling(true) }
        geometryChanged(geometry)
        setUserScrolling(userScrolling)
    }

    func geometryChanged(_ next: CoordinatorChatScrollGeometry) {
        defer { geometry = next }
        guard isUserScrolling, let previous = geometry,
              previous.contentSize == next.contentSize,
              previous.containerSize == next.containerSize,
              previous.bottomInset == next.bottomInset,
              previous.offsetY != next.offsetY else { return }
        // A layout change is never a request to stop following. Only movement
        // during a user scroll can change the pin, including momentum.
        if next.isAtBottom {
            setFollowing(true)
        } else if next.offsetY < previous.offsetY {
            setFollowing(false)
        }
    }

    private func setFollowing(_ value: Bool) {
        guard isFollowing != value else { return }
        metrics?.stateUpdates += 1
        isFollowing = value
    }

    private func setUserScrolling(_ value: Bool) {
        guard isUserScrolling != value else { return }
        metrics?.stateUpdates += 1
        isUserScrolling = value
    }
}

struct CoordinatorChatScrollGeometry: Equatable {
    let offsetY: CGFloat
    let contentSize: CGSize
    let containerSize: CGSize
    let bottomInset: CGFloat

    init(_ geometry: ScrollGeometry) {
        offsetY = geometry.contentOffset.y
        contentSize = geometry.contentSize
        containerSize = geometry.containerSize
        bottomInset = geometry.contentInsets.bottom
    }

    init(offsetY: CGFloat, contentSize: CGSize, containerSize: CGSize, bottomInset: CGFloat = 0) {
        self.offsetY = offsetY
        self.contentSize = contentSize
        self.containerSize = containerSize
        self.bottomInset = bottomInset
    }

    var isAtBottom: Bool {
        offsetY + containerSize.height >= contentSize.height + bottomInset - 20
    }
}

/// Optional counters for hosted scrolling regressions; never observed by SwiftUI.
final class CoordinatorChatScrollMetrics {
    var bodyEvaluations = 0
    var geometryCallbacks = 0
    var stateUpdates = 0
    var scrollCommands = 0
}
