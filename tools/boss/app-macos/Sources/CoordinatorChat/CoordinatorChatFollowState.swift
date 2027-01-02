import AppKit
import Observation
import os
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

/// Per-row observable visibility state driven by `NSScrollView` clip bounds so
/// off-screen mounted rows can disable Textual layout tracking, unmount nested
/// horizontal scroll containers, and freeze already-measured off-screen
/// markdown segments at their exact measured heights without registering
/// SwiftUI `.onScrollVisibilityChange` observers across the transcript.
@MainActor
@Observable
final class CoordinatorChatRowVisibilityBox {
    var isVisible: Bool
    var isNearViewport: Bool
    var hasActiveSelection = false
    var offscreenFreezeRevision: UInt64 = 0
    @ObservationIgnored var allowsOffscreenFreeze: Bool

    init(isVisible: Bool, isNearViewport: Bool, allowsOffscreenFreeze: Bool = false) {
        self.isVisible = isVisible
        self.isNearViewport = isNearViewport
        self.allowsOffscreenFreeze = allowsOffscreenFreeze
    }
}

/// Caches exact measured heights of parsed `CoordinatorChatMarkdownBlockView`
/// segments per proposed column width and Dynamic Type size so off-screen
/// mounted transcript rows can shed their ~1,000-node `StructuredText` /
/// `EnvironmentBox` subtrees while preserving sub-pixel identical layout height.
final class CoordinatorChatMarkdownSizeCache: Sendable {
    struct SegmentKey: Hashable, Sendable {
        let segmentSource: String
        let allowCodeBlockCopy: Bool
        let dynamicTypeSize: DynamicTypeSize
        let halfPointWidth: Int
    }

    struct BlockIdentity: Hashable, Sendable {
        let blockMarkdown: String
        let allowCodeBlockCopy: Bool
    }

    private struct Storage: Sendable {
        var segmentHeights: [SegmentKey: CGFloat] = [:]
        var passCountsByEntry: [String: [SegmentKey: Int]] = [:]
        var widthsByDocHalfWidth: [Int: [BlockIdentity: Int]] = [:]
        var latestHalfWidths: [BlockIdentity: Int] = [:]
        var frozenEntriesByDocHalfWidth: [Int: Set<String>] = [:]
        var pendingRetireEntryIDs: Set<String> = []
        var remeasuringEntryID: String? = nil
        var pendingWidthRemeasureQueue: [String] = []
        var pendingWidthRemeasureSet: Set<String> = []
        var documentHalfPointWidth: Int = 0
        var coordinatorColumnWidth: CGFloat? = nil
        var retireScheduled = false
        var onOffscreenMeasurementRecorded: (@MainActor @Sendable (Set<String>) -> Void)?
    }

    private let storage = OSAllocatedUnfairLock(initialState: Storage())

    static func halfPointWidth(_ width: CGFloat) -> Int {
        guard width.isFinite, width > 1, width < 1_000_000 else { return 0 }
        return Int((width * 2).rounded())
    }

    private static func hasAsyncOnscreenWidthReader(_ segmentSource: String) -> Bool {
        segmentSource.hasPrefix("c:")
            || segmentSource.contains("|")
            || segmentSource.contains("```")
            || segmentSource.contains("~~~")
            || segmentSource.contains("\n    ")
            || segmentSource.contains("\n\t")
    }

    var currentDocumentHalfPointWidth: Int {
        storage.withLock { $0.documentHalfPointWidth }
    }

    var coordinatorColumnWidth: CGFloat? {
        storage.withLock { $0.coordinatorColumnWidth }
    }

    func setOnOffscreenMeasurementRecorded(_ handler: (@MainActor @Sendable (Set<String>) -> Void)?) {
        storage.withLock { $0.onOffscreenMeasurementRecorded = handler }
    }

    func beginWidthTransition() -> Bool {
        false
    }

    func updateDocumentWidth(_ width: CGFloat) -> Bool {
        let next = Self.halfPointWidth(width)
        guard next > 2 else { return false }
        let colWidth: CGFloat? = width > 40 ? (width - 24) : nil
        return storage.withLock { state -> Bool in
            state.coordinatorColumnWidth = colWidth
            if state.documentHalfPointWidth == next {
                return false
            }
            let widthChanged = state.documentHalfPointWidth > 0 && state.documentHalfPointWidth != next
            state.documentHalfPointWidth = next
            if widthChanged {
                state.passCountsByEntry.removeAll()
                state.remeasuringEntryID = nil
                state.pendingWidthRemeasureQueue.removeAll()
                state.pendingWidthRemeasureSet.removeAll()
            }
            return widthChanged
        }
    }

