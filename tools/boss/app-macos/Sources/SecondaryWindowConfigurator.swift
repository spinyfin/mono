import AppKit
import SwiftUI

/// Enforces independent top-level `NSWindow` behavior for Boss's secondary
/// windows (screenshot viewer, transcript viewer, design-doc viewers, review
/// terminal, Settings, and utility windows).
///
/// ## Why SwiftUI's secondary-scene defaults fail under fullscreen
///
/// On macOS, SwiftUI's `AppWindowsController.WindowInfo.collectionBehaviors`
/// assigns `[.primary, .fullScreenPrimary]` only to the first scene declared
/// in `App.body` (the main kanban/workspace window) and assigns
/// `[.auxiliary, .fullScreenAuxiliary]` to every subsequent `Window` and
/// `WindowGroup` scene. In addition, value-keyed `WindowGroup` scenes (such as
/// `"attachment-viewer"`, `"transcript-viewer"`, and `"design-renderer"`) leave
/// `NSWindow.tabbingMode` at `.automatic`.
///
/// When any Boss window is in native fullscreen and a secondary window with
/// `tabbingMode == .automatic` and `[.auxiliary, .fullScreenAuxiliary]` opens:
/// - `_shouldOpenInNewFullScreenSpace` is `false` (because of `.auxiliary` /
///   `.fullScreenAuxiliary`), and
/// - under macOS's default "Prefer tabs when opening documents: In Full Screen"
///   setting, AppKit's `_doTabbedWindowOrderInWithWasVisible:mode:` sees a
///   mismatched `tabbingIdentifier` and routes the secondary window into
///   `_NSFullScreenModalStackController` over the fullscreen Space, stretching
///   it to screen height while leaving its windowed Close and Minimize buttons
///   lit up even though Minimize (`miniaturize:`) becomes a no-op and opening
///   additional viewers stacks/traps them in the fullscreen Space.
/// - Furthermore, SwiftUI's `WindowBehaviorBridge` re-writes
///   `window.collectionBehavior = [.auxiliary, .fullScreenAuxiliary]` whenever
///   view preferences change (for example, when `.navigationTitle` updates to
///   a loaded screenshot caption), clobbering any one-shot `onAppear` fix.
///
/// Giving every secondary window `tabbingMode = .disallowed` and replacing
/// `[.auxiliary, .fullScreenAuxiliary]` with `[.primary, .fullScreenPrimary]`
/// — and keeping those invariants enforced via KVO across SwiftUI preference
/// passes — ensures every secondary window opens as a genuinely independent
/// window with working Close, Minimize, and Zoom controls and full native
/// fullscreen capability of its own.
@MainActor
enum SecondaryWindowConfiguration {
    static let requiredWindowedStyleMask: NSWindow.StyleMask = [
        .titled,
        .closable,
        .miniaturizable,
        .resizable,
    ]

    static func normalizedCollectionBehavior(
        from current: NSWindow.CollectionBehavior
    ) -> NSWindow.CollectionBehavior {
        var behavior = current
        behavior.remove([.auxiliary, .fullScreenAuxiliary, .fullScreenNone])
        behavior.insert([.primary, .fullScreenPrimary])
        return behavior
    }

    static func apply(to window: NSWindow, isTransitioningFullScreen: Bool = false) {
        if window.tabbingMode != .disallowed {
            window.tabbingMode = .disallowed
        }

        let desiredBehavior = normalizedCollectionBehavior(from: window.collectionBehavior)
        if window.collectionBehavior != desiredBehavior {
            window.collectionBehavior = desiredBehavior
        }

        if !isTransitioningFullScreen, !window.styleMask.contains(.fullScreen) {
            let desiredMask = window.styleMask.union(requiredWindowedStyleMask)
            if window.styleMask != desiredMask {
                window.styleMask = desiredMask
            }
        }
    }
}

