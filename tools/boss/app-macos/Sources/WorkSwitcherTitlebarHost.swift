import AppKit
import SwiftUI

/// Tracks whether the hosting window is in native macOS full screen.
///
/// Only native full screen (`styleMask.contains(.fullScreen)`) hides the
/// traffic-light buttons from the toolbar strip above the sidebar. Zoomed
/// windows (`isZoomed` without `.fullScreen`) keep the traffic-light buttons
/// in that strip, so they do not count as maximized for switcher placement.
@MainActor
final class WindowFullScreenObserver: ObservableObject {
    @Published private(set) var isFullScreen = false

    private weak var observedWindow: NSWindow?
    private var tokens: [NSObjectProtocol] = []

    func attach(to window: NSWindow?) {
        guard window !== observedWindow else { return }
        detach()
        guard let window else { return }
        observedWindow = window
        isFullScreen = window.styleMask.contains(.fullScreen)

        let center = NotificationCenter.default
        tokens = [
            center.addObserver(
                forName: NSWindow.didEnterFullScreenNotification,
                object: window,
                queue: .main
            ) { [weak self] _ in
                MainActor.assumeIsolated {
                    self?.isFullScreen = true
                }
            },
            // Move back to the sidebar before the traffic lights animate back in.
            center.addObserver(
                forName: NSWindow.willExitFullScreenNotification,
                object: window,
                queue: .main
            ) { [weak self] _ in
                MainActor.assumeIsolated {
                    self?.isFullScreen = false
                }
            },
            center.addObserver(
                forName: NSWindow.didExitFullScreenNotification,
                object: window,
                queue: .main
            ) { [weak self] _ in
                MainActor.assumeIsolated {
                    self?.isFullScreen = false
                }
            },
        ]
    }

    func detach() {
        let center = NotificationCenter.default
        for token in tokens {
            center.removeObserver(token)
        }
        tokens.removeAll()
        observedWindow = nil
    }
}

/// Minimal snapshot for the titlebar-strip switcher header so it updates
/// without forcing `WindowContentView` to observe board payloads.
private struct WorkSwitcherTitlebarSnapshot: Equatable {
    let hasActiveProducts: Bool
    let isKanban: Bool
    let editorialControlsEnabled: Bool
    let isConnected: Bool
    let hasSelectedProduct: Bool

    @MainActor
    init(model: ChatViewModel) {
        hasActiveProducts = !model.activeProducts.isEmpty
        isKanban = model.navigator.mode == .kanban
        editorialControlsEnabled = model.isEditorialControlsEnabled
        isConnected = model.isConnected
        hasSelectedProduct = model.selectedProduct != nil
    }
}

/// Hosted inside the titlebar strip above the sidebar when the window is in
/// full screen and the Work sidebar is visible.
struct WorkSwitcherSidebarToolbarContent: View {
    let model: ChatViewModel
    @StateObject private var state: WorkPresentationValue<WorkSwitcherTitlebarSnapshot>

    init(model: ChatViewModel) {
        self.model = model
        _state = StateObject(wrappedValue: WorkPresentationValue(updates: model.presentationUpdates) {
            WorkSwitcherTitlebarSnapshot(model: model)
        })
    }

    var body: some View {
        let value = state.value
        if value.hasActiveProducts {
            WorkSwitcherSidebarHeader(
                model: model,
                productsOnly: value.isKanban,
                showsProductActions: value.isKanban,
                editorialControlsEnabled: value.editorialControlsEnabled,
                isConnected: value.isConnected,
                hasSelectedProduct: value.hasSelectedProduct
            )
        }
    }
}

/// Places a `WorkSwitcherSidebarHeader` inside the window's `NSTitlebarView`,
/// aligned horizontally with the sidebar column (and clamped left of the
/// sidebar toggle button when that control sits over the sidebar strip) and
/// centered vertically in the toolbar strip. When not presented, the hosted
/// view is replaced with `EmptyView` and hidden so there is never a duplicate
/// accessibility node or `⌘⇧P` responder.
@MainActor
final class WorkSwitcherTitlebarHost {
    private var container: WorkSwitcherTitlebarContainer?
    private weak var attachedWindow: NSWindow?
    private weak var observedSplitView: NSSplitView?
    private var windowResizeToken: NSObjectProtocol?
    private var splitResizeToken: NSObjectProtocol?
    private var isPresented = false

