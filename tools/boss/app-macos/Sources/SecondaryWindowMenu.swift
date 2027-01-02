import SwiftUI

/// One Window-menu entry that opens a singleton secondary window. The menu and
/// its capture are both built from `SecondaryWindowMenu.entries`.
struct SecondaryWindowMenuEntry: Identifiable {
    let title: String
    let windowID: String
    /// Remembers whether the window is open so the entry can close it again.
    let defaultsKey: String
    let key: KeyEquivalent

    var id: String { windowID }

    /// The shortcut as the menu shows it: ⇧⌘A.
    var shortcutLabel: String { "⇧⌘" + String(key.character).uppercased() }
}

enum SecondaryWindowMenu {
    /// The end-user feed of significant events.
    static let activity = SecondaryWindowMenuEntry(
        title: "Activity", windowID: "activity", defaultsKey: "boss.activityFeed.visible", key: "a")
    /// Dispatch events, engine attempts and raw logs.
    static let diagnostics = SecondaryWindowMenuEntry(
        title: "Diagnostics", windowID: "diagnostics", defaultsKey: "boss.diagnostics.visible", key: "l")
    static let metrics = SecondaryWindowMenuEntry(
        title: "Metrics", windowID: "metrics", defaultsKey: "boss.metricsViewer.visible", key: "m")
    static let tokenUsage = SecondaryWindowMenuEntry(
        title: "Token Usage", windowID: "token-usage", defaultsKey: "boss.tokenUsage.visible", key: "o")
    static let gatekeeperDigest = SecondaryWindowMenuEntry(
        title: "Gatekeeper Digest", windowID: "gatekeeper-digest", defaultsKey: "boss.gatekeeperDigest.visible", key: "d")
    static let uiStalls = SecondaryWindowMenuEntry(
        title: "UI Stalls", windowID: "ui-stalls", defaultsKey: "boss.uiStalls.visible", key: "u")
    static let terminalLoop = SecondaryWindowMenuEntry(
        title: "Terminal Loop", windowID: "terminal-loop", defaultsKey: "boss.terminalLoopViewer.visible", key: "t")

    static let entries = [activity, diagnostics, metrics, tokenUsage, gatekeeperDigest, uiStalls, terminalLoop]
}

/// Window ▸ entry: opens the window, or closes it when it is already open.
struct SecondaryWindowCommand: View {
    let entry: SecondaryWindowMenuEntry
    @Environment(\.openWindow) private var openWindow
    @Environment(\.dismissWindow) private var dismissWindow
    @AppStorage private var isOpen: Bool

    init(_ entry: SecondaryWindowMenuEntry) {
        self.entry = entry
        _isOpen = AppStorage(wrappedValue: false, entry.defaultsKey, store: BossDefaults.store)
    }

    var body: some View {
        Button(entry.title) {
            if isOpen {
                isOpen = false
                dismissWindow(id: entry.windowID)
            } else {
                isOpen = true
                openWindow(id: entry.windowID)
            }
        }
        .keyboardShortcut(entry.key, modifiers: [.command, .shift])
    }
}

/// Dispatch events, engine attempts and raw logs, for debugging Boss itself.
struct DiagnosticsView: View {
    @EnvironmentObject private var chatModel: ChatViewModel
    @AppStorage(SecondaryWindowMenu.diagnostics.defaultsKey, store: BossDefaults.store) private var isOpen = false

    var body: some View {
        WindowScopedContent(model: chatModel) {
            TabView {
                ActivityLogView()
                    .tabItem { Label("Events", systemImage: "list.bullet") }
                LogViewer()
                    .tabItem { Label("Logs", systemImage: "doc.text.magnifyingglass") }
            }
            .onAppear { isOpen = true }
            .onDisappear { isOpen = false }
        }
        .equatable()
    }
}
