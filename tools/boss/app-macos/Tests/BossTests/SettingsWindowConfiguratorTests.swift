import AppKit
import SwiftUI
import UpdateCore
import XCTest
@testable import Boss

@MainActor
final class SettingsWindowConfiguratorTests: XCTestCase {
    func testRealSettingsControllerResizesEveryTabAndRestoresSize() async throws {
        let suite = "SettingsWindowTests.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        let model = ChatViewModel(socketPath: "/tmp/boss-settings-test-\(UUID().uuidString).sock")
        model.registeredHosts = [EngineHost(hostId: "local", sshTarget: nil, poolSize: 1,
            enabled: true, lastSeenAt: nil, lastErrorText: nil, createdAt: "", capabilities: [])]
        let updates = UpdateModel.makeForApp(defaults: defaults)
        let controller = SettingsWindowController(chatModel: model, updateModel: updates, defaults: defaults)
        let window = try XCTUnwrap(controller.window)
        defer { window.close() }
        for (index, tab) in SettingsTab.allCases.enumerated() {
            controller.tabs.selectedTabViewItemIndex = index
            if index > 0 {
                try await Task.sleep(for: .milliseconds(50))
                XCTAssertEqual(window.contentLayoutRect.size, NSSize(width: 1000, height: 900),
                    "Switching to \(tab.rawValue) must preserve the window size")
            }
            window.setContentSize(NSSize(width: 760, height: 600))
            try await Task.sleep(for: .milliseconds(50))
            window.contentView?.layoutSubtreeIfNeeded()
            let small = largestScrollSize(window.contentView)
            window.setContentSize(NSSize(width: 1000, height: 900))
            try await Task.sleep(for: .milliseconds(50))
            window.contentView?.layoutSubtreeIfNeeded()
            XCTAssertTrue(window.styleMask.contains(.resizable), tab.rawValue)
            XCTAssertEqual(window.contentMinSize, SettingsWindowConfigurator.minContentSize)
            XCTAssertGreaterThanOrEqual(window.contentMaxSize.width, 1000, tab.rawValue)
            XCTAssertGreaterThanOrEqual(window.contentMaxSize.height, 900, tab.rawValue)
            XCTAssertEqual(window.contentLayoutRect.size, NSSize(width: 1000, height: 900), tab.rawValue)
            let large = largestScrollSize(window.contentView)
            XCTAssertGreaterThan(small.height, 0, "\(tab.rawValue) must have a scrollable pane")
            XCTAssertGreaterThan(large.height, small.height + 200, "\(tab.rawValue) pins its height")
            XCTAssertGreaterThan(large.width, small.width + 150, "\(tab.rawValue) pins its width")
        }
        window.close()
        let reopened = SettingsWindowController(chatModel: model, updateModel: updates, defaults: defaults)
        XCTAssertEqual(reopened.window?.contentLayoutRect.size, NSSize(width: 1000, height: 900))
        reopened.window?.close()
    }

    func testSettingsCaptureTabFlagSelectsEngineAndDefaultsToNil() {
        XCTAssertEqual(
            BossSettingsCapture.parseTab(from: ["Boss", "--capture-settings-tab=engine"]),
            .engine
        )
        XCTAssertEqual(
            BossSettingsCapture.parseTab(from: ["Boss", "--capture-settings-tab", "Engine"]),
            .engine
        )
        XCTAssertNil(BossSettingsCapture.parseTab(from: ["Boss", "--capture-settings"]))
    }

    func testSettingsCaptureBedrockStateFlag() {
        XCTAssertEqual(
            BossSettingsCapture.parseBedrockState(from: ["Boss", "--capture-bedrock-state=stored"]),
            "stored"
        )
        XCTAssertEqual(
            BossSettingsCapture.parseBedrockState(from: ["Boss", "--capture-bedrock-state", "empty"]),
            "empty"
        )
        XCTAssertNil(BossSettingsCapture.parseBedrockState(from: ["Boss", "--capture-settings"]))
    }

    private func largestScrollSize(_ view: NSView?) -> NSSize {
        guard let view else { return .zero }
        let sizes = view.subviews.map { largestScrollSize($0) }
            + [(view as? NSScrollView)?.contentSize ?? .zero]
        return sizes.max { $0.width * $0.height < $1.width * $1.height } ?? .zero
    }

