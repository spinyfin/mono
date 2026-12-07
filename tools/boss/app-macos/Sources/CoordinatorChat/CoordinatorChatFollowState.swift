import Observation
import SwiftUI

/// Keep scroll intent separate from distance to the bottom: streamed text,
/// lazy row measurement and composer resizing can all change that distance.
@MainActor
@Observable
final class CoordinatorChatFollowState {
    private(set) var pinVersion = 0
    private(set) var isFollowing = true
    private(set) var isUserScrolling = false
    // Pixel offsets and lazy height estimates only feed the intent state
    // machine. They are not observed, so a layout pass does not invalidate
    // views that read isFollowing or isUserScrolling.
    @ObservationIgnored var layoutChanged: (@MainActor () -> Void)?
    @ObservationIgnored private var geometry: CoordinatorChatScrollGeometry?

    @ObservationIgnored private var lastIsAtBottom = true
    @ObservationIgnored private var catchUpScheduled = false
    @ObservationIgnored private var forcePending = false
    @ObservationIgnored private var pendingScroll: (@MainActor () -> Void)?

    var shouldFollowLayout: Bool { isFollowing && !isUserScrolling }

    func pinToBottom() {
        pinVersion &+= 1
        isFollowing = true
        isUserScrolling = false
        geometry = nil
    }

    func phaseChanged(_ phase: ScrollPhase, geometry: CoordinatorChatScrollGeometry) {
        // Sample the final movement before leaving a user-driven phase. This
        // also handles geometry and phase callbacks arriving in either order.
        let userScrolling = phase == .interacting || phase == .decelerating
        if userScrolling { isUserScrolling = true }
        geometryChanged(geometry)
        isUserScrolling = userScrolling
    }

    func geometryChanged(_ next: CoordinatorChatScrollGeometry) {
        lastIsAtBottom = next.isAtBottom
        defer { geometry = next }
        guard isUserScrolling, let previous = geometry,
              previous.contentSize == next.contentSize,
              previous.containerSize == next.containerSize,
              previous.bottomInset == next.bottomInset,
              previous.offsetY != next.offsetY else { return }
        // A layout change is never a request to stop following. Only movement
        // during a user scroll can change the pin, including momentum.
        if next.isAtBottom {
            isFollowing = true
        } else if next.offsetY < previous.offsetY {
            isFollowing = false
        }
    }

    // Commit only the latest requested follow outside the view update, and
    // recheck user intent before applying it. Queue bookkeeping is unobserved.
    func scheduleCatchUpIfNeeded(force: Bool = false, scrollToBottom: @escaping @MainActor () -> Void) {
        guard shouldFollowLayout, force || !lastIsAtBottom else { return }
        if force || pendingScroll == nil { pendingScroll = scrollToBottom }
        forcePending = forcePending || force
        guard !catchUpScheduled else { return }
        catchUpScheduled = true
        DispatchQueue.main.async { [weak self] in
            guard let self else { return }
            self.catchUpScheduled = false
            let force = self.forcePending
            let scroll = self.pendingScroll
            self.forcePending = false
            self.pendingScroll = nil
            guard self.shouldFollowLayout, force || !self.lastIsAtBottom else { return }
            scroll?()
        }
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
        let bottomOffset = max(0, contentSize.height + bottomInset - containerSize.height)
        return abs(offsetY - bottomOffset) <= 20
    }
}
