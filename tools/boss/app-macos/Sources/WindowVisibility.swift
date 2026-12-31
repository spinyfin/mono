import AppKit
import Combine
import SwiftUI

/// Whether a window's SwiftUI content should keep drawing: not closed, hidden,
/// minimised, or entirely covered. Capture and hosted tests that set
/// `alphaValue` to 0 keep drawing even when AppKit reports them covered.
enum WindowVisibility {
    /// Hosted tests that cannot hide the real app or cover the window set these
    /// and post a visibility notification so probes re-evaluate.
    @MainActor static var testAppHidden: Bool?
    @MainActor static var testOcclusionVisible: Bool?

    @MainActor
    static func resetTestOverrides() {
        testAppHidden = nil
        testOcclusionVisible = nil
    }

    @MainActor
    static func isContentVisible(_ window: NSWindow) -> Bool {
        let appHidden = testAppHidden ?? NSApp.isHidden
        let occlusionVisible = testOcclusionVisible ?? window.occlusionState.contains(.visible)
        return !appHidden
            && window.isVisible
            && !window.isMiniaturized
            && (occlusionVisible || window.alphaValue == 0)
    }

    /// Ask every probe on `window` to re-read visibility after a test override.
    @MainActor
    static func ping(_ window: NSWindow) {
        NotificationCenter.default.post(name: NSWindow.didChangeOcclusionStateNotification, object: window)
        NotificationCenter.default.post(name: NSApplication.didHideNotification, object: NSApp)
    }
}

/// ChatViewModel without observing `objectWillChange`. Window-scoped views
/// observe [[WindowScopedModel]] and read the model through this key, so a
/// hidden window's cards do not subscribe to the whole app model.
private struct UnobservedChatViewModelKey: EnvironmentKey {
    static let defaultValue: ChatViewModel? = nil
}

extension EnvironmentValues {
    var unobservedChatViewModel: ChatViewModel? {
        get { self[UnobservedChatViewModelKey.self] }
        set { self[UnobservedChatViewModelKey.self] = newValue }
    }
}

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
            onChange?(WindowVisibility.isContentVisible(window))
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
    private var subscriptions: [AnyCancellable] = []
    private var isVisible = true
    private var pending = false

    init(model: ChatViewModel) {
        self.model = model
        observe(model)
    }

    var windowIsVisible: Bool { isVisible }

    /// Forward another window-local observable (a terminal VM, markdown
    /// loader, …) through the same visibility gate. The view must not also
    /// `@EnvironmentObject` / `@ObservedObject` that object.
    func observe<O: ObservableObject>(_ object: O) {
        object.objectWillChange
            .sink { [weak self] _ in self?.sourceChanged() }
            .store(in: &subscriptions)
    }

    /// Opens an `any ObservableObject` so ``observe`` can subscribe.
    func observeAny(_ object: any ObservableObject) {
        observeOpened(object)
    }

    private func observeOpened<O: ObservableObject>(_ object: O) {
        observe(object)
    }

    func setWindowVisible(_ visible: Bool) {
        guard visible != isVisible else { return }
        isVisible = visible
        if visible { pending = false }
        // Publish on hide so TimelineViews unmount, and on show so catch-up
        // handlers run even when no model value changed while covered.
        objectWillChange.send()
    }

    private func sourceChanged() {
        if isVisible {
            objectWillChange.send()
        } else {
            pending = true
        }
    }
}

/// Owns one `WindowScopedModel` for a window root, installs the visibility
/// probe that drives it, and is the Equatable boundary so a parent that
/// observes `ChatViewModel` does not rebuild the window on unrelated
/// publishes. Content observes the scoped model via the environment.
struct WindowScopedContent<Content: View, Identity: Equatable>: View, @MainActor Equatable {
    let model: ChatViewModel
    let identity: Identity
    private let content: () -> Content
    @StateObject private var scope: WindowScopedModel

    init(
        model: ChatViewModel,
        identity: Identity,
        extra: (any ObservableObject)? = nil,
        @ViewBuilder content: @escaping () -> Content
    ) {
        self.model = model
        self.identity = identity
        self.content = content
        let scope = WindowScopedModel(model: model)
        if let extra {
            scope.observeAny(extra)
        }
        _scope = StateObject(wrappedValue: scope)
    }

    var body: some View {
        content()
            .environmentObject(scope)
            .environment(\.unobservedChatViewModel, model)
            .background(
                WindowVisibilityProbe { visible in
                    scope.setWindowVisible(visible)
                }
                .frame(width: 0, height: 0)
                .allowsHitTesting(false)
            )
    }

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.model === rhs.model && lhs.identity == rhs.identity
    }
}

extension WindowScopedContent where Identity == Bool {
    init(
        model: ChatViewModel,
        extra: (any ObservableObject)? = nil,
        @ViewBuilder content: @escaping () -> Content
    ) {
        self.init(model: model, identity: true, extra: extra, content: content)
    }
}

/// Tick counters for hosted tests that assert TimelineView clocks pause
/// while a window is not visible.
@MainActor
enum HiddenWindowTimelineDiagnostics {
    static var reviewTerminalTicks = 0
    static var tokenUsageStaleTicks = 0
    static var reviewTerminalContentEvaluations = 0
    static var windowScopedModelEvaluations = 0

    static func reset() {
        reviewTerminalTicks = 0
        tokenUsageStaleTicks = 0
        reviewTerminalContentEvaluations = 0
        windowScopedModelEvaluations = 0
    }
}
