import Foundation
import Observation
import SwiftUI

/// The content rectangle currently visible in the UIKit scroll view. The
/// hosting view is the height of the whole timeline, so SwiftUI's own scroll
/// visibility cannot see which rows are actually on screen.
@MainActor
@Observable
final class ChatImageViewport {
    var rect: CGRect = .zero
}

/// Carries the measured timeline height straight to the scroll controller so
/// layout never waits on a SwiftUI state round trip.
@MainActor
final class ChatContentMetrics {
    private(set) var height: CGFloat = 0
    var onChange: ((CGFloat) -> Void)?

    func update(height newHeight: CGFloat) {
        guard newHeight > 0, abs(newHeight - height) > 0.5 else { return }
        height = newHeight
        onChange?(newHeight)
    }
}

enum ChatTimelineCoordinate {
    static let name = "chat-timeline"
}

/// Position decisions use the viewport before a content update. Layout of new
/// content must never turn "reading earlier messages" back into tail follow.
struct ChatScrollPositionPolicy {
    private(set) var followsTail = true
    private(set) var historyWasPrepended = false

    mutating func contentChanged(
        previousRowIDs: [String], rowIDs: [String],
        previousPendingCount: Int, pendingCount: Int
    ) {
        if pendingCount > previousPendingCount { followsTail = true }
        if Self.prependedHistory(previousRowIDs: previousRowIDs, rowIDs: rowIDs) {
            historyWasPrepended = true
        }
    }

    mutating func readerMoved(offset: Double, contentHeight: Double, viewportHeight: Double) {
        followsTail = Self.isAtEnd(
            offset: offset, contentHeight: contentHeight, viewportHeight: viewportHeight)
    }

    mutating func readerDragged(offset: Double, startingAt dragStartOffset: Double) {
        if offset < dragStartOffset - 0.5 { followsTail = false }
    }

    mutating func readerSettled(
        offset: Double, startingAt dragStartOffset: Double,
        contentHeight: Double, viewportHeight: Double
    ) {
        // A short drag up from the end is still a leave; the 40-point resume
        // window only applies when the gesture did not finish above its start.
        if offset < dragStartOffset - 0.5 {
            followsTail = false
            return
        }
        followsTail = Self.isAtEnd(
            offset: offset, contentHeight: contentHeight, viewportHeight: viewportHeight)
    }

    mutating func sentMessage() { followsTail = true }
    mutating func resumeFollowing() { followsTail = true }
    mutating func statusBarScrollToTop() { followsTail = false }

    static func prependedHistory(previousRowIDs: [String], rowIDs: [String]) -> Bool {
        // Anchor on the first old row that still exists. The old first row may
        // be an unloaded-agent placeholder that the real agent replaces.
        guard let anchor = previousRowIDs.first(where: { rowIDs.contains($0) }) else {
            return false
        }
        return anchor != rowIDs.first
    }

    static func prependedHistory(previousFirst: String?, rowIDs: [String]) -> Bool {
        prependedHistory(previousRowIDs: previousFirst.map { [$0] } ?? [], rowIDs: rowIDs)
    }

    /// Reader positions within this many points of the end count as the end.
    static let atEndTolerance = 40.0

    private static func isAtEnd(
        offset: Double, contentHeight: Double, viewportHeight: Double
    ) -> Bool {
        offset + viewportHeight >= contentHeight - atEndTolerance
    }

    /// The height delta of a pending history prepend. The prepend stays pending
    /// until a layout pass actually sees a new content height.
    mutating func takePrependDelta(oldHeight: Double, newHeight: Double) -> Double {
        guard historyWasPrepended, newHeight != oldHeight else { return 0 }
        historyWasPrepended = false
        return newHeight - oldHeight
    }

    mutating func offsetAfterLayout(
        offset: Double, oldHeight: Double, newHeight: Double, viewportHeight: Double
    ) -> Double {
        let maximum = max(0, newHeight - viewportHeight)
        let delta = takePrependDelta(oldHeight: oldHeight, newHeight: newHeight)
        if followsTail { return maximum }
        return min(maximum, max(0, offset + delta))
    }
}

#if os(iOS)
import UIKit

/// Measures the actual stack rather than estimating heights of giant Markdown
/// rows in LazyVStack. UIScrollView then scrolls already-laid-out content, and
/// preserves its pixel offset while the reader is above the changing tail.
struct ChatStableScrollView<Content: View>: UIViewControllerRepresentable {
    let rowIDs: [String]
    let pendingCount: Int
    let loadOlder: (() -> Void)?
    @Binding var followsTail: Bool
    let newestRequest: Int
    let metrics: ChatContentMetrics
    let imageViewport: ChatImageViewport
    @ViewBuilder var content: () -> Content

