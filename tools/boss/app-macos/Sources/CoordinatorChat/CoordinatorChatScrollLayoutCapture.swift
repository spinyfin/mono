import AppKit
import SwiftUI

/// Observe actual scroll dimensions, rather than feeding SwiftUI's intermediate
/// lazy-layout estimates back through its geometry change action.
struct CoordinatorChatScrollLayoutCapture: NSViewRepresentable {
    let follow: CoordinatorChatFollowState
    var historyPrependVersion: UInt64 = 0
    var contentVersion: UInt64 = 0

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
        private var anchorDistanceFromBottom: CGFloat?
        private var lastCompensatedDocHeight: CGFloat?
        private var keepPinnedAtBottomDuringPrepend = false
        private var isCompensatingPrepend = false
        private var prependSettleWorkItem: DispatchWorkItem?

        init(follow: CoordinatorChatFollowState) {
            self.follow = follow
            follow.clearPrependAnchor = { [weak self] in
                self?.clearPrependAnchor()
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
            keepPinnedAtBottomDuringPrepend = false
            anchorDistanceFromBottom = nil
            lastCompensatedDocHeight = nil
            prependSettleWorkItem?.cancel()
            prependSettleWorkItem = nil
        }

        private func armPrependSettleTimer() {
            prependSettleWorkItem?.cancel()
            let work = DispatchWorkItem { [weak self] in
                MainActor.assumeIsolated {
                    self?.clearPrependAnchor()
                }
            }
            prependSettleWorkItem = work
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.35, execute: work)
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
                isCompensatingPrepend = true
                scroll.contentView.scroll(to: NSPoint(x: currentOrigin.x, y: desiredY))
                scroll.reflectScrolledClipView(scroll.contentView)
                if let adjusted = currentGeometry {
                    lastKnownGeometry = adjusted
                    if isLiveScrolling || follow.isUserScrollInProgress {
                        anchorDistanceFromBottom = max(0, adjusted.contentSize.height - adjusted.offsetY)
                    }
                    follow.noteProgrammaticAnchorAdjustment(adjusted)
                }
                isCompensatingPrepend = false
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
                isCompensatingPrepend = true
                scroll.contentView.scroll(to: NSPoint(x: currentOrigin.x, y: maxOffset))
                scroll.reflectScrolledClipView(scroll.contentView)
                if let adjusted = currentGeometry {
                    lastKnownGeometry = adjusted
                    follow.noteProgrammaticAnchorAdjustment(adjusted)
                }
                isCompensatingPrepend = false
            }
            armPrependSettleTimer()
        }

        func attach(_ scroll: NSScrollView?) {
            if let scroll, self.scroll === scroll, document === scroll.documentView {
                recordRestingGeometry()
                scheduleIfChanged()
                return
            }
            observers.forEach(NotificationCenter.default.removeObserver)
            observers.removeAll()
            clearPrependAnchor()
            lastKnownGeometry = nil
            self.scroll = scroll
            document = scroll?.documentView
            committed = nil
            documentFrameChangedSinceCommit = false
            viewportFrameChangedSinceCommit = false
            isLiveScrolling = false
            follow.setNativeLiveScrolling(false)
            guard let scroll, let document else { return }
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
                    guard let self, !self.isCompensatingPrepend, !self.isLiveScrolling else { return }
                    self.recordClipBounds()
                }
            })
            observers.append(NotificationCenter.default.addObserver(
                forName: NSScrollView.willStartLiveScrollNotification, object: scroll, queue: .main
            ) { [weak self] _ in
                MainActor.assumeIsolated {
                    self?.clearPrependAnchor()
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
                }
            })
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
        }

        private func recordClipBounds() {
            guard !follow.isUserScrollInProgress, !isLiveScrolling, let geometry = currentGeometry else { return }
            if anchorDistanceFromBottom == nil {
                lastKnownGeometry = geometry
            }
            follow.clipBoundsChanged(geometry)
        }

        private func recordLiveScroll() {
            guard isLiveScrolling, scroll?.window?.inLiveResize != true,
                  let geometry = currentGeometry else { return }
            lastKnownGeometry = geometry
            follow.nativeLiveScrolled(geometry)
        }

        private func documentFrameChanged() {
            scheduleBottomVisibilityUpdate()
            if keepPinnedAtBottomDuringPrepend {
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
                } else {
                    applyPrependAnchorIfNeeded()
                    return
                }
            }
            if let geometry = currentGeometry {
                lastKnownGeometry = geometry
            }
            documentFrameChangedSinceCommit = true
            scheduleIfChanged()
        }

        private func viewportFrameChanged() {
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
                    // The clip view is clamped to the shorter document and
                    // stays there, leaving the reply below the fold even though
                    // the net size is unchanged. Catch up only in that case;
                    // ignore sibling chrome resizes (composer, status row, API retry)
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