    func testShowWindowBringsExistingWindowToFrontAfterCloseOrOrderOut() throws {
        let app = NSApplication.shared
        let oldPolicy = app.activationPolicy()
        _ = app.setActivationPolicy(.regular)
        defer { _ = app.setActivationPolicy(oldPolicy) }
        let suite = "SettingsShowWindowTests.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        let model = ChatViewModel(socketPath: "/tmp/boss-settings-show-\(UUID().uuidString).sock")
        let updates = UpdateModel.makeForApp(defaults: defaults)
        let controller = SettingsWindowController(chatModel: model, updateModel: updates, defaults: defaults)
        let window = try XCTUnwrap(controller.window)
        window.alphaValue = 0
        defer { window.close() }

        let openSettings = NSSelectorFromString("showWindow:")
        _ = controller.perform(openSettings, with: nil)
        XCTAssertTrue(window.isVisible)
        let workersHost = controller.tabs.tabViewItems.first?.viewController
        window.orderOut(nil)
        XCTAssertFalse(window.isVisible)
        XCTAssertFalse(window.isReleasedWhenClosed)
        XCTAssertTrue(controller.window === window)
        XCTAssertNotNil(window.contentViewController,
                        "orderOut must keep the tab hosts mounted on the retained window")
        XCTAssertTrue(controller.tabs.tabViewItems.first?.viewController === workersHost,
                      "orderOut must not replace Settings tab hosts")
        _ = controller.perform(openSettings, with: nil)
        XCTAssertTrue(window.isVisible, "Settings must reorder an existing window to the front")

        window.close()
        XCTAssertFalse(window.isVisible)
        XCTAssertFalse(window.isReleasedWhenClosed)
        XCTAssertTrue(controller.window === window,
                      "close must keep the cached Settings window object")
        XCTAssertNotNil(window.contentViewController,
                        "close must keep the tab hosts mounted, which is how Feature Flags kept drawing while the window was gone")
        XCTAssertTrue(controller.tabs.tabViewItems.first?.viewController === workersHost,
                      "close must not replace Settings tab hosts")
        _ = controller.perform(openSettings, with: nil)
        XCTAssertTrue(window.isVisible, "Settings must reopen an existing closed window")
        XCTAssertTrue(controller.window === window)
    }

    func testIntegerDraftSurvivesOrderOutAndAppHide() throws {
        let app = NSApplication.shared
        let oldPolicy = app.activationPolicy()
        _ = app.setActivationPolicy(.regular)
        defer { _ = app.setActivationPolicy(oldPolicy) }
        WindowVisibility.resetTestOverrides()
        defer { WindowVisibility.resetTestOverrides() }

        let suite = "SettingsDraftTests.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        let model = ChatViewModel(socketPath: "/tmp/boss-settings-draft-\(UUID().uuidString).sock")
        seedWorkerSettings(on: model, inactivityHours: 72)
        let updates = UpdateModel.makeForApp(defaults: defaults)
        let controller = SettingsWindowController(chatModel: model, updateModel: updates, defaults: defaults)
        let window = try XCTUnwrap(controller.window)
        window.alphaValue = 0
        defer { window.close() }
        controller.tabs.selectedTabViewItemIndex = try XCTUnwrap(SettingsTab.allCases.firstIndex(of: .workers))
        _ = controller.perform(NSSelectorFromString("showWindow:"), with: nil)
        window.layoutIfNeeded()
        let field = try XCTUnwrap(
            waitForTextField(in: window, identifier: "settings-int-draft"),
            "integer draft field must materialize; identifiers=\(accessibilityIdentifiers(in: window))"
        )
        window.makeFirstResponder(field)
        field.stringValue = "42"
        NotificationCenter.default.post(name: NSControl.textDidChangeNotification, object: field)
        field.sendAction(field.action, to: field.target)
        RunLoop.current.run(until: Date().addingTimeInterval(0.05))
        XCTAssertEqual(field.stringValue, "42")

        window.orderOut(nil)
        RunLoop.current.run(until: Date().addingTimeInterval(0.05))
        _ = controller.perform(NSSelectorFromString("showWindow:"), with: nil)
        WindowVisibility.ping(window)
        RunLoop.current.run(until: Date().addingTimeInterval(0.05))
        WindowVisibility.testAppHidden = true
        WindowVisibility.ping(window)
        RunLoop.current.run(until: Date().addingTimeInterval(0.05))
        WindowVisibility.testAppHidden = false
        WindowVisibility.ping(window)
        WindowVisibility.resetTestOverrides()
        _ = controller.perform(NSSelectorFromString("showWindow:"), with: nil)
        WindowVisibility.ping(window)
        RunLoop.current.run(until: Date().addingTimeInterval(0.05))
        let restored = try XCTUnwrap(waitForTextField(in: window, identifier: "settings-int-draft"))
        XCTAssertEqual(restored.stringValue, "42",
                       "hiding Settings must not re-run onAppear and discard an unapplied draft")
    }

