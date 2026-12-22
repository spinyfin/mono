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
        let next = window.styleMask.contains(.fullScreen)
        // `updateNSView` calls attach; publishing during a view update is
        // illegal, so apply on the next main-runloop turn if the window is
        // still the one we attached.
        DispatchQueue.main.async { [weak self] in
            guard let self, self.observedWindow === window else { return }
            self.applyIsFullScreen(next)
        }

        let center = NotificationCenter.default
        tokens = [
            center.addObserver(
                forName: NSWindow.didEnterFullScreenNotification,
                object: window,
                queue: .main
            ) { [weak self] _ in
                MainActor.assumeIsolated {
                    self?.applyIsFullScreen(true)
                }
            },
            // Move back to the sidebar before the traffic lights animate back in.
            center.addObserver(
                forName: NSWindow.willExitFullScreenNotification,
                object: window,
                queue: .main
            ) { [weak self] _ in
                MainActor.assumeIsolated {
                    self?.applyIsFullScreen(false)
                }
            },
            center.addObserver(
                forName: NSWindow.didExitFullScreenNotification,
                object: window,
                queue: .main
            ) { [weak self] _ in
                MainActor.assumeIsolated {
                    self?.applyIsFullScreen(false)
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

    private func applyIsFullScreen(_ next: Bool) {
        if isFullScreen != next {
            isFullScreen = next
        }
    }
}

/// Whether the titlebar host currently has a usable picker frame. Starts
/// false so the sidebar row stays up until install succeeds.
@MainActor
final class WorkSwitcherTitlebarInstallState: ObservableObject {
    @Published private(set) var isMounted = false

    func setMounted(_ mounted: Bool) {
        if isMounted != mounted {
            isMounted = mounted
        }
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
    var openAttentions: (() -> Void)? = nil
    @StateObject private var state: WorkPresentationValue<WorkSwitcherTitlebarSnapshot>

    init(model: ChatViewModel, openAttentions: (() -> Void)? = nil) {
        self.model = model
        self.openAttentions = openAttentions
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
                hasSelectedProduct: value.hasSelectedProduct,
                openAttentions: openAttentions
            )
            .id(value.isKanban)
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
    /// Narrower than this after toggle-clamping is treated as unusable; the
    /// host reports failure so the sidebar row stays. Chosen below the ~92pt
    /// strip left of `boss.sidebarToggle` in the capture window so the
    /// intended maximized layout still hosts in the titlebar.
    static let minimumSwitcherWidth: CGFloat = 72

    private var container: WorkSwitcherTitlebarContainer?
    private weak var attachedWindow: NSWindow?
    private weak var observedSplitView: NSSplitView?
    private weak var titlebarWindow: NSWindow?
    private var windowResizeToken: NSObjectProtocol?
    private var titlebarWindowResizeToken: NSObjectProtocol?
    private var splitResizeToken: NSObjectProtocol?
    private var isPresented = false
    private var chromeTimer: Timer?
    private var lastReportedMounted = false

    /// Called whenever the host gains or loses a usable titlebar frame.
    /// The SwiftUI owner must apply the value on the next runloop turn when
    /// this fires from `updateNSView`.
    var onMountedChange: ((Bool) -> Void)?

    /// Exposed for unit tests.
    var installedContainerView: WorkSwitcherTitlebarContainer? { container }

    @discardableResult
    func update(
        window: NSWindow?,
        content: AnyView,
        isPresented: Bool
    ) -> Bool {
        self.isPresented = isPresented
        guard let window else {
            detach()
            return false
        }
        if attachedWindow !== window {
            detachFromWindowKeepingContainer()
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

        if isPresented, chromeTimer == nil {
            // AppKit reparents and animates full-screen chrome without a public
            // reveal notification. Sample actual geometry, never pointer position.
            let timer = Timer(timeInterval: 1.0 / 30, repeats: true) { [weak self] _ in
                MainActor.assumeIsolated { self?.layoutIfNeeded() }
            }
            RunLoop.main.add(timer, forMode: .common)
            chromeTimer = timer
        } else if !isPresented {
            chromeTimer?.invalidate()
            chromeTimer = nil
        }

        guard isPresented else {
            if let container {
                container.isHidden = true
                container.hosting.rootView = AnyView(EmptyView())
            }
            reportMounted(false)
            return false
        }

        guard let titlebarView = Self.findTitlebarView(in: window) else {
            if let container {
                container.isHidden = true
            }
            reportMounted(false)
            return false
        }
        let container = container ?? makeContainer()
        if container.superview !== titlebarView {
            titlebarView.addSubview(container)
        }
        container.hosting.rootView = content
        observeTitlebarWindowIfNeeded(titlebarView)
        observeSplitViewIfNeeded(in: window)
        layoutIfNeeded()
        return lastReportedMounted
    }

    func layoutIfNeeded() {
        guard isPresented,
              let window = attachedWindow,
              let container,
              let titlebarView = container.superview else { return }
        guard let frame = Self.computeFrame(in: titlebarView, window: window, hosting: container.hosting) else {
            container.frame = .zero
            container.isHidden = true
            reportMounted(false)
            return
        }
        if container.frame != frame {
            container.frame = frame
        }
        container.isHidden = false
        reportMounted(true)
    }

    func detach() {
        detachFromWindowKeepingContainer()
        container?.removeFromSuperview()
        container = nil
        reportMounted(false)
    }

    private func detachFromWindowKeepingContainer() {
        chromeTimer?.invalidate()
        chromeTimer = nil
        let center = NotificationCenter.default
        if let windowResizeToken {
            center.removeObserver(windowResizeToken)
        }
        if let titlebarWindowResizeToken {
            center.removeObserver(titlebarWindowResizeToken)
        }
        if let splitResizeToken {
            center.removeObserver(splitResizeToken)
        }
        windowResizeToken = nil
        titlebarWindowResizeToken = nil
        splitResizeToken = nil
        observedSplitView = nil
        titlebarWindow = nil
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

    private func observeTitlebarWindowIfNeeded(_ titlebarView: NSView) {
        let next = titlebarView.window
        guard next !== titlebarWindow else { return }
        if let titlebarWindowResizeToken {
            NotificationCenter.default.removeObserver(titlebarWindowResizeToken)
            self.titlebarWindowResizeToken = nil
        }
        titlebarWindow = next
        guard let next, next !== attachedWindow else { return }
        titlebarWindowResizeToken = NotificationCenter.default.addObserver(
            forName: NSWindow.didResizeNotification,
            object: next,
            queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                self?.layoutIfNeeded()
            }
        }
    }

    private func reportMounted(_ mounted: Bool) {
        guard lastReportedMounted != mounted else { return }
        lastReportedMounted = mounted
        onMountedChange?(mounted)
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
        let sidebarRect = convert(sidebarView.bounds, from: sidebarView, to: titlebarView)
        var originX = max(0, sidebarRect.minX)
        var maxX = sidebarRect.maxX

        if let toggleItem = window.toolbar?.items.first(where: {
            $0.itemIdentifier.rawValue.contains("boss.sidebarToggle")
        }),
           let toggleView = toggleItem.view,
           toggleView.window != nil,
           isUnhiddenInHierarchy(toggleView) {
            // A hidden or reparenting toolbar item can retain its old frame.
            // Reserve only space occupied by a visible control in this strip.
            // Do not sample `visibleRect` here: it can force a toolbar layout
            // while this method already runs from a layout pass.
            let toggleRect = convert(toggleView.bounds, from: toggleView, to: titlebarView)
            if toggleRect.intersects(titlebarView.bounds), toggleRect.minX > originX && toggleRect.minX < maxX {
                maxX = toggleRect.minX - 4
            }
        }

        if window.styleMask.contains(.fullScreen) {
            let buttons = titlebarCandidateWindows(for: window).flatMap { candidate in
                [NSWindow.ButtonType.closeButton, .miniaturizeButton, .zoomButton]
                    .compactMap { candidate.standardWindowButton($0) }
            }
            let visibleFrames = buttons.compactMap { button -> NSRect? in
                guard isEffectivelyVisible(button), let buttonWindow = button.window,
                      buttonWindow.isVisible, buttonWindow.alphaValue > 0 else { return nil }
                // Hidden full-screen chrome can remain ordered above the
                // screen. Its local view frames alone then look visible.
                let screenFrame = buttonWindow.convertToScreen(button.convert(button.visibleRect, to: nil))
                guard let screen = window.screen, screen.frame.intersects(screenFrame) else { return nil }
                let frame = convert(button.bounds, from: button, to: titlebarView)
                return frame.intersects(titlebarView.bounds) ? frame : nil
            }
            originX = leadingEdge(normal: originX, visibleButtonFrames: visibleFrames)
        }

        let width = max(0, maxX - originX)
        guard width >= minimumSwitcherWidth else { return nil }

        let barRect: NSRect
        if let toolbarView = findView(matchingClassName: "NSToolbarView", in: titlebarView) {
            barRect = convert(toolbarView.bounds, from: toolbarView, to: titlebarView)
        } else {
            barRect = titlebarView.bounds
        }

        let fittingHeight = hosting.fittingSize.height
        let height = min(barRect.height, max(28, fittingHeight > 0 ? fittingHeight : 34))
        let y = barRect.minY + (barRect.height - height) / 2
        return NSRect(x: originX, y: y, width: width, height: height)
    }

    /// The header already supplies the same 8pt leading padding as the
    /// windowed sidebar. Start its container at the buttons' trailing edge
    /// so that existing padding supplies the gap, without reserving space
    /// when the buttons disappear.
    static func leadingEdge(normal: CGFloat, visibleButtonFrames: [NSRect]) -> CGFloat {
        max(normal, visibleButtonFrames.map(\.maxX).max() ?? normal)
    }

    static func isUnhiddenInHierarchy(_ view: NSView) -> Bool {
        var ancestor: NSView? = view
        while let current = ancestor {
            if current.isHidden || current.alphaValue <= 0 { return false }
            ancestor = current.superview
        }
        return true
    }

    static func isEffectivelyVisible(_ view: NSView) -> Bool {
        isUnhiddenInHierarchy(view) && !view.visibleRect.isEmpty
    }

    /// Native full screen can reparent the toolbar into an
    /// `NSToolbarFullScreenWindow`. Search this window, its children, and
    /// full-screen chrome that belongs to this window. Class-name matches
    /// without an ownership signal are ignored so another Boss window's
    /// toolbar is never claimed; lookup then fails and the sidebar row stays.
    static func findTitlebarView(in window: NSWindow) -> NSView? {
        for candidate in titlebarCandidateWindows(for: window) {
            if let found = titlebarView(in: candidate) {
                return found
            }
        }
        return nil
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

    static func convert(_ rect: NSRect, from source: NSView, to destination: NSView) -> NSRect {
        if source.window === destination.window {
            return source.convert(rect, to: destination)
        }
        guard let sourceWindow = source.window, let destWindow = destination.window else {
            return source.convert(rect, to: destination)
        }
        let inSourceWindow = source.convert(rect, to: nil)
        let screenRect = sourceWindow.convertToScreen(inSourceWindow)
        let inDestWindow = destWindow.convertFromScreen(screenRect)
        return destination.convert(inDestWindow, from: nil)
    }

    private static func titlebarCandidateWindows(for window: NSWindow) -> [NSWindow] {
        var seen = Set<ObjectIdentifier>()
        var candidates: [NSWindow] = []
        func append(_ candidate: NSWindow) {
            let id = ObjectIdentifier(candidate)
            guard !seen.contains(id) else { return }
            seen.insert(id)
            candidates.append(candidate)
        }
        append(window)
        for child in window.childWindows ?? [] {
            append(child)
        }
        for other in NSApp.windows where other !== window {
            if isOwnedTitlebarCandidate(other, of: window) {
                append(other)
            }
        }
        return candidates
    }

    /// Parent/child always counts. Unparented windows whose class name
    /// contains `"FullScreen"` are claimed only when this window is itself
    /// full screen, shares a screen, and shares chrome geometry — and no
    /// other full-screen content window on that screen could own the same
    /// chrome. Otherwise lookup fails closed.
    private static func isOwnedTitlebarCandidate(_ other: NSWindow, of window: NSWindow) -> Bool {
        if other.parent === window { return true }
        if window.parent === other { return true }
        if (other.childWindows ?? []).contains(where: { $0 === window }) { return true }
        if let parent = other.parent, parent !== window { return false }
        let typeName = String(describing: type(of: other))
        guard typeName.contains("FullScreen") else { return false }
        guard window.styleMask.contains(.fullScreen) else { return false }
        guard other.screen === window.screen else { return false }
        guard framesShareFullScreenChrome(window.frame, other.frame) else { return false }
        let hasCompetingOwner = NSApp.windows.contains { candidate in
            guard candidate !== window, candidate !== other else { return false }
            guard candidate.styleMask.contains(.fullScreen) else { return false }
            guard candidate.screen === window.screen else { return false }
            guard framesShareFullScreenChrome(candidate.frame, other.frame) else { return false }
            return !String(describing: type(of: candidate)).contains("FullScreen")
        }
        return !hasCompetingOwner
    }

    private static func framesShareFullScreenChrome(_ content: NSRect, _ chrome: NSRect) -> Bool {
        if content.equalTo(chrome) { return true }
        let xMatch = abs(content.minX - chrome.minX) < 1
        let widthMatch = abs(content.width - chrome.width) < 1
        return xMatch && widthMatch && chrome.height <= content.height + 1
    }

    private static func titlebarView(in window: NSWindow) -> NSView? {
        if let frameView = window.contentView?.superview,
           let found = findView(matchingClassName: "NSTitlebarView", in: frameView) {
            return found
        }
        if let content = window.contentView,
           let found = findView(matchingClassName: "NSTitlebarView", in: content) {
            return found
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
    let install: WorkSwitcherTitlebarInstallState
    let isPresented: Bool
    let openWindow: OpenWindowAction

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
            install: install,
            model: model,
            isPresented: isPresented,
            openWindow: openWindow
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
        private weak var install: WorkSwitcherTitlebarInstallState?
        private weak var model: ChatViewModel?
        private var isPresented = false
        private var openWindow: OpenWindowAction?
        private var pendingMounted: Bool?

        init() {
            host.onMountedChange = { [weak self] mounted in
                self?.scheduleMounted(mounted)
            }
        }

        func attachWindow(_ window: NSWindow?) {
            observer?.attach(to: window)
            publishHostedContent(window: window)
        }

        func update(
            window: NSWindow?,
            observer: WindowFullScreenObserver,
            install: WorkSwitcherTitlebarInstallState,
            model: ChatViewModel,
            isPresented: Bool,
            openWindow: OpenWindowAction
        ) {
            self.observer = observer
            self.install = install
            self.model = model
            self.isPresented = isPresented
            self.openWindow = openWindow
            observer.attach(to: window)
            publishHostedContent(window: window)
        }

        func tearDown() {
            observer?.detach()
            host.detach()
        }

        private func publishHostedContent(window: NSWindow?) {
            guard let model else { return }
            let content: AnyView
            if let openWindow {
                content = AnyView(
                    WorkSwitcherSidebarToolbarContent(
                        model: model,
                        openAttentions: { openWindow(id: "attentions") }
                    )
                )
            } else {
                content = AnyView(WorkSwitcherSidebarToolbarContent(model: model))
            }
            host.update(
                window: window,
                content: content,
                isPresented: isPresented
            )
        }

        private func scheduleMounted(_ mounted: Bool) {
            pendingMounted = mounted
            DispatchQueue.main.async { [weak self] in
                guard let self, let pending = self.pendingMounted else { return }
                self.pendingMounted = nil
                self.install?.setMounted(pending)
            }
        }
    }
}
