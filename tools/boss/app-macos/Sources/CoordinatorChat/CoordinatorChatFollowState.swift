import Observation
import SwiftUI

/// Keep scroll intent separate from distance to the bottom: streamed text,
/// lazy row measurement and composer resizing can all change that distance.
@MainActor
@Observable
final class CoordinatorChatFollowState {
    private(set) var isFollowing = true
    private(set) var isUserScrolling = false
    // Pixel offsets and lazy height estimates are input to the intent state
    // machine, not view state. Publishing each measurement from the panel's
    // @State used to invalidate its entire markdown environment on every
    // layout pass, feeding new measurements back into another render.
    @ObservationIgnored private var geometry: CoordinatorChatScrollGeometry?

    var shouldFollowLayout: Bool { isFollowing && !isUserScrolling }

    func pinToBottom() {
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
