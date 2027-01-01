import AppKit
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
        let oldPolicy = NSApp.activationPolicy()
        _ = NSApp.setActivationPolicy(.regular)
        defer { _ = NSApp.setActivationPolicy(oldPolicy) }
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
        window.orderOut(nil)
        XCTAssertFalse(window.isVisible)
        XCTAssertFalse(window.isReleasedWhenClosed)
        XCTAssertTrue(controller.window === window)
        XCTAssertNotNil(window.contentViewController,
                        "orderOut must keep the tab hosts mounted on the retained window")
        _ = controller.perform(openSettings, with: nil)
        XCTAssertTrue(window.isVisible, "Settings must reorder an existing window to the front")

        window.close()
        XCTAssertFalse(window.isVisible)
        XCTAssertFalse(window.isReleasedWhenClosed)
        XCTAssertTrue(controller.window === window,
                      "close must keep the cached Settings window object")
        XCTAssertNotNil(window.contentViewController,
                        "close must keep the tab hosts mounted, which is how Feature Flags kept drawing while the window was gone")
        _ = controller.perform(openSettings, with: nil)
        XCTAssertTrue(window.isVisible, "Settings must reopen an existing closed window")
        XCTAssertTrue(controller.window === window)
    }

    func testIntegerDraftSurvivesOrderOutAndAppHide() throws {
        let oldPolicy = NSApp.activationPolicy()
        _ = NSApp.setActivationPolicy(.regular)
        defer { _ = NSApp.setActivationPolicy(oldPolicy) }
        WindowVisibility.resetTestOverrides()
        defer { WindowVisibility.resetTestOverrides() }

        let suite = "SettingsDraftSurvival.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        let model = ChatViewModel(socketPath: "/tmp/boss-settings-draft-\(UUID().uuidString).sock")
        model.engineSettings = [EngineSetting(
            key: "coordinator.direct_developer_mode", description: "",
            defaultEnabled: false, enabled: false
        )]
        model.engineIntSettings = [EngineIntSetting(
            key: CoordinatorSettingKey.threadInactivityHours,
            description: "Inactive threads expire.",
            defaultValue: 72, value: 72, min: 0, max: 720
        )]
        let updates = UpdateModel.makeForApp(defaults: defaults)
        let controller = SettingsWindowController(chatModel: model, updateModel: updates, defaults: defaults)
        let window = try XCTUnwrap(controller.window)
        window.alphaValue = 0
        defer { window.close() }
        controller.tabs.selectedTabViewItemIndex = try XCTUnwrap(SettingsTab.allCases.firstIndex(of: .workers))
        _ = controller.perform(NSSelectorFromString("showWindow:"), with: nil)
        window.layoutIfNeeded()
        RunLoop.current.run(until: Date().addingTimeInterval(0.2))

        let field = try XCTUnwrap(
            textField(in: window.contentView, identifier: "settings-int-draft"),
            "Workers pane must host the integer draft field"
        )
        window.makeFirstResponder(field)
        field.stringValue = "42"
        field.sendAction(field.action, to: field.target)
        RunLoop.current.run(until: Date().addingTimeInterval(0.05))
        XCTAssertEqual(field.stringValue, "42")

        window.orderOut(nil)
        WindowVisibility.testAppHidden = true
        WindowVisibility.ping(window)
        RunLoop.current.run(until: Date().addingTimeInterval(0.05))
        WindowVisibility.testAppHidden = false
        WindowVisibility.ping(window)
        _ = controller.perform(NSSelectorFromString("showWindow:"), with: nil)
        window.layoutIfNeeded()
        RunLoop.current.run(until: Date().addingTimeInterval(0.15))

        let restored = try XCTUnwrap(textField(in: window.contentView, identifier: "settings-int-draft"))
        XCTAssertEqual(restored.stringValue, "42",
                       "hiding Settings must not re-run onAppear and discard an unapplied draft")
    }

    private func textField(in view: NSView?, identifier: String) -> NSTextField? {
        guard let view else { return nil }
        if let field = view as? NSTextField, field.accessibilityIdentifier() == identifier {
            return field
        }
        for sub in view.subviews {
            if let found = textField(in: sub, identifier: identifier) { return found }
        }
        return nil
    }
}

