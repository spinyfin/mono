import AppKit
import SwiftUI

/// Observe actual scroll dimensions, rather than feeding SwiftUI's intermediate
/// lazy-layout estimates back through its geometry change action.
///
/// Reconciles `NSClipView` offset once after layout has settled (and before
/// AppKit draws) rather than mutating clip bounds mid-layout, preserving
/// tail-follow, unpinned reading anchors, prepend compensation, and collapse
/// restoration without re-entering SwiftUI layout.
struct CoordinatorChatScrollLayoutCapture: NSViewRepresentable {
    let follow: CoordinatorChatFollowState
    var historyPrependVersion: UInt64 = 0
    var contentVersion: UInt64 = 0
    var tailTargetID: String? = nil
    var pendingEntryJump: CoordinatorChatScrollJump?
    var canJumpToEntry: ((String) -> Bool)? = nil
    var isSeekingEntry = false

    func makeCoordinator() -> Coordinator { Coordinator(follow: follow) }

    func makeNSView(context: Context) -> Marker {
        let view = Marker(frame: .zero)
        view.isHidden = true
        view.attach = { [weak coordinator = context.coordinator] scroll in
            coordinator?.attach(scroll)
        }
        return view
    }

    func updateNSView(_ view: Marker, context: Context) {
        context.coordinator.isUpdatingNSView = true
        defer { context.coordinator.isUpdatingNSView = false }
        context.coordinator.canJumpToEntry = canJumpToEntry
        context.coordinator.tailTargetID = tailTargetID
        context.coordinator.notePendingEntryJump(pendingEntryJump)
        context.coordinator.noteEntryJumpAvailability(canJumpToEntry, isSeeking: isSeekingEntry)
        context.coordinator.attach(view.enclosingScrollView)
        context.coordinator.noteContentVersion(contentVersion)
        context.coordinator.noteHistoryPrependVersion(historyPrependVersion)
    }

    static func dismantleNSView(_ view: Marker, coordinator: Coordinator) {
        view.attach = nil
        coordinator.attach(nil)
    }

    final class Marker: NSView {
        var attach: ((NSScrollView?) -> Void)?
        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            attach?(enclosingScrollView)
        }

