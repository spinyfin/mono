import AppKit
import SwiftUI
@testable import Boss
import XCTest

@MainActor
final class WorkSwitcherRevealTests: XCTestCase {
    func testRevealedButtonsMoveLeadingEdgeAndHidingRestoresIt() {
        let buttons = [NSRect(x: 12, y: 8, width: 14, height: 14),
                       NSRect(x: 32, y: 8, width: 14, height: 14),
                       NSRect(x: 52, y: 8, width: 14, height: 14)]
        XCTAssertEqual(WorkSwitcherTitlebarHost.leadingEdge(normal: 0, visibleButtonFrames: buttons), 66)
        XCTAssertEqual(WorkSwitcherTitlebarHost.leadingEdge(normal: 0, visibleButtonFrames: []), 0)
        // Geometry, rather than a fixed traffic-light width, determines clearance.
        XCTAssertEqual(WorkSwitcherTitlebarHost.leadingEdge(
            normal: 8, visibleButtonFrames: [NSRect(x: 80, y: 0, width: 20, height: 20)]
        ), 100)
        XCTAssertEqual(WorkSwitcherTitlebarHost.leadingEdge(normal: 120, visibleButtonFrames: buttons), 120)
    }

    func testHiddenAndTransparentButtonAncestorsDoNotReserveSpace() {
        let parent = NSView(frame: NSRect(x: 0, y: 0, width: 100, height: 30))
        let button = NSButton(frame: NSRect(x: 10, y: 8, width: 14, height: 14))
        parent.addSubview(button)
        XCTAssertTrue(WorkSwitcherTitlebarHost.isEffectivelyVisible(button))
        parent.isHidden = true
        XCTAssertFalse(WorkSwitcherTitlebarHost.isEffectivelyVisible(button))
        parent.isHidden = false
        parent.alphaValue = 0
        XCTAssertFalse(WorkSwitcherTitlebarHost.isEffectivelyVisible(button))
        parent.alphaValue = 1
        XCTAssertTrue(WorkSwitcherTitlebarHost.isEffectivelyVisible(button))
    }

    func testNativeButtonVisibilityChangesHostFrameOnlyInFullScreen() throws {
        let window = RevealFixtureWindow(contentRect: NSRect(x: 0, y: 0, width: 900, height: 600),
                                         styleMask: [.titled, .closable, .miniaturizable, .resizable],
                                         backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        defer { window.close() }
        let split = NSSplitView(frame: NSRect(x: 0, y: 0, width: 900, height: 600))
        split.isVertical = true
        split.addArrangedSubview(NSView(frame: NSRect(x: 0, y: 0, width: 280, height: 600)))
        split.addArrangedSubview(NSView(frame: NSRect(x: 281, y: 0, width: 619, height: 600)))
        window.contentView = split
        split.setPosition(280, ofDividerAt: 0)
        window.contentView?.superview?.layoutSubtreeIfNeeded()
        let titlebar = try XCTUnwrap(WorkSwitcherTitlebarHost.findTitlebarView(in: window))
        let hosting = NSHostingView(rootView: AnyView(Text("Boss")))
        func frame() throws -> NSRect {
            try XCTUnwrap(WorkSwitcherTitlebarHost.computeFrame(in: titlebar, window: window, hosting: hosting))
        }
        let windowed = try frame()
        window.fixtureFullScreen = true
        let revealed = try frame()
        let zoom = try XCTUnwrap(window.standardWindowButton(.zoomButton))
        let zoomFrame = WorkSwitcherTitlebarHost.convert(zoom.bounds, from: zoom, to: titlebar)
        XCTAssertGreaterThan(revealed.minX, windowed.minX)
        XCTAssertGreaterThanOrEqual(revealed.minX, zoomFrame.maxX)
        for type in [NSWindow.ButtonType.closeButton, .miniaturizeButton, .zoomButton] {
            window.standardWindowButton(type)?.isHidden = true
        }
        XCTAssertEqual(try frame(), windowed)
        window.fixtureFullScreen = false
        XCTAssertEqual(try frame(), windowed)
    }

}


private final class RevealFixtureWindow: NSWindow {
    var fixtureFullScreen = false
    override var styleMask: NSWindow.StyleMask {
        get { fixtureFullScreen ? super.styleMask.union(.fullScreen) : super.styleMask }
        set { super.styleMask = newValue }
    }
    override var isVisible: Bool { true }
}