    /// Exposed for unit tests.
    var installedContainerView: WorkSwitcherTitlebarContainer? { container }

    func update(
        window: NSWindow?,
        content: AnyView,
        isPresented: Bool
    ) {
        self.isPresented = isPresented
        guard let window else {
            detach()
            return
        }
        if attachedWindow !== window {
            detach()
            attachedWindow = window
            windowResizeToken = NotificationCenter.default.addObserver(
                forName: NSWindow.didResizeNotification,
                object: window,
                queue: .main
            ) { [weak self] _ in
                MainActor.assumeIsolated {
                    self?.layoutIfNeeded()
                }
            }
        }

        guard isPresented else {
            if let container {
                container.isHidden = true
                container.hosting.rootView = AnyView(EmptyView())
            }
            return
        }

        guard let titlebarView = Self.findTitlebarView(in: window) else { return }
        let container = container ?? makeContainer()
        if container.superview !== titlebarView {
            titlebarView.addSubview(container)
        }
        container.hosting.rootView = content
        container.isHidden = false
        observeSplitViewIfNeeded(in: window)
        layoutIfNeeded()
    }

    func layoutIfNeeded() {
        guard isPresented,
              let window = attachedWindow,
              let container,
              let titlebarView = container.superview else { return }
        guard let frame = Self.computeFrame(in: titlebarView, window: window, hosting: container.hosting) else {
            container.frame = .zero
            return
        }
        container.frame = frame
    }

    func detach() {
        let center = NotificationCenter.default
        if let windowResizeToken {
            center.removeObserver(windowResizeToken)
        }
        if let splitResizeToken {
            center.removeObserver(splitResizeToken)
        }
        windowResizeToken = nil
        splitResizeToken = nil
        observedSplitView = nil
        container?.removeFromSuperview()
        container = nil
        attachedWindow = nil
    }

    private func makeContainer() -> WorkSwitcherTitlebarContainer {
        let hosting = NSHostingView(rootView: AnyView(EmptyView()))
        hosting.translatesAutoresizingMaskIntoConstraints = true
        let container = WorkSwitcherTitlebarContainer(hosting: hosting)
        self.container = container
        return container
    }

    private func observeSplitViewIfNeeded(in window: NSWindow) {
        let split = Self.outermostVerticalSplitView(in: window.contentView)
        guard split !== observedSplitView else { return }
        if let splitResizeToken {
            NotificationCenter.default.removeObserver(splitResizeToken)
            self.splitResizeToken = nil
        }
        observedSplitView = split
        guard let split else { return }
        splitResizeToken = NotificationCenter.default.addObserver(
            forName: NSSplitView.didResizeSubviewsNotification,
            object: split,
            queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                self?.layoutIfNeeded()
            }
        }
    }

    static func computeFrame(
        in titlebarView: NSView,
        window: NSWindow,
        hosting: NSHostingView<AnyView>
    ) -> NSRect? {
        guard let split = outermostVerticalSplitView(in: window.contentView),
              let sidebarView = split.arrangedSubviews.first else {
            return nil
        }
        let sidebarRect = sidebarView.convert(sidebarView.bounds, to: titlebarView)
        let originX = max(0, sidebarRect.minX)
        var maxX = sidebarRect.maxX

        if let toggleItem = window.toolbar?.items.first(where: {
            $0.itemIdentifier.rawValue.contains("boss.sidebarToggle")
        }),
           let toggleView = toggleItem.view,
           toggleView.window === window {
            let toggleRect = toggleView.convert(toggleView.bounds, to: titlebarView)
            if toggleRect.minX > originX && toggleRect.minX < maxX {
                maxX = toggleRect.minX - 4
            }
        }

        let width = max(0, maxX - originX)
        guard width > 1 else { return nil }

        let barRect: NSRect
        if let toolbarView = findView(matchingClassName: "NSToolbarView", in: titlebarView) {
            barRect = toolbarView.convert(toolbarView.bounds, to: titlebarView)
        } else {
            barRect = titlebarView.bounds
        }

        let fittingHeight = hosting.fittingSize.height
        let height = min(barRect.height, max(28, fittingHeight > 0 ? fittingHeight : 34))
        let y = barRect.minY + (barRect.height - height) / 2
        return NSRect(x: originX, y: y, width: width, height: height)
    }

    static func findTitlebarView(in window: NSWindow) -> NSView? {
        guard let frameView = window.contentView?.superview else { return nil }
        return findView(matchingClassName: "NSTitlebarView", in: frameView)
    }

    static func outermostVerticalSplitView(in view: NSView?) -> NSSplitView? {
        var queue = view.map { [$0] } ?? []
        while !queue.isEmpty {
            let next = queue.removeFirst()
            if let split = next as? NSSplitView, split.isVertical, split.arrangedSubviews.count > 1 {
                return split
            }
            queue.append(contentsOf: next.subviews)
        }
        return nil
    }

    private static func findView(matchingClassName target: String, in root: NSView) -> NSView? {
        var queue = [root]
        while !queue.isEmpty {
            let next = queue.removeFirst()
            if String(describing: type(of: next)).contains(target) {
                return next
            }
            queue.append(contentsOf: next.subviews)
        }
        return nil
    }
}

