import AppKit
import Observation
import SwiftUI
import Textual

/// Saved scroll state before expanding a collapsible message so closing it
/// returns the reader to where they were.
struct CoordinatorChatPreExpandPosition: Equatable, Sendable {
    let offsetY: CGFloat
    let rowViewportOffset: CGFloat?
    let wasFollowing: Bool
}

/// Saved unpinned reading anchor preserved across width reflows and panel
/// unmount/remount cycles (such as collapsing and expanding the Boss panel).
struct CoordinatorChatReadingAnchor: Equatable, Sendable {
    let rowID: String
    let offsetFromRowTop: CGFloat
    let rowMinYAtCapture: CGFloat
    let rowHeightAtCapture: CGFloat
    let docWidthAtCapture: CGFloat
    let enclosingSegmentID: String?
    let offsetFromSegmentTop: CGFloat?
    let segmentMinYAtCapture: CGFloat?
    let segmentHeightAtCapture: CGFloat?
}

/// Keep scroll intent separate from distance to the bottom: streamed text,
/// row measurement and composer resizing can all change that distance.
///
/// Baselines: `nonUserBaseline` is the last resting sample outside a user
/// gesture and is authoritative until a user phase starts (then it becomes
/// `geometry`). `geometry` is the previous sample during a gesture.
/// `liveScrollGeometry` is the newest unconfirmed sample seen before SwiftUI
/// delivers the phase, replayed once when the phase arrives.
@MainActor
@Observable
final class CoordinatorChatFollowState {
    static let bottomVisibilityFlag = "coordinator_chat_bottom_visibility"
    private(set) var pinVersion = 0
    private(set) var isFollowing = true
    private(set) var isBottomVisible = true
    @ObservationIgnored private(set) var repinnedFromUnpinned = false
    /// Distance from the top of the scroll document (`offsetY == 0`) within
    /// which an unpinned reader triggers top-of-scroll history pagination.
    static let topLoadThreshold: CGFloat = 200

    /// Synchronous user-scroll state used by the intent state machine and
    /// prepend anchoring so callbacks always reason about the current gesture.
    @ObservationIgnored private(set) var isUserScrollInProgress = false
    // Pixel offsets and estimated row heights only feed the intent state
    // machine. They are not observed, so a layout pass does not invalidate
    // views that read isFollowing.
    @ObservationIgnored var layoutChanged: (@MainActor () -> Void)?
    @ObservationIgnored var onNearTop: (@MainActor () -> Void)?
    @ObservationIgnored var clearPrependAnchor: (@MainActor () -> Void)?
    @ObservationIgnored var clearPendingCollapseRestore: (@MainActor () -> Void)?
    @ObservationIgnored var currentScrollOffset: (@MainActor () -> CGFloat?)?
    @ObservationIgnored var scheduleCollapseRestore: (@MainActor (String, CoordinatorChatPreExpandPosition) -> Void)?
    @ObservationIgnored let nativeRows = CoordinatorChatNativeRowGeometry()
    @ObservationIgnored var prepareNativeDrawing: (@MainActor () -> Void)?
    @ObservationIgnored var nativeRowGeometryDidUpdate: (@MainActor (String) -> Void)?
    @ObservationIgnored var rowFrameDidReport: (@MainActor (String) -> Void)?
    @ObservationIgnored var userScrollDidEnd: (@MainActor () -> Void)?
    @ObservationIgnored var rowFramesDidUpdate: (@MainActor () -> Void)?
    @ObservationIgnored var pendingTailRealizationID: String?
    @ObservationIgnored var tailRowDidRealize: (@MainActor (String) -> Void)?
    @ObservationIgnored var cancelExplicitEntryJump: (@MainActor () -> Void)?
    @ObservationIgnored var releaseRealizedAnchorRow: (@MainActor () -> Void)?
    @ObservationIgnored var positionReadingAnchorRow: (@MainActor (String, UnitPoint?, CGFloat) -> Void)?
    @ObservationIgnored weak var renderProbe: CoordinatorChatRenderProbe?
    @ObservationIgnored private var geometry: CoordinatorChatScrollGeometry?
    @ObservationIgnored private var nonUserBaseline: CoordinatorChatScrollGeometry?
    @ObservationIgnored private var liveScrollGeometry: CoordinatorChatScrollGeometry?
    @ObservationIgnored private var isNativeLiveScrolling = false
    @ObservationIgnored private var sawPrePhaseClipJump = false