    func testNonFlagsPaneStopsEvaluatingWhileHiddenOrClosed() throws {
        let app = NSApplication.shared
        let oldPolicy = app.activationPolicy()
        _ = app.setActivationPolicy(.regular)
        defer { _ = app.setActivationPolicy(oldPolicy) }
        WindowVisibility.resetTestOverrides()
        defer { WindowVisibility.resetTestOverrides() }

        let suite = "SettingsPaneVisibilityTests.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        let model = ChatViewModel(socketPath: "/tmp/boss-settings-pane-\(UUID().uuidString).sock")
        seedWorkerSettings(on: model, inactivityHours: 72)
        let updates = UpdateModel.makeForApp(defaults: defaults)
        let controller = SettingsWindowController(chatModel: model, updateModel: updates, defaults: defaults)
        let window = try XCTUnwrap(controller.window)
        window.alphaValue = 0
        defer { window.close() }
        controller.tabs.selectedTabViewItemIndex = try XCTUnwrap(SettingsTab.allCases.firstIndex(of: .workers))
        SettingsPaneDiagnostics.reset()
        _ = controller.perform(NSSelectorFromString("showWindow:"), with: nil)
        window.layoutIfNeeded()
        RunLoop.current.run(until: Date().addingTimeInterval(0.15))
        WindowVisibility.ping(window)
        RunLoop.current.run(until: Date().addingTimeInterval(0.05))
        XCTAssertGreaterThan(SettingsPaneDiagnostics.workerPaneEvaluations, 0)
        let initialField = try XCTUnwrap(waitForTextField(in: window, identifier: "settings-int-draft"))
        XCTAssertEqual(initialField.stringValue, "72")

        window.orderOut(nil)
        RunLoop.current.run(until: Date().addingTimeInterval(0.05))
        SettingsPaneDiagnostics.reset()
        seedWorkerSettings(on: model, inactivityHours: 48)
        RunLoop.current.run(until: Date().addingTimeInterval(0.05))
        XCTAssertEqual(SettingsPaneDiagnostics.workerPaneEvaluations, 0,
                       "an ordered-out Settings window must not evaluate a non-Flags pane")

        SettingsPaneDiagnostics.reset()
        _ = controller.perform(NSSelectorFromString("showWindow:"), with: nil)
        window.layoutIfNeeded()
        RunLoop.current.run(until: Date().addingTimeInterval(0.15))
        XCTAssertGreaterThan(SettingsPaneDiagnostics.workerPaneEvaluations, 0)
        let updatedField = try XCTUnwrap(waitForTextField(in: window, identifier: "settings-int-draft"))
        XCTAssertEqual(updatedField.stringValue, "48",
                       "returning to Settings must render the update published while hidden")

        window.close()
        RunLoop.current.run(until: Date().addingTimeInterval(0.05))
        SettingsPaneDiagnostics.reset()
        seedWorkerSettings(on: model, inactivityHours: 36)
        RunLoop.current.run(until: Date().addingTimeInterval(0.05))
        XCTAssertEqual(SettingsPaneDiagnostics.workerPaneEvaluations, 0,
                       "a closed Settings window must not evaluate a non-Flags pane")

        SettingsPaneDiagnostics.reset()
        _ = controller.perform(NSSelectorFromString("showWindow:"), with: nil)
        window.layoutIfNeeded()
        RunLoop.current.run(until: Date().addingTimeInterval(0.15))
        XCTAssertGreaterThan(SettingsPaneDiagnostics.workerPaneEvaluations, 0)
        let reopenedField = try XCTUnwrap(waitForTextField(in: window, identifier: "settings-int-draft"))
        XCTAssertEqual(reopenedField.stringValue, "36",
                       "reopening Settings must render updates made while closed")
    }

