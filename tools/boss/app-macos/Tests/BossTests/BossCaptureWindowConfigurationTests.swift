import AppKit
import XCTest

@testable import Boss

@MainActor
final class BossCaptureWindowConfigurationTests: XCTestCase {
    func testEntryWithoutOverridesRestoresMainWindowDefaults() {
        _ = NSApplication.shared
        let originalAppearance = NSApp.appearance
        defer { NSApp.appearance = originalAppearance }
        let size = CGSize(width: 900, height: 700)
        let window = NSWindow(contentRect: NSRect(origin: .zero, size: size),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        defer { window.close() }
        let dark = BossCaptureArgs.parse([
            "Boss", "--capture-appearance=dark", "--capture-size=1400x900"
        ])
        dark.applyAppearanceIfRequested()
        BossCaptureWindowConfiguration.prepare(window, args: dark, ephemeral: false)
        XCTAssertEqual(NSApp.appearance?.name, .darkAqua)
        XCTAssertEqual(window.appearance?.name, .darkAqua)
        XCTAssertEqual(window.contentRect(forFrameRect: window.frame).size,
                       CGSize(width: 1400, height: 900))

        let defaults = BossCaptureArgs.parse(["Boss"])
        defaults.applyAppearanceIfRequested()
        BossCaptureWindowConfiguration.prepare(window, args: defaults, ephemeral: false)
        XCTAssertNil(NSApp.appearance)
        XCTAssertNil(window.appearance)
        XCTAssertEqual(window.contentRect(forFrameRect: window.frame).size, size)
        XCTAssertNotEqual(window.identifier, BossWindowCapture.ephemeralWindowIdentifier)
    }

    func testFixtureKeepsPinnedAppearanceWithoutOverrideAndSettlesAfterChanges() {
        _ = NSApplication.shared
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 780, height: 540),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        defer { window.close() }
        window.appearance = NSAppearance(named: .aqua)
        XCTAssertFalse(BossCaptureWindowConfiguration.prepare(window, args: .parse(["Boss"])))
        XCTAssertEqual(window.appearance?.name, .aqua)
        let dark = BossCaptureArgs.parse(["Boss", "--capture-appearance=dark"])
        XCTAssertTrue(BossCaptureWindowConfiguration.prepare(window, args: dark))
        XCTAssertEqual(window.appearance?.name, .darkAqua)
        XCTAssertFalse(BossCaptureWindowConfiguration.prepare(window, args: dark))
        XCTAssertTrue(BossCaptureWindowConfiguration.prepare(
            window, args: .parse(["Boss"]), ephemeral: false
        ))
        XCTAssertNil(window.appearance)
    }

    func testFixtureSizeChangesContentBoundsAndMarksWindowForCleanup() {
        _ = NSApplication.shared
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 780, height: 540),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        defer { window.close() }
        window.contentView = NSView(frame: NSRect(x: 0, y: 0, width: 780, height: 540))
        let args = BossCaptureArgs.parse(["Boss", "--capture-size=1400x900"])
        BossCaptureWindowConfiguration.prepare(window, args: args)
        XCTAssertEqual(window.contentView?.bounds.size, CGSize(width: 1400, height: 900))
        XCTAssertEqual(window.identifier, BossWindowCapture.ephemeralWindowIdentifier)
    }
}