        override func viewDidMoveToSuperview() {
            super.viewDidMoveToSuperview()
            attach?(enclosingScrollView)
        }
    }

    final class PreDrawTriggerView: NSView {
        var onWillDraw: (() -> Void)?

        override var isOpaque: Bool { false }

        override func hitTest(_ point: NSPoint) -> NSView? { nil }

        override func viewWillDraw() {
            super.viewWillDraw()
            onWillDraw?()
        }

        override func draw(_ dirtyRect: NSRect) {}
    }

    @MainActor
    final class Coordinator {
        private struct Layout: Equatable {
            let document: CGSize
            let viewport: CGSize
            let window: CGSize?
        }

        private let follow: CoordinatorChatFollowState
        private weak var scroll: NSScrollView?
        private weak var document: NSView?
        private weak var preDrawHost: (any CoordinatorChatPreDrawHost)?
        private var preDrawView: PreDrawTriggerView?
        var isUpdatingNSView = false
        private var observers: [NSObjectProtocol] = []
        private var committed: Layout?
        private var scheduled = false
        private var visibilityRefreshScheduled = false
        private var bottomVisibilityScheduled = false
        private var documentFrameChangedSinceCommit = false
        private var viewportFrameChangedSinceCommit = false
        private var needsSettledScrollReconcile = false
        private var needsPinnedFollowReconcile = false
        private var isNotifyingHostedFrameChange = false
        private var isLiveScrolling = false
        private var lastHistoryPrependVersion: UInt64 = 0
        private var lastContentVersion: UInt64 = 0
        private var lastKnownGeometry: CoordinatorChatScrollGeometry?
        private var lastObservedWindowSize: CGSize?
        private var lastObservedDocumentSize: CGSize?
        private var lastObservedViewportWidth: CGFloat?
        private var lastObservedHostWidth: CGFloat?
        private var anchorDistanceFromBottom: CGFloat?
        private var lastCompensatedDocHeight: CGFloat?
        private var keepPinnedAtBottomDuringPrepend = false
        private var isApplyingProgrammaticScroll = false
        private var isPreparingNativeDrawing = false
        private var prependSettleWorkItem: DispatchWorkItem?
        private let readingRange = CoordinatorChatReadingRange()
        private var anchorFrameObservers: [NSObjectProtocol] = []
        private var observedAnchorNodes: [ObjectIdentifier] = []
        private var readingAnchor: CoordinatorChatReadingAnchor? {
            didSet {
                if readingAnchor?.rowID != oldValue?.rowID { observeReadingAnchorGeometry() }
                if readingAnchor == nil { readingRange.clear() }
            }
        }
        private var pendingDetachedUnpinnedOffsetY: CGFloat?
        private var pendingCollapseRestore: (entryID: String, saved: CoordinatorChatPreExpandPosition, documentHeight: CGFloat, rowHeight: CGFloat?)?
        private struct VisibilityScanSignature: Equatable {
            let viewport: CGRect
            let documentSize: CGSize
            let nativeRevision: UInt64
            let tailTargetID: String?
            let shouldFollow: Bool
        }

        private struct PreparedDrawSignature: Equatable {
            let viewport: CGRect
            let documentSize: CGSize
            let nativeRevision: UInt64
            let contentVersion: UInt64
            let prependVersion: UInt64
            let isFollowing: Bool
            let hasCollapseRestore: Bool
        }

        private var lastVisibilitySignature: VisibilityScanSignature?
        private var lastPreparedDrawSignature: PreparedDrawSignature?
        private var lastPresentationTrace: String?
        var tailTargetID: String?
        var canJumpToEntry: ((String) -> Bool)?
        private(set) var hasPendingEntryJump = false
        private var explicitEntryTarget: (id: String, alignTop: Bool)?
        private var isSettlingExplicitEntryJump = false
        private var explicitJumpSettleWorkItem: DispatchWorkItem?
        private var isSettlingRemountAnchor = false
        private var remountAnchorRowReported = false
        // Row geometry can arrive before the marker finds its enclosing scroll view.
        private var reportedAnchorRowID: String?
        private var requestedRealizeRowID: String?

        private var isExplicitJumpActive: Bool {
            hasPendingEntryJump || isSettlingExplicitEntryJump
        }

        private var isInLayoutPass: Bool {
            AppIdleLayoutScope.chatLayoutDepth > 0 || isNotifyingHostedFrameChange
        }

        private func deferScrollReconcileUntilSettled() {
            needsSettledScrollReconcile = true
            preDrawView?.needsDisplay = true
            scheduleIfChanged()
        }

        private func scheduleVisibilityRefreshIfNeeded() {
            guard !visibilityRefreshScheduled else { return }
            visibilityRefreshScheduled = true
            DispatchQueue.main.async { [weak self] in
                guard let self else { return }
                self.visibilityRefreshScheduled = false
                if !self.isInLayoutPass {
                    self.refreshViewportRowVisibility()
                }
            }
        }

        private func cancelRemountAnchorSettle() {
            isSettlingRemountAnchor = false
            if requestedRealizeRowID != nil { follow.releaseRealizedAnchorRow?() }
            requestedRealizeRowID = nil
        }

        private func beginRemountAnchorSettle() {
            cancelRemountAnchorSettle()
            guard readingAnchor != nil || pendingDetachedUnpinnedOffsetY != nil else { return }
            isSettlingRemountAnchor = true
            remountAnchorRowReported = reportedAnchorRowID == readingAnchor?.rowID
        }

        /// Layout reports, rather than elapsed time, complete remount restoration.
        private func finishRemountIfReachable(_ rawTarget: CGFloat, maxOffset: CGFloat) {
            guard readingAnchor == nil || (remountAnchorRowReported && readingAnchor.map { frameForReadingAnchor($0.rowID) != nil } == true),
                  rawTarget <= maxOffset + 0.5 else { return }
            if let anchor = readingAnchor, let frame = frameForReadingAnchor(anchor.rowID),
               anchor.offsetFromRowTop > frame.height { return }
            cancelRemountAnchorSettle()
            pendingDetachedUnpinnedOffsetY = nil
            requestedRealizeRowID = nil
            if let geometry = currentGeometry { captureReadingAnchor(from: geometry) }
        }

        private func requestAnchorRow(_ anchor: CoordinatorChatReadingAnchor) {
            guard requestedRealizeRowID != anchor.rowID,
                  follow.positionReadingAnchorRow != nil,
                  let scroll, scroll.contentView.bounds.height > 0 else { return }
            requestedRealizeRowID = anchor.rowID
            // Align the saved point in the row with the same viewport point.
            // ScrollPosition uses the same unit anchor in both rectangles.
            let travel = anchor.rowHeightAtCapture - scroll.contentView.bounds.height
            let unitAnchor = abs(travel) > 0.5 ? UnitPoint(x: 0, y: anchor.offsetFromRowTop / travel) : nil
            // Equal-height rectangles cannot express an interior offset with a
            // shared unit anchor. Use the saved document point in that case.
            let offsetY = frameForReadingAnchor(anchor.rowID).map { $0.minY + anchor.offsetFromRowTop }
                ?? pendingDetachedUnpinnedOffsetY ?? (anchor.rowMinYAtCapture + anchor.offsetFromRowTop)
            follow.trace("layoutCapture realize row=\(anchor.rowID) anchor=\(String(describing: unitAnchor)) point=\(offsetY)")
            // Request realization from the layout event itself, at the saved
            // viewport point. Queuing this until another turn exposes an empty
            // lazy slot for a frame when width reflow evicts the anchor row.
            follow.positionReadingAnchorRow?(anchor.rowID, unitAnchor, offsetY)
        }

        func noteEntryJumpAvailability(_ contains: ((String) -> Bool)?, isSeeking: Bool) {
            if let target = explicitEntryTarget, let contains, !isSeeking, !contains(target.id) {
                cancelExplicitEntryJump()
            }
        }

        private func cancelExplicitEntryJump() {
            hasPendingEntryJump = false
            explicitJumpSettleWorkItem?.cancel()
            explicitJumpSettleWorkItem = nil
            isSettlingExplicitEntryJump = false
            explicitEntryTarget = nil
            if requestedRealizeRowID != nil { follow.releaseRealizedAnchorRow?() }
            requestedRealizeRowID = nil
            if !follow.isFollowing, let geometry = currentGeometry {
                captureReadingAnchor(from: geometry)
            }
        }

        func notePendingEntryJump(_ jump: CoordinatorChatScrollJump?) {
            let pending: Bool
            if case let .entry(id, alignTop) = jump {
                explicitEntryTarget = (id, alignTop)
                pending = true
            } else {
                pending = false
            }
            if pending {
                // An explicit jump (thread-filter restore, Show in full chat)
                // supersedes any earlier reading anchor.
                cancelRemountAnchorSettle()
                clearPendingCollapseRestore()
                explicitJumpSettleWorkItem?.cancel()
                explicitJumpSettleWorkItem = nil
                isSettlingExplicitEntryJump = true
                readingAnchor = nil
                requestedRealizeRowID = nil
                pendingDetachedUnpinnedOffsetY = nil
                follow.savedReadingAnchor = nil
                follow.savedDetachedOffsetY = nil
            } else if hasPendingEntryJump {
                explicitJumpSettleWorkItem?.cancel()
                let work = DispatchWorkItem { [weak self] in
                    MainActor.assumeIsolated {
                        guard let self else { return }
                        self.explicitJumpSettleWorkItem = nil
                        self.finishExplicitEntryJumpIfMeasured()
                    }
                }
                explicitJumpSettleWorkItem = work
                DispatchQueue.main.asyncAfter(deadline: .now() + 0.12, execute: work)
            }
            hasPendingEntryJump = pending
        }

        // ScrollPosition can consume a jump before lazy row measurements land.
        // Preserve navigation intent instead of adopting the estimated landing.
        private func finishExplicitEntryJumpIfMeasured() {
            guard isSettlingExplicitEntryJump, !hasPendingEntryJump,
                  explicitJumpSettleWorkItem == nil else { return }
            guard !follow.isFollowing else {
                cancelExplicitEntryJump()
                return
            }
            guard let target = explicitEntryTarget, let geometry = currentGeometry else { return }
            guard let frame = frameForReadingAnchor(target.id), frame.height > 0 else {
                if requestedRealizeRowID != target.id, follow.positionReadingAnchorRow != nil {
                    requestedRealizeRowID = target.id
                    follow.positionReadingAnchorRow?(target.id, target.alignTop ? .top : .center, geometry.offsetY)
                }
                return
            }
            let offset = target.alignTop ? frame.minY
                : frame.midY - geometry.containerSize.height / 2
            isSettlingExplicitEntryJump = false
            explicitEntryTarget = nil
            captureReadingAnchor(from: CoordinatorChatScrollGeometry(
                offsetY: offset, contentSize: geometry.contentSize,
                containerSize: geometry.containerSize, bottomInset: geometry.bottomInset
            ), preservingRowID: target.id)
            applyUnpinnedReadingAnchorIfNeeded()
        }

        init(follow: CoordinatorChatFollowState) {
            self.follow = follow
            follow.cancelExplicitEntryJump = { [weak self] in self?.cancelExplicitEntryJump() }
            follow.clearPrependAnchor = { [weak self] in
                self?.clearPrependAnchor()
            }
            follow.clearPendingCollapseRestore = { [weak self] in
                self?.clearPendingCollapseRestore()
            }
            follow.currentScrollOffset = { [weak self] in
                self?.scroll?.contentView.bounds.origin.y
            }
            follow.scheduleCollapseRestore = { [weak self] entryID, saved in
                self?.beginCollapseRestore(entryID: entryID, saved: saved)
            }
            follow.prepareNativeDrawing = { [weak self] in self?.prepareForDrawing() }
            follow.isInViewOrLayoutPass = { [weak self] in
                guard let self else { return false }
                return self.isUpdatingNSView || self.isInLayoutPass
            }
            follow.reconcileSettledFollow = { [weak self] in
                self?.reconcileSettledPinnedFollowFromCatchUp() ?? false
            }
            follow.nativeRowGeometryDidUpdate = { [weak self] rowID in
                guard let self else { return }
                if self.isInLayoutPass {
                    self.deferScrollReconcileUntilSettled()
                    return
                }
                self.scheduleVisibilityRefreshIfNeeded()
                self.finishExplicitEntryJumpIfMeasured()
                if self.pendingCollapseRestore?.entryID == rowID { self.applyPendingCollapseRestoreIfNeeded() }
                guard self.readingAnchor?.rowID == rowID else { return }
                self.observeReadingAnchorGeometry()
                self.applyUnpinnedReadingAnchorIfNeeded()
            }
            follow.rowFramesDidUpdate = { [weak self] in
                guard let self else { return }
                if self.isInLayoutPass {
                    self.deferScrollReconcileUntilSettled()
                    return
                }
                self.handleRowFramesUpdated()
            }
            follow.rowFrameDidReport = { [weak self] rowID in
                guard let self else { return }
                if rowID == self.readingAnchor?.rowID || rowID == self.follow.savedReadingAnchor?.rowID {
                    self.reportedAnchorRowID = rowID
                }
                if self.isSettlingRemountAnchor, self.readingAnchor?.rowID == rowID {
                    self.remountAnchorRowReported = true
                }
                if self.isInLayoutPass {
                    self.deferScrollReconcileUntilSettled()
                    return
                }
                self.finishExplicitEntryJumpIfMeasured()
                if self.pendingCollapseRestore?.entryID == rowID { self.applyPendingCollapseRestoreIfNeeded() }
                guard self.isSettlingRemountAnchor, self.readingAnchor?.rowID == rowID else { return }
                self.applyUnpinnedReadingAnchorIfNeeded()
            }
            follow.userScrollDidEnd = { [weak self] in
                guard let self else { return }
                self.scheduleVisibilityRefreshIfNeeded()
                guard !self.follow.isFollowing, let geometry = self.currentGeometry else { return }
                self.cancelRemountAnchorSettle()
                self.cancelExplicitEntryJump()
                self.pendingDetachedUnpinnedOffsetY = nil
                self.captureReadingAnchor(from: geometry)
            }
            follow.tailRowDidRealize = { [weak self] rowID in
                guard let self, self.follow.shouldFollowLayout else { return }
                let matchesPending = rowID == self.follow.pendingTailRealizationID
                guard matchesPending || rowID == self.tailTargetID else { return }
                self.needsPinnedFollowReconcile = true
                self.follow.layoutChanged?()
                self.deferScrollReconcileUntilSettled()
            }
            follow.onFollowCatchUpScroll = { [weak self] in
                guard let self else { return }
                self.needsPinnedFollowReconcile = true
                self.deferScrollReconcileUntilSettled()
            }
            follow.onPinToBottomRequested = { [weak self] in
                guard let self else { return }
                self.needsPinnedFollowReconcile = true
                self.deferScrollReconcileUntilSettled()
            }
            follow.onScrollCaptureStateChanged = { [weak self] contentVersion, prependVersion, tailTargetID, pendingJump, isSeeking in
                guard let self else { return }
                self.tailTargetID = tailTargetID
                self.notePendingEntryJump(pendingJump)
                self.noteEntryJumpAvailability(self.canJumpToEntry, isSeeking: isSeeking)
                let contentChanged = contentVersion != self.lastContentVersion
                self.noteContentVersion(contentVersion)
                self.noteHistoryPrependVersion(prependVersion)
                if contentChanged, self.follow.shouldFollowLayout {
                    self.needsPinnedFollowReconcile = true
                    self.deferScrollReconcileUntilSettled()
                }
            }
        }

        func noteContentVersion(_ version: UInt64) {
            guard version != lastContentVersion else { return }
            lastContentVersion = version
            follow.trace("layoutCapture contentVersion=\(version)")
            if follow.shouldFollowLayout {
                needsPinnedFollowReconcile = true
            }
            // A live tail append grows the document below the viewport; stop
            // compensating for an earlier top prepend so it cannot shift down.
            clearPrependAnchor()
        }

        func noteHistoryPrependVersion(_ version: UInt64) {
            guard version != lastHistoryPrependVersion else { return }
            lastHistoryPrependVersion = version
            if follow.isFollowing {
                if follow.shouldFollowLayout,
                   let baseline = lastKnownGeometry ?? currentGeometry,
                   baseline.contentSize.height > 0,
                   baseline.isAtBottom
                {
                    anchorDistanceFromBottom = nil
                    lastCompensatedDocHeight = nil
                    keepPinnedAtBottomDuringPrepend = true
                    follow.trace("layoutCapture prependVersion=\(version) keepPinnedAtBottom docHeight=\(baseline.contentSize.height)")
                    armPrependSettleTimer()
                    applyPinnedPrependCompensationIfNeeded()
                } else {
                    follow.trace("layoutCapture prependVersion=\(version) ignoredWhileFollowing")
                    clearPrependAnchor()
                }
                return
            }
            keepPinnedAtBottomDuringPrepend = false
            readingAnchor = nil
            requestedRealizeRowID = nil
            follow.savedReadingAnchor = nil
            if anchorDistanceFromBottom == nil {
                if let baseline = lastKnownGeometry ?? currentGeometry {
                    anchorDistanceFromBottom = max(0, baseline.contentSize.height - baseline.offsetY)
                    lastCompensatedDocHeight = baseline.contentSize.height
                }
            }
            follow.trace("layoutCapture prependVersion=\(version) anchorDistance=\(anchorDistanceFromBottom ?? -1)")
            armPrependSettleTimer()
            applyPrependAnchorIfNeeded()
        }

        func clearPrependAnchor() {
            let hadUnpinnedPrependAnchor = anchorDistanceFromBottom != nil
            keepPinnedAtBottomDuringPrepend = false
            anchorDistanceFromBottom = nil
            lastCompensatedDocHeight = nil
            prependSettleWorkItem?.cancel()
            prependSettleWorkItem = nil
            if hadUnpinnedPrependAnchor, !follow.isFollowing, !isExplicitJumpActive, let geometry = currentGeometry {
                captureReadingAnchor(from: geometry)
            }
        }

        private func armPrependSettleTimer() {
            prependSettleWorkItem?.cancel()
            let work = DispatchWorkItem { [weak self] in
                MainActor.assumeIsolated {
                    guard let self else { return }
                    self.clearPrependAnchor()
                    if !self.follow.isFollowing, let geometry = self.currentGeometry {
                        self.captureReadingAnchor(from: geometry)
                    }
                }
            }
            prependSettleWorkItem = work
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.35, execute: work)
        }

        private func clearPendingCollapseRestore() {
            let hadPending = pendingCollapseRestore != nil
            pendingCollapseRestore = nil
            if hadPending {
                DispatchQueue.main.async { [weak self] in
                    guard let self, self.pendingCollapseRestore == nil else { return }
                    self.follow.isCollapseRestoreActive = false
                    self.follow.flushPendingFreezeEntryIDs()
                }
            } else {
                follow.isCollapseRestoreActive = false
            }
        }

        private func beginCollapseRestore(entryID: String, saved: CoordinatorChatPreExpandPosition) {
            clearPendingCollapseRestore()
            follow.isCollapseRestoreActive = true
            // Clear any readingAnchor (and its temporary readingRange bottom
            // inset) captured while scrolled deep inside the expanded body so
            // maxOffset reflects the real collapsed document height.
            readingAnchor = nil
            follow.savedReadingAnchor = nil
            pendingCollapseRestore = (entryID, saved, document?.frame.height ?? 0, frameForReadingAnchor(entryID)?.height)
            deferScrollReconcileUntilSettled()
        }

        private func applyPendingCollapseRestoreIfNeeded() {
            guard let pending = pendingCollapseRestore,
                  let scroll,
                  let document,
                  document.isFlipped
            else { return }
            let docHeight = document.frame.height
            let viewportHeight = scroll.contentView.bounds.height
            guard docHeight > 0, viewportHeight > 0 else { return }

            if pending.saved.wasFollowing {
                readingAnchor = nil
                follow.savedReadingAnchor = nil
            }
            let maxOffset = max(0, docHeight + scroll.contentInsets.bottom - viewportHeight)
            let rowFrame = frameForReadingAnchor(pending.entryID)
            let rowChanged: Bool
            if let previousHeight = pending.rowHeight, let frame = rowFrame {
                rowChanged = abs(frame.height - previousHeight) >= 0.5
            } else {
                rowChanged = false
            }

            // If the collapsed row was virtualized out of the native view tree,
            // move toward the saved offset and ask SwiftUI to realize it so the
            // measured correction can run instead of leaving the restore stuck.
            if pending.rowHeight != nil, rowFrame == nil {
                guard docHeight != pending.documentHeight else { return }
                if pending.saved.wasFollowing {
                    clearPendingCollapseRestore()
                    scrollProgrammatically(to: maxOffset, updateReadingAnchor: false)
                    readingAnchor = nil
                    follow.resumeFollowingFromCollapseRestore()
                    needsPinnedFollowReconcile = true
                    follow.layoutChanged?()
                    return
                }
                let targetY = min(maxOffset, max(0, pending.saved.offsetY))
                // Move the clip view directly so LazyVStack realizes rows
                // around the saved offset without queuing a competing SwiftUI
                // ScrollPosition update that could overwrite the measured
                // rowViewportOffset correction after pending state clears.
                scrollProgrammatically(to: targetY, updateReadingAnchor: false)
                if pending.saved.rowViewportOffset == nil {
                    clearPendingCollapseRestore()
                    follow.releaseRealizedAnchorRow?()
                    if let geometry = currentGeometry {
                        captureReadingAnchor(from: geometry)
                    }
                }
                return
            }

            let documentChanged = abs(docHeight - pending.documentHeight) >= 0.5
            // Isolated always-mounted reports can shrink the document in the
            // same turn the native row frame is still the expanded height.
            // Waiting only for rowChanged then misses the only layout event.
            guard rowChanged || documentChanged else { return }
            let desiredY: CGFloat
            if pending.saved.wasFollowing {
                desiredY = maxOffset
            } else if let rowFrame,
                      let rowViewportOffset = pending.saved.rowViewportOffset
            {
                desiredY = min(maxOffset, max(0, rowFrame.minY - rowViewportOffset))
            } else {
                desiredY = min(maxOffset, max(0, pending.saved.offsetY))
            }

            clearPendingCollapseRestore()
            scrollProgrammatically(to: desiredY, updateReadingAnchor: false)
            if !pending.saved.wasFollowing {
                follow.releaseRealizedAnchorRow?()
                if let geometry = currentGeometry {
                    captureReadingAnchor(from: geometry, preservingRowID: pending.entryID)
                }
            }
            if pending.saved.wasFollowing {
                readingAnchor = nil
                follow.resumeFollowingFromCollapseRestore()
                needsPinnedFollowReconcile = true
                follow.layoutChanged?()
            }
        }

        private func scrollProgrammatically(to desiredY: CGFloat, updateReadingAnchor shouldUpdateAnchor: Bool) {
            guard let scroll else { return }
            let currentOrigin = scroll.contentView.bounds.origin
            if abs(desiredY - currentOrigin.y) >= 0.5 {
                if let probe = AppIdleMeasurement.active {
                    probe.work["chat_programmatic_scroll", default: 0] += 1
                    if AppIdleLayoutScope.chatLayoutDepth > 0 {
                        probe.work["chat_scroll_in_layout", default: 0] += 1
                    }
                }
                isApplyingProgrammaticScroll = true
                scroll.contentView.scroll(to: NSPoint(x: currentOrigin.x, y: desiredY))
                scroll.reflectScrolledClipView(scroll.contentView)
                if let adjusted = currentGeometry {
                    lastKnownGeometry = adjusted
                    follow.noteProgrammaticAnchorAdjustment(adjusted)
                    if shouldUpdateAnchor, !follow.isFollowing {
                        captureReadingAnchor(from: adjusted)
                    }
                }
                isApplyingProgrammaticScroll = false
                if !isPreparingNativeDrawing {
                    scheduleVisibilityRefreshIfNeeded()
                }
            } else if let current = currentGeometry {
                if anchorDistanceFromBottom == nil {
                    lastKnownGeometry = current
                }
                if shouldUpdateAnchor, !follow.isFollowing {
                    captureReadingAnchor(from: current)
                }
            }
        }

        private func applyPrependAnchorIfNeeded() {
            guard let targetDistance = anchorDistanceFromBottom,
                  !follow.isFollowing,
                  let scroll,
                  let document
            else { return }
            let docHeight = document.frame.height
            let viewportHeight = scroll.contentView.bounds.height
            let maxOffset = max(0, docHeight + scroll.contentInsets.bottom - viewportHeight)
            let currentOrigin = scroll.contentView.bounds.origin
            let desiredY: CGFloat
            if isLiveScrolling || follow.isUserScrollInProgress {
                let previousHeight = lastCompensatedDocHeight ?? docHeight
                let deltaHeight = docHeight - previousHeight
                desiredY = min(maxOffset, max(0, currentOrigin.y + deltaHeight))
            } else {
                desiredY = min(maxOffset, max(0, docHeight - targetDistance))
            }
            lastCompensatedDocHeight = docHeight
            if abs(desiredY - currentOrigin.y) >= 0.5 {
                follow.trace("layoutCapture prependScroll from=\(currentOrigin.y) to=\(desiredY) docHeight=\(docHeight) targetDistance=\(targetDistance)")
                isApplyingProgrammaticScroll = true
                scroll.contentView.scroll(to: NSPoint(x: currentOrigin.x, y: desiredY))
                scroll.reflectScrolledClipView(scroll.contentView)
                if let adjusted = currentGeometry {
                    lastKnownGeometry = adjusted
                    if isLiveScrolling || follow.isUserScrollInProgress {
                        anchorDistanceFromBottom = max(0, adjusted.contentSize.height - adjusted.offsetY)
                    }
                    follow.noteProgrammaticAnchorAdjustment(adjusted)
                }
                isApplyingProgrammaticScroll = false
            }
            armPrependSettleTimer()
        }

        private func applyPinnedPrependCompensationIfNeeded() {
            if follow.hasPendingPrePhaseScroll {
                clearPrependAnchor()
                return
            }
            guard keepPinnedAtBottomDuringPrepend,
                  follow.shouldFollowLayout,
                  let scroll,
                  let document
            else { return }
            let docHeight = document.frame.height
            let viewportHeight = scroll.contentView.bounds.height
            let maxOffset = max(0, docHeight + scroll.contentInsets.bottom - viewportHeight)
            let currentOrigin = scroll.contentView.bounds.origin
            if abs(maxOffset - currentOrigin.y) >= 0.5 {
                follow.trace("layoutCapture pinnedPrependScroll from=\(currentOrigin.y) to=\(maxOffset) docHeight=\(docHeight)")
                scrollProgrammatically(to: maxOffset, updateReadingAnchor: false)
            }
            armPrependSettleTimer()
        }

        private func hasRealizedTailRow(_ id: String) -> Bool {
            follow.rowFrame(for: id) != nil
        }

        private func refreshViewportRowVisibility(force: Bool = false) {
            guard !isInLayoutPass, let scroll, let document else { return }
            let viewport = scroll.contentView.bounds
            guard viewport.height > 0 else { return }
            follow.lastViewportHeight = viewport.height
            if document.frame.width > 1 {
                follow.syncDocumentWidth(document.frame.width, inLayoutPass: false)
            }
            let signature = VisibilityScanSignature(
                viewport: viewport,
                documentSize: document.frame.size,
                nativeRevision: follow.nativeRows.revision,
                tailTargetID: tailTargetID,
                shouldFollow: follow.shouldFollowLayout
            )
            if !force, signature == lastVisibilitySignature {
                return
            }
            lastVisibilitySignature = signature
            let frames = follow.rowFrames
            let enterMargin = max(240, viewport.height * 0.6)
            let exitMargin = max(720, viewport.height * 1.6)
            let enterRect = viewport.insetBy(dx: 0, dy: -enterMargin)
            let stayRect = viewport.insetBy(dx: 0, dy: -exitMargin)
            var visible: Set<String> = []
            var entering: Set<String> = []
            var staying: Set<String> = []
            for (id, frame) in frames where frame.height > 0 {
                if frame.maxY > stayRect.minY && frame.minY < stayRect.maxY {
                    staying.insert(id)
                    if frame.maxY > enterRect.minY && frame.minY < enterRect.maxY {
                        entering.insert(id)
                    }
                }
                let intersectionHeight = min(frame.maxY, viewport.maxY) - max(frame.minY, viewport.minY)
                let requiredHeight = min(max(1, frame.height * 0.01), viewport.height * 0.5)
                if intersectionHeight >= requiredHeight {
                    visible.insert(id)
                }
            }
            if follow.shouldFollowLayout, let tailTargetID {
                entering.insert(tailTargetID)
                staying.insert(tailTargetID)
            }
            follow.updateViewportVisibility(
                visible: visible,
                enteringTracking: entering,
                stayingTracking: staying
            )
        }

        /// Keeps a pinned flipped scroll view at its bottom edge once layout has
        /// settled (or right before AppKit draws) without mutating clip bounds
        /// mid-layout.
        private func applySettledPinnedFollowIfNeeded(reason: StaticString) {
            guard !isInLayoutPass else {
                deferScrollReconcileUntilSettled()
                return
            }
            guard needsPinnedFollowReconcile,
                  !follow.hasPendingPrePhaseScroll,
                  !isExplicitJumpActive,
                  pendingCollapseRestore == nil,
                  follow.shouldFollowLayout,
                  let scroll,
                  let document,
                  document.isFlipped
            else { return }
            if committed == nil, lastKnownGeometry == nil, let tailTargetID, !hasRealizedTailRow(tailTargetID) {
                let tentativeMax = max(
                    0,
                    document.frame.height + scroll.contentInsets.bottom - scroll.contentView.bounds.height
                )
                if tentativeMax < 1 {
                    return
                }
            }
            let docHeight = document.frame.height
            let viewportHeight = scroll.contentView.bounds.height
            guard docHeight > 0, viewportHeight > 0 else { return }
            let maxOffset = max(0, docHeight + scroll.contentInsets.bottom - viewportHeight)
            let currentOrigin = scroll.contentView.bounds.origin
            if abs(maxOffset - currentOrigin.y) >= 0.5 {
                follow.trace("layoutCapture settledFollow reason=\(reason) from=\(currentOrigin.y) to=\(maxOffset) docHeight=\(docHeight)")
                scrollProgrammatically(to: maxOffset, updateReadingAnchor: false)
            }
            if abs(maxOffset - scroll.contentView.bounds.origin.y) < 0.5 {
                needsPinnedFollowReconcile = false
            }
        }

        private var isPinnedTailSettled: Bool {
            guard !isInLayoutPass,
                  !follow.hasPendingPrePhaseScroll,
                  !isExplicitJumpActive,
                  pendingCollapseRestore == nil,
                  follow.shouldFollowLayout,
                  let scroll,
                  let document,
                  document.isFlipped
            else { return false }
            if let tailTargetID, !hasRealizedTailRow(tailTargetID) {
                return false
            }
            let docHeight = document.frame.height
            let viewportHeight = scroll.contentView.bounds.height
            guard docHeight > 0, viewportHeight > 0 else { return false }
            let maxOffset = max(0, docHeight + scroll.contentInsets.bottom - viewportHeight)
            return abs(maxOffset - scroll.contentView.bounds.origin.y) < 0.5
        }

        private func reconcileSettledPinnedFollowFromCatchUp() -> Bool {
            guard !isInLayoutPass else {
                deferScrollReconcileUntilSettled()
                return false
            }
            applySettledPinnedFollowIfNeeded(reason: "catchUp")
            return isPinnedTailSettled
        }

        private func reconcileSettledScrollPosition(reason: StaticString) {
            guard !isInLayoutPass else {
                deferScrollReconcileUntilSettled()
                return
            }
            if pendingCollapseRestore != nil {
                applyPendingCollapseRestoreIfNeeded()
            } else if keepPinnedAtBottomDuringPrepend {
                if !follow.shouldFollowLayout {
                    clearPrependAnchor()
                } else {
                    applyPinnedPrependCompensationIfNeeded()
                }
            } else if anchorDistanceFromBottom != nil {
                if follow.isFollowing {
                    clearPrependAnchor()
                    cancelRemountAnchorSettle()
                    applySettledPinnedFollowIfNeeded(reason: reason)
                } else {
                    applyPrependAnchorIfNeeded()
                }
            } else if follow.isFollowing {
                cancelRemountAnchorSettle()
                readingAnchor = nil
                applySettledPinnedFollowIfNeeded(reason: reason)
            } else {
                self.observeReadingAnchorGeometry()
                applyUnpinnedReadingAnchorIfNeeded()
            }
        }

        private func clearAnchorFrameObservers() {
            anchorFrameObservers.forEach(NotificationCenter.default.removeObserver)
            anchorFrameObservers.removeAll()
            observedAnchorNodes.removeAll()
        }

        /// Watch only the anchored row's native ancestor chain. Placement can
        /// change after SwiftUI's geometry action and even after viewWillDraw.
        private func observeReadingAnchorGeometry() {
            var nodes: [NSView] = []
            if let rowID = readingAnchor?.rowID, let document,
               let view = follow.nativeRows.view(rowID), view.isDescendant(of: document) {
                var node: NSView? = view
                while let current = node, current !== document {
                    nodes.append(current)
                    node = current.superview
                }
            }
            let identities = nodes.map(ObjectIdentifier.init)
            guard identities != observedAnchorNodes else { return }
            clearAnchorFrameObservers()
            observedAnchorNodes = identities
            for node in nodes {
                node.postsFrameChangedNotifications = true
                node.postsBoundsChangedNotifications = true
                for notification in [NSView.frameDidChangeNotification, NSView.boundsDidChangeNotification] {
                    anchorFrameObservers.append(NotificationCenter.default.addObserver(
                        forName: notification, object: node, queue: .main
                    ) { [weak self] _ in
                        MainActor.assumeIsolated {
                            guard let self else { return }
                            if self.isInLayoutPass {
                                self.deferScrollReconcileUntilSettled()
                            } else {
                                self.applyUnpinnedReadingAnchorIfNeeded()
                            }
                        }
                    })
                }
            }
        }

        private func readingOffset(_ anchor: CoordinatorChatReadingAnchor, in frame: CGRect) -> CGFloat {
            let width = document?.frame.width ?? anchor.docWidthAtCapture
            if abs(width - anchor.docWidthAtCapture) >= 1,
               anchor.offsetFromRowTop > 0, anchor.rowHeightAtCapture > 1 {
                return min(1, max(0, anchor.offsetFromRowTop / anchor.rowHeightAtCapture)) * frame.height
            }
            return anchor.offsetFromRowTop
        }

        private var readingAnchorIsAligned: Bool {
            guard let anchor = readingAnchor, let frame = frameForReadingAnchor(anchor.rowID),
                  let scroll, let document else { return false }
            let target = frame.minY + readingOffset(anchor, in: frame)
            let maxOffset = max(0, document.frame.height + scroll.contentInsets.bottom - scroll.contentView.bounds.height)
            return target >= -0.5 && target <= maxOffset + 0.5
                && abs(scroll.contentView.bounds.minY - target) < 0.5
        }

        private func frameForReadingAnchor(_ id: String) -> CGRect? {
            if let document, follow.nativeRows.hasBeenUsed {
                return follow.nativeRows.frame(id, in: document)
            }
            return follow.rowFrame(for: id)
        }

        /// Reconciles scroll offset once immediately after `AppIdleHostingView.layout()`
        /// completes (`AppIdleLayoutScope.chatLayoutDepth == 0`), keeping all clip-view
        /// scrolling out of `super.layout()` while ensuring no un-reconciled frame can
        /// be observed or drawn after layout settles.
        private func reconcileAfterHostLayout() {
            guard !isInLayoutPass,
                  !isPreparingNativeDrawing,
                  !readingRange.isAdjusting,
                  !follow.isUserScrollInProgress,
                  !isLiveScrolling,
                  !isExplicitJumpActive
            else { return }
            let needsWork = needsSettledScrollReconcile
                || needsPinnedFollowReconcile
                || pendingCollapseRestore != nil
                || keepPinnedAtBottomDuringPrepend
                || anchorDistanceFromBottom != nil
                || (!follow.isFollowing && (readingAnchor != nil || pendingDetachedUnpinnedOffsetY != nil))
            guard needsWork else { return }
            needsSettledScrollReconcile = false
            if !follow.isFollowing, let anchor = readingAnchor, frameForReadingAnchor(anchor.rowID) != nil {
                remountAnchorRowReported = true
            }
            reconcileSettledScrollPosition(reason: "afterHostLayout")
            scheduleVisibilityRefreshIfNeeded()
        }

        /// Reconcile actual row placement after layout settles and before AppKit
        /// draws it. Never runs while inside `layout()`.
        private func prepareForDrawing() {
            guard !isInLayoutPass else {
                deferScrollReconcileUntilSettled()
                return
            }
            if let scroll, let document {
                let sig = PreparedDrawSignature(
                    viewport: scroll.contentView.bounds,
                    documentSize: document.frame.size,
                    nativeRevision: follow.nativeRows.revision,
                    contentVersion: lastContentVersion,
                    prependVersion: lastHistoryPrependVersion,
                    isFollowing: follow.isFollowing,
                    hasCollapseRestore: pendingCollapseRestore != nil
                )
                if sig == lastPreparedDrawSignature && !isSettlingExplicitEntryJump && !needsSettledScrollReconcile && !needsPinnedFollowReconcile {
                    return
                }
                lastPreparedDrawSignature = sig
            }
            needsSettledScrollReconcile = false
            finishExplicitEntryJumpIfMeasured()
            defer {
                if CoordinatorChatFollowState.traceEnabled, let geometry = currentGeometry {
                    let frame = readingAnchor.flatMap { frameForReadingAnchor($0.rowID) }
                    let sample = "present offset=\(geometry.offsetY) docH=\(geometry.contentSize.height) viewportH=\(geometry.containerSize.height) row=\(readingAnchor?.rowID ?? "nil") rowY=\(frame?.minY ?? -1) rowH=\(frame?.height ?? -1) remount=\(isSettlingRemountAnchor) following=\(follow.shouldFollowLayout)"
                    if sample != lastPresentationTrace {
                        lastPresentationTrace = sample
                        follow.trace(sample)
                    }
                }
            }
            guard !isPreparingNativeDrawing, !readingRange.isAdjusting,
                  !follow.isUserScrollInProgress, !isLiveScrolling,
                  !isExplicitJumpActive else { return }
            isPreparingNativeDrawing = true
            defer { isPreparingNativeDrawing = false }
            if !follow.isFollowing, let anchor = readingAnchor, frameForReadingAnchor(anchor.rowID) != nil {
                remountAnchorRowReported = true
            }
            reconcileSettledScrollPosition(reason: "prepareForDrawing")
            refreshViewportRowVisibility()
            if !follow.isFollowing, anchorDistanceFromBottom == nil, pendingCollapseRestore == nil,
               !isSettlingRemountAnchor, pendingDetachedUnpinnedOffsetY == nil,
               requestedRealizeRowID == nil, let geometry = currentGeometry,
               readingAnchor == nil || (readingAnchorIsAligned && readingAnchor.map({ abs($0.docWidthAtCapture - geometry.contentSize.width) >= 1 }) == true) {
                captureReadingAnchor(from: geometry, preservingRowID: readingAnchor?.rowID)
            }
            if let scroll, let document {
                lastPreparedDrawSignature = PreparedDrawSignature(
                    viewport: scroll.contentView.bounds,
                    documentSize: document.frame.size,
                    nativeRevision: follow.nativeRows.revision,
                    contentVersion: lastContentVersion,
                    prependVersion: lastHistoryPrependVersion,
                    isFollowing: follow.isFollowing,
                    hasCollapseRestore: pendingCollapseRestore != nil
                )
            }
        }

        private func captureReadingAnchor(from geometry: CoordinatorChatScrollGeometry, preservingRowID: String? = nil) {
            guard !follow.isFollowing else {
                readingAnchor = nil
                follow.savedReadingAnchor = nil
                return
            }
            let frames: [String: CGRect]
            if let document, follow.nativeRows.hasBeenUsed {
                frames = follow.nativeRows.frames(in: document)
            } else {
                frames = follow.rowFrames
            }
            guard !frames.isEmpty, geometry.containerSize.height > 0 else { return }
            let viewportMinY = geometry.offsetY
            let viewportMaxY = geometry.offsetY + geometry.containerSize.height

            // Choose the topmost visible transcript row intersecting the viewport.
            var bestID: String?
            var bestFrame: CGRect?
            for (id, frame) in frames {
                if let preservingRowID, id != preservingRowID { continue }
                guard frame.height > 0,
                      frame.maxY > viewportMinY + 2,
                      frame.minY < viewportMaxY - 1
                else { continue }
                if let currentBest = bestFrame {
                    if frame.minY < currentBest.minY {
                        bestID = id
                        bestFrame = frame
                    }
                } else {
                    bestID = id
                    bestFrame = frame
                }
            }
            guard let rowID = bestID, let frame = bestFrame else { return }
            let enclosingSegment = follow.segmentFrames.first { _, segFrame in
                segFrame.height > 0 && frame.minY >= segFrame.minY - 1 && frame.maxY <= segFrame.maxY + 1
            }
            let anchor = CoordinatorChatReadingAnchor(
                rowID: rowID,
                offsetFromRowTop: viewportMinY - frame.minY,
                rowMinYAtCapture: frame.minY,
                rowHeightAtCapture: frame.height,
                docWidthAtCapture: geometry.contentSize.width,
                enclosingSegmentID: enclosingSegment?.key,
                offsetFromSegmentTop: enclosingSegment.map { viewportMinY - $0.value.minY },
                segmentMinYAtCapture: enclosingSegment?.value.minY,
                segmentHeightAtCapture: enclosingSegment?.value.height
            )
            readingAnchor = anchor
            follow.trace("layoutCapture capture row=\(rowID) rowY=\(frame.minY) rowH=\(frame.height) offset=\(anchor.offsetFromRowTop) docW=\(geometry.contentSize.width)")
            requestedRealizeRowID = nil
            follow.savedReadingAnchor = anchor
            follow.savedDetachedOffsetY = viewportMinY
            readingRange.ensureReachable(viewportMinY)
        }

        /// Keeps an unpinned reader's visible row fixed in the viewport when
        /// content above it reflows (such as a width resize reflowing large
        /// earlier messages). Content changes below the anchor row leave
        /// `currentFrame.minY` unchanged and produce zero scroll movement.
        private func applyUnpinnedReadingAnchorIfNeeded() {
            guard !follow.isFollowing,
                  !readingRange.isAdjusting,
                  !isExplicitJumpActive,
                  !isLiveScrolling,
                  !follow.isUserScrollInProgress,
                  anchorDistanceFromBottom == nil,
                  pendingCollapseRestore == nil,
                  let scroll,
                  let document,
                  document.isFlipped
            else { return }
            let docHeight = document.frame.height
            let viewportHeight = scroll.contentView.bounds.height
            guard docHeight > 0, viewportHeight > 0 else { return }
            var maxOffset = max(0, docHeight + scroll.contentInsets.bottom - viewportHeight)

            if isSettlingRemountAnchor || pendingDetachedUnpinnedOffsetY != nil {
                let rawTarget: CGFloat
                if let anchor = readingAnchor, remountAnchorRowReported,
                   let frame = frameForReadingAnchor(anchor.rowID), frame.height > 0 {
                    rawTarget = frame.minY + anchor.offsetFromRowTop
                } else if let anchor = readingAnchor,
                          let segmentID = anchor.enclosingSegmentID,
                          let frame = follow.segmentFrames[segmentID],
                          let offset = anchor.offsetFromSegmentTop {
                    rawTarget = frame.minY + offset
                } else {
                    rawTarget = pendingDetachedUnpinnedOffsetY ?? 0
                }
                if let anchor = readingAnchor, frameForReadingAnchor(anchor.rowID) != nil {
                    readingRange.ensureReachable(rawTarget)
                    maxOffset = max(0, docHeight + scroll.contentInsets.bottom - viewportHeight)
                }
                scrollProgrammatically(to: min(maxOffset, max(0, rawTarget)), updateReadingAnchor: false)
                if let anchor = readingAnchor, !remountAnchorRowReported {
                    requestAnchorRow(anchor)
                }
                finishRemountIfReachable(rawTarget, maxOffset: maxOffset)
                return
            }

            guard let anchor = readingAnchor else { return }
            let widthChanged = abs(document.frame.width - anchor.docWidthAtCapture) >= 1.0
            if frameForReadingAnchor(anchor.rowID) == nil { requestAnchorRow(anchor) }

            let rawTarget: CGFloat
            if let currentFrame = frameForReadingAnchor(anchor.rowID), currentFrame.height > 0 {
                if requestedRealizeRowID != nil { follow.releaseRealizedAnchorRow?() }
                requestedRealizeRowID = nil
                let rowMovedVertically = abs(currentFrame.minY - anchor.rowMinYAtCapture) >= 0.5
                rawTarget = currentFrame.minY + readingOffset(anchor, in: currentFrame)
                readingRange.ensureReachable(rawTarget)
                maxOffset = max(0, docHeight + scroll.contentInsets.bottom - viewportHeight)
                guard widthChanged || rowMovedVertically || abs(rawTarget - scroll.contentView.bounds.minY) >= 0.5 else { return }
            } else if let segID = anchor.enclosingSegmentID,
                      let segFrame = follow.segmentFrames[segID],
                      segFrame.height > 0,
                      let segOffset = anchor.offsetFromSegmentTop,
                      let segMinYAtCapture = anchor.segmentMinYAtCapture
            {
                // If an above-viewport reflow pushed a LazyVStack row thousands
                // of points below the viewport and LazyVStack unmounted it, use
                // its always-mounted lazy segment container to bring that region
                // back into view and ask ScrollPosition to re-realize the row.
                let segMovedVertically = abs(segFrame.minY - segMinYAtCapture) >= 0.5
                guard widthChanged || segMovedVertically else { return }
                let scaledSegOffset: CGFloat
                if widthChanged, let segH = anchor.segmentHeightAtCapture, segH > 1 {
                    scaledSegOffset = min(1, max(0, segOffset / segH)) * segFrame.height
                } else {
                    scaledSegOffset = segOffset
                }
                rawTarget = segFrame.minY + scaledSegOffset
            } else {
                return
            }

            if !widthChanged, rawTarget > maxOffset, abs(scroll.contentView.bounds.origin.y - maxOffset) < 0.5 {
                return
            }
            let desiredY = min(maxOffset, max(0, rawTarget))
            let currentY = scroll.contentView.bounds.origin.y
            if abs(desiredY - currentY) >= 0.5 {
                follow.trace("layoutCapture readingAnchor row=\(anchor.rowID) from=\(currentY) to=\(desiredY) docW=\(document.frame.width)")
                scrollProgrammatically(to: desiredY, updateReadingAnchor: false)
                follow.savedDetachedOffsetY = desiredY
            }
            if widthChanged,
               !isInLayoutPass,
               abs(document.frame.width - scroll.contentView.bounds.width) < 1,
               frameForReadingAnchor(anchor.rowID) != nil,
               let geometry = currentGeometry
            {
                captureReadingAnchor(from: geometry, preservingRowID: readingAnchorIsAligned ? anchor.rowID : nil)
            }
        }

        private func handleRowFramesUpdated() {
            finishExplicitEntryJumpIfMeasured()
            if pendingCollapseRestore != nil {
                applyPendingCollapseRestoreIfNeeded()
                return
            }
            if !follow.isFollowing, !isExplicitJumpActive {
                if readingAnchor == nil, pendingDetachedUnpinnedOffsetY == nil, let geometry = currentGeometry {
                    captureReadingAnchor(from: geometry)
                } else {
                    applyUnpinnedReadingAnchorIfNeeded()
                }
            }
        }

        func attach(_ scroll: NSScrollView?) {
            if let scroll, self.scroll === scroll, document === scroll.documentView {
                recordRestingGeometry()
                scheduleIfChanged()
                return
            }
            if scroll == nil, let existingScroll = self.scroll {
                follow.needsRemountScrollRestore = true
                if existingScroll.contentView.bounds.height > 0 {
                    follow.lastViewportHeight = existingScroll.contentView.bounds.height
                }
                if !follow.isFollowing {
                    let currentY = existingScroll.contentView.bounds.origin.y
                    if currentY > 0 || follow.savedDetachedOffsetY == nil {
                        follow.savedDetachedOffsetY = currentY
                    }
                    if let readingAnchor {
                        follow.savedReadingAnchor = readingAnchor
                    }
                } else {
                    follow.savedDetachedOffsetY = nil
                    follow.savedReadingAnchor = nil
                }
            }
            clearAnchorFrameObservers()
            observers.forEach(NotificationCenter.default.removeObserver)
            observers.removeAll()
            preDrawHost?.onDidFinishChatLayout = nil
            preDrawHost?.onDidPrepareForDrawing = nil
            preDrawHost = nil
            preDrawView?.onWillDraw = nil
            preDrawView?.removeFromSuperview()
            preDrawView = nil
            explicitJumpSettleWorkItem?.cancel()
            explicitJumpSettleWorkItem = nil
            cancelRemountAnchorSettle()
            clearPrependAnchor()
            clearPendingCollapseRestore()
            lastKnownGeometry = nil
            lastVisibilitySignature = nil
            lastPreparedDrawSignature = nil
            readingRange.attach(scroll)
            self.scroll = scroll
            document = scroll?.documentView
            follow.noteViewportAttached(scroll != nil && document != nil, document: document)
            observeReadingAnchorGeometry()
            committed = nil
            lastObservedWindowSize = scroll?.window?.contentLayoutRect.size
            lastObservedDocumentSize = document?.frame.size
            lastObservedViewportWidth = scroll?.contentView.bounds.width
            lastObservedHostWidth = scroll?.window?.contentView?.bounds.width ?? scroll?.superview?.bounds.width
            documentFrameChangedSinceCommit = false
            viewportFrameChangedSinceCommit = false
            needsPinnedFollowReconcile = follow.isFollowing
            isLiveScrolling = false
            follow.setNativeLiveScrolling(false)
            if scroll == nil {
                reportedAnchorRowID = nil
                explicitEntryTarget = nil
                hasPendingEntryJump = false
                isSettlingExplicitEntryJump = false
                requestedRealizeRowID = nil
            }
            guard let scroll, let document else { return }

            var candidateHost = scroll.superview
            while let view = candidateHost {
                if let host = view as? any CoordinatorChatPreDrawHost {
                    host.onDidFinishChatLayout = { [weak self] in
                        self?.reconcileAfterHostLayout()
                    }
                    host.onDidPrepareForDrawing = { [weak self] in
                        guard let self else { return }
                        self.prepareForDrawing()
                        self.follow.renderProbe?.willDraw?()
                    }
                    preDrawHost = host
                    break
                }
                candidateHost = view.superview
            }

            let trigger = PreDrawTriggerView(frame: NSRect(x: 0, y: 0, width: 2, height: 2))
            trigger.onWillDraw = { [weak self] in
                guard let self else { return }
                self.prepareForDrawing()
                self.follow.renderProbe?.willDraw?()
            }
            (scroll.superview ?? scroll).addSubview(trigger)
            preDrawView = trigger

            var hostTargets: [NSView] = []
            if let windowContent = scroll.window?.contentView {
                hostTargets.append(windowContent)
            }
            var ancestor = scroll.superview
            while let view = ancestor {
                if String(describing: type(of: view)).contains("HostingView"),
                   !hostTargets.contains(where: { $0 === view })
                {
                    hostTargets.append(view)
                }
                ancestor = view.superview
            }
            for target in hostTargets {
                target.postsFrameChangedNotifications = true
                observers.append(NotificationCenter.default.addObserver(
                    forName: NSView.frameDidChangeNotification, object: target, queue: nil
                ) { [weak self] note in
                    guard let resized = note.object as? NSView else { return }
                    MainActor.assumeIsolated {
                        guard let self else { return }
                        let nextW = resized.bounds.width
                        guard nextW > 1 else { return }
                        if let prevW = self.lastObservedHostWidth, abs(nextW - prevW) < 0.5 {
                            return
                        }
                        self.lastObservedHostWidth = nextW
                        if self.follow.isFollowing {
                            self.needsPinnedFollowReconcile = true
                            self.deferScrollReconcileUntilSettled()
                        }
                    }
                })
            }

            if !follow.isFollowing {
                readingAnchor = follow.savedReadingAnchor
                pendingDetachedUnpinnedOffsetY = follow.savedDetachedOffsetY
                beginRemountAnchorSettle()
            } else {
                readingAnchor = nil
                pendingDetachedUnpinnedOffsetY = nil
            }

            document.postsFrameChangedNotifications = true
            observers.append(NotificationCenter.default.addObserver(
                forName: NSView.frameDidChangeNotification, object: document, queue: .main
            ) { [weak self] _ in
                MainActor.assumeIsolated { self?.documentFrameChanged() }
            })
            scroll.contentView.postsFrameChangedNotifications = true
            observers.append(NotificationCenter.default.addObserver(
                forName: NSView.frameDidChangeNotification, object: scroll.contentView, queue: .main
            ) { [weak self] _ in
                MainActor.assumeIsolated { self?.viewportFrameChanged() }
            })
            scroll.contentView.postsBoundsChangedNotifications = true
            observers.append(NotificationCenter.default.addObserver(
                forName: NSView.boundsDidChangeNotification, object: scroll.contentView, queue: .main
            ) { [weak self] _ in
                MainActor.assumeIsolated {
                    self?.scheduleBottomVisibilityUpdate()
                    guard let self, !self.isApplyingProgrammaticScroll else { return }
                    if self.isLiveScrolling || self.follow.isUserScrollInProgress {
                        self.scheduleVisibilityRefreshIfNeeded()
                        return
                    }
                    self.recordClipBounds()
                }
            })
            observers.append(NotificationCenter.default.addObserver(
                forName: NSScrollView.willStartLiveScrollNotification, object: scroll, queue: .main
            ) { [weak self] _ in
                MainActor.assumeIsolated {
                    self?.cancelExplicitEntryJump()
                    self?.clearPrependAnchor()
                    self?.clearPendingCollapseRestore()
                    self?.cancelRemountAnchorSettle()
                    self?.pendingDetachedUnpinnedOffsetY = nil
                    self?.recordRestingGeometry()
                    self?.isLiveScrolling = true
                    self?.follow.setNativeLiveScrolling(true)
                }
            })
            observers.append(NotificationCenter.default.addObserver(
                forName: NSScrollView.didLiveScrollNotification, object: scroll, queue: .main
            ) { [weak self] _ in
                MainActor.assumeIsolated { self?.recordLiveScroll() }
            })
            observers.append(NotificationCenter.default.addObserver(
                forName: NSScrollView.didEndLiveScrollNotification, object: scroll, queue: .main
            ) { [weak self] _ in
                MainActor.assumeIsolated {
                    self?.isLiveScrolling = false
                    self?.follow.setNativeLiveScrolling(false)
                    if let self, !self.follow.isFollowing, let geometry = self.currentGeometry {
                        self.captureReadingAnchor(from: geometry)
                    }
                }
            })

            if follow.isFollowing {
                if !isInLayoutPass {
                    applySettledPinnedFollowIfNeeded(reason: "attach")
                } else {
                    needsSettledScrollReconcile = true
                }
            } else if !isInLayoutPass {
                applyUnpinnedReadingAnchorIfNeeded()
            } else {
                needsSettledScrollReconcile = true
            }
            recordRestingGeometry()
            refreshViewportRowVisibility()
            scheduleIfChanged()
        }

        private var layout: Layout? {
            guard let scroll, let document else { return nil }
            return Layout(
                document: document.frame.size,
                viewport: scroll.contentView.bounds.size,
                window: scroll.window?.contentLayoutRect.size
            )
        }

        private var currentGeometry: CoordinatorChatScrollGeometry? {
            guard let scroll, let document else { return nil }
            return CoordinatorChatScrollGeometry(
                offsetY: scroll.contentView.bounds.origin.y,
                contentSize: document.frame.size,
                containerSize: scroll.contentView.bounds.size,
                bottomInset: scroll.contentInsets.bottom
            )
        }

        private func recordRestingGeometry() {
            guard !readingRange.isAdjusting, !follow.isUserScrollInProgress, !isLiveScrolling, let geometry = currentGeometry else { return }
            if anchorDistanceFromBottom == nil {
                lastKnownGeometry = geometry
            }
            follow.geometryChanged(geometry)
            refreshViewportRowVisibility()
            if follow.isFollowing {
                cancelRemountAnchorSettle()
                readingAnchor = nil
            } else if !isExplicitJumpActive, !isSettlingRemountAnchor, pendingCollapseRestore == nil,
                      readingAnchor == nil, pendingDetachedUnpinnedOffsetY == nil {
                captureReadingAnchor(from: geometry)
            }
        }

        private func recordClipBounds() {
            guard !readingRange.isAdjusting, !follow.isUserScrollInProgress, !isLiveScrolling, let geometry = currentGeometry else { return }
            if geometry.containerSize.height > 0 {
                follow.lastViewportHeight = geometry.containerSize.height
            }
            // A message-target scroll realizes lazy text but aligns above the
            // transcript padding. Recognize that exact programmatic placement
            // once the row is realized before interpreting it as a wheel
            // movement away from the bottom, and finish the remaining padding
            // snap after layout settles.
            if follow.shouldFollowLayout,
               let id = follow.pendingTailRealizationID ?? tailTargetID,
               let frame = frameForReadingAnchor(id),
               abs(frame.maxY - geometry.containerSize.height - geometry.offsetY) < 2.0
            {
                follow.pendingTailRealizationID = nil
                follow.noteProgrammaticAnchorAdjustment(geometry)
                needsPinnedFollowReconcile = true
                follow.layoutChanged?()
                if isInLayoutPass {
                    deferScrollReconcileUntilSettled()
                } else {
                    applySettledPinnedFollowIfNeeded(reason: "tailRealized")
                }
                return
            }
            let previous = lastKnownGeometry
            let previousWidth = previous?.contentSize.width
            let discreteMovement = !documentFrameChangedSinceCommit
                && !viewportFrameChangedSinceCommit
                && (previous.map {
                    abs($0.contentSize.width - geometry.contentSize.width) < 0.5
                        && abs($0.contentSize.height - geometry.contentSize.height) < 0.5
                        && abs($0.containerSize.width - geometry.containerSize.width) < 0.5
                        && abs($0.containerSize.height - geometry.containerSize.height) < 0.5
                        && abs($0.offsetY - geometry.offsetY) >= 0.5
                } ?? false)
            let documentSizeChangedFromPrevious = previous.map {
                abs($0.contentSize.width - geometry.contentSize.width) >= 0.5
                    || abs($0.contentSize.height - geometry.contentSize.height) >= 0.5
            } ?? false
            if discreteMovement, isSettlingRemountAnchor || pendingDetachedUnpinnedOffsetY != nil {
                cancelRemountAnchorSettle()
                pendingDetachedUnpinnedOffsetY = nil
                captureReadingAnchor(from: geometry)
            }
            if anchorDistanceFromBottom == nil {
                lastKnownGeometry = geometry
            }
            follow.clipBoundsChanged(geometry, inLayoutPass: isInLayoutPass)
            if isInLayoutPass, follow.shouldFollowLayout, abs(geometry.offsetY - geometry.bottomOffset) >= 0.5 {
                needsPinnedFollowReconcile = true
                deferScrollReconcileUntilSettled()
                return
            }
            refreshViewportRowVisibility()
            if !follow.isFollowing, !isExplicitJumpActive, anchorDistanceFromBottom == nil, pendingCollapseRestore == nil {
                if isInLayoutPass {
                    deferScrollReconcileUntilSettled()
                    return
                }
                if discreteMovement {
                    follow.releaseRealizedAnchorRow?()
                    captureReadingAnchor(from: geometry)
                    return
                }
                // SwiftUI can reapply an estimated offset after placing rows
                // within the same document/viewport layout pass. Compensate
                // after layout settles (and before drawing), keeping that clamp
                // out of the reading anchor. Never treat an out-of-layout
                // discrete wheel step (unchanged document & viewport) as a clamp.
                let viewportWidthChanged = committed.map {
                    abs($0.viewport.width - geometry.containerSize.width) >= 1
                } ?? false
                let widthLayoutIsIncomplete = abs(geometry.contentSize.width - geometry.containerSize.width) >= 1
                if documentFrameChangedSinceCommit || documentSizeChangedFromPrevious
                    || (viewportFrameChangedSinceCommit && (viewportWidthChanged || widthLayoutIsIncomplete))
                {
                    applyUnpinnedReadingAnchorIfNeeded()
                    return
                }
                if isSettlingRemountAnchor || pendingDetachedUnpinnedOffsetY != nil {
                    return
                }
                // Do not overwrite an existing reading anchor when AppKit clamps
                // clip bounds during a document-width reflow before our frame
                // observer runs. User wheel steps and height-only clamps keep
                // the same document width and update the anchor immediately.
                let widthChangedFromAnchor = readingAnchor.map {
                    abs(geometry.contentSize.width - $0.docWidthAtCapture) >= 1.0
                } ?? false
                let widthChangedFromPrevious = previousWidth.map {
                    abs(geometry.contentSize.width - $0) >= 1.0
                } ?? false
                if !widthChangedFromAnchor && !widthChangedFromPrevious {
                    captureReadingAnchor(from: geometry)
                }
            }
        }

        private func recordLiveScroll() {
            guard isLiveScrolling, scroll?.window?.inLiveResize != true,
                  let geometry = currentGeometry else { return }
            lastKnownGeometry = geometry
            follow.nativeLiveScrolled(geometry)
            refreshViewportRowVisibility()
            if !follow.isFollowing {
                cancelRemountAnchorSettle()
                pendingDetachedUnpinnedOffsetY = nil
                captureReadingAnchor(from: geometry)
            } else {
                cancelRemountAnchorSettle()
                readingAnchor = nil
            }
        }

        private func documentFrameChanged() {
            scheduleBottomVisibilityUpdate()
            let currentDocSize = document?.frame.size ?? .zero
            let docSizeChanged = lastObservedDocumentSize.map {
                abs($0.width - currentDocSize.width) >= 0.5 || abs($0.height - currentDocSize.height) >= 0.5
            } ?? true
            lastObservedDocumentSize = currentDocSize
            if currentDocSize.width > 1 {
                follow.syncDocumentWidth(currentDocSize.width, inLayoutPass: isInLayoutPass)
            }
            if docSizeChanged, follow.isFollowing {
                needsPinnedFollowReconcile = true
            }
            if isInLayoutPass {
                let wasNotifying = isNotifyingHostedFrameChange
                isNotifyingHostedFrameChange = true
                defer { isNotifyingHostedFrameChange = wasNotifying }
                if follow.isFollowing, !keepPinnedAtBottomDuringPrepend {
                    if anchorDistanceFromBottom != nil {
                        clearPrependAnchor()
                    }
                    cancelRemountAnchorSettle()
                    readingAnchor = nil
                }
                if anchorDistanceFromBottom == nil, let geometry = currentGeometry {
                    lastKnownGeometry = geometry
                }
                documentFrameChangedSinceCommit = true
                needsSettledScrollReconcile = true
                scheduleIfChanged()
                return
            }

            if pendingCollapseRestore != nil {
                applyPendingCollapseRestoreIfNeeded()
            } else if keepPinnedAtBottomDuringPrepend {
                if !follow.shouldFollowLayout {
                    clearPrependAnchor()
                } else {
                    applyPinnedPrependCompensationIfNeeded()
                }
            } else if anchorDistanceFromBottom != nil {
                if follow.isFollowing {
                    clearPrependAnchor()
                    cancelRemountAnchorSettle()
                    applySettledPinnedFollowIfNeeded(reason: "documentChangedAfterPin")
                } else {
                    applyPrependAnchorIfNeeded()
                    return
                }
            } else if follow.isFollowing {
                cancelRemountAnchorSettle()
                readingAnchor = nil
                applySettledPinnedFollowIfNeeded(reason: "documentFrameChanged")
            } else {
                applyUnpinnedReadingAnchorIfNeeded()
            }
            if let geometry = currentGeometry {
                lastKnownGeometry = geometry
            }
            documentFrameChangedSinceCommit = true
            needsSettledScrollReconcile = true
            scheduleIfChanged()
        }

        private func viewportFrameChanged() {
            if let h = scroll?.contentView.bounds.height, h > 0 {
                follow.lastViewportHeight = h
            }
            let currentViewportWidth = scroll?.contentView.bounds.width
            let viewportWidthChanged = (currentViewportWidth != nil && lastObservedViewportWidth != nil)
                ? abs((currentViewportWidth ?? 0) - (lastObservedViewportWidth ?? 0)) >= 0.5
                : false
            lastObservedViewportWidth = currentViewportWidth
            let currentWindowSize = scroll?.window?.contentLayoutRect.size
            let windowSizeChanged = lastObservedWindowSize != currentWindowSize
            lastObservedWindowSize = currentWindowSize
            if windowSizeChanged || viewportWidthChanged {
                if follow.isFollowing {
                    needsPinnedFollowReconcile = true
                }
                if isInLayoutPass {
                    needsSettledScrollReconcile = true
                } else if follow.isFollowing {
                    applySettledPinnedFollowIfNeeded(reason: "windowResize")
                } else {
                    applyUnpinnedReadingAnchorIfNeeded()
                }
            }
            viewportFrameChangedSinceCommit = true
            scheduleIfChanged()
        }

        private func scheduleIfChanged() {
            scheduleBottomVisibilityUpdate()
            guard layout != committed || documentFrameChangedSinceCommit || viewportFrameChangedSinceCommit || needsSettledScrollReconcile,
                  !scheduled else { return }
            scheduled = true
            DispatchQueue.main.async { [weak self] in
                guard let self else { return }
                self.scheduled = false
                if self.isInLayoutPass {
                    self.scheduleIfChanged()
                    return
                }
                let documentFrameChanged = self.documentFrameChangedSinceCommit
                self.documentFrameChangedSinceCommit = false
                self.viewportFrameChangedSinceCommit = false
                self.needsSettledScrollReconcile = false
                self.reconcileSettledScrollPosition(reason: "postLayoutSettle")
                self.refreshViewportRowVisibility()
                if !self.follow.isFollowing, !self.follow.isUserScrollInProgress,
                   !self.isLiveScrolling, !self.isSettlingRemountAnchor,
                   self.pendingDetachedUnpinnedOffsetY == nil, !self.isExplicitJumpActive,
                   self.requestedRealizeRowID == nil, !self.follow.nativeRows.hasBeenUsed,
                   self.readingAnchor.map({ self.frameForReadingAnchor($0.rowID) != nil }) ?? true,
                   let geometry = self.currentGeometry {
                    self.captureReadingAnchor(from: geometry)
                }
                self.recordRestingGeometry()
                guard let layout = self.layout else { return }
                let previous = self.committed
                self.committed = layout
                let documentChanged = previous.map { layout.document != $0.document } ?? true
                let windowChanged = previous.map { layout.window != $0.window } ?? false
                if !documentChanged && !windowChanged {
                    // The document can shrink and grow back before this pass:
                    // a new Textual row first lays out without its text, so a
                    // finished reply briefly measures as its header alone.
                    // Ignore sibling chrome resizes (composer, status row, API retry)
                    // that change only the scroll viewport inside an unchanged window.
                    guard documentFrameChanged, self.currentGeometry?.isAtBottom == false else { return }
                }
                self.follow.trace("layoutCapture layoutChanged prevDoc=\(previous?.document.height ?? -1) doc=\(layout.document.height) docChanged=\(documentChanged) winChanged=\(windowChanged)")
                self.follow.layoutChanged?()
            }
        }

        /// Read the final native bounds after this layout turn. Clip movement
        /// alone must also reconcile the button, including a jump or scrollbar
        /// drag that never changes the document size. Publish only edge changes;
        /// pixel-by-pixel geometry must not invalidate the transcript owner.
        private func scheduleBottomVisibilityUpdate() {
            guard !bottomVisibilityScheduled else { return }
            bottomVisibilityScheduled = true
            DispatchQueue.main.async { [weak self] in
                guard let self else { return }
                self.bottomVisibilityScheduled = false
                guard let geometry = self.currentGeometry else { return }
                self.follow.reconcileBottomVisibility(geometry)
            }
        }
    }
}
