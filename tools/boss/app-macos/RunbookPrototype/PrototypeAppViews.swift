import AppKit
import SwiftUI

struct RunbookPrototypeScreen: View {
    @ObservedObject var store: RunbookStore
    @ObservedObject var terminal: RunbookTerminalController

    init(store: RunbookStore) {
        self.store = store
        self.terminal = store.terminal
    }

    var body: some View {
        VStack(spacing: 0) {
            topControlBar
            Divider()

            HStack(spacing: 0) {
                if store.showsSidebar {
                    NeedsAttentionSidebarView(store: store)
                        .frame(width: 265)
                    Divider()
                }

                if store.showsNeedsAttentionOverview {
                    NeedsAttentionBoardOverviewView(store: store)
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                } else {
                    VStack(spacing: 0) {
                        RunbookSummaryBannerView(store: store)
                        Divider()
                        RunbookTerminalContainerView(store: store, terminal: terminal) {
                            activeDesignContent
                        }
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                    }
                }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)

            Divider()
            bottomStatusBar
        }
        .background(RunbookTheme.ground)
        .preferredColorScheme(store.appearance == .dark ? .dark : .light)
    }

    private var topControlBar: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 8) {
                Button {
                    store.showsSidebar.toggle()
                } label: {
                    Image(systemName: "sidebar.left")
                }
                .buttonStyle(.bordered)
                .controlSize(.small)
                .help("Show or hide Needs Attention navigator (⌘0)")
                .accessibilityLabel("Toggle Needs Attention sidebar")

                // Design switcher — preserves all state and live terminal session
                HStack(spacing: 4) {
                    ForEach(RunbookDesign.allCases) { mode in
                        let selected = !store.showsNeedsAttentionOverview && store.design == mode
                        Button {
                            store.showsNeedsAttentionOverview = false
                            store.selectDesign(mode)
                        } label: {
                            Label("\(mode.shortcutNumber). \(mode.rawValue)", systemImage: mode.icon)
                                .font(.caption.weight(selected ? .semibold : .regular))
                                .padding(.horizontal, 8)
                                .padding(.vertical, 5)
                                .background(
                                    RoundedRectangle(cornerRadius: 7)
                                        .fill(selected ? Color.accentColor.opacity(0.16) : Color.clear)
                                )
                                .overlay(
                                    RoundedRectangle(cornerRadius: 7)
                                        .strokeBorder(selected ? Color.accentColor : RunbookTheme.border.opacity(0.7), lineWidth: 1)
                                )
                                .foregroundStyle(selected ? Color.accentColor : RunbookTheme.ink)
                        }
                        .buttonStyle(.plain)
                        .accessibilityLabel("Design \(mode.shortcutNumber): \(mode.rawValue)")
                    }
                }

                Spacer(minLength: 4)

                // Real GhosttyKit login-shell terminal toggle
                Button {
                    store.showsNeedsAttentionOverview = false
                    terminal.toggleOpen()
                } label: {
                    HStack(spacing: 4) {
                        Image(systemName: terminal.isOpen ? "terminal.fill" : "terminal")
                        Text(terminal.isOpen ? "Hide Terminal" : "Terminal")
                        if terminal.shell.state == .running {
                            Circle()
                                .fill(RunbookTheme.agentInk)
                                .frame(width: 6, height: 6)
                        }
                    }
                    .font(.caption.weight(.medium))
                }
                .controlSize(.small)
                .buttonStyle(.bordered)
                .help("Open or hide your private GhosttyKit login-shell terminal (⌘J)")
                .accessibilityLabel(terminal.isOpen ? "Hide Terminal" : "Open Terminal")

                // Runbook selector (10-step TestFlight vs 47-step CI worker horza)
                Picker("Runbook", selection: Binding(
                    get: { store.activeRunbookID },
                    set: { store.selectRunbook($0, openToNextAction: true) }
                )) {
                    ForEach(store.runbooks) { rb in
                        Text(rb.shortPickerTitle).tag(rb.id)
                    }
                }
                .labelsHidden()
                .controlSize(.small)
                .frame(width: 205)
                .accessibilityLabel("Choose runbook")

                // Situation menu (1..5)
                Menu {
                    ForEach(RunbookSituation.allCases) { sit in
                        Button {
                            store.showsNeedsAttentionOverview = false
                            store.selectSituation(sit)
                        } label: {
                            if store.activeSession.situation == sit {
                                Label(sit.menuTitle, systemImage: "checkmark")
                            } else {
                                Text(sit.menuTitle)
                            }
                        }
                    }
                } label: {
                    Label(store.activeSession.situation.menuTitle, systemImage: "slider.horizontal.3")
                        .font(.caption.weight(.medium))
                }
                .controlSize(.small)
                .frame(width: 235)
                .accessibilityLabel("Choose prototype situation")

                // Light / Dark picker
                Picker("Appearance", selection: $store.appearance) {
                    ForEach(PrototypeAppearance.allCases) { mode in
                        Text(mode.rawValue).tag(mode)
                    }
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .controlSize(.small)
                .frame(width: 100)
                .accessibilityLabel("Appearance")

                // Reset button
                Menu {
                    Button("Reset current situation") {
                        store.resetCurrentSituation()
                    }
                    Button("Reset all saved prototype state", role: .destructive) {
                        store.resetAllToFreshDefaults()
                    }
                } label: {
                    Label("Reset", systemImage: "arrow.counterclockwise")
                        .font(.caption)
                }
                .controlSize(.small)
                .fixedSize()
                .accessibilityLabel("Reset prototype state")
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 9)
        .background(RunbookTheme.surface)
    }

    @ViewBuilder
    private var activeDesignContent: some View {
        switch store.design {
        case .inPlace:
            InPlaceChecklistDesignView(store: store)
        case .workbench:
            SplitWorkbenchDesignView(store: store)
        case .focusedGuide:
            FocusedGuideDesignView(store: store)
        case .splitLanes:
            SplitLanesDesignView(store: store)
        }
    }

    private var bottomStatusBar: some View {
        HStack(spacing: 12) {
            Label("Stand-alone prototype · Real GhosttyKit shell · Simulated checks & agents · Does not touch Boss", systemImage: "flask")
            if let toast = store.copiedToast {
                Text("·")
                Label(toast, systemImage: "checkmark.circle.fill")
                    .foregroundStyle(RunbookTheme.checkedInk)
            }
            Spacer()
            Text(store.design.subtitle)
                .lineLimit(1)
        }
        .font(.caption)
        .foregroundStyle(RunbookTheme.muted)
        .padding(.horizontal, 16)
        .padding(.vertical, 6)
        .background(RunbookTheme.surface)
    }
}

