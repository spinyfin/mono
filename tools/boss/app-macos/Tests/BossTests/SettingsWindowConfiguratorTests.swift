import AppKit
import XCTest
@testable import Boss

@MainActor
final class SettingsWindowConfiguratorTests: XCTestCase {
    func testConfigureMakesWindowResizableWithMinimumAndAutosave() {
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 600, height: 450),
            styleMask: [.titled, .closable],
            backing: .buffered,
            defer: true
        )
        XCTAssertFalse(window.styleMask.contains(.resizable))

        SettingsWindowConfigurator.configure(window)

        XCTAssertTrue(window.styleMask.contains(.resizable))
        XCTAssertEqual(window.contentMinSize, SettingsWindowConfigurator.minContentSize)
        XCTAssertEqual(window.frameAutosaveName, SettingsWindowConfigurator.frameAutosaveName)
    }
}
