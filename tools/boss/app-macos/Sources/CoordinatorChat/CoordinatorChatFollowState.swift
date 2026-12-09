import Observation
import SwiftUI

/// Keep scroll intent separate from distance to the bottom: streamed text,
/// row measurement and composer resizing can all change that distance.
@MainActor
@Observable
final class CoordinatorChatFollowState {
    private(set) var pinVersion = 0
    private(set) var isFollowing = true
    private(set) var isUserScrolling = false
    @ObservationIgnored private(set) var repinnedFromUnpinned = false
    // Pixel offsets and estimated row heights only feed the intent state
    // machine. They are not observed, so a layout pass does not invalidate
    // views that read isFollowing or isUserScrolling.
    @ObservationIgnored var layoutChanged: (@MainActor () -> Void)?
    @ObservationIgnored weak var renderProbe: CoordinatorChatRenderProbe?
    @ObservationIgnored private var geometry: CoordinatorChatScrollGeometry?
    @ObservationIgnored private var nonUserBaseline: CoordinatorChatScrollGeometry?
    @ObservationIgnored private var liveScrollGeometry: CoordinatorChatScrollGeometry?
    @ObservationIgnored private var isNativeLiveScrolling = false
    @ObservationIgnored private var sawPrePhaseClipJump = false

    @ObservationIgnored private var catchUpScheduled = false
    @ObservationIgnored private var pendingScroll: (@MainActor () -> Void)?

    var shouldFollowLayout: Bool {
        isFollowing && !isUserScrolling && !isNativeLiveScrolling
    }

    func pinToBottom() {
        repinnedFromUnpinned = !isFollowing
        pinVersion &+= 1
        setFollowing(true)
        setUserScrolling(false)
        isNativeLiveScrolling = false
        sawPrePhaseClipJump = false
        geometry = nil
        nonUserBaseline = nil
        liveScrollGeometry = nil
    }

    func setNativeLiveScrolling(_ active: Bool) {
        isNativeLiveScrolling = active
    }

    func phaseChanged(_ phase: ScrollPhase, geometry next: CoordinatorChatScrollGeometry) {
        // Sample the final movement before leaving a user-driven phase, and
        // preserve the pre-gesture resting baseline when entering one so
        // geometry and phase callbacks can arrive in either order.
        isNativeLiveScrolling = false
        sawPrePhaseClipJump = false
        let userScrolling = phase == .interacting || phase == .decelerating
        if userScrolling, !isUserScrolling {
            if let nonUserBaseline {
                geometry = nonUserBaseline
            }
            nonUserBaseline = nil
            setUserScrolling(true)
            if let live = liveScrollGeometry, live != geometry {
                liveScrollGeometry = nil
                geometryChanged(live)
            }
            liveScrollGeometry = nil
        }
        geometryChanged(next)
        setUserScrolling(userScrolling)
        if !userScrolling {
            nonUserBaseline = next
            liveScrollGeometry = nil
        }
    }

    func clipBoundsChanged(_ next: CoordinatorChatScrollGeometry) {
        defer { geometry = next }
        guard !isUserScrolling else { return }
        guard let baseline = nonUserBaseline else {
            nonUserBaseline = next
            return
        }
        if isFollowing {
            if next.isAtBottom
                || !next.hasSameViewport(as: baseline)
                || next.offsetY >= baseline.offsetY
            {
                nonUserBaseline = next
                liveScrollGeometry = nil
                sawPrePhaseClipJump = false
            } else if next.offsetY < baseline.offsetY - 20 {
                liveScrollGeometry = next
                sawPrePhaseClipJump = true
            }
        } else if !next.hasSameViewport(as: baseline) {
            nonUserBaseline = next
            liveScrollGeometry = nil
        } else if !(liveScrollGeometry?.isAtBottom == true && !next.isAtBottom) {
            liveScrollGeometry = next
        }
    }

