import Foundation
import SwiftUI

/// Position decisions use the viewport before a content update. Layout of new
/// content must never turn "reading earlier messages" back into tail follow.
struct ChatScrollPositionPolicy {
    private(set) var followsTail = true

    mutating func readerMoved(offset: Double, contentHeight: Double, viewportHeight: Double) {
        followsTail = offset + viewportHeight >= contentHeight - 40
    }

    mutating func sentMessage() { followsTail = true }

    static func prependedHistory(previousFirst: String?, rowIDs: [String]) -> Bool {
        guard let previousFirst else { return false }
        return previousFirst != rowIDs.first && rowIDs.contains(previousFirst)
    }

    func offsetAfterLayout(
        offset: Double, oldHeight: Double, newHeight: Double, viewportHeight: Double, prepended: Bool
    ) -> Double {
        let maximum = max(0, newHeight - viewportHeight)
        if followsTail { return maximum }
        let preserved = offset + (prepended ? newHeight - oldHeight : 0)
        return min(maximum, max(0, preserved))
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
    let loadOlder: () -> Void
    @ViewBuilder var content: () -> Content

    func makeUIViewController(context: Context) -> ChatScrollController<Content> {
        ChatScrollController(content: content())
    }

    func updateUIViewController(_ controller: ChatScrollController<Content>, context: Context) {
        controller.update(content: content(), rowIDs: rowIDs, pendingCount: pendingCount, loadOlder: loadOlder)
    }
}

final class ChatScrollController<Content: View>: UIViewController, UIScrollViewDelegate {
    private let scroll = UIScrollView()
    private let host: UIHostingController<Content>
    private var policy = ChatScrollPositionPolicy()
    private var rowIDs: [String] = []
    private var pendingCount = 0
    private var prepended = false
    private var applyingLayout = false
    private var loadOlder: (() -> Void)?

    init(content: Content) {
        host = UIHostingController(rootView: content)
        super.init(nibName: nil, bundle: nil)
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
        host.sizingOptions = [.preferredContentSize]
        host.view.backgroundColor = .clear
        scroll.addSubview(host.view)
        host.didMove(toParent: self)
    }

    func update(content: Content, rowIDs: [String], pendingCount: Int, loadOlder: @escaping () -> Void) {
        self.loadOlder = loadOlder
        if ChatScrollPositionPolicy.prependedHistory(previousFirst: self.rowIDs.first, rowIDs: rowIDs) {
            prepended = true
        }
        if pendingCount > self.pendingCount { policy.sentMessage() }
        self.rowIDs = rowIDs
        self.pendingCount = pendingCount
        host.rootView = content
        view.setNeedsLayout()
    }

    override func preferredContentSizeDidChange(forChildContentContainer container: any UIContentContainer) {
        super.preferredContentSizeDidChange(forChildContentContainer: container)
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
        let size = host.sizeThatFits(in: CGSize(width: scroll.bounds.width, height: .greatestFiniteMagnitude))
        host.view.frame = CGRect(x: 0, y: 0, width: scroll.bounds.width, height: size.height)
        scroll.contentSize = CGSize(width: scroll.bounds.width, height: size.height)
        let target = policy.offsetAfterLayout(
            offset: offset, oldHeight: oldHeight, newHeight: size.height,
            viewportHeight: scroll.bounds.height, prepended: prepended)
        prepended = false
        if abs(scroll.contentOffset.y - target) > 0.5 {
            scroll.setContentOffset(CGPoint(x: 0, y: target), animated: false)
        }
    }

    func scrollViewDidScroll(_ scrollView: UIScrollView) {
        guard !applyingLayout else { return }
        policy.readerMoved(
            offset: scrollView.contentOffset.y, contentHeight: scrollView.contentSize.height,
            viewportHeight: scrollView.bounds.height)
        if scrollView.contentOffset.y < 100, scrollView.isDragging || scrollView.isDecelerating {
            loadOlder?()
        }
    }
}
#endif