/// Zero-size `NSView` that binds to its hosting `NSWindow` as soon as the
/// SwiftUI hierarchy mounts (before `showWindow` orders the window on screen)
/// and keeps [[SecondaryWindowConfiguration]] enforced across SwiftUI
/// `WindowBehaviorBridge` preference updates.
@MainActor
final class SecondaryWindowConfiguratorView: NSView {
    private weak var observedWindow: NSWindow?
    private var kvoTokens: [NSKeyValueObservation] = []
    private var notificationTokens: [NSObjectProtocol] = []
    private var isApplying = false
    private var isTransitioningFullScreen = false

    override func hitTest(_ point: NSPoint) -> NSView? {
        nil
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        attach(to: window)
    }

    func tearDownObservers() {
        kvoTokens.removeAll()
        for token in notificationTokens {
            NotificationCenter.default.removeObserver(token)
        }
        notificationTokens.removeAll()
        observedWindow = nil
        isTransitioningFullScreen = false
    }

    func reapplyIfNeeded() {
        guard let window = observedWindow ?? self.window, !isApplying else { return }
        isApplying = true
        defer { isApplying = false }
        SecondaryWindowConfiguration.apply(
            to: window,
            isTransitioningFullScreen: isTransitioningFullScreen
        )
    }

    private func attach(to newWindow: NSWindow?) {
        guard newWindow !== observedWindow else {
            reapplyIfNeeded()
            return
        }
        tearDownObservers()
        guard let newWindow else { return }
        observedWindow = newWindow

        reapplyIfNeeded()

        kvoTokens = [
            newWindow.observe(\.collectionBehavior, options: [.new]) { [weak self] _, _ in
                MainActor.assumeIsolated {
                    self?.reapplyIfNeeded()
                }
            },
            newWindow.observe(\.tabbingMode, options: [.new]) { [weak self] _, _ in
                MainActor.assumeIsolated {
                    self?.reapplyIfNeeded()
                }
            },
            newWindow.observe(\.styleMask, options: [.new]) { [weak self] _, _ in
                MainActor.assumeIsolated {
                    self?.reapplyIfNeeded()
                }
            },
        ]

        let center = NotificationCenter.default
        notificationTokens = [
            center.addObserver(
                forName: NSWindow.willEnterFullScreenNotification,
                object: newWindow,
                queue: .main
            ) { [weak self] _ in
                MainActor.assumeIsolated {
                    self?.isTransitioningFullScreen = true
                }
            },
            center.addObserver(
                forName: NSWindow.didEnterFullScreenNotification,
                object: newWindow,
                queue: .main
            ) { [weak self] _ in
                MainActor.assumeIsolated {
                    self?.isTransitioningFullScreen = false
                    self?.reapplyIfNeeded()
                }
            },
            center.addObserver(
                forName: NSWindow.willExitFullScreenNotification,
                object: newWindow,
                queue: .main
            ) { [weak self] _ in
                MainActor.assumeIsolated {
                    self?.isTransitioningFullScreen = true
                }
            },
            center.addObserver(
                forName: NSWindow.didExitFullScreenNotification,
                object: newWindow,
                queue: .main
            ) { [weak self] _ in
                MainActor.assumeIsolated {
                    self?.isTransitioningFullScreen = false
                    self?.reapplyIfNeeded()
                }
            },
        ]
    }
}

private struct SecondaryWindowConfigurator: NSViewRepresentable {
    func makeNSView(context: Context) -> SecondaryWindowConfiguratorView {
        SecondaryWindowConfiguratorView(frame: .zero)
    }

    func updateNSView(_ nsView: SecondaryWindowConfiguratorView, context: Context) {
        nsView.reapplyIfNeeded()
    }

    static func dismantleNSView(_ nsView: SecondaryWindowConfiguratorView, coordinator: ()) {
        nsView.tearDownObservers()
    }
}

extension View {
    /// Configures the hosting `NSWindow` as an independent secondary window
    /// (`tabbingMode = .disallowed`, `[.primary, .fullScreenPrimary]`, and
    /// standard close/minimize/resize style mask).
    ///
    /// Attached via a zero-size non-hit-testing `.background(...)` view so a
    /// root `NavigationSplitView` keeps its native split-view controller
    /// promotion.
    func secondaryWindowConfiguration() -> some View {
        background(
            SecondaryWindowConfigurator()
                .frame(width: 0, height: 0)
                .allowsHitTesting(false)
        )
    }
}