    func testDriverQuotaClockPausesWhileSettingsIsHiddenOrClosed() throws {
        let app = NSApplication.shared
        let oldPolicy = app.activationPolicy()
        _ = app.setActivationPolicy(.regular)
        defer { _ = app.setActivationPolicy(oldPolicy) }
        WindowVisibility.resetTestOverrides()
        defer { WindowVisibility.resetTestOverrides() }

        let suite = "SettingsQuotaClockTests.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        let model = ChatViewModel(socketPath: "/tmp/boss-settings-quota-\(UUID().uuidString).sock")
        let updates = UpdateModel.makeForApp(defaults: defaults)
        let controller = SettingsWindowController(
            chatModel: model,
            updateModel: updates,
            defaults: defaults,
            driverQuotaTickPeriod: 0.1
        )
        let window = try XCTUnwrap(controller.window)
        window.alphaValue = 0
        defer { window.close() }
        controller.tabs.selectedTabViewItemIndex = try XCTUnwrap(SettingsTab.allCases.firstIndex(of: .engine))
        SettingsPaneDiagnostics.reset()
        _ = controller.perform(NSSelectorFromString("showWindow:"), with: nil)
        window.layoutIfNeeded()
        waitForQuotaWindowVisible(window, true)
        XCTAssertGreaterThan(SettingsPaneDiagnostics.driverQuotaPaneEvaluations, 0,
                             "the Engine tab must render the quota section while visible")
        let renderedAt = try XCTUnwrap(SettingsPaneDiagnostics.driverQuotaRenderedAt)

        window.orderOut(nil)
        waitForQuotaWindowVisible(window, false)
        RunLoop.current.run(until: Date().addingTimeInterval(0.1))
        SettingsPaneDiagnostics.reset()
        RunLoop.current.run(until: Date().addingTimeInterval(0.35))
        XCTAssertEqual(SettingsPaneDiagnostics.driverQuotaPaneEvaluations, 0,
                       "an ordered-out Settings window must not redraw the quota section")

        SettingsPaneDiagnostics.reset()
        _ = controller.perform(NSSelectorFromString("showWindow:"), with: nil)
        window.layoutIfNeeded()
        waitForQuotaWindowVisible(window, true)
        XCTAssertGreaterThan(SettingsPaneDiagnostics.driverQuotaPaneEvaluations, 0,
                             "reopening Settings must redraw the quota section")
        let reopenedAt = try XCTUnwrap(SettingsPaneDiagnostics.driverQuotaRenderedAt)
        XCTAssertGreaterThan(reopenedAt, renderedAt,
                             "returning to Settings must refresh the 'Checked … ago' clock")

        window.close()
        waitForQuotaWindowVisible(window, false)
        RunLoop.current.run(until: Date().addingTimeInterval(0.1))
        SettingsPaneDiagnostics.reset()
        RunLoop.current.run(until: Date().addingTimeInterval(0.35))
        XCTAssertEqual(SettingsPaneDiagnostics.driverQuotaPaneEvaluations, 0,
                       "a closed Settings window must not redraw the quota section")

        SettingsPaneDiagnostics.reset()
        _ = controller.perform(NSSelectorFromString("showWindow:"), with: nil)
        window.layoutIfNeeded()
        waitForQuotaWindowVisible(window, true)
        XCTAssertGreaterThan(SettingsPaneDiagnostics.driverQuotaPaneEvaluations, 0,
                             "reopening a closed Settings window must redraw the quota section")
        let reopenedAfterClose = try XCTUnwrap(SettingsPaneDiagnostics.driverQuotaRenderedAt)
        XCTAssertGreaterThan(reopenedAfterClose, reopenedAt,
                             "reopening after close must refresh the 'Checked … ago' clock")
    }

    private func waitForQuotaWindowVisible(_ window: NSWindow, _ visible: Bool) {
        let deadline = Date().addingTimeInterval(2)
        while Date() < deadline {
            window.layoutIfNeeded()
            WindowVisibility.ping(window)
            RunLoop.current.run(until: Date().addingTimeInterval(0.05))
            if SettingsPaneDiagnostics.driverQuotaWindowIsVisible == visible { return }
        }
        XCTAssertEqual(SettingsPaneDiagnostics.driverQuotaWindowIsVisible, visible,
                       "quota section visibility did not settle; window.isVisible=\(window.isVisible)")
    }

    private func seedWorkerSettings(on model: ChatViewModel, inactivityHours: Int64) {
        model.engineSettings = [
            EngineSetting(
                key: "default_pr_draft_mode",
                description: "Open PRs as drafts by default.",
                defaultEnabled: true,
                enabled: true
            ),
        ]
        model.engineIntSettings = [
            EngineIntSetting(
                key: CoordinatorSettingKey.threadInactivityHours,
                description: "Inactive threads expire.",
                defaultValue: 72,
                value: inactivityHours,
                min: 0,
                max: 720
            ),
            EngineIntSetting(
                key: CoordinatorSettingKey.historyRetentionDays,
                description: "Days of coordinator chat history kept.",
                defaultValue: 0,
                value: 0,
                min: 0,
                max: 3650
            ),
        ]
    }

