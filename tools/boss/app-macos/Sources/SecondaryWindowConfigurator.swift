import AppKit
import SwiftUI

/// Keeps secondary windows untabbed without changing SwiftUI's Space placement.
/// Automatic tabbing can route value-keyed viewers through AppKit's fullscreen
/// modal stack. Disallow tabbing before ordering the window and after preference
/// updates. Preserve auxiliary collection behavior, including for singleton scenes
/// such as the description viewer (see mono#2527).
/// Close failures have not been reproduced by the modal-state tests; the tabbing
/// mechanism alone does not establish a cause for an unresponsive Close button.
@MainActor
enum SecondaryWindowConfiguration {
    static let requiredWindowedStyleMask: NSWindow.StyleMask = [
        .titled,
        .closable,
        .miniaturizable,
        .resizable,
    ]

    static func apply(to window: NSWindow, isTransitioningFullScreen: Bool = false) {
        if window.tabbingMode != .disallowed {
            window.tabbingMode = .disallowed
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
    /// (`tabbingMode = .disallowed` and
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
