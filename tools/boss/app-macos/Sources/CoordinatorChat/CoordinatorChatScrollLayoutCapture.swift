import AppKit
import SwiftUI

/// Observe actual scroll dimensions, rather than feeding SwiftUI's intermediate
/// lazy-layout estimates back through its geometry change action.
struct CoordinatorChatScrollLayoutCapture: NSViewRepresentable {
    let follow: CoordinatorChatFollowState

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
        private var documentFrameChangedSinceCommit = false
        private var viewportFrameChangedSinceCommit = false
        private var isLiveScrolling = false

        init(follow: CoordinatorChatFollowState) { self.follow = follow }

        func attach(_ scroll: NSScrollView?) {
            if let scroll, self.scroll === scroll, document === scroll.documentView {
                recordRestingGeometry()
                scheduleIfChanged()
                return
            }
            observers.forEach(NotificationCenter.default.removeObserver)
            observers.removeAll()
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
                    guard let self else { return }
                    if self.isLiveScrolling {
                        self.recordLiveScroll()
                    } else {
                        self.recordClipBounds()
                    }
                }
            })
            observers.append(NotificationCenter.default.addObserver(
                forName: NSScrollView.willStartLiveScrollNotification, object: scroll, queue: .main
            ) { [weak self] _ in
                MainActor.assumeIsolated {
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
            guard !follow.isUserScrolling, !isLiveScrolling, let geometry = currentGeometry else { return }
            follow.geometryChanged(geometry)
        }

        private func recordClipBounds() {
            guard !follow.isUserScrolling, !isLiveScrolling, let geometry = currentGeometry else { return }
            follow.clipBoundsChanged(geometry)
        }

        private func recordLiveScroll() {
            guard isLiveScrolling, scroll?.window?.inLiveResize != true,
                  let geometry = currentGeometry else { return }
            follow.nativeLiveScrolled(geometry)
        }

        private func documentFrameChanged() {
            documentFrameChangedSinceCommit = true
            scheduleIfChanged()
        }

        private func viewportFrameChanged() {
            viewportFrameChangedSinceCommit = true
            scheduleIfChanged()
        }

        private func scheduleIfChanged() {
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
                self.follow.layoutChanged?()
            }
        }
    }
}