    func makeUIViewController(context: Context) -> ChatScrollController<Content> {
        let controller = ChatScrollController(
            content: content(), imageViewport: imageViewport, metrics: metrics)
        controller.onFollowChanged = { followsTail = $0 }
        controller.update(
            content: content(), rowIDs: rowIDs, pendingCount: pendingCount,
            loadOlder: loadOlder, newestRequest: newestRequest)
        return controller
    }

    func updateUIViewController(_ controller: ChatScrollController<Content>, context: Context) {
        controller.onFollowChanged = { followsTail = $0 }
        controller.update(
            content: content(), rowIDs: rowIDs, pendingCount: pendingCount,
            loadOlder: loadOlder, newestRequest: newestRequest)
    }
}

final class ChatScrollController<Content: View>: UIViewController, UIScrollViewDelegate {
    private let scroll = UIScrollView()
    private let host: UIHostingController<Content>
    private let imageViewport: ChatImageViewport
    private let metrics: ChatContentMetrics
    private var policy = ChatScrollPositionPolicy() {
        didSet {
            if oldValue.followsTail != policy.followsTail {
                // Never write SwiftUI state while a view update may be running.
                DispatchQueue.main.async { [weak self] in
                    guard let self else { return }
                    self.onFollowChanged?(self.policy.followsTail)
                }
            }
        }
    }
    private var rowIDs: [String] = []
    private var pendingCount = 0
    private var applyingLayout = false
    private var loadOlder: (() -> Void)?
    private var newestRequest = 0
    private var measuredContentHeight: CGFloat = 0
    private var pendingContent: Content?
    private var contentFlushTask: Task<Void, Never>?
    private var dragStartOffset: CGFloat?
    private var wasNearTop = false
    private var requestedOlderAtTop = false

    var onFollowChanged: ((Bool) -> Void)?

    init(content: Content, imageViewport: ChatImageViewport, metrics: ChatContentMetrics) {
        host = UIHostingController(rootView: content)
        self.imageViewport = imageViewport
        self.metrics = metrics
        measuredContentHeight = metrics.height
        super.init(nibName: nil, bundle: nil)
        metrics.onChange = { [weak self] height in
            self?.measuredContentHeight = height
            self?.view.setNeedsLayout()
        }
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError("init(coder:) is unavailable") }

    override func viewDidLoad() {
        super.viewDidLoad()
        view.addSubview(scroll)
        scroll.delegate = self
        scroll.keyboardDismissMode = .interactive
        scroll.alwaysBounceVertical = true
        scroll.contentInsetAdjustmentBehavior = .never
        addChild(host)
        host.safeAreaRegions = []
        host.view.backgroundColor = .clear
        scroll.addSubview(host.view)
        host.didMove(toParent: self)
    }

    func update(
        content: Content, rowIDs: [String], pendingCount: Int,
        loadOlder: (() -> Void)?, newestRequest: Int
    ) {
        self.loadOlder = loadOlder
        policy.contentChanged(
            previousRowIDs: self.rowIDs, rowIDs: rowIDs,
            previousPendingCount: self.pendingCount, pendingCount: pendingCount)
        let structuralChange = rowIDs != self.rowIDs || pendingCount != self.pendingCount
        self.rowIDs = rowIDs
        self.pendingCount = pendingCount
        if structuralChange || newestRequest != self.newestRequest {
            contentFlushTask?.cancel()
            contentFlushTask = nil
            pendingContent = nil
            host.rootView = content
            view.setNeedsLayout()
        } else {
            pendingContent = content
            scheduleContentFlush()
        }
        if newestRequest != self.newestRequest {
            self.newestRequest = newestRequest
            resumeFollowingAndScroll()
        }
    }

    private func scheduleContentFlush() {
        guard contentFlushTask == nil else { return }
        contentFlushTask = Task { [weak self] in
            try? await Task.sleep(for: .milliseconds(50))
            guard !Task.isCancelled else { return }
            self?.flushPendingContent()
        }
    }

    private func flushPendingContent() {
        contentFlushTask?.cancel()
        contentFlushTask = nil
        guard let content = pendingContent else { return }
        pendingContent = nil
        host.rootView = content
        view.setNeedsLayout()
    }

