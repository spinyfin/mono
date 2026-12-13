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
            BossSettingsCapture.parseBedrockState(from: ["Boss", "--capture-bedrock-state=present"]),
            "present"
        )
        XCTAssertEqual(
            BossSettingsCapture.parseBedrockState(from: ["Boss", "--capture-bedrock-state", "unknown"]),
            "unknown"
        )
        XCTAssertNil(BossSettingsCapture.parseBedrockState(from: ["Boss", "--capture-settings"]))
    }

    private func largestScrollSize(_ view: NSView?) -> NSSize {
        guard let view else { return .zero }
        let sizes = view.subviews.map { largestScrollSize($0) }
            + [(view as? NSScrollView)?.contentSize ?? .zero]
        return sizes.max { $0.width * $0.height < $1.width * $1.height } ?? .zero
    }
}