    func noteEntryFrozen(_ entryID: String?, docHalfWidth: Int) {
        guard let entryID, !entryID.isEmpty, docHalfWidth > 0 else { return }
        storage.withLock { state in
            _ = state.frozenEntriesByDocHalfWidth[docHalfWidth, default: []].insert(entryID)
        }
    }

    func unmarkEntryFrozen(_ entryID: String) {
        guard !entryID.isEmpty else { return }
        let poppedNext = storage.withLock { state -> Bool in
            state.passCountsByEntry.removeValue(forKey: entryID)
            var popped = false
            if state.remeasuringEntryID == entryID {
                state.remeasuringEntryID = nil
                Self.popNextWidthRemeasureLocked(&state)
                popped = state.remeasuringEntryID != nil
            }
            state.pendingWidthRemeasureSet.remove(entryID)
            for key in Array(state.frozenEntriesByDocHalfWidth.keys) {
                state.frozenEntriesByDocHalfWidth[key]?.remove(entryID)
            }
            return popped
        }
        if poppedNext {
            scheduleOffscreenRetireIfNeeded()
        }
    }

    func isEntryFrozen(_ entryID: String, atDocHalfWidth docHalfWidth: Int) -> Bool {
        guard docHalfWidth > 0 else { return false }
        return storage.withLock { state in
            state.frozenEntriesByDocHalfWidth[docHalfWidth]?.contains(entryID) == true
        }
    }

    func recordSegment(
        entryID: String?,
        height: CGFloat,
        segmentSource: String,
        allSegmentSources: [String],
        spacing: CGFloat,
        blockMarkdown: String,
        allowCodeBlockCopy: Bool,
        dynamicTypeSize: DynamicTypeSize,
        proposedWidth: CGFloat,
        isOffscreen: Bool,
        hasSeededColumnWidth: Bool
    ) {
        guard height.isFinite, height >= 0 else { return }
        let halfWidth = Self.halfPointWidth(proposedWidth)
        guard halfWidth > 2 else { return }
        let isBlank = segmentSource.dropFirst(2).trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        guard height > 1 || isBlank else { return }

        let blockID = BlockIdentity(
            blockMarkdown: blockMarkdown,
            allowCodeBlockCopy: allowCodeBlockCopy
        )
        let segKey = SegmentKey(
            segmentSource: segmentSource,
            allowCodeBlockCopy: allowCodeBlockCopy,
            dynamicTypeSize: dynamicTypeSize,
            halfPointWidth: halfWidth
        )
        let needsSecondPass = Self.hasAsyncOnscreenWidthReader(segmentSource) && !hasSeededColumnWidth
        if needsSecondPass, (entryID == nil || entryID?.isEmpty == true) {
            return
        }
        let shouldRetire = storage.withLock { state -> Bool in
            state.latestHalfWidths[blockID] = halfWidth
            if state.documentHalfPointWidth > 0 {
                state.widthsByDocHalfWidth[state.documentHalfPointWidth, default: [:]][blockID] = halfWidth
            }
            if needsSecondPass, let entryID, !entryID.isEmpty {
                let pass = state.passCountsByEntry[entryID, default: [:]][segKey, default: 0] + 1
                state.passCountsByEntry[entryID, default: [:]][segKey] = pass
                guard pass >= 2 else { return false }
            }
            let previous = state.segmentHeights.updateValue(height, forKey: segKey)
            let changed = previous == nil || abs((previous ?? 0) - height) >= 0.5
            let allSegmentsReady = Self.totalHeightLocked(
                state: state,
                segmentSources: allSegmentSources,
                allowCodeBlockCopy: allowCodeBlockCopy,
                dynamicTypeSize: dynamicTypeSize,
                halfPointWidth: halfWidth,
                spacing: spacing
            ) != nil
            var queuedNext = false
            if allSegmentsReady, let entryID, !entryID.isEmpty, state.remeasuringEntryID == entryID {
                state.remeasuringEntryID = nil
                _ = state.pendingRetireEntryIDs.insert(entryID)
                queuedNext = true
                Self.popNextWidthRemeasureLocked(&state)
            }
            if isOffscreen, allSegmentsReady, let entryID, !entryID.isEmpty {
                let docHalfWidth = state.documentHalfPointWidth
                let alreadyFrozen = docHalfWidth > 0
                    && state.frozenEntriesByDocHalfWidth[docHalfWidth]?.contains(entryID) == true
                if changed || !alreadyFrozen {
                    _ = state.pendingRetireEntryIDs.insert(entryID)
                    return true
                }
            }
            return queuedNext
        }
        if shouldRetire {
            scheduleOffscreenRetireIfNeeded()
        }
    }

