import AppKit
import Combine
import ObjectiveC
import SwiftUI

/// Observes a hosting `NSWindow` and reports when its content should stop
/// drawing: closed, hidden, minimised, or entirely covered.
///
/// Reports are event-driven. A window that has never been on screen is left
/// visible so captures and hosted layout tests that never order a window can
/// still render and update their fixture content.
struct WindowVisibilityProbe: NSViewRepresentable {
    let onChange: @MainActor (Bool) -> Void

    func makeNSView(context: Context) -> Probe {
        let probe = Probe()
        probe.onChange = onChange
        return probe
    }

    func updateNSView(_ probe: Probe, context: Context) {
        probe.onChange = onChange
    }

    static func dismantleNSView(_ probe: Probe, coordinator: ()) {
        probe.stopObserving()
    }

    final class Probe: NSView {
        var onChange: (@MainActor (Bool) -> Void)?
        private var tokens: [NSObjectProtocol] = []
        private var observations: [NSKeyValueObservation] = []

        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            stopObserving()
            guard let window else { return }
            let center = NotificationCenter.default
            let windowNames: [Notification.Name] = [
                NSWindow.didChangeOcclusionStateNotification,
                NSWindow.didMiniaturizeNotification,
                NSWindow.didDeminiaturizeNotification,
                NSWindow.willCloseNotification,
            ]
            let appNames: [Notification.Name] = [
                NSApplication.didHideNotification,
                NSApplication.didUnhideNotification,
            ]
            let notify: @Sendable (Notification) -> Void = { [weak self] _ in
                MainActor.assumeIsolated { self?.report() }
            }
            tokens = windowNames.map { center.addObserver(forName: $0, object: window, queue: .main, using: notify) }
                + appNames.map { center.addObserver(forName: $0, object: NSApp, queue: .main, using: notify) }
            observations = [
                window.observe(\.isVisible, options: [.new]) { [weak self] _, _ in
                    MainActor.assumeIsolated { self?.report() }
                },
                window.observe(\.isMiniaturized, options: [.new]) { [weak self] _, _ in
                    MainActor.assumeIsolated { self?.report() }
                },
            ]
            if window.isVisible {
                report()
            }
        }

        func stopObserving() {
            let center = NotificationCenter.default
            for token in tokens { center.removeObserver(token) }
            tokens.removeAll()
            observations.removeAll()
        }

        private func report() {
            guard let window else { return }
            let appHidden = NSApp.isHidden
            let visible = !appHidden
                && window.isVisible
                && !window.isMiniaturized
                && (window.occlusionState.contains(.visible) || window.alphaValue == 0)
            onChange?(visible)
        }
    }
}

/// A value boundary that forwards `ChatViewModel` publications only while the
/// hosting window can be seen. Views observe this object instead of the whole
/// model, so an unrelated app update does not redraw a hidden window's content
/// and stale state is delivered in one update when the window returns.
@MainActor
final class WindowScopedModel: ObservableObject {
    let model: ChatViewModel
    private var subscription: AnyCancellable?
    private var isVisible = true
    private var pending = false

    init(model: ChatViewModel) {
        self.model = model
        subscription = model.objectWillChange.sink { [weak self] _ in
            guard let self else { return }
            if self.isVisible {
                self.objectWillChange.send()
            } else {
                self.pending = true
            }
        }
    }

    var windowIsVisible: Bool { isVisible }

    func setWindowVisible(_ visible: Bool) {
        guard visible != isVisible else { return }
        isVisible = visible
        guard visible else { return }
        let deliver = pending
        pending = false
        if deliver { objectWillChange.send() }
    }
}

/// Owns one `WindowScopedModel` for a window root and installs the visibility
/// probe that drives it. Content observes the scoped model via the environment.
struct WindowScopedContent<Content: View>: View {
    @StateObject private var scope: WindowScopedModel
    private let content: Content

    init(model: ChatViewModel, @ViewBuilder content: () -> Content) {
        _scope = StateObject(wrappedValue: WindowScopedModel(model: model))
        self.content = content()
    }

    var body: some View {
        content
            .environmentObject(scope)
            .background(
                WindowVisibilityProbe { visible in
                    scope.setWindowVisible(visible)
                }
                .frame(width: 0, height: 0)
                .allowsHitTesting(false)
            )
    }
}

