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

private struct WindowScopedModelKey: EnvironmentKey {
    static let defaultValue: WindowScopedModel? = nil
}

extension EnvironmentValues {
    var windowScopedModel: WindowScopedModel? {
        get { self[WindowScopedModelKey.self] }
        set { self[WindowScopedModelKey.self] = newValue }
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
        probe.dismantle()
    }

    final class Probe: NSView {
        var onChange: (@MainActor (Bool) -> Void)?
        private var tokens: [NSObjectProtocol] = []
        private var observations: [NSKeyValueObservation] = []
        private var hasBeenAttached = false

        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            stopObserving()
            guard let window else {
                if hasBeenAttached {
                    onChange?(false)
                }
                return
            }
            let wasAttached = hasBeenAttached
            hasBeenAttached = true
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
            if window.isVisible || wasAttached {
                report()
            }
        }

        func dismantle() {
            if hasBeenAttached {
                onChange?(false)
                hasBeenAttached = false
            }
            stopObserving()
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
        _scope = StateObject(wrappedValue: {
            let scope = WindowScopedModel(model: model)
            if let extra {
                scope.observeAny(extra)
            }
            return scope
        }())
    }

    var body: some View {
        content()
            .environmentObject(scope)
            .environment(\.windowScopedModel, scope)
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

/// Supplies a Settings view with the window-scoped chat model when hosted in
/// the real Settings window, or with a directly injected `ChatViewModel` in
/// component captures and hosted tests. Observers subscribe to the source so a
/// hidden window's content stops redrawing and a visible one stays current.
@MainActor
final class SettingsModelSource: ObservableObject {
    let model: ChatViewModel
    private var subscription: AnyCancellable?
    /// Nil on the direct-injection path (component captures and hosted tests),
    /// where there is no window whose visibility could gate redraws.
    private let windowModel: WindowScopedModel?

    init(windowModel: WindowScopedModel) {
        self.model = windowModel.model
        self.windowModel = windowModel
        subscription = windowModel.objectWillChange.sink { [weak self] _ in
            self?.objectWillChange.send()
        }
    }

    init(chatModel: ChatViewModel) {
        self.model = chatModel
        self.windowModel = nil
        subscription = chatModel.objectWillChange.sink { [weak self] _ in
            self?.objectWillChange.send()
        }
    }

    /// Whether the hosting window can be seen. Direct-injection callers have
    /// no window to hide, so they stay visible and keep their clock running.
    var windowIsVisible: Bool {
        windowModel?.windowIsVisible ?? true
    }
}

struct WindowScopedOrLegacyModel<Content: View>: View {
    @Environment(\.windowScopedModel) private var windowModel
    private let content: () -> Content

    init(@ViewBuilder content: @escaping () -> Content) {
        self.content = content
    }

    var body: some View {
        if let windowModel {
            ScopedModelSourceHost(windowModel: windowModel, content: content)
        } else {
            LegacyModelSourceHost(content: content)
        }
    }
}

private struct ScopedModelSourceHost<Content: View>: View {
    @StateObject private var source: SettingsModelSource
    private let content: () -> Content

    init(windowModel: WindowScopedModel, @ViewBuilder content: @escaping () -> Content) {
        _source = StateObject(wrappedValue: SettingsModelSource(windowModel: windowModel))
        self.content = content
    }

    var body: some View {
        content().environmentObject(source)
    }
}

private struct LegacyModelSourceHost<Content: View>: View {
    @EnvironmentObject private var chatModel: ChatViewModel
    private let content: () -> Content

    init(@ViewBuilder content: @escaping () -> Content) {
        self.content = content
    }

    var body: some View {
        LegacyChatModelSourceHost(chatModel: chatModel, content: content)
    }
}

private struct LegacyChatModelSourceHost<Content: View>: View {
    @StateObject private var source: SettingsModelSource
    private let content: () -> Content

    init(chatModel: ChatViewModel, @ViewBuilder content: @escaping () -> Content) {
        _source = StateObject(wrappedValue: SettingsModelSource(chatModel: chatModel))
        self.content = content
    }

    var body: some View {
        content().environmentObject(source)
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