    private static func popNextWidthRemeasureLocked(_ state: inout Storage) {
        while state.remeasuringEntryID == nil, !state.pendingWidthRemeasureQueue.isEmpty {
            let candidate = state.pendingWidthRemeasureQueue.removeFirst()
            guard state.pendingWidthRemeasureSet.remove(candidate) != nil else { continue }
            state.remeasuringEntryID = candidate
            for key in Array(state.frozenEntriesByDocHalfWidth.keys) {
                state.frozenEntriesByDocHalfWidth[key]?.remove(candidate)
            }
            _ = state.pendingRetireEntryIDs.insert(candidate)
        }
    }

    func frozenBlockSize(
        entryID: String?,
        markdown: String,
        allowCodeBlockCopy: Bool,
        dynamicTypeSize: DynamicTypeSize,
        segmentSources: [String],
        spacing: CGFloat
    ) -> (docHalfWidth: Int, halfPointWidth: Int, height: CGFloat)? {
        guard !segmentSources.isEmpty else { return nil }
        let blockID = BlockIdentity(
            blockMarkdown: markdown,
            allowCodeBlockCopy: allowCodeBlockCopy
        )
        return storage.withLock { state in
            if let entryID, !entryID.isEmpty, state.remeasuringEntryID == entryID {
                return nil
            }
            let docHalfWidth = state.documentHalfPointWidth
            let resolvedHalfWidth = (docHalfWidth > 0 ? state.widthsByDocHalfWidth[docHalfWidth]?[blockID] : nil)
                ?? state.latestHalfWidths[blockID]
            guard let halfWidth = resolvedHalfWidth, halfWidth > 2 else { return nil }
            return Self.totalHeightLocked(
                state: state,
                segmentSources: segmentSources,
                allowCodeBlockCopy: allowCodeBlockCopy,
                dynamicTypeSize: dynamicTypeSize,
                halfPointWidth: halfWidth,
                spacing: spacing
            ).map { (docHalfWidth, halfWidth, $0) }
        }
    }

    func totalHeightAndAdoptWidth(
        blockMarkdown: String,
        segmentSources: [String],
        allowCodeBlockCopy: Bool,
        dynamicTypeSize: DynamicTypeSize,
        halfPointWidth: Int,
        spacing: CGFloat
    ) -> CGFloat? {
        let blockID = BlockIdentity(
            blockMarkdown: blockMarkdown,
            allowCodeBlockCopy: allowCodeBlockCopy
        )
        return storage.withLock { state in
            guard let total = Self.totalHeightLocked(
                state: state,
                segmentSources: segmentSources,
                allowCodeBlockCopy: allowCodeBlockCopy,
                dynamicTypeSize: dynamicTypeSize,
                halfPointWidth: halfPointWidth,
                spacing: spacing
            ) else { return nil }
            state.latestHalfWidths[blockID] = halfPointWidth
            if state.documentHalfPointWidth > 0 {
                state.widthsByDocHalfWidth[state.documentHalfPointWidth, default: [:]][blockID] = halfPointWidth
            }
            return total
        }
    }

    private static func totalHeightLocked(
        state: Storage,
        segmentSources: [String],
        allowCodeBlockCopy: Bool,
        dynamicTypeSize: DynamicTypeSize,
        halfPointWidth: Int,
        spacing: CGFloat
    ) -> CGFloat? {
        guard halfPointWidth > 2, !segmentSources.isEmpty else { return nil }
        var total: CGFloat = 0
        for source in segmentSources {
            let key = SegmentKey(
                segmentSource: source,
                allowCodeBlockCopy: allowCodeBlockCopy,
                dynamicTypeSize: dynamicTypeSize,
                halfPointWidth: halfPointWidth
            )
            guard let segHeight = state.segmentHeights[key] else { return nil }
            total += segHeight
        }
        total += spacing * CGFloat(max(0, segmentSources.count - 1))
        return total
    }

