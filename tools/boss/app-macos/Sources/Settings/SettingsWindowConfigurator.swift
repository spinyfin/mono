import AppKit
import SwiftUI

/// Makes the hosting Settings window user-resizable and remembers its frame.
///
/// SwiftUI's `Settings` scene sizes its window to the selected tab's content
/// and, by default, does not offer a resize affordance. This reaches the
/// backing `NSWindow` once it exists, adds `.resizable`, enforces a content
/// minimum so every pane stays usable, and registers a frame autosave name so
/// AppKit restores the size on the next launch.
struct SettingsWindowConfigurator: NSViewRepresentable {
    static let frameAutosaveName = "BossSettingsWindow"
    static let minContentSize = NSSize(width: 560, height: 400)

    func makeNSView(context: Context) -> NSView {
        let view = ConfiguratorView(frame: .zero)
        return view
    }

    func updateNSView(_ nsView: NSView, context: Context) {}

    /// Applies the configuration whenever the view lands in a window.
    final class ConfiguratorView: NSView {
        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            guard let window else { return }
            SettingsWindowConfigurator.configure(window)
        }
    }

    @MainActor
    static func configure(_ window: NSWindow) {
        window.styleMask.insert(.resizable)
        window.contentMinSize = minContentSize
        window.setFrameAutosaveName(frameAutosaveName)
    }
}