@MainActor
final class PrototypeAppDelegate: NSObject, NSApplicationDelegate, NSWindowDelegate {
    private let store: RunbookStore
    private var window: NSWindow?
    private var forceCloseApproved = false

    init(store: RunbookStore) {
        self.store = store
    }

    func openWindow() {
        installMenus()
        let contentSize = NSSize(width: 1_440, height: 940)
        let win = NSWindow(
            contentRect: NSRect(origin: .zero, size: contentSize),
            styleMask: [.titled, .closable, .miniaturizable, .resizable],
            backing: .buffered,
            defer: false
        )
        win.title = "Boss Runbook Prototype"
        win.minSize = NSSize(width: 880, height: 640)
        win.delegate = self
        win.contentView = NSHostingView(rootView: RunbookPrototypeScreen(store: store))
        win.center()
        win.makeKeyAndOrderFront(nil)
        self.window = win
    }

    func windowShouldClose(_ sender: NSWindow) -> Bool {
        if forceCloseApproved || !store.terminal.shouldConfirmWindowClose {
            store.terminal.tearDownForTermination()
            return true
        }
        presentRunningCommandCloseConfirmation(on: sender, terminateAfterClose: false)
        return false
    }

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        if forceCloseApproved || !store.terminal.shouldConfirmWindowClose {
            store.terminal.tearDownForTermination()
            return .terminateNow
        }
        if let win = window {
            presentRunningCommandCloseConfirmation(on: win, terminateAfterClose: true)
            return .terminateLater
        }
        return .terminateNow
    }

    private func presentRunningCommandCloseConfirmation(on win: NSWindow, terminateAfterClose: Bool) {
        let alert = NSAlert()
        alert.alertStyle = .warning
        alert.messageText = "Your terminal may still be running something"
        alert.informativeText = "The shell has not reported that it is idle at its prompt. Closing the runbook window stops anything still running or half typed. Close anyway?"
        alert.addButton(withTitle: "Keep Open")
        alert.addButton(withTitle: "Close Window")
        alert.beginSheetModal(for: win) { [weak self] response in
            guard let self else { return }
            if response == .alertSecondButtonReturn {
                self.forceCloseApproved = true
                self.store.terminal.tearDownForTermination()
                if terminateAfterClose {
                    NSApp.reply(toApplicationShouldTerminate: true)
                } else {
                    win.close()
                }
            } else if terminateAfterClose {
                NSApp.reply(toApplicationShouldTerminate: false)
            }
        }
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
        true
    }

    private func installMenus() {
        let mainMenu = NSMenu()

        let appItem = NSMenuItem()
        mainMenu.addItem(appItem)
        let appMenu = NSMenu()
        appItem.submenu = appMenu
        appMenu.addItem(withTitle: "Reset Current Situation", action: #selector(resetCurrent), keyEquivalent: "")
        appMenu.addItem(NSMenuItem.separator())
        appMenu.addItem(withTitle: "Quit Runbook Prototype", action: #selector(NSApplication.terminate(_:)), keyEquivalent: "q")

        let editItem = NSMenuItem()
        mainMenu.addItem(editItem)
        let editMenu = NSMenu(title: "Edit")
        editItem.submenu = editMenu
        editMenu.addItem(withTitle: "Cut", action: #selector(NSText.cut(_:)), keyEquivalent: "x")
        editMenu.addItem(withTitle: "Copy", action: #selector(NSText.copy(_:)), keyEquivalent: "c")
        editMenu.addItem(withTitle: "Paste", action: #selector(NSText.paste(_:)), keyEquivalent: "v")
        editMenu.addItem(withTitle: "Select All", action: #selector(NSText.selectAll(_:)), keyEquivalent: "a")

        let viewItem = NSMenuItem()
        mainMenu.addItem(viewItem)
        let viewMenu = NSMenu(title: "Designs & Terminal")
        viewItem.submenu = viewMenu

        let sidebarToggle = NSMenuItem(title: "Toggle Needs Attention Sidebar", action: #selector(toggleSidebar), keyEquivalent: "0")
        sidebarToggle.target = self
        viewMenu.addItem(sidebarToggle)

        let termToggle = NSMenuItem(title: "Toggle Private Terminal", action: #selector(toggleTerminal), keyEquivalent: "j")
        termToggle.target = self
        viewMenu.addItem(termToggle)
        viewMenu.addItem(NSMenuItem.separator())

        for design in RunbookDesign.allCases {
            let item = NSMenuItem(
                title: "\(design.shortcutNumber). \(design.rawValue)",
                action: #selector(switchDesign(_:)),
                keyEquivalent: "\(design.shortcutNumber)"
            )
            item.tag = design.shortcutNumber
            item.target = self
            viewMenu.addItem(item)
        }

        viewMenu.addItem(NSMenuItem.separator())
        for (idx, place) in TerminalPlacement.allCases.enumerated() {
            let item = NSMenuItem(
                title: "Place Terminal \(place.rawValue)",
                action: #selector(switchTerminalPlacement(_:)),
                keyEquivalent: ""
            )
            item.tag = idx
            item.target = self
            viewMenu.addItem(item)
        }

        viewMenu.addItem(NSMenuItem.separator())
        let prevStep = NSMenuItem(title: "Previous Step", action: #selector(previousStep), keyEquivalent: "[")
        prevStep.target = self
        viewMenu.addItem(prevStep)
        let nextStep = NSMenuItem(title: "Next Step", action: #selector(nextStep), keyEquivalent: "]")
        nextStep.target = self
        viewMenu.addItem(nextStep)

        NSApplication.shared.mainMenu = mainMenu
    }

    @objc private func toggleSidebar() {
        store.showsSidebar.toggle()
    }

    @objc private func toggleTerminal() {
        store.showsNeedsAttentionOverview = false
        store.terminal.toggleOpen()
    }

    @objc private func resetCurrent() {
        store.resetCurrentSituation()
    }

    @objc private func switchDesign(_ sender: NSMenuItem) {
        if let match = RunbookDesign.allCases.first(where: { $0.shortcutNumber == sender.tag }) {
            store.showsNeedsAttentionOverview = false
            store.selectDesign(match)
        }
    }

    @objc private func switchTerminalPlacement(_ sender: NSMenuItem) {
        let all = TerminalPlacement.allCases
        guard sender.tag >= 0, sender.tag < all.count else { return }
        store.terminal.setPlacement(all[sender.tag], for: store.design)
    }

    @objc private func previousStep() {
        store.stepSelectionByOffset(-1)
    }

    @objc private func nextStep() {
        store.stepSelectionByOffset(1)
    }
}
