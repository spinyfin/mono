import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class FullRowDisclosureHeaderTests: XCTestCase {
    private struct Harness: View {
        @State private var isExpanded = false

        var body: some View {
            VStack(alignment: .leading, spacing: 0) {
                FullRowDisclosureHeader(isExpanded: $isExpanded) {
                    Text("Disclosure label")
                        .accessibilityIdentifier("full-row-disclosure-label")
                }
                Text(isExpanded ? "Expanded content" : "Collapsed content")
                    .accessibilityIdentifier("full-row-disclosure-state")
            }
            .frame(width: 320, height: 100, alignment: .topLeading)
        }
    }

    private struct StyleHarness: View {
        @State private var isExpanded = false

        var body: some View {
            VStack(alignment: .leading, spacing: 0) {
                DisclosureGroup("Disclosure label", isExpanded: $isExpanded) {
                    Text("Expanded body")
                }
                .disclosureGroupStyle(.fullRow)
                Text(isExpanded ? "Expanded content" : "Collapsed content")
                    .accessibilityIdentifier("full-row-disclosure-state")
            }
            .frame(width: 320, height: 100, alignment: .topLeading)
        }
    }

    func testClickingLabelTextAndChevronBothToggleExpansion() throws {
        try assertLabelAndChevronClicksToggle(rootView: Harness())
    }

    func testFullRowDisclosureGroupStyleTogglesOnLabelAndChevronClicks() throws {
        try assertLabelAndChevronClicksToggle(rootView: StyleHarness())
    }

    func testTimelineTitleTogglesDetailsAndLinkRemainsIndependent() throws {
        try AccessibilityTestHelpers.withAccessibilityTree {
            let link = WorkItemHistoryLink(kind: "transcript", label: "Transcript", target: "/recorded-run")
            let event = WorkItemHistoryEvent(id: "example", workItemId: "work", kind: "run_finished",
                                             title: "Review run finished", links: [link], detail: "Full recorded detail")
            var opened: WorkItemHistoryLink?
            let host = NSHostingView(rootView: WorkHistoryEventRow(
                row: WorkHistoryRowPresentation(event: event), ownPR: nil,
                openLink: { link, _ in opened = link }, origin: nil, initiallyExpanded: false
            ).frame(width: 720, height: 400, alignment: .topLeading))
            let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 720, height: 400),
                                  styleMask: [.borderless], backing: .buffered, defer: false)
            window.isReleasedWhenClosed = false
            window.contentView = host
            defer { window.close() }
            settle(host)
            let header = try XCTUnwrap(AccessibilityTestHelpers.findIdentifier("history-disclosure-example", in: host))
            let frame = try accessibilityScreenFrame(of: header)
            try pressHitTarget(at: NSPoint(x: frame.minX + 90, y: frame.midY), in: host, description: "event title")
            settle(host)
            XCTAssertEqual(AccessibilityTestHelpers.value(of: header) as? String, "expanded")
            try pressHitTarget(at: NSPoint(x: frame.minX + 5, y: frame.midY), in: host, description: "event chevron")
            settle(host)
            let transcript = try XCTUnwrap(AccessibilityTestHelpers.findIdentifier(
                "history-link-transcript-/recorded-run", in: host
            ))
            XCTAssertTrue(AccessibilityTestHelpers.performPress(transcript))
            XCTAssertEqual(opened, link)
            XCTAssertEqual(AccessibilityTestHelpers.value(of: header) as? String, "collapsed")
        }
    }

    private func assertLabelAndChevronClicksToggle<V: View>(rootView: V) throws {
        try AccessibilityTestHelpers.withAccessibilityTree {
            let host = NSHostingView(rootView: rootView)
            let window = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 320, height: 100),
                styleMask: [.borderless],
                backing: .buffered,
                defer: false
            )
            window.isReleasedWhenClosed = false
            window.contentView = host
            host.frame = NSRect(x: 0, y: 0, width: 320, height: 100)
            defer { window.close() }

            settle(host)
            let button = try XCTUnwrap(
                findDisclosure(labeled: "Disclosure label", in: host),
                "the full-row disclosure header should be one accessibility control"
            )
            let screenFrame = try accessibilityScreenFrame(of: button)
            let windowFrame = window.convertFromScreen(screenFrame)
            XCTAssertGreaterThanOrEqual(
                windowFrame.width,
                300,
                "disclosure header hit target should span the full row width"
            )
            let labelWidth = ("Disclosure label" as NSString).size(
                withAttributes: [.font: NSFont.systemFont(ofSize: NSFont.systemFontSize)]
            ).width
            let chevronPoint = NSPoint(x: screenFrame.minX + 5, y: screenFrame.midY)
            // The header lays out a 10-point chevron slot, 6-point spacing,
            // then the label. Aim at the middle of the rendered text.
            let labelPoint = NSPoint(
                x: screenFrame.minX + 10 + 6 + labelWidth / 2,
                y: screenFrame.midY
            )
            let trailingPoint = NSPoint(x: screenFrame.maxX - 10, y: screenFrame.midY)
            XCTAssertTrue(
                screenFrame.contains(chevronPoint),
                "chevron point \(chevronPoint) should lie inside header frame \(screenFrame)"
            )
            XCTAssertTrue(
                screenFrame.contains(labelPoint),
                "label point \(labelPoint) should lie inside header frame \(screenFrame)"
            )
            XCTAssertTrue(
                screenFrame.contains(trailingPoint),
                "trailing point \(trailingPoint) should lie inside header frame \(screenFrame)"
            )

            XCTAssertFalse(isExpanded(host))

            try pressHitTarget(at: labelPoint, in: host, description: "label text")
            settle(host)
            XCTAssertTrue(isExpanded(host), "clicking the label text should expand")

            try pressHitTarget(at: chevronPoint, in: host, description: "chevron")
            settle(host)
            XCTAssertFalse(isExpanded(host), "clicking the chevron should collapse")

            try pressHitTarget(at: chevronPoint, in: host, description: "chevron")
            settle(host)
            XCTAssertTrue(isExpanded(host), "clicking the chevron should expand")

            try pressHitTarget(at: trailingPoint, in: host, description: "trailing row space")
            settle(host)
            XCTAssertFalse(isExpanded(host), "clicking trailing row space should collapse")

            try pressHitTarget(at: labelPoint, in: host, description: "label text")
            settle(host)
            XCTAssertTrue(isExpanded(host), "clicking the label text should expand again")

            try pressHitTarget(at: labelPoint, in: host, description: "label text")
            settle(host)
            XCTAssertFalse(isExpanded(host), "clicking the label text should collapse")
        }
    }

    private func findDisclosure(labeled target: String, in root: Any) -> NSObject? {
        AccessibilityTestHelpers.findFirst(in: root) { node in
            let role = AccessibilityTestHelpers.role(of: node)
            guard role == NSAccessibility.Role.button.rawValue
                || role == NSAccessibility.Role.disclosureTriangle.rawValue else { return false }
            return AccessibilityTestHelpers.label(of: node) == target
        }
    }

    private func isExpanded(_ host: NSView) -> Bool {
        guard let state = AccessibilityTestHelpers.findIdentifier("full-row-disclosure-state", in: host) else {
            return false
        }
        return (AccessibilityTestHelpers.value(of: state) as? String) == "Expanded content"
    }

    private func accessibilityScreenFrame(of node: NSObject) throws -> NSRect {
        let selector = NSSelectorFromString("accessibilityFrame")
        guard node.responds(to: selector) else { throw FrameError.unavailable }
        typealias Frame = @convention(c) (AnyObject, Selector) -> CGRect
        let frame = unsafeBitCast(node.method(for: selector), to: Frame.self)(node, selector)
        guard frame.width > 0, frame.height > 0 else { throw FrameError.empty }
        return frame
    }

    private enum FrameError: Error {
        case unavailable
        case empty
    }

    private func pressHitTarget(at screenPoint: NSPoint, in host: NSView, description: String) throws {
        let hit = try XCTUnwrap(
            host.accessibilityHitTest(screenPoint) as? NSObject,
            "hit-testing \(description) at \(screenPoint) should resolve an accessibility element"
        )
        XCTAssertTrue(
            AccessibilityTestHelpers.performPress(hit),
            "hit target at \(description) (\(screenPoint)) should be pressable"
        )
    }

    private func settle(_ host: NSView) {
        host.layoutSubtreeIfNeeded()
        RunLoop.current.run(until: Date().addingTimeInterval(0.1))
        host.layoutSubtreeIfNeeded()
        if let bitmap = host.bitmapImageRepForCachingDisplay(in: host.bounds) {
            host.cacheDisplay(in: host.bounds, to: bitmap)
        }
    }
}