/// Keeps the window's content view detached while the window is closed,
/// hidden, minimised, or entirely covered. Detaching the view (rather than
/// merely hiding it) stops SwiftUI from updating the view graph; the same
/// hosting controller/view is retained and reattached when the window returns,
/// preserving its state.
///
/// Used by AppKit-owned windows such as Settings, which do not run any
/// close/lease lifecycle in `.onAppear`/`.onDisappear`.
@MainActor
final class WindowContentSuspension {
    private weak var window: NSWindow?
    private var tokens: [NSObjectProtocol] = []
    private var observations: [NSKeyValueObservation] = []
    private var retainedController: NSViewController?
    private var retainedView: NSView?
    private var hasBeenVisible = false
    private var isSuspended = false

    static func install(on window: NSWindow) {
        guard objc_getAssociatedObject(window, &Self.associationKey) == nil else { return }
        let suspension = WindowContentSuspension(window: window)
        objc_setAssociatedObject(window, &Self.associationKey, suspension, .OBJC_ASSOCIATION_RETAIN_NONATOMIC)
        suspension.observe()
    }

    /// Reattach suspended content synchronously before an explicit `showWindow`.
    static func resume(on window: NSWindow) {
        guard let suspension = objc_getAssociatedObject(window, &Self.associationKey) as? WindowContentSuspension else {
            return
        }
        suspension.hasBeenVisible = true
        suspension.setSuspended(false)
    }

    private static var associationKey: UInt8 = 0

    private init(window: NSWindow) {
        self.window = window
        hasBeenVisible = window.isVisible
    }

    private func observe() {
        guard let window else { return }
        let center = NotificationCenter.default
        let windowNames: [Notification.Name] = [
            NSWindow.didChangeOcclusionStateNotification,
            NSWindow.didMiniaturizeNotification,
            NSWindow.didDeminiaturizeNotification,
            NSWindow.willCloseNotification,
        ]
        let appNames: [Notification.Name] = [
            NSApplication.didHideNotification,
            NSApplication.didUnhideNotification,
        ]
        let notify: @Sendable (Notification) -> Void = { [weak self] _ in
            MainActor.assumeIsolated { self?.report() }
        }
        tokens = windowNames.map { center.addObserver(forName: $0, object: window, queue: .main, using: notify) }
            + appNames.map { center.addObserver(forName: $0, object: NSApp, queue: .main, using: notify) }
        observations = [
            window.observe(\.isVisible, options: [.new]) { [weak self] _, _ in
                MainActor.assumeIsolated { self?.report() }
            },
            window.observe(\.isMiniaturized, options: [.new]) { [weak self] _, _ in
                MainActor.assumeIsolated { self?.report() }
            },
        ]
        if window.isVisible {
            report()
        }
    }

    private func report() {
        guard let window else { return }
        if window.isVisible { hasBeenVisible = true }
        guard hasBeenVisible else { return }
        let visible = !NSApp.isHidden
            && window.isVisible
            && !window.isMiniaturized
            && (window.occlusionState.contains(.visible) || window.alphaValue == 0)
        setSuspended(!visible)
    }

    private func setSuspended(_ suspend: Bool) {
        guard let window, suspend != isSuspended else { return }
        if suspend {
            if let controller = window.contentViewController {
                retainedController = controller
                window.contentViewController = nil
            } else if let view = window.contentView {
                retainedView = view
                let placeholder = NSView(frame: window.contentView?.bounds ?? .zero)
                placeholder.autoresizingMask = [.width, .height]
                window.contentView = placeholder
            }
            isSuspended = retainedController != nil || retainedView != nil
        } else {
            if let controller = retainedController {
                window.contentViewController = controller
            } else if let view = retainedView {
                window.contentView = view
            }
            retainedController = nil
            retainedView = nil
            isSuspended = false
        }
    }
}

/// Installs [[WindowContentSuspension]] on the hosting window from a view
/// background. For AppKit-owned windows and tool windows whose content has no
/// close/lease lifecycle that a detach could disturb.
struct WindowContentSuspensionProbe: NSViewRepresentable {
    func makeNSView(context: Context) -> Probe { Probe() }
    func updateNSView(_ probe: Probe, context: Context) {}

    final class Probe: NSView {
        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            guard let window else { return }
            MainActor.assumeIsolated {
                WindowContentSuspension.install(on: window)
            }
        }
    }
}