    func noteFrozenWidthMismatch(entryID: String?) {
        guard let entryID, !entryID.isEmpty else { return }
        let shouldSchedule = storage.withLock { state -> Bool in
            if state.remeasuringEntryID == entryID || state.pendingWidthRemeasureSet.contains(entryID) {
                return false
            }
            state.pendingWidthRemeasureQueue.append(entryID)
            state.pendingWidthRemeasureSet.insert(entryID)
            if state.remeasuringEntryID == nil {
                Self.popNextWidthRemeasureLocked(&state)
                return true
            }
            return false
        }
        if shouldSchedule {
            scheduleOffscreenRetireIfNeeded()
        }
    }

    func scheduleOffscreenRetireIfNeeded() {
        let shouldDispatch = storage.withLock { state -> Bool in
            guard !state.retireScheduled else { return false }
            state.retireScheduled = true
            return true
        }
        guard shouldDispatch else { return }
        DispatchQueue.main.async { [weak self] in
            guard let self else { return }
            let payload = self.storage.withLock { state -> ((@MainActor @Sendable (Set<String>) -> Void)?, Set<String>) in
                state.retireScheduled = false
                let ids = state.pendingRetireEntryIDs
                state.pendingRetireEntryIDs.removeAll()
                return (state.onOffscreenMeasurementRecorded, ids)
            }
            payload.0?(payload.1)
        }
    }

    func clear() {
        storage.withLock { state in
            state.segmentHeights.removeAll()
            state.passCountsByEntry.removeAll()
            state.widthsByDocHalfWidth.removeAll()
            state.latestHalfWidths.removeAll()
            state.frozenEntriesByDocHalfWidth.removeAll()
            state.pendingRetireEntryIDs.removeAll()
            state.remeasuringEntryID = nil
            state.pendingWidthRemeasureQueue.removeAll()
            state.pendingWidthRemeasureSet.removeAll()
            state.documentHalfPointWidth = 0
            state.coordinatorColumnWidth = nil
        }
    }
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
    @ObservationIgnored let nativeSegments = CoordinatorChatNativeRowGeometry()
    @ObservationIgnored weak var nativeDocumentView: NSView?
    @ObservationIgnored let markdownSizeCache = CoordinatorChatMarkdownSizeCache()
    @ObservationIgnored var prepareNativeDrawing: (@MainActor () -> Void)?
    @ObservationIgnored var isInViewOrLayoutPass: (@MainActor () -> Bool)?
    @ObservationIgnored var reconcileSettledFollow: (@MainActor () -> Bool)?
    @ObservationIgnored var nativeRowGeometryDidUpdate: (@MainActor (String) -> Void)?
    @ObservationIgnored var rowFrameDidReport: (@MainActor (String) -> Void)?
    @ObservationIgnored var userScrollDidEnd: (@MainActor () -> Void)?
    @ObservationIgnored var rowFramesDidUpdate: (@MainActor () -> Void)?
    @ObservationIgnored var pendingTailRealizationID: String?
    @ObservationIgnored var tailRowDidRealize: (@MainActor (String) -> Void)?
    @ObservationIgnored var cancelExplicitEntryJump: (@MainActor () -> Void)?
    @ObservationIgnored var releaseRealizedAnchorRow: (@MainActor () -> Void)?
    @ObservationIgnored var positionReadingAnchorRow: (@MainActor (String, UnitPoint?, CGFloat) -> Void)?
    @ObservationIgnored var onContentVersionChanged: (@MainActor (UInt64, String?, CoordinatorChatScrollJump?) -> Void)?
    @ObservationIgnored var onSendVersionChanged: (@MainActor (UInt64) -> Void)?
    @ObservationIgnored var onPendingJumpChanged: (@MainActor (CoordinatorChatScrollJump?) -> Void)?
    @ObservationIgnored var onFollowCatchUpScroll: (@MainActor () -> Void)?
    @ObservationIgnored var onPinToBottomRequested: (@MainActor () -> Void)?
    @ObservationIgnored var onScrollCaptureStateChanged: (@MainActor (UInt64, UInt64, String?, CoordinatorChatScrollJump?, Bool) -> Void)?
    @ObservationIgnored var lastViewportHeight: CGFloat?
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
    @ObservationIgnored private(set) var textTrackingEntryIDs: Set<String> = []
    @ObservationIgnored private var rowVisibilityBoxes: [String: CoordinatorChatRowVisibilityBox] = [:]
    @ObservationIgnored private var hasAttachedViewport = false
    @ObservationIgnored private var hasSyncedViewportVisibility = false
    @ObservationIgnored private var configuredMarkdownSizeCache = false
    @ObservationIgnored private var hasCompletedInitialFreezeSweep = false
    @ObservationIgnored private var staggeredFreezeScheduled = false
    @ObservationIgnored private var pendingFreezeEntryIDs: Set<String> = []
    @ObservationIgnored private var pendingLeaveNearEntryIDs: Set<String> = []
    @ObservationIgnored var isCollapseRestoreActive = false
    @ObservationIgnored var visibleAnchorResolver: (@MainActor (Set<String>) -> String?)?
    @ObservationIgnored private var storedRowFrames: [String: CGRect] = [:]
    @ObservationIgnored private var storedSegmentFrames: [String: CGRect] = [:]
    @ObservationIgnored private var preExpandPositions: [String: CoordinatorChatPreExpandPosition] = [:]

