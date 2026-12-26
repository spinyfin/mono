import AppKit
import SwiftUI

/// Observe actual scroll dimensions, rather than feeding SwiftUI's intermediate
/// lazy-layout estimates back through its geometry change action.
///
/// Also performs synchronous `NSClipView` offset compensation inside layout
/// notifications so the viewport never flashes to `minY = 0` on mount/remount,
/// never lags multi-thousand-point tail arrivals or pinned width reflows across
/// RunLoop turns, preserves an unpinned reader's visible row across width
/// resizes and above-viewport height changes, and restores pre-expand scroll
/// position when a collapsible message closes.
struct CoordinatorChatScrollLayoutCapture: NSViewRepresentable {
    let follow: CoordinatorChatFollowState
    var historyPrependVersion: UInt64 = 0
    var contentVersion: UInt64 = 0
    var tailTargetID: String? = nil
    var hasPendingEntryJump = false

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
        context.coordinator.tailTargetID = tailTargetID
        context.coordinator.notePendingEntryJump(hasPendingEntryJump)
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
        private var observers: [NSObjectProtocol] = []
        private var committed: Layout?
        private var scheduled = false
        private var bottomVisibilityScheduled = false
        private var documentFrameChangedSinceCommit = false
        private var viewportFrameChangedSinceCommit = false
        private var isLiveScrolling = false
        private var lastHistoryPrependVersion: UInt64 = 0
        private var lastContentVersion: UInt64 = 0
        private var lastKnownGeometry: CoordinatorChatScrollGeometry?
        private var lastObservedWindowSize: CGSize?
        private var anchorDistanceFromBottom: CGFloat?
        private var lastCompensatedDocHeight: CGFloat?
        private var keepPinnedAtBottomDuringPrepend = false
        private var isApplyingProgrammaticScroll = false
        private var prependSettleWorkItem: DispatchWorkItem?
        private var readingAnchor: CoordinatorChatReadingAnchor?
        private var pendingDetachedUnpinnedOffsetY: CGFloat?
        private var pendingCollapseRestore: (entryID: String, saved: CoordinatorChatPreExpandPosition)?
        var tailTargetID: String?
        private(set) var hasPendingEntryJump = false
        private var isSettlingExplicitEntryJump = false
        private var explicitJumpSettleWorkItem: DispatchWorkItem?
        private var isSettlingRemountAnchor = false
        private var remountSettleWorkItem: DispatchWorkItem?
        private var remountClipAdjustScheduled = false
        private var requestedRealizeRowID: String?

        private var isExplicitJumpActive: Bool {
            hasPendingEntryJump || isSettlingExplicitEntryJump
        }

        private func cancelRemountAnchorSettle() {
            remountSettleWorkItem?.cancel()
            remountSettleWorkItem = nil
            isSettlingRemountAnchor = false
            remountClipAdjustScheduled = false
        }