final class WorkSwitcherTitlebarContainer: NSView {
    let hosting: NSHostingView<AnyView>

    init(hosting: NSHostingView<AnyView>) {
        self.hosting = hosting
        super.init(frame: .zero)
        addSubview(hosting)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    override var mouseDownCanMoveWindow: Bool { false }

    override func layout() {
        super.layout()
        hosting.frame = bounds
    }
}

/// Zero-size SwiftUI anchor that binds `WindowFullScreenObserver` and
/// `WorkSwitcherTitlebarHost` to the enclosing `NSWindow`.
struct WorkSwitcherTitlebarAnchor: NSViewRepresentable {
    let model: ChatViewModel
    let observer: WindowFullScreenObserver
    let isPresented: Bool

    func makeNSView(context: Context) -> AnchorView {
        let view = AnchorView(frame: .zero)
        view.coordinator = context.coordinator
        return view
    }

    func updateNSView(_ nsView: AnchorView, context: Context) {
        nsView.coordinator = context.coordinator
        context.coordinator.update(
            window: nsView.window,
            observer: observer,
            model: model,
            isPresented: isPresented
        )
    }

    static func dismantleNSView(_ nsView: AnchorView, coordinator: Coordinator) {
        coordinator.tearDown()
    }

    func makeCoordinator() -> Coordinator {
        Coordinator()
    }

    final class AnchorView: NSView {
        weak var coordinator: Coordinator?

        override func hitTest(_ point: NSPoint) -> NSView? { nil }

        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            coordinator?.attachWindow(window)
        }
    }

    @MainActor
    final class Coordinator {
        let host = WorkSwitcherTitlebarHost()
        private weak var observer: WindowFullScreenObserver?
        private weak var model: ChatViewModel?
        private var isPresented = false

        func attachWindow(_ window: NSWindow?) {
            observer?.attach(to: window)
            guard let model else { return }
            host.update(
                window: window,
                content: AnyView(WorkSwitcherSidebarToolbarContent(model: model)),
                isPresented: isPresented
            )
        }

        func update(
            window: NSWindow?,
            observer: WindowFullScreenObserver,
            model: ChatViewModel,
            isPresented: Bool
        ) {
            self.observer = observer
            self.model = model
            self.isPresented = isPresented
            observer.attach(to: window)
            host.update(
                window: window,
                content: AnyView(WorkSwitcherSidebarToolbarContent(model: model)),
                isPresented: isPresented
            )
        }

        func tearDown() {
            observer?.detach()
            host.detach()
        }
    }
}