    var rowFrames: [String: CGRect] {
        guard let doc = nativeDocumentView, nativeRows.hasBeenUsed else {
            return storedRowFrames
        }
        if storedRowFrames.isEmpty {
            return nativeRows.frames(in: doc)
        }
        var merged = storedRowFrames
        for (id, frame) in nativeRows.frames(in: doc) {
            merged[id] = frame
        }
        return merged
    }

    var segmentFrames: [String: CGRect] {
        guard let doc = nativeDocumentView, nativeSegments.hasBeenUsed else {
            return storedSegmentFrames
        }
        if storedSegmentFrames.isEmpty {
            return nativeSegments.frames(in: doc)
        }
        var merged = storedSegmentFrames
        for (id, frame) in nativeSegments.frames(in: doc) {
            merged[id] = frame
        }
        return merged
    }

    func rowFrame(for id: String) -> CGRect? {
        if let doc = nativeDocumentView, nativeRows.hasBeenUsed,
           let frame = nativeRows.frame(id, in: doc)
        {
            return frame
        }
        return storedRowFrames[id]
    }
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
        storedRowFrames.removeAll()
        storedSegmentFrames.removeAll()
        visibleEntryIDs.removeAll()
        textTrackingEntryIDs.removeAll()
        rowVisibilityBoxes.removeAll()
        markdownSizeCache.clear()
        hasAttachedViewport = false
        hasSyncedViewportVisibility = false
        hasCompletedInitialFreezeSweep = false
        staggeredFreezeScheduled = false
        pendingFreezeEntryIDs.removeAll()
        pendingLeaveNearEntryIDs.removeAll()
        isCollapseRestoreActive = false
        lastViewportHeight = nil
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
        onPinToBottomRequested?()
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
        onPinToBottomRequested?()
    }

    func noteRowFrame(_ id: String, frame: CGRect?) {
        let shouldNotify = !isFollowing || !preExpandPositions.isEmpty
        if let frame {
            let previous = storedRowFrames.updateValue(frame, forKey: id)
            rowFrameDidReport?(id)
            if previous == nil, isFollowing {
                tailRowDidRealize?(id)
            }
            if shouldNotify, previous != frame {
                rowFramesDidUpdate?()
            }
        } else if storedRowFrames.removeValue(forKey: id) != nil, shouldNotify {
            rowFramesDidUpdate?()
        }
    }

    func noteSegmentFrame(_ id: String, frame: CGRect?) {
        let shouldNotify = !isFollowing || !preExpandPositions.isEmpty
        if let frame {
            let previous = storedSegmentFrames.updateValue(frame, forKey: id)
            if shouldNotify, previous != frame {
                rowFramesDidUpdate?()
            }
        } else if storedSegmentFrames.removeValue(forKey: id) != nil, shouldNotify {
            rowFramesDidUpdate?()
        }
    }

    func noteNativeRowSizeChanged(_ id: String) {
        nativeRows.bumpRevision()
        if isFollowing, let doc = nativeDocumentView, nativeRows.frame(id, in: doc) != nil {
            tailRowDidRealize?(id)
        }
        nativeRowGeometryDidUpdate?(id)
    }

    func noteNativeSegmentSizeChanged(_ id: String) {
        nativeSegments.bumpRevision()
        if !isFollowing || !preExpandPositions.isEmpty {
            rowFramesDidUpdate?()
        }
    }

    /// Records the viewport position before opening a collapsible message and
    /// pauses tail-follow so expanding does not jump past the revealed text.
    func willExpandMessage(_ entryID: String?, expansionKey: String? = nil) {
        if let entryID {
            let offset = currentScrollOffset?() ?? geometry?.offsetY ?? 0
            let rowOffset = rowFrame(for: entryID).map { $0.minY - offset }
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

    private func ensureMarkdownSizeCacheConfigured() {
        guard !configuredMarkdownSizeCache else { return }
        configuredMarkdownSizeCache = true
        markdownSizeCache.setOnOffscreenMeasurementRecorded { [weak self] entryIDs in
            self?.handleRecordedOffscreenMeasurements(entryIDs)
        }
    }

    private func handleRecordedOffscreenMeasurements(_ entryIDs: Set<String>) {
        pendingFreezeEntryIDs.formUnion(entryIDs)
        flushPendingFreezeEntryIDs()
    }

    func flushPendingFreezeEntryIDs() {
        guard !isCollapseRestoreActive else { return }
        let maxPerTurn = hasCompletedInitialFreezeSweep ? 2 : Int.max
        var applied = 0

        if !pendingLeaveNearEntryIDs.isEmpty {
            for id in Array(pendingLeaveNearEntryIDs) {
                guard applied < maxPerTurn else { break }
                pendingLeaveNearEntryIDs.remove(id)
                guard !textTrackingEntryIDs.contains(id),
                      let box = rowVisibilityBoxes[id],
                      box.allowsOffscreenFreeze,
                      box.isNearViewport,
                      !box.hasActiveSelection
                else { continue }
                box.isNearViewport = false
                applied += 1
            }
        }

        if !pendingFreezeEntryIDs.isEmpty {
            for id in Array(pendingFreezeEntryIDs) {
                guard applied < maxPerTurn else { break }
                pendingFreezeEntryIDs.remove(id)
                guard let box = rowVisibilityBoxes[id],
                      box.allowsOffscreenFreeze,
                      !box.isNearViewport,
                      !box.hasActiveSelection
                else { continue }
                box.offscreenFreezeRevision &+= 1
                applied += 1
            }
        }

        if !hasCompletedInitialFreezeSweep && applied > 0 && pendingFreezeEntryIDs.isEmpty && pendingLeaveNearEntryIDs.isEmpty {
            hasCompletedInitialFreezeSweep = true
        }
        if !pendingFreezeEntryIDs.isEmpty || !pendingLeaveNearEntryIDs.isEmpty {
            scheduleStaggeredFreezeFlushIfNeeded()
        }
    }

    private func scheduleStaggeredFreezeFlushIfNeeded() {
        guard !staggeredFreezeScheduled else { return }
        staggeredFreezeScheduled = true
        DispatchQueue.main.async { [weak self] in
            guard let self else { return }
            self.staggeredFreezeScheduled = false
            self.flushPendingFreezeEntryIDs()
        }
    }

    private func hasAnyActiveTranscriptSelection() -> Bool {
        guard let document = nativeDocumentView else { return false }
        return CoordinatorChatSelectionQuoteView
            .descendants(of: document, as: (any TextualSelectionHost).self)
            .contains { $0.selectedPlainText?.isEmpty == false }
    }

    func invalidateOffscreenFreezeForWidthChange() {
        _ = markdownSizeCache.beginWidthTransition()
    }

    func syncDocumentWidth(_ width: CGFloat, inLayoutPass _: Bool) {
        _ = markdownSizeCache.updateDocumentWidth(width)
    }

    func bumpOffscreenFreezeRevision(forceAllOffscreen: Bool = false) {
        guard forceAllOffscreen else {
            flushPendingFreezeEntryIDs()
            return
        }
        for (_, box) in rowVisibilityBoxes where box.allowsOffscreenFreeze && !box.isNearViewport && !box.hasActiveSelection {
            box.offscreenFreezeRevision &+= 1
        }
    }

    func noteViewportAttached(_ attached: Bool, document: NSView? = nil) {
        ensureMarkdownSizeCacheConfigured()
        hasAttachedViewport = attached
        nativeDocumentView = attached ? document : nil
        if let width = document?.frame.width, width > 1 {
            _ = markdownSizeCache.updateDocumentWidth(width)
        }
        if !attached {
            hasSyncedViewportVisibility = false
        }
    }

    func rowVisibilityBox(for id: String, allowsOffscreenFreeze: Bool = false) -> CoordinatorChatRowVisibilityBox {
        ensureMarkdownSizeCacheConfigured()
        if let existing = rowVisibilityBoxes[id] {
            existing.allowsOffscreenFreeze = allowsOffscreenFreeze
            return existing
        }
        let initialVisible = !hasAttachedViewport || visibleEntryIDs.contains(id)
        let initialNear = allowsOffscreenFreeze
            ? (!hasSyncedViewportVisibility || textTrackingEntryIDs.contains(id))
            : true
        let box = CoordinatorChatRowVisibilityBox(
            isVisible: initialVisible,
            isNearViewport: initialNear,
            allowsOffscreenFreeze: allowsOffscreenFreeze
        )
        rowVisibilityBoxes[id] = box
        return box
    }

    func updateViewportVisibility(
        visible: Set<String>,
        enteringTracking: Set<String>,
        stayingTracking: Set<String>
    ) {
        ensureMarkdownSizeCacheConfigured()
        hasAttachedViewport = true
        let previousVisible = visibleEntryIDs
        visibleEntryIDs = visible
        var nextNear = enteringTracking
        for id in textTrackingEntryIDs where stayingTracking.contains(id) {
            nextNear.insert(id)
        }
        let anySelection = hasAnyActiveTranscriptSelection()
        for (id, box) in rowVisibilityBoxes where box.allowsOffscreenFreeze {
            if box.hasActiveSelection != anySelection {
                if anySelection {
                    markdownSizeCache.unmarkEntryFrozen(id)
                }
                box.hasActiveSelection = anySelection
            }
        }
        if !hasSyncedViewportVisibility {
            hasSyncedViewportVisibility = true
            textTrackingEntryIDs = nextNear
            for (id, box) in rowVisibilityBoxes {
                let vis = visible.contains(id)
                if box.isVisible != vis {
                    box.isVisible = vis
                }
                if box.allowsOffscreenFreeze {
                    let near = nextNear.contains(id)
                    if near {
                        markdownSizeCache.unmarkEntryFrozen(id)
                    }
                    if box.isNearViewport != near {
                        box.isNearViewport = near
                    }
                }
            }
            return
        }
        if previousVisible != visible {
            for id in previousVisible.symmetricDifference(visible) {
                guard let box = rowVisibilityBoxes[id] else { continue }
                let vis = visible.contains(id)
                if box.isVisible != vis {
                    box.isVisible = vis
                }
            }
        }
        if nextNear != textTrackingEntryIDs {
            let changedNear = textTrackingEntryIDs.symmetricDifference(nextNear)
            textTrackingEntryIDs = nextNear
            var retiredThisTurn = 0
            let retireCap = hasCompletedInitialFreezeSweep ? 2 : Int.max
            for id in changedNear {
                guard let box = rowVisibilityBoxes[id], box.allowsOffscreenFreeze else { continue }
                let near = nextNear.contains(id)
                if near {
                    pendingLeaveNearEntryIDs.remove(id)
                    markdownSizeCache.unmarkEntryFrozen(id)
                    if !box.isNearViewport {
                        box.isNearViewport = true
                    }
                } else if box.isNearViewport {
                    if retiredThisTurn < retireCap {
                        box.isNearViewport = false
                        retiredThisTurn += 1
                    } else {
                        pendingLeaveNearEntryIDs.insert(id)
                    }
                }
            }
        }
        flushPendingFreezeEntryIDs()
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

    func clipBoundsChanged(_ next: CoordinatorChatScrollGeometry, inLayoutPass: Bool = false) {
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
            } else if !inLayoutPass,
                      abs(next.contentSize.width - baseline.contentSize.width) < 0.5,
                      abs(next.contentSize.height - baseline.contentSize.height) < 0.5,
                      next.offsetY < baseline.offsetY
            {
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
    private let rowVisibilityBoxLookup: @MainActor @Sendable (String, Bool) -> CoordinatorChatRowVisibilityBox?
    private let sizeCacheLookup: @MainActor @Sendable () -> CoordinatorChatMarkdownSizeCache?
    private let rowFrame: @MainActor @Sendable (String, CGRect?) -> Void
    private let segmentFrame: @MainActor @Sendable (String, CGRect?) -> Void
    private let nativeRow: @MainActor @Sendable (String, NSView, Bool) -> Void
    private let nativeRowSizeChanged: @MainActor @Sendable (String) -> Void
    private let nativeSegment: @MainActor @Sendable (String, NSView, Bool) -> Void
    private let nativeSegmentSizeChanged: @MainActor @Sendable (String) -> Void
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
        self.rowVisibilityBoxLookup = { [weak state] id, allowsOffscreenFreeze in
            state?.rowVisibilityBox(for: id, allowsOffscreenFreeze: allowsOffscreenFreeze)
        }
        self.sizeCacheLookup = { [weak state] in
            state?.markdownSizeCache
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
        self.nativeRowSizeChanged = { [weak state] id in
            state?.noteNativeRowSizeChanged(id)
        }
        self.nativeSegment = { [weak state] id, view, mounted in
            state?.nativeSegments.note(id, view: view, mounted: mounted)
        }
        self.nativeSegmentSizeChanged = { [weak state] id in
            state?.noteNativeSegmentSizeChanged(id)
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
    func rowVisibilityBox(for entryID: String, allowsOffscreenFreeze: Bool = false) -> CoordinatorChatRowVisibilityBox? {
        rowVisibilityBoxLookup(entryID, allowsOffscreenFreeze)
    }

    @MainActor
    var markdownSizeCache: CoordinatorChatMarkdownSizeCache? {
        sizeCacheLookup()
    }

    @MainActor
    var coordinatorColumnWidth: CGFloat? {
        sizeCacheLookup()?.coordinatorColumnWidth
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
    func noteNativeRowSizeChanged(_ entryID: String) {
        nativeRowSizeChanged(entryID)
    }

    @MainActor
    func noteNativeSegment(_ segmentID: String, view: NSView, mounted: Bool) {
        nativeSegment(segmentID, view, mounted)
    }

    @MainActor
    func noteNativeSegmentSizeChanged(_ segmentID: String) {
        nativeSegmentSizeChanged(segmentID)
    }

    @MainActor
    func prepareForDrawing() { prepareDrawing() }

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.id == rhs.id
    }
}

private struct CoordinatorChatOffscreenFreezeRevisionKey: EnvironmentKey {
    static let defaultValue: UInt64 = 0
}

private struct CoordinatorChatAllowOffscreenFreezeKey: EnvironmentKey {
    static let defaultValue = false
}

private struct CoordinatorChatFreezeEntryIDKey: EnvironmentKey {
    static let defaultValue: String? = nil
}

extension EnvironmentValues {
    var coordinatorChatOffscreenFreezeRevision: UInt64 {
        get { self[CoordinatorChatOffscreenFreezeRevisionKey.self] }
        set { self[CoordinatorChatOffscreenFreezeRevisionKey.self] = newValue }
    }

    var coordinatorChatAllowOffscreenFreeze: Bool {
        get { self[CoordinatorChatAllowOffscreenFreezeKey.self] }
        set { self[CoordinatorChatAllowOffscreenFreezeKey.self] = newValue }
    }

    var coordinatorChatFreezeEntryID: String? {
        get { self[CoordinatorChatFreezeEntryIDKey.self] }
        set { self[CoordinatorChatFreezeEntryIDKey.self] = newValue }
    }
}

/// Keeps a transcript row's text ready for selection only while on screen so
/// scrolling or tail-following does not resolve off-screen `Text.Layout`s, and
/// freezes oversized `.mounted` markdown blocks at their exact live height
/// once they leave the viewport buffer.
struct CoordinatorChatRowTextTracking: ViewModifier {
    @Environment(\.coordinatorChatRenderProbe) private var renderProbe
    @Environment(\.coordinatorChatTailFollowControl) private var control
    @State private var isVisible = false
    let entryID: String
    var allowsOffscreenFreeze = false

    @ViewBuilder
    func body(content: Content) -> some View {
        let tracked = content
            .textual.textSelectionTracksLayout(isVisible)
            .onScrollVisibilityChange(threshold: 0.0001) { note($0, "visible=\($0)") }
            .onDisappear { note(false, "disappeared") }
        if !allowsOffscreenFreeze {
            tracked
        } else {
            let box = control?.rowVisibilityBox(for: entryID, allowsOffscreenFreeze: true)
            let isNearViewport = box?.isNearViewport ?? true
            let hasActiveSelection = box?.hasActiveSelection ?? false
            let freezeRevision = box?.offscreenFreezeRevision ?? 0
            let viewportActive = isNearViewport || hasActiveSelection
            let allowFreeze = !isNearViewport && !hasActiveSelection
            tracked
                .environment(\.bossMarkdownViewportActive, viewportActive)
                .environment(\.coordinatorChatAllowOffscreenFreeze, allowFreeze)
                .environment(\.coordinatorChatOffscreenFreezeRevision, freezeRevision)
                .environment(\.coordinatorChatFreezeEntryID, entryID)
        }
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