        private func beginRemountAnchorSettle() {
            cancelRemountAnchorSettle()
            guard readingAnchor != nil || pendingDetachedUnpinnedOffsetY != nil else { return }
            isSettlingRemountAnchor = true
            let work = DispatchWorkItem { [weak self] in
                MainActor.assumeIsolated {
                    guard let self else { return }
                    self.remountSettleWorkItem = nil
                    if !self.follow.isFollowing, !self.isExplicitJumpActive {
                        self.applyUnpinnedReadingAnchorIfNeeded()
                    }
                    self.isSettlingRemountAnchor = false
                    self.pendingDetachedUnpinnedOffsetY = nil
                    if !self.follow.isFollowing, !self.isExplicitJumpActive, let geometry = self.currentGeometry {
                        self.captureReadingAnchor(from: geometry)
                    }
                }
            }
            remountSettleWorkItem = work
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.12, execute: work)
        }

        func notePendingEntryJump(_ pending: Bool) {
            if pending {
                // An explicit jump (thread-filter restore, Show in full chat)
                // supersedes any earlier reading anchor.
                cancelRemountAnchorSettle()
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
                        self.isSettlingExplicitEntryJump = false
                        if !self.follow.isFollowing, let geometry = self.currentGeometry {
                            self.captureReadingAnchor(from: geometry)
                        }
                    }
                }
                explicitJumpSettleWorkItem = work
                DispatchQueue.main.asyncAfter(deadline: .now() + 0.12, execute: work)
            }
            hasPendingEntryJump = pending
        }

        init(follow: CoordinatorChatFollowState) {
            self.follow = follow
            follow.clearPrependAnchor = { [weak self] in
                self?.clearPrependAnchor()
            }
            follow.currentScrollOffset = { [weak self] in
                self?.scroll?.contentView.bounds.origin.y
            }
            follow.scheduleCollapseRestore = { [weak self] entryID, saved in
                self?.beginCollapseRestore(entryID: entryID, saved: saved)
            }
            follow.rowFramesDidUpdate = { [weak self] in
                self?.handleRowFramesUpdated()
            }
            follow.tailRowDidRealize = { [weak self] rowID in
                guard let self, rowID == self.tailTargetID, self.follow.shouldFollowLayout else { return }
                self.follow.layoutChanged?()
            }
        }

        func noteContentVersion(_ version: UInt64) {
            guard version != lastContentVersion else { return }
            lastContentVersion = version
            follow.trace("layoutCapture contentVersion=\(version)")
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

        private func beginCollapseRestore(entryID: String, saved: CoordinatorChatPreExpandPosition) {
            pendingCollapseRestore = (entryID: entryID, saved: saved)
            // Also schedule a fallback flush in case the row height change already settled.
            DispatchQueue.main.async { [weak self] in
                guard let self, self.pendingCollapseRestore?.entryID == entryID else { return }
                self.applyPendingCollapseRestoreIfNeeded(finalize: true)
            }
        }

        private func applyPendingCollapseRestoreIfNeeded(finalize: Bool) {
            guard let pending = pendingCollapseRestore,
                  let scroll,
                  let document,
                  document.isFlipped
            else { return }
            let docHeight = document.frame.height
            let viewportHeight = scroll.contentView.bounds.height
            guard docHeight > 0, viewportHeight > 0 else { return }

            let maxOffset = max(0, docHeight + scroll.contentInsets.bottom - viewportHeight)
            let desiredY: CGFloat
            if let rowFrame = follow.rowFrames[pending.entryID],
               let rowViewportOffset = pending.saved.rowViewportOffset
            {
                desiredY = min(maxOffset, max(0, rowFrame.minY - rowViewportOffset))
            } else {
                desiredY = min(maxOffset, max(0, pending.saved.offsetY))
            }

            scrollProgrammatically(to: desiredY, updateReadingAnchor: true)
            if finalize {
                pendingCollapseRestore = nil
                if pending.saved.wasFollowing, currentGeometry?.isAtBottom == true {
                    readingAnchor = nil
                    follow.resumeFollowingFromCollapseRestore()
                }
            }
        }

        private func scrollProgrammatically(to desiredY: CGFloat, updateReadingAnchor shouldUpdateAnchor: Bool) {
            guard let scroll else { return }
            let currentOrigin = scroll.contentView.bounds.origin
            if abs(desiredY - currentOrigin.y) >= 0.5 {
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
            } else if shouldUpdateAnchor, !follow.isFollowing, let current = currentGeometry {
                captureReadingAnchor(from: current)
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

        /// Synchronously keeps a pinned flipped scroll view at its bottom edge
        /// during initial mount, tail growth, and width-resize reflows so an
        /// intermediate frame never flashes `minY = 0` or an earlier message.
        private func applySynchronousPinnedFollowIfNeeded(reason: StaticString) {
            guard !follow.hasPendingPrePhaseScroll,
                  !isExplicitJumpActive,
                  pendingCollapseRestore == nil,
                  follow.shouldFollowLayout,
                  let scroll,
                  let document,
                  document.isFlipped
            else { return }
            // Only move NSClipView directly once the tail row is realized in
            // the transcript coordinate space. If the tail sits in an unrealized
            // LazyVStack slot, let SwiftUI's ScrollPosition.scrollTo(id:) drive
            // the scroll so LazyVStack realizes its visible tail rows.
            if let tailTargetID, follow.rowFrames[tailTargetID] == nil {
                return
            }
            let docHeight = document.frame.height
            let viewportHeight = scroll.contentView.bounds.height
            guard docHeight > 0, viewportHeight > 0 else { return }
            let maxOffset = max(0, docHeight + scroll.contentInsets.bottom - viewportHeight)
            let currentOrigin = scroll.contentView.bounds.origin
            if abs(maxOffset - currentOrigin.y) >= 0.5 {
                follow.trace("layoutCapture syncFollow reason=\(reason) from=\(currentOrigin.y) to=\(maxOffset) docHeight=\(docHeight)")
                scrollProgrammatically(to: maxOffset, updateReadingAnchor: false)
            }
        }

        private func captureReadingAnchor(from geometry: CoordinatorChatScrollGeometry) {
            guard !follow.isFollowing else {
                readingAnchor = nil
                follow.savedReadingAnchor = nil
                return
            }
            let frames = follow.rowFrames
            guard !frames.isEmpty, geometry.containerSize.height > 0 else { return }
            let viewportMinY = geometry.offsetY
            let viewportMaxY = geometry.offsetY + geometry.containerSize.height

            // Choose the topmost visible transcript row intersecting the viewport.
            var bestID: String?
            var bestFrame: CGRect?
            for (id, frame) in frames {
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
            requestedRealizeRowID = nil
            follow.savedReadingAnchor = anchor
            follow.savedDetachedOffsetY = viewportMinY
        }

        /// Keeps an unpinned reader's visible row fixed in the viewport when
        /// content above it reflows (such as a width resize reflowing large
        /// earlier messages). Content changes below the anchor row leave
        /// `currentFrame.minY` unchanged and produce zero scroll movement.
        private func applyUnpinnedReadingAnchorIfNeeded() {
            guard !follow.isFollowing,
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
            let maxOffset = max(0, docHeight + scroll.contentInsets.bottom - viewportHeight)

            if isSettlingRemountAnchor || pendingDetachedUnpinnedOffsetY != nil {
                if let anchor = readingAnchor, let currentFrame = follow.rowFrames[anchor.rowID], currentFrame.height > 0 {
                    let rawTarget = currentFrame.minY + anchor.offsetFromRowTop
                    let desiredY = min(maxOffset, max(0, rawTarget))
                    scrollProgrammatically(to: desiredY, updateReadingAnchor: false)
                    if rawTarget <= maxOffset + 1.0 {
                        requestedRealizeRowID = nil
                    } else if requestedRealizeRowID != anchor.rowID {
                        requestedRealizeRowID = anchor.rowID
                        let rowID = anchor.rowID
                        DispatchQueue.main.async { [weak self] in
                            guard let self,
                                  !self.follow.isFollowing,
                                  !self.isExplicitJumpActive
                            else { return }
                            self.follow.realizeUnmountedAnchorRow?(rowID)
                        }
                    }
                    if !isSettlingRemountAnchor {
                        pendingDetachedUnpinnedOffsetY = nil
                        if let current = currentGeometry {
                            captureReadingAnchor(from: current)
                        }
                    }
                } else if let anchor = readingAnchor,
                          let segID = anchor.enclosingSegmentID,
                          let segFrame = follow.segmentFrames[segID],
                          segFrame.height > 0,
                          let segOffset = anchor.offsetFromSegmentTop
                {
                    let desiredY = min(maxOffset, max(0, segFrame.minY + segOffset))
                    scrollProgrammatically(to: desiredY, updateReadingAnchor: false)
                    if maxOffset > 0, requestedRealizeRowID != anchor.rowID {
                        requestedRealizeRowID = anchor.rowID
                        let rowID = anchor.rowID
                        DispatchQueue.main.asyncAfter(deadline: .now() + 0.025) { [weak self] in
                            MainActor.assumeIsolated {
                                guard let self,
                                      !self.follow.isFollowing,
                                      !self.isExplicitJumpActive,
                                      self.follow.rowFrames[rowID] == nil
                                else { return }
                                self.follow.realizeUnmountedAnchorRow?(rowID)
                            }
                        }
                    }
                } else if let savedY = pendingDetachedUnpinnedOffsetY {
                    let desiredY = min(maxOffset, max(0, savedY))
                    scrollProgrammatically(to: desiredY, updateReadingAnchor: false)
                    if let anchor = readingAnchor, maxOffset > 0, requestedRealizeRowID != anchor.rowID {
                        requestedRealizeRowID = anchor.rowID
                        let rowID = anchor.rowID
                        DispatchQueue.main.asyncAfter(deadline: .now() + 0.025) { [weak self] in
                            MainActor.assumeIsolated {
                                guard let self,
                                      !self.follow.isFollowing,
                                      !self.isExplicitJumpActive,
                                      self.follow.rowFrames[rowID] == nil
                                else { return }
                                self.follow.realizeUnmountedAnchorRow?(rowID)
                            }
                        }
                    } else if !isSettlingRemountAnchor, readingAnchor == nil, maxOffset >= savedY - 0.5 {
                        pendingDetachedUnpinnedOffsetY = nil
                        if let current = currentGeometry {
                            captureReadingAnchor(from: current)
                        }
                    }
                }
                return
            }

            guard let anchor = readingAnchor else { return }
            let widthChanged = abs(document.frame.width - anchor.docWidthAtCapture) >= 1.0

            var needsLazyRealize = false
            let rawTarget: CGFloat
            if let currentFrame = follow.rowFrames[anchor.rowID], currentFrame.height > 0 {
                requestedRealizeRowID = nil
                let rowMovedVertically = abs(currentFrame.minY - anchor.rowMinYAtCapture) >= 0.5
                guard widthChanged || rowMovedVertically else { return }
                let targetOffsetFromTop: CGFloat
                if widthChanged, anchor.offsetFromRowTop > 0, anchor.rowHeightAtCapture > 1 {
                    let fraction = min(1, max(0, anchor.offsetFromRowTop / anchor.rowHeightAtCapture))
                    targetOffsetFromTop = fraction * currentFrame.height
                } else {
                    targetOffsetFromTop = anchor.offsetFromRowTop
                }
                rawTarget = currentFrame.minY + targetOffsetFromTop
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
                needsLazyRealize = true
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
            if needsLazyRealize, requestedRealizeRowID != anchor.rowID {
                requestedRealizeRowID = anchor.rowID
                let rowID = anchor.rowID
                DispatchQueue.main.async { [weak self] in
                    guard let self,
                          !self.follow.isFollowing,
                          !self.isExplicitJumpActive,
                          self.follow.rowFrames[rowID] == nil
                    else { return }
                    self.follow.realizeUnmountedAnchorRow?(rowID)
                }
            }
        }

        private func handleRowFramesUpdated() {
            if pendingCollapseRestore != nil {
                applyPendingCollapseRestoreIfNeeded(finalize: false)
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
                if !follow.isFollowing {
                    let currentY = existingScroll.contentView.bounds.origin.y
                    if existingScroll.window != nil || currentY > 0 || follow.savedDetachedOffsetY == nil {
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
            observers.forEach(NotificationCenter.default.removeObserver)
            observers.removeAll()
            explicitJumpSettleWorkItem?.cancel()
            explicitJumpSettleWorkItem = nil
            cancelRemountAnchorSettle()
            if scroll == nil {
                isSettlingExplicitEntryJump = false
                requestedRealizeRowID = nil
            }
            clearPrependAnchor()
            lastKnownGeometry = nil
            self.scroll = scroll
            document = scroll?.documentView
            committed = nil
            lastObservedWindowSize = scroll?.window?.contentLayoutRect.size
            documentFrameChangedSinceCommit = false
            viewportFrameChangedSinceCommit = false
            isLiveScrolling = false
            follow.setNativeLiveScrolling(false)
            guard let scroll, let document else { return }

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
                    guard let self, !self.isApplyingProgrammaticScroll, !self.isLiveScrolling else { return }
                    self.recordClipBounds()
                }
            })
            observers.append(NotificationCenter.default.addObserver(
                forName: NSScrollView.willStartLiveScrollNotification, object: scroll, queue: .main
            ) { [weak self] _ in
                MainActor.assumeIsolated {
                    self?.clearPrependAnchor()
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
                applySynchronousPinnedFollowIfNeeded(reason: "attach")
            } else {
                applyUnpinnedReadingAnchorIfNeeded()
            }
            recordRestingGeometry()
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
            guard !follow.isUserScrollInProgress, !isLiveScrolling, let geometry = currentGeometry else { return }
            if anchorDistanceFromBottom == nil {
                lastKnownGeometry = geometry
            }
            follow.geometryChanged(geometry)
            if follow.isFollowing {
                cancelRemountAnchorSettle()
                readingAnchor = nil
            } else if !isExplicitJumpActive, !isSettlingRemountAnchor, readingAnchor == nil, pendingDetachedUnpinnedOffsetY == nil {
                captureReadingAnchor(from: geometry)
            }
        }

        private func recordClipBounds() {
            guard !follow.isUserScrollInProgress, !isLiveScrolling, let geometry = currentGeometry else { return }
            let previousWidth = lastKnownGeometry?.contentSize.width
            if anchorDistanceFromBottom == nil {
                lastKnownGeometry = geometry
            }
            follow.clipBoundsChanged(geometry)
            if !follow.isFollowing, !isExplicitJumpActive, anchorDistanceFromBottom == nil, pendingCollapseRestore == nil {
                if isSettlingRemountAnchor || pendingDetachedUnpinnedOffsetY != nil {
                    if !remountClipAdjustScheduled {
                        remountClipAdjustScheduled = true
                        DispatchQueue.main.async { [weak self] in
                            guard let self else { return }
                            self.remountClipAdjustScheduled = false
                            self.applyUnpinnedReadingAnchorIfNeeded()
                        }
                    }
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
            if pendingCollapseRestore != nil {
                applyPendingCollapseRestoreIfNeeded(finalize: true)
            } else if keepPinnedAtBottomDuringPrepend {
                if !follow.shouldFollowLayout {
                    clearPrependAnchor()
                } else {
                    applyPinnedPrependCompensationIfNeeded()
                }
            } else if anchorDistanceFromBottom != nil {
                if follow.isFollowing {
                    // Tail-follow resumed mid-settle: a stale anchor would only
                    // suppress layout catch-up until the settle timer fires.
                    clearPrependAnchor()
                    cancelRemountAnchorSettle()
                    applySynchronousPinnedFollowIfNeeded(reason: "documentChangedAfterPin")
                } else {
                    applyPrependAnchorIfNeeded()
                    return
                }
            } else if follow.isFollowing {
                cancelRemountAnchorSettle()
                readingAnchor = nil
                applySynchronousPinnedFollowIfNeeded(reason: "documentFrameChanged")
            } else {
                applyUnpinnedReadingAnchorIfNeeded()
            }
            if let geometry = currentGeometry {
                lastKnownGeometry = geometry
            }
            documentFrameChangedSinceCommit = true
            scheduleIfChanged()
        }

        private func viewportFrameChanged() {
            let currentWindowSize = scroll?.window?.contentLayoutRect.size
            let windowSizeChanged = lastObservedWindowSize != currentWindowSize
            lastObservedWindowSize = currentWindowSize
            if windowSizeChanged {
                if follow.isFollowing {
                    applySynchronousPinnedFollowIfNeeded(reason: "windowResize")
                } else {
                    applyUnpinnedReadingAnchorIfNeeded()
                }
            }
            viewportFrameChangedSinceCommit = true
            scheduleIfChanged()
        }

        private func scheduleIfChanged() {
            scheduleBottomVisibilityUpdate()
            guard layout != committed || documentFrameChangedSinceCommit || viewportFrameChangedSinceCommit,
                  !scheduled else { return }
            scheduled = true
            DispatchQueue.main.async { [weak self] in
                guard let self else { return }
                self.scheduled = false
                let documentFrameChanged = self.documentFrameChangedSinceCommit
                self.documentFrameChangedSinceCommit = false
                self.viewportFrameChangedSinceCommit = false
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