    func geometryChanged(_ next: CoordinatorChatScrollGeometry) {
        defer { geometry = next }
        guard isUserScrolling else {
            // Preserve the resting baseline if a user scroll moves the clip
            // view upward before SwiftUI delivers its phase transition.
            if let baseline = nonUserBaseline {
                if isFollowing {
                    if next.isAtBottom
                        || !next.hasSameViewport(as: baseline)
                        || next.offsetY >= baseline.offsetY
                    {
                        nonUserBaseline = next
                        sawPrePhaseClipJump = false
                    }
                } else if !next.hasSameViewport(as: baseline) || liveScrollGeometry == nil {
                    nonUserBaseline = next
                }
            } else {
                nonUserBaseline = next
            }
            return
        }
        if next.isAtBottom {
            setFollowing(true)
            return
        }
        guard let previous = geometry,
              previous.hasSameViewport(as: next),
              previous.offsetY != next.offsetY else { return }
        if next.contentSize.height < previous.contentSize.height,
           next.distanceFromBottom < previous.distanceFromBottom,
           previous.offsetY >= next.bottomOffset - 20
        {
            setFollowing(true)
            return
        }
        // A layout change is never a request to stop following. Only upward
        // movement that increases distance from the bottom during a user
        // scroll can unpin, including momentum, even when lazy row measurement
        // updates contentSize in the same sample.
        if next.offsetY < previous.offsetY,
           next.distanceFromBottom > previous.distanceFromBottom,
           next.offsetY < previous.bottomOffset - 20
        {
            setFollowing(false)
        }
    }

    func nativeLiveScrolled(_ next: CoordinatorChatScrollGeometry) {
        let reference = isUserScrolling ? geometry : (nonUserBaseline ?? geometry)
        defer {
            geometry = next
            if !isUserScrolling { liveScrollGeometry = next }
        }
        if next.isAtBottom {
            sawPrePhaseClipJump = false
            setFollowing(true)
            return
        }
        guard let previous = reference,
              previous.hasSameViewport(as: next),
              previous.offsetY != next.offsetY else { return }
        if next.contentSize.height < previous.contentSize.height,
           next.distanceFromBottom < previous.distanceFromBottom,
           previous.offsetY >= next.bottomOffset - 20
        {
            sawPrePhaseClipJump = false
            setFollowing(true)
            return
        }
        if next.offsetY < previous.offsetY,
           next.distanceFromBottom > previous.distanceFromBottom,
           next.offsetY < previous.bottomOffset - 20
        {
            setFollowing(false)
        }
    }

    private func setFollowing(_ value: Bool) {
        guard isFollowing != value else { return }
        renderProbe?.followStateUpdates += 1
        isFollowing = value
    }

    private func setUserScrolling(_ value: Bool) {
        guard isUserScrolling != value else { return }
        renderProbe?.followStateUpdates += 1
        isUserScrolling = value
    }

    // Commit only the latest requested follow outside the view update, and
    // recheck user intent before applying it. Queue bookkeeping is unobserved.
    func scheduleCatchUpIfNeeded(scrollToBottom: @escaping @MainActor () -> Void) {
        guard shouldFollowLayout else { return }
        pendingScroll = scrollToBottom
        guard !catchUpScheduled else { return }
        catchUpScheduled = true
        DispatchQueue.main.async { [weak self] in
            self?.flushScheduledCatchUp(allowPrePhaseYield: true)
        }
    }

    private func flushScheduledCatchUp(allowPrePhaseYield: Bool) {
        if allowPrePhaseYield, sawPrePhaseClipJump {
            // Discrete wheel events move NSClipView bounds synchronously before
            // SwiftUI commits the interacting ScrollPhase at BeforeWaiting.
            // Defer to the next RunLoop block pass (after BeforeWaiting) so that
            // phase transition can unpin first; if none arrives, commit then.
            sawPrePhaseClipJump = false
            RunLoop.main.perform(inModes: [.common]) { [weak self] in
                MainActor.assumeIsolated {
                    self?.flushScheduledCatchUp(allowPrePhaseYield: false)
                }
            }
            return
        }
        catchUpScheduled = false
        let scroll = pendingScroll
        pendingScroll = nil
        guard shouldFollowLayout else { return }
        scroll?()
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

    var bottomOffset: CGFloat {
        max(0, contentSize.height + bottomInset - containerSize.height)
    }

    var distanceFromBottom: CGFloat {
        bottomOffset - offsetY
    }

    var isAtBottom: Bool {
        offsetY >= bottomOffset - 20
    }

    func hasSameViewport(as other: Self) -> Bool {
        abs(containerSize.width - other.containerSize.width) < 1
            && abs(containerSize.height - other.containerSize.height) < 1
            && abs(bottomInset - other.bottomInset) < 1
    }
}