    override func viewDidLayoutSubviews() {
        super.viewDidLayoutSubviews()
        applyingLayout = true
        defer { applyingLayout = false }
        let offset = scroll.contentOffset.y
        let oldHeight = scroll.contentSize.height
        scroll.frame = view.bounds
        guard scroll.bounds.width > 0 else { return }
        let width = scroll.bounds.width
        let newHeight: CGFloat
        if measuredContentHeight > 0 {
            newHeight = measuredContentHeight
        } else {
            newHeight = host.sizeThatFits(
                in: CGSize(width: width, height: .greatestFiniteMagnitude)
            ).height
        }
        host.view.frame = CGRect(x: 0, y: 0, width: width, height: newHeight)
        scroll.contentSize = CGSize(width: width, height: newHeight)
        let hadPendingPrepend = policy.historyWasPrepended
        let target = policy.offsetAfterLayout(
            offset: offset, oldHeight: oldHeight, newHeight: newHeight,
            viewportHeight: scroll.bounds.height)
        let prependApplied = hadPendingPrepend && !policy.historyWasPrepended
        let userIsScrolling = scroll.isTracking || scroll.isDragging || scroll.isDecelerating
        if !userIsScrolling {
            if abs(scroll.contentOffset.y - target) > 0.5 {
                scroll.setContentOffset(CGPoint(x: 0, y: target), animated: false)
            }
        } else if prependApplied, !policy.followsTail {
            // Keep the reader's place even mid-drag: shift by the prepended height only.
            scroll.setContentOffset(CGPoint(x: 0, y: target), animated: false)
            if let start = dragStartOffset { dragStartOffset = start + (target - offset) }
        }
        updateImageViewport()
    }

    private func updateImageViewport() {
        let visible = CGRect(
            x: 0, y: scroll.contentOffset.y,
            width: scroll.bounds.width, height: scroll.bounds.height)
        if imageViewport.rect != visible {
            imageViewport.rect = visible
        }
    }

    private func resumeFollowingAndScroll() {
        policy.resumeFollowing()
        view.setNeedsLayout()
        let target = max(0, scroll.contentSize.height - scroll.bounds.height)
        applyingLayout = true
        // Stop any fling and forget the drag so the jump is not read as a drag up.
        scroll.setContentOffset(scroll.contentOffset, animated: false)
        dragStartOffset = nil
        scroll.setContentOffset(CGPoint(x: 0, y: target), animated: false)
        applyingLayout = false
    }

    private func finishUserScroll(_ scrollView: UIScrollView) {
        if policy.followsTail {
            policy.resumeFollowing()
        } else {
            policy.readerSettled(
                offset: scrollView.contentOffset.y,
                startingAt: Double(dragStartOffset ?? scrollView.contentOffset.y),
                contentHeight: scrollView.contentSize.height,
                viewportHeight: scrollView.bounds.height)
        }
        dragStartOffset = nil
        view.setNeedsLayout()
    }

    func scrollViewWillBeginDragging(_ scrollView: UIScrollView) {
        dragStartOffset = scrollView.contentOffset.y
    }

    func scrollViewDidEndDragging(_ scrollView: UIScrollView, willDecelerate decelerate: Bool) {
        if !decelerate { finishUserScroll(scrollView) }
    }

    func scrollViewDidEndDecelerating(_ scrollView: UIScrollView) {
        finishUserScroll(scrollView)
    }

    func scrollViewDidScrollToTop(_ scrollView: UIScrollView) {
        policy.statusBarScrollToTop()
        updateImageViewport()
        view.setNeedsLayout()
    }

    func scrollViewDidScroll(_ scrollView: UIScrollView) {
        guard !applyingLayout else { return }
        let offset = scrollView.contentOffset.y
        if scrollView.isDragging || scrollView.isDecelerating {
            if let dragStartOffset {
                policy.readerDragged(offset: offset, startingAt: dragStartOffset)
            }
        } else {
            policy.readerMoved(
                offset: offset, contentHeight: scrollView.contentSize.height,
                viewportHeight: scrollView.bounds.height)
        }

        updateImageViewport()

        let nearTop = offset < 100
        if !nearTop {
            wasNearTop = false
            requestedOlderAtTop = false
            return
        }
        if !wasNearTop {
            wasNearTop = true
            requestedOlderAtTop = false
        }
        guard !requestedOlderAtTop, scrollView.isDragging || scrollView.isDecelerating else {
            return
        }
        requestedOlderAtTop = true
        loadOlder?()
    }
}
#endif