    @ObservationIgnored private var catchUpScheduled = false
    @ObservationIgnored private var pendingScroll: (@MainActor () -> Void)?
    @ObservationIgnored private var explicitJumpScheduled = false
    @ObservationIgnored private var pendingExplicitJump: (@MainActor () -> Void)?
    @ObservationIgnored private(set) var visibleEntryIDs: Set<String> = []
    @ObservationIgnored var visibleAnchorResolver: (@MainActor (Set<String>) -> String?)?
    @ObservationIgnored private(set) var rowFrames: [String: CGRect] = [:]
    @ObservationIgnored private(set) var segmentFrames: [String: CGRect] = [:]
    @ObservationIgnored private var preExpandPositions: [String: CoordinatorChatPreExpandPosition] = [:]
    /// Preserved across `CoordinatorChatPanel` unmount/remount (e.g. panel collapse).
    @ObservationIgnored var needsRemountScrollRestore = false
    @ObservationIgnored var savedDetachedOffsetY: CGFloat?
    @ObservationIgnored var savedReadingAnchor: CoordinatorChatReadingAnchor?

    var shouldFollowLayout: Bool {
        isFollowing && !isUserScrollInProgress && !isNativeLiveScrolling
    }

    /// Visibility is a layout fact, not permission to move the viewport.
    /// In particular, a resize or a finished row shrinking can reveal the end
    /// while the reader still intends to stay put when more content arrives.
    func reconcileBottomVisibility(_ sample: CoordinatorChatScrollGeometry) {
        guard sample.containerSize.height > 0 else { return }
        let visible = sample.isAtBottom
        if isBottomVisible != visible { isBottomVisible = visible }
    }

    func trace(_ event: @autoclosure () -> String) {
        guard Self.traceEnabled else { return }
        let line = "CHAT_SCROLL \(event()) following=\(isFollowing) user=\(isUserScrollInProgress) native=\(isNativeLiveScrolling) offset=\(geometry?.offsetY ?? -1) bottom=\(geometry?.bottomOffset ?? -1)"
        Self.emitTrace(line)
    }

    static let traceEnabled = ProcessInfo.processInfo.environment["BOSS_CHAT_SCROLL_TRACE"] == "1"
    static func emitTrace(_ line: @autoclosure () -> String) {
        guard traceEnabled else { return }
        print(line())
    }

    /// AppKit can move the clip view before SwiftUI reports a wheel phase.
    var hasPendingPrePhaseScroll: Bool { sawPrePhaseClipJump }

    func resetForFixture() {
        pendingTailRealizationID = nil
        clearPrependAnchor?()
        clearPendingCollapseRestore?()
        pendingExplicitJump = nil
        pendingScroll = nil
        catchUpScheduled = false
        explicitJumpScheduled = false
        preExpandPositions.removeAll()
        needsRemountScrollRestore = false
        savedDetachedOffsetY = nil
        savedReadingAnchor = nil
        repinnedFromUnpinned = false
        isFollowing = true
        isBottomVisible = true
        isUserScrollInProgress = false
        isNativeLiveScrolling = false
        sawPrePhaseClipJump = false
        geometry = nil
        nonUserBaseline = nil
        liveScrollGeometry = nil
    }

