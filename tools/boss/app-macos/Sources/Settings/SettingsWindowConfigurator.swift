import AppKit
import UpdateCore
import SwiftUI

/// Settings owns its AppKit window instead of mutating a SwiftUI Settings
/// scene during view attachment. The scene can overwrite those mutations
/// when it applies the selected tab's sizing policy.
enum SettingsWindowConfigurator {
    static let minContentSize = NSSize(width: 560, height: 400)
    static let sizeKey = "boss.settings.contentSize"
}

enum SettingsTab: String, CaseIterable {
    case workers = "Workers", engine = "Engine", backups = "Backups", hosts = "Hosts"
    case flags = "Feature Flags", trunk = "Trunk", updates = "Updates"

    var symbol: String {
        switch self {
        case .workers: "person.2"
        case .engine: "gearshape"
        case .backups: "externaldrive.badge.icloud"
        case .hosts: "server.rack"
        case .flags: "flag"
        case .trunk: "arrow.triangle.merge"
        case .updates: "arrow.down.circle"
        }
    }
}

@MainActor
final class SettingsWindowController: NSWindowController, NSWindowDelegate {
    let tabs = NSTabViewController()
    let flagStore: FeatureFlagsStore
    private let defaults: UserDefaults

    init(
        chatModel: ChatViewModel,
        updateModel: UpdateModel,
        defaults: UserDefaults = BossDefaults.store,
        driverQuotaTickPeriod: TimeInterval = 60
    ) {
        self.defaults = defaults
        self.flagStore = FeatureFlagsStore(model: chatModel, initiallyVisible: false)
        let minimum = SettingsWindowConfigurator.minContentSize
        let saved = defaults.string(forKey: SettingsWindowConfigurator.sizeKey).map(NSSizeFromString)
        let size = saved.map { NSSize(width: max(minimum.width, $0.width), height: max(minimum.height, $0.height)) }
            ?? NSSize(width: 760, height: 600)
        let window = NSWindow(
            contentRect: NSRect(origin: .zero, size: size),
            styleMask: [.titled, .closable, .miniaturizable, .resizable],
            backing: .buffered, defer: false
        )
        super.init(window: window)
        window.title = "Settings"
        window.isReleasedWhenClosed = false
        SecondaryWindowConfiguration.apply(to: window)
        tabs.tabStyle = .toolbar
        // AppKit must preserve the user's size when selecting a different tab.
        tabs.tabView.translatesAutoresizingMaskIntoConstraints = true
        for tab in SettingsTab.allCases {
            let host = NSHostingController(rootView: SettingsView(
                chatModel: chatModel,
                tab: tab,
                driverQuotaTickPeriod: driverQuotaTickPeriod
            )
            .environmentObject(updateModel)
            .environmentObject(flagStore))
            host.sizingOptions = []
            let item = NSTabViewItem(viewController: host)
            item.label = tab.rawValue
            item.image = NSImage(systemSymbolName: tab.symbol, accessibilityDescription: tab.rawValue)
            tabs.addTabViewItem(item)
        }
        window.contentViewController = tabs
        window.contentMinSize = minimum
        window.setContentSize(size)
        window.center()
        window.delegate = self
    }

    required init?(coder: NSCoder) { nil }

    /// AppDelegate keeps this controller, and `isReleasedWhenClosed` is false, so
    /// `close()` / `orderOut` take the window off screen while the tab hosts stay
    /// mounted. Activate and order that same window front so Settings can be found
    /// again; `NSWindowController.showWindow` already re-shows an offscreen window,
    /// and the explicit `makeKeyAndOrderFront` also recovers a miniaturized one.
    override func showWindow(_ sender: Any?) {
        guard let window else {
            super.showWindow(sender)
            return
        }
        SecondaryWindowConfiguration.apply(to: window)
        if window.isMiniaturized { window.deminiaturize(nil) }
        if !BossEnginePaths.isIsolatedInstance && !BossEnginePaths.isRunningInTestContext {
            NSApp.activate(ignoringOtherApps: true)
        }
        window.makeKeyAndOrderFront(sender)
    }

    func windowDidResize(_ notification: Notification) {
        guard let window else { return }
        defaults.set(NSStringFromSize(window.contentLayoutRect.size), forKey: SettingsWindowConfigurator.sizeKey)
    }
}