    private func waitForTextField(in window: NSWindow, identifier: String) -> NSTextField? {
        let deadline = Date().addingTimeInterval(2)
        while Date() < deadline {
            window.layoutIfNeeded()
            window.contentView?.layoutSubtreeIfNeeded()
            if let field = textField(in: window, identifier: identifier) { return field }
            RunLoop.current.run(until: Date().addingTimeInterval(0.05))
        }
        if let field = textField(in: window, identifier: identifier) { return field }
        return firstView(in: window.contentView, as: NSTextField.self)
    }

    private func textField(in window: NSWindow, identifier: String) -> NSTextField? {
        if let field = textField(in: window.contentView, identifier: identifier) { return field }
        if let selected = controllerTabView(window)?.selectedTabViewItem?.view,
           let field = textField(in: selected, identifier: identifier) {
            return field
        }
        return axTextField(in: window, identifier: identifier)
    }

    private func controllerTabView(_ window: NSWindow) -> NSTabView? {
        if let tabs = window.contentViewController as? NSTabViewController {
            return tabs.tabView
        }
        return firstView(in: window.contentView, as: NSTabView.self)
    }

    private func textField(in view: NSView?, identifier: String) -> NSTextField? {
        guard let view else { return nil }
        if viewMatches(view, identifier: identifier) {
            if let field = view as? NSTextField { return field }
            if let nested = firstView(in: view, as: NSTextField.self) { return nested }
        }
        if let field = view as? NSTextField, viewMatches(field, identifier: identifier) {
            return field
        }
        if let scroll = view as? NSScrollView,
           let field = textField(in: scroll.documentView, identifier: identifier) {
            return field
        }
        for sub in view.subviews {
            if let found = textField(in: sub, identifier: identifier) { return found }
        }
        return nil
    }

    private func viewMatches(_ view: NSView, identifier: String) -> Bool {
        view.accessibilityIdentifier() == identifier
            || view.identifier?.rawValue == identifier
    }

    private func firstView<T: NSView>(in view: NSView?, as type: T.Type) -> T? {
        guard let view else { return nil }
        if let match = view as? T { return match }
        if let scroll = view as? NSScrollView, let match = firstView(in: scroll.documentView, as: type) {
            return match
        }
        for sub in view.subviews {
            if let found = firstView(in: sub, as: type) { return found }
        }
        return nil
    }

    private func axTextField(in window: NSWindow, identifier: String) -> NSTextField? {
        guard let node = findAXIdentifier(identifier, in: window) else { return nil }
        if let field = node as? NSTextField { return field }
        if let view = node as? NSView {
            return firstView(in: view, as: NSTextField.self)
        }
        return nil
    }

    private func findAXIdentifier(_ identifier: String, in element: Any) -> NSObject? {
        guard let node = element as? NSObject else { return nil }
        if axIdentifier(of: node) == identifier { return node }
        for child in accessibilityChildren(of: node) {
            if let match = findAXIdentifier(identifier, in: child) { return match }
        }
        return nil
    }

    private func axIdentifier(of node: NSObject) -> String? {
        if let view = node as? NSView {
            let value = view.accessibilityIdentifier()
            if !value.isEmpty { return value }
        }
        let selector = NSSelectorFromString("accessibilityIdentifier")
        guard node.responds(to: selector) else { return nil }
        let value = node.perform(selector)?.takeUnretainedValue() as? String
        if let value, !value.isEmpty { return value }
        return nil
    }

    private func accessibilityChildren(of node: NSObject) -> [Any] {
        if let accessible = node as? any NSAccessibilityProtocol {
            return accessible.accessibilityChildren() ?? []
        }
        let selector = NSSelectorFromString("accessibilityChildren")
        guard node.responds(to: selector) else { return [] }
        return node.perform(selector)?.takeUnretainedValue() as? [Any] ?? []
    }

    private func accessibilityIdentifiers(in window: NSWindow) -> [String] {
        var ids = accessibilityIdentifiers(in: window.contentView)
        if let selected = controllerTabView(window)?.selectedTabViewItem?.view {
            ids.append(contentsOf: accessibilityIdentifiers(in: selected))
        }
        return ids
    }

    private func accessibilityIdentifiers(in view: NSView?) -> [String] {
        guard let view else { return [] }
        var ids: [String] = []
        let accessibilityId = view.accessibilityIdentifier()
        if !accessibilityId.isEmpty { ids.append(accessibilityId) }
        if let id = view.identifier?.rawValue, !id.isEmpty { ids.append(id) }
        if let scroll = view as? NSScrollView {
            ids.append(contentsOf: accessibilityIdentifiers(in: scroll.documentView))
        }
        for sub in view.subviews {
            ids.append(contentsOf: accessibilityIdentifiers(in: sub))
        }
        return ids
    }
}