    func pinToBottom() {
        trace("pinToBottom")
        clearPrependAnchor?()
        clearPendingCollapseRestore?()
        pendingExplicitJump = nil
        needsRemountScrollRestore = false
        savedDetachedOffsetY = nil
        savedReadingAnchor = nil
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

    func noteRowFrame(_ id: String, frame: CGRect?) {
        let shouldNotify = !isFollowing || !preExpandPositions.isEmpty
        if let frame {
            let previous = rowFrames.updateValue(frame, forKey: id)
            rowFrameDidReport?(id)
            if previous == nil, isFollowing {
                tailRowDidRealize?(id)
            }
            if shouldNotify, previous != frame {
                rowFramesDidUpdate?()
            }
        } else if rowFrames.removeValue(forKey: id) != nil, shouldNotify {
            rowFramesDidUpdate?()
        }
    }

    func noteSegmentFrame(_ id: String, frame: CGRect?) {
        let shouldNotify = !isFollowing || !preExpandPositions.isEmpty
        if let frame {
            let previous = segmentFrames.updateValue(frame, forKey: id)
            if shouldNotify, previous != frame {
                rowFramesDidUpdate?()
            }
        } else if segmentFrames.removeValue(forKey: id) != nil, shouldNotify {
            rowFramesDidUpdate?()
        }
    }

    /// Records the viewport position before opening a collapsible message and
    /// pauses tail-follow so expanding does not jump past the revealed text.
    func willExpandMessage(_ entryID: String?, expansionKey: String? = nil) {
        if let entryID {
            let offset = currentScrollOffset?() ?? geometry?.offsetY ?? 0
            let rowOffset = rowFrames[entryID].map { $0.minY - offset }
            preExpandPositions[expansionKey ?? entryID] = CoordinatorChatPreExpandPosition(
                offsetY: offset,
                rowViewportOffset: rowOffset,
                wasFollowing: isFollowing
            )
        }
        pauseFollowing()
    }

    /// Restores the saved viewport position when closing a previously opened message.
    func willCollapseMessage(_ entryID: String?, expansionKey: String? = nil) {
        guard let entryID, let saved = preExpandPositions.removeValue(forKey: expansionKey ?? entryID) else { return }
        scheduleCollapseRestore?(entryID, saved)
    }

    func resumeFollowingFromCollapseRestore() {
        savedDetachedOffsetY = nil
        savedReadingAnchor = nil
        setFollowing(true)
    }

    /// Each timeline item row reports whether it intersects the viewport.
    func noteRowVisibility(_ id: String, isVisible: Bool) {
        if isVisible {
            visibleEntryIDs.insert(id)
        } else {
            visibleEntryIDs.remove(id)
        }
    }

    func captureScrollSnapshot(fallbackEntryID: String? = nil) -> CoordinatorChatUnfilteredScrollSnapshot {
        let resolved = visibleAnchorResolver?(visibleEntryIDs) ?? fallbackEntryID
        return CoordinatorChatUnfilteredScrollSnapshot(
            wasFollowing: isFollowing,
            anchorEntryID: resolved
        )
    }

    /// Updates internal geometry baselines after programmatic scroll-offset
    /// compensation without altering follow intent.
    func noteProgrammaticAnchorAdjustment(_ next: CoordinatorChatScrollGeometry) {
        trace("programmaticAnchor \(next)")
        geometry = next
        nonUserBaseline = next
        liveScrollGeometry = nil
        sawPrePhaseClipJump = false
    }

    func setNativeLiveScrolling(_ active: Bool) {
        if active { pendingTailRealizationID = nil }
        let wasActive = isNativeLiveScrolling
        isNativeLiveScrolling = active
        if wasActive, !active, !isUserScrollInProgress {
            nonUserBaseline = geometry
            liveScrollGeometry = nil
            sawPrePhaseClipJump = false
        }
        // Growth that arrived during the gesture was dropped; catch up if the
        // user ended it still pinned.
        if wasActive, !active, shouldFollowLayout { layoutChanged?() }
    }

    /// Stops tail-following when the user takes an explicit reading action
    /// inside the transcript (such as expanding a collapsed message) so layout
    /// growth does not jump the viewport past the revealed text.
    func pauseFollowing() {
        trace("pauseFollowing")
        setFollowing(false)
    }

    func phaseChanged(_ phase: ScrollPhase, geometry next: CoordinatorChatScrollGeometry) {
        trace("phaseGeometry \(next)")
        // Sample the final movement before leaving a user-driven phase, and
        // preserve the pre-gesture resting baseline when entering one so
        // geometry and phase callbacks can arrive in either order.
        isNativeLiveScrolling = false
        sawPrePhaseClipJump = false
        let userScrolling = phase == .interacting || phase == .decelerating
        if userScrolling, !isUserScrollInProgress {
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
            notifyNearTopIfNeeded(next)
        }
    }

    func clipBoundsChanged(_ next: CoordinatorChatScrollGeometry) {
        trace("clip next=\(next.offsetY) bottom=\(next.bottomOffset)")
        defer { geometry = next }
        guard !isUserScrollInProgress else { return }
        guard let baseline = nonUserBaseline else {
            nonUserBaseline = next
            return
        }
        if isFollowing {
            if next.offsetY >= next.bottomOffset
                || (next.contentSize.height < baseline.contentSize.height && next.offsetY >= next.bottomOffset - 1)
                || !next.hasSameViewport(as: baseline)
                || next.offsetY >= baseline.offsetY
            {
                nonUserBaseline = next
                liveScrollGeometry = nil
                sawPrePhaseClipJump = false
            } else if next.offsetY < baseline.offsetY {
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
        trace("geometry next=\(next) previous=\(String(describing: geometry))")
        guard isUserScrollInProgress else {
            defer { geometry = next }
            // Preserve the resting baseline if a user scroll moves the clip
            // view upward before SwiftUI delivers its phase transition.
            if let baseline = nonUserBaseline {
                if isFollowing {
                    if next.offsetY >= next.bottomOffset
                        || !next.hasSameViewport(as: baseline)
                        || next.offsetY >= baseline.offsetY
                    {
                        nonUserBaseline = next
                        sawPrePhaseClipJump = false
                    }
                } else if !next.hasSameViewport(as: baseline)
                    || (liveScrollGeometry == nil && next.contentSize != baseline.contentSize) {
                    nonUserBaseline = next
                }
            } else {
                nonUserBaseline = next
            }
            return
        }
        let previous = geometry
        geometry = next
        guard let previous,
              previous.hasSameViewport(as: next),
              previous.offsetY != next.offsetY else { return }
        applyUserMovement(from: previous, to: next)
    }

    /// Single rule for a user-driven sample. A lazy
    /// height collapse only preserves intent that was already pinned; it never
    /// re-establishes it. Only upward movement that increases distance from
    /// the bottom unpins, even when contentSize changes in the same sample.
    private func applyUserMovement(
        from previous: CoordinatorChatScrollGeometry,
        to next: CoordinatorChatScrollGeometry
    ) {
        // Proximity alone is not intent. Layout can clamp an unpinned clip
        // view to the bottom during a gesture, and small upward wheel steps
        // can remain inside the bottom tolerance. Only downward movement to
        // the bottom resumes following, including concurrent growth; upward reading
        // movement below the old bottom releases it first.
        if next.isAtBottom,
           next.offsetY > previous.offsetY,
           (next.distanceFromBottom < previous.distanceFromBottom
               || next.offsetY >= previous.bottomOffset - 20) {
            setFollowing(true)
            return
        }
        if isFollowing,
           next.contentSize.height < previous.contentSize.height,
           next.distanceFromBottom < previous.distanceFromBottom,
           previous.offsetY >= next.bottomOffset - 20
        {
            sawPrePhaseClipJump = false
            return
        }
        if next.offsetY < previous.offsetY,
           next.distanceFromBottom > previous.distanceFromBottom,
           next.offsetY < previous.bottomOffset
        {
            setFollowing(false)
        }
        notifyNearTopIfNeeded(next)
    }

    private func notifyNearTopIfNeeded(_ sample: CoordinatorChatScrollGeometry) {
        guard !isFollowing,
              sample.bottomOffset > 0,
              sample.offsetY <= Self.topLoadThreshold
        else { return }
        trace("nearTop offset=\(sample.offsetY) bottom=\(sample.bottomOffset)")
        onNearTop?()
    }

    func nativeLiveScrolled(_ next: CoordinatorChatScrollGeometry) {
        trace("native next=\(next)")
        let reference = isUserScrollInProgress ? geometry : (liveScrollGeometry ?? nonUserBaseline ?? geometry)
        geometry = next
        if !isUserScrollInProgress { liveScrollGeometry = next }
        guard let previous = reference,
              previous.hasSameViewport(as: next),
              previous.offsetY != next.offsetY else { return }
        applyUserMovement(from: previous, to: next)
    }

    private func setFollowing(_ value: Bool) {
        guard isFollowing != value else { return }
        trace("following -> \(value)")
        if value {
            savedDetachedOffsetY = nil
            savedReadingAnchor = nil
        }
        renderProbe?.followStateUpdates += 1
        isFollowing = value
    }

    private func setUserScrolling(_ value: Bool) {
        guard isUserScrollInProgress != value else { return }
        trace("userScrolling -> \(value)")
        isUserScrollInProgress = value
        if !value { userScrollDidEnd?() }
    }

    /// Executes an explicit navigation jump (such as "Show in full chat",
    /// off-filter permission reveal, or restoring an unpinned anchor) without
    /// going through the tail-follow scheduler. Keeps `isFollowing` paused and
    /// calls `onApplied` only after `scroll` runs.
    func scheduleExplicitJump(
        scroll: @escaping @MainActor () -> Void,
        onApplied: @escaping @MainActor () -> Void = {}
    ) {
        pendingExplicitJump = {
            scroll()
            onApplied()
        }
        guard !explicitJumpScheduled else { return }
        explicitJumpScheduled = true
        DispatchQueue.main.async { [weak self] in
            self?.flushExplicitJump()
        }
    }

    private func flushExplicitJump() {
        explicitJumpScheduled = false
        guard let jump = pendingExplicitJump else { return }
        pendingExplicitJump = nil
        jump()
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
            // RunLoop.perform can execute before BeforeWaiting in the same
            // iteration. Use a late one-shot observer so SwiftUI's phase
            // transition can unpin first; if none arrives, commit then.
            sawPrePhaseClipJump = false
            let observer = CFRunLoopObserverCreateWithHandler(
                nil, CFRunLoopActivity.beforeWaiting.rawValue, false, Int.max
            ) { [weak self] _, _ in
                MainActor.assumeIsolated {
                    self?.flushScheduledCatchUp(allowPrePhaseYield: false)
                }
            }
            CFRunLoopAddObserver(CFRunLoopGetMain(), observer, .commonModes)
            return
        }
        catchUpScheduled = false
        let scroll = pendingScroll
        pendingScroll = nil
        guard shouldFollowLayout else { return }
        // The catch-up supersedes any pre-phase clip sample recorded before it
        // committed, so a later phase cannot replay it as a user movement.
        liveScrollGeometry = nil
        sawPrePhaseClipJump = false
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
        // SwiftUI includes the traditional scrollbar in containerSize.width;
        // AppKit's NSClipView excludes it. Alternating those samples must not
        // discard a wheel movement as a resize. Both report the same document
        // width, which is also the width that controls transcript reflow.
        abs(contentSize.width - other.contentSize.width) < 1
            && abs(containerSize.height - other.containerSize.height) < 1
            && abs(bottomInset - other.bottomInset) < 1
    }
}

/// Equatable handle injected into the environment so descendant rows can pause
/// tail-follow before expanding content without invalidating `.equatable()`
/// rows or subscribing to `CoordinatorChatFollowState` observation.
struct CoordinatorChatTailFollowControl: Equatable, Sendable {
    private let id: ObjectIdentifier
    private let pause: @MainActor @Sendable () -> Void
    private let willExpand: @MainActor @Sendable (String?, String?) -> Void
    private let willCollapse: @MainActor @Sendable (String?, String?) -> Void
    private let snapshot: @MainActor @Sendable () -> CoordinatorChatUnfilteredScrollSnapshot
    private let rowVisibility: @MainActor @Sendable (String, Bool) -> Void
    private let rowFrame: @MainActor @Sendable (String, CGRect?) -> Void
    private let segmentFrame: @MainActor @Sendable (String, CGRect?) -> Void
    private let nativeRow: @MainActor @Sendable (String, NSView, Bool) -> Void
    private let prepareDrawing: @MainActor @Sendable () -> Void

    @MainActor
    init(state: CoordinatorChatFollowState) {
        self.id = ObjectIdentifier(state)
        self.pause = { [weak state] in
            state?.pauseFollowing()
        }
        self.willExpand = { [weak state] entryID, key in
            state?.willExpandMessage(entryID, expansionKey: key)
        }
        self.willCollapse = { [weak state] entryID, key in
            state?.willCollapseMessage(entryID, expansionKey: key)
        }
        self.rowVisibility = { [weak state] id, isVisible in
            state?.noteRowVisibility(id, isVisible: isVisible)
        }
        self.rowFrame = { [weak state] id, frame in
            state?.noteRowFrame(id, frame: frame)
        }
        self.segmentFrame = { [weak state] id, frame in
            state?.noteSegmentFrame(id, frame: frame)
        }
        self.nativeRow = { [weak state] id, view, mounted in
            state?.nativeRows.note(id, view: view, mounted: mounted)
            state?.nativeRowGeometryDidUpdate?(id)
        }
        self.prepareDrawing = { [weak state] in state?.prepareNativeDrawing?() }
        self.snapshot = { [weak state] in
            state?.captureScrollSnapshot() ?? CoordinatorChatUnfilteredScrollSnapshot(wasFollowing: true, anchorEntryID: nil)
        }
    }

    @MainActor
    func pauseFollowing() {
        pause()
    }

    @MainActor
    func willExpandMessage(_ entryID: String?, expansionKey: String? = nil) {
        willExpand(entryID, expansionKey)
    }

    @MainActor
    func willCollapseMessage(_ entryID: String?, expansionKey: String? = nil) {
        willCollapse(entryID, expansionKey)
    }

    @MainActor
    func captureScrollSnapshot() -> CoordinatorChatUnfilteredScrollSnapshot {
        snapshot()
    }

    @MainActor
    func noteRowVisibility(_ entryID: String, isVisible: Bool) {
        rowVisibility(entryID, isVisible)
    }

    @MainActor
    func noteRowFrame(_ entryID: String, frame: CGRect?) {
        rowFrame(entryID, frame)
    }

    @MainActor
    func noteSegmentFrame(_ segmentID: String, frame: CGRect?) {
        segmentFrame(segmentID, frame)
    }

    @MainActor
    func noteNativeRow(_ entryID: String, view: NSView, mounted: Bool) {
        nativeRow(entryID, view, mounted)
    }

    @MainActor
    func prepareForDrawing() { prepareDrawing() }

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.id == rhs.id
    }
}

/// Reports a timeline row's viewport visibility, so entering a thread filter
/// can remember which row the reader was on. Scroll-target visibility cannot
/// do this: rows nested inside the transcript's stacks are not scroll targets.
struct CoordinatorChatRowVisibility: ViewModifier {
    @Environment(\.coordinatorChatTailFollowControl) private var control
    let entryID: String

