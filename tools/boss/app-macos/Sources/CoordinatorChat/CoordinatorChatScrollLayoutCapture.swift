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
        }

        private let follow: CoordinatorChatFollowState
        private weak var scroll: NSScrollView?
        private weak var document: NSView?
        private var observers: [NSObjectProtocol] = []
        private var committed: Layout?
        private var scheduled = false

        init(follow: CoordinatorChatFollowState) { self.follow = follow }

        func attach(_ scroll: NSScrollView?) {
            if let scroll, self.scroll === scroll, document === scroll.documentView {
                scheduleIfChanged()
                return
            }
            observers.forEach(NotificationCenter.default.removeObserver)
            observers.removeAll()
            self.scroll = scroll
            document = scroll?.documentView
            committed = nil
            guard let scroll, let document else { return }
            for view in [document, scroll.contentView] {
                view.postsFrameChangedNotifications = true
                observers.append(NotificationCenter.default.addObserver(
                    forName: NSView.frameDidChangeNotification, object: view, queue: .main
                ) { [weak self] _ in
                    MainActor.assumeIsolated { self?.scheduleIfChanged() }
                })
            }
            scheduleIfChanged()
        }

        private var layout: Layout? {
            guard let scroll, let document else { return nil }
            return Layout(document: document.frame.size, viewport: scroll.contentView.bounds.size)
        }

        private func scheduleIfChanged() {
            guard layout != committed, !scheduled else { return }
            scheduled = true
            DispatchQueue.main.async { [weak self] in
                guard let self else { return }
                self.scheduled = false
                guard let layout = self.layout, layout != self.committed else { return }
                self.committed = layout
                self.follow.layoutChanged?()
            }
        }
    }
}
