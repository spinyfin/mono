import AppKit
import SwiftUI

/// A native toolbar control with explicit per-page availability and action routing.
struct SidebarToolbarButton: NSViewRepresentable {
    let isEnabled: Bool
    let action: () -> Void

    func makeCoordinator() -> Coordinator { Coordinator(action: action) }

    func makeNSView(context: Context) -> NSButton {
        let button = NSButton(
            image: NSImage(systemSymbolName: "sidebar.left", accessibilityDescription: "Toggle Sidebar")!,
            target: context.coordinator,
            action: #selector(Coordinator.press)
        )
        button.bezelStyle = .texturedRounded
        button.isBordered = false
        button.toolTip = "Toggle Sidebar"
        button.setAccessibilityLabel("Toggle Sidebar")
        button.setAccessibilityIdentifier("boss.sidebarToggle")
        button.isEnabled = isEnabled
        return button
    }

    func updateNSView(_ button: NSButton, context: Context) {
        context.coordinator.action = action
        button.isEnabled = isEnabled
    }

    final class Coordinator: NSObject {
        var action: () -> Void

        init(action: @escaping () -> Void) { self.action = action }

        @objc func press() { action() }
    }
}