    func body(content: Content) -> some View {
        content
            // A small threshold, so a row much taller than the viewport still
            // counts while the reader is inside it.
            .onScrollVisibilityChange(threshold: 0.01) { isVisible in
                control?.noteRowVisibility(entryID, isVisible: isVisible)
            }
            .onDisappear { control?.noteRowVisibility(entryID, isVisible: false) }
    }
}

/// Keeps a row's text ready for selection only while the row is on screen.
/// Every mounted row moves when the transcript follows its tail, and SwiftUI
/// resolves the text layout of each moved row that tracks it, which made one
/// streamed chunk cost more the longer the transcript was. A row that holds a
/// selection keeps tracking off screen.
struct CoordinatorChatRowTextTracking: ViewModifier {
    @Environment(\.coordinatorChatRenderProbe) private var renderProbe
    let entryID: String
    @State private var isVisible = false

    func body(content: Content) -> some View {
        content
            .textual.textSelectionTracksLayout(isVisible)
            // Any visible part counts, even of a row hundreds of screens tall.
            .onScrollVisibilityChange(threshold: 0.0001) { note($0, "visible=\($0)") }
            .onDisappear { note(false, "disappeared") }
    }

    private func note(_ visible: Bool, _ report: @autoclosure () -> String) {
        isVisible = visible
        renderProbe?.rowTextVisibility[entryID, default: []].append(report())
    }
}

private struct CoordinatorChatTailFollowControlKey: EnvironmentKey {
    static var defaultValue: CoordinatorChatTailFollowControl? { nil }
}

extension EnvironmentValues {
    var coordinatorChatTailFollowControl: CoordinatorChatTailFollowControl? {
        get { self[CoordinatorChatTailFollowControlKey.self] }
        set { self[CoordinatorChatTailFollowControlKey.self] = newValue }
    }
}
