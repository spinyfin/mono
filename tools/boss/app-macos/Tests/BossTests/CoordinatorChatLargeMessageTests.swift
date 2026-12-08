import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class CoordinatorChatLargeMessageTests: XCTestCase {
    func testByteThresholdBoundary() {
        let atLimit = String(repeating: "a", count: CoordinatorChatLargeMessagePresentation.byteThreshold)
        let atPresentation = CoordinatorChatLargeMessagePresentation(text: atLimit)
        XCTAssertFalse(atPresentation.isCollapsible)
        XCTAssertEqual(atPresentation.previewText, atLimit)

        let overLimit = String(repeating: "a", count: CoordinatorChatLargeMessagePresentation.byteThreshold + 1)
        let overPresentation = CoordinatorChatLargeMessagePresentation(text: overLimit)
        XCTAssertTrue(overPresentation.isCollapsible)
        XCTAssertEqual(overPresentation.expandLabel, "Show full message (16 KB)")
        XCTAssertLessThanOrEqual(overPresentation.previewText.utf8.count, CoordinatorChatLargeMessagePresentation.previewByteLimit)
    }

    func testLineThresholdBoundary() {
        let atLimit = (1...CoordinatorChatLargeMessagePresentation.lineThreshold)
            .map { "Line \($0)" }
            .joined(separator: "\n")
        let atPresentation = CoordinatorChatLargeMessagePresentation(text: atLimit)
        XCTAssertEqual(atPresentation.lineCount, CoordinatorChatLargeMessagePresentation.lineThreshold)
        XCTAssertFalse(atPresentation.isCollapsible)

        let overLimit = (1...(CoordinatorChatLargeMessagePresentation.lineThreshold + 1))
            .map { "Line \($0)" }
            .joined(separator: "\n")
        let overPresentation = CoordinatorChatLargeMessagePresentation(text: overLimit)
        XCTAssertEqual(overPresentation.lineCount, CoordinatorChatLargeMessagePresentation.lineThreshold + 1)
        XCTAssertTrue(overPresentation.isCollapsible)
        XCTAssertEqual(overPresentation.expandLabel, "Show full message (3 KB)")
    }

    func testCollapsedPreviewShowsFirst40LinesAndOmitsTail() {
        let lines = (1...350).map { "Line \($0): coordinator status entry" }
        let text = lines.joined(separator: "\n")
        let presentation = CoordinatorChatLargeMessagePresentation(text: text)

        XCTAssertTrue(presentation.isCollapsible)
        let previewLines = presentation.previewText.split(separator: "\n", omittingEmptySubsequences: false)
        XCTAssertEqual(previewLines.count, CoordinatorChatLargeMessagePresentation.previewLineLimit)
        XCTAssertEqual(String(previewLines.first ?? ""), "Line 1: coordinator status entry")
        XCTAssertEqual(String(previewLines.last ?? ""), "Line 40: coordinator status entry")
        XCTAssertFalse(presentation.previewText.contains("Line 41:"))
        XCTAssertFalse(presentation.previewText.contains("Line 350:"))
    }

    func testSingleLongLineOverByteThresholdIsBoundedInPreview() {
        let text = String(repeating: "word ", count: 4000) // ~20 KB on 1 line
        let presentation = CoordinatorChatLargeMessagePresentation(text: text)

        XCTAssertTrue(presentation.isCollapsible)
        XCTAssertLessThanOrEqual(presentation.previewText.utf8.count, CoordinatorChatLargeMessagePresentation.previewByteLimit)
        XCTAssertFalse(presentation.previewText.isEmpty)
    }

    func testMultiByteUTF8DoesNotSplitScalarInPreview() {
        let text = String(repeating: "😀", count: 5000) // 20 KB UTF-8
        let presentation = CoordinatorChatLargeMessagePresentation(text: text)

        XCTAssertTrue(presentation.isCollapsible)
        XCTAssertLessThanOrEqual(presentation.previewText.utf8.count, CoordinatorChatLargeMessagePresentation.previewByteLimit)
        XCTAssertTrue(presentation.previewText.allSatisfy { $0 == "😀" })
    }

    func testNormalTrafficFixturesDoNotCollapseWhileSessionBriefDoes() {
        let performanceModel = CoordinatorChatPerformanceFixture.model()
        let items = performanceModel.transcriptItems
        let briefItem = items.first
        let otherItems = items.dropFirst()

        if case let .message(briefMessage) = briefItem?.kind {
            let presentation = CoordinatorChatLargeMessagePresentation(text: briefMessage.text)
            XCTAssertTrue(presentation.isCollapsible)
            XCTAssertTrue(presentation.expandLabel.hasPrefix("Show full message ("))
        } else {
            XCTFail("Expected session brief message first in performance fixture")
        }

        for item in otherItems {
            if case let .message(msg) = item.kind {
                XCTAssertFalse(
                    CoordinatorChatLargeMessagePresentation(text: msg.text).isCollapsible,
                    "Normal fixture message should not collapse: \(item.id)"
                )
            }
        }

        for item in BossCoordinatorChatSourceFixtures.items() {
            if case let .message(msg) = item.kind {
                XCTAssertFalse(CoordinatorChatLargeMessagePresentation(text: msg.text).isCollapsible)
            }
        }
    }

    func testExpandAndCollapseToggleInHostedView() throws {
        _ = NSApplication.shared.perform(
            NSSelectorFromString("accessibilitySetValue:forAttribute:"),
            with: NSNumber(value: true),
            with: "AXEnhancedUserInterface"
        )
        defer {
            _ = NSApplication.shared.perform(
                NSSelectorFromString("accessibilitySetValue:forAttribute:"),
                with: NSNumber(value: false),
                with: "AXEnhancedUserInterface"
            )
        }

        let tailMarker = "TAIL_MARKER_LINE_320"
        let lines = (1...319).map { "Line \($0): message content for coordinator pane" } + [tailMarker]
        let largeText = lines.joined(separator: "\n")

        for role in [CoordinatorChatMessageRole.engine, .coordinator, .operator] {
            let item = CoordinatorChatItem(
                id: "large-\(role)",
                seq: 1,
                updatedSeq: 1,
                tsMs: 1_000,
                kind: .message(CoordinatorChatMessageItem(
                    role: role,
                    text: largeText,
                    clientMessageId: nil,
                    messageId: nil,
                    sender: nil
                ))
            )
            let hosted = hostedRow(CoordinatorChatItemRow(item: item))
            defer { hosted.window.orderOut(nil) }

            let toggleElement = try XCTUnwrap(
                findToggleElement(in: hosted.hosting),
                "Expected toggle button for collapsed \(role) message"
            )
            let collapsedLabel = toggleElement.label
            XCTAssertTrue(collapsedLabel.hasPrefix("Show full message ("), "Unexpected label: \(collapsedLabel)")
            XCTAssertFalse(
                visibleText(in: hosted.hosting).contains(tailMarker),
                "Tail marker must not appear while collapsed"
            )

            let collapsedHeight = hosted.hosting.fittingSize.height

            // Click to expand.
            toggleElement.press()
            settle(hosted.hosting)

            let expandedElement = try XCTUnwrap(findToggleElement(in: hosted.hosting))
            XCTAssertEqual(expandedElement.label, "Collapse message")
            XCTAssertTrue(
                visibleText(in: hosted.hosting).contains(tailMarker),
                "Full unmodified message including tail marker must appear when expanded"
            )
            let expandedHeight = hosted.hosting.fittingSize.height
            XCTAssertGreaterThan(expandedHeight, collapsedHeight)

            // Click again to collapse.
            expandedElement.press()
            settle(hosted.hosting)

            let recollapsedElement = try XCTUnwrap(findToggleElement(in: hosted.hosting))
            XCTAssertEqual(recollapsedElement.label, collapsedLabel)
            XCTAssertFalse(
                visibleText(in: hosted.hosting).contains(tailMarker),
                "Tail marker must disappear after collapsing again"
            )
        }
    }

    func testSmallMessageHasNoToggleButton() {
        let item = CoordinatorChatItem(
            id: "small-1",
            seq: 1,
            updatedSeq: 1,
            tsMs: 1_000,
            kind: .message(CoordinatorChatMessageItem(
                role: .coordinator,
                text: "Ordinary short reply.",
                clientMessageId: nil,
                messageId: nil,
                sender: nil
            ))
        )
        let hosted = hostedRow(CoordinatorChatItemRow(item: item))
        defer { hosted.window.orderOut(nil) }

        XCTAssertNil(findToggleElement(in: hosted.hosting))
    }

    // MARK: - Helpers

    private struct AccessibilityTarget {
        let label: String
        let press: () -> Void
    }

    private func hostedRow(_ row: CoordinatorChatItemRow) -> (hosting: NSHostingView<some View>, window: NSWindow) {
        let hosting = NSHostingView(
            rootView: row
                .frame(width: 460, alignment: .topLeading)
                .background(Color(nsColor: .windowBackgroundColor))
        )
        hosting.appearance = NSAppearance(named: .aqua)
        hosting.frame = NSRect(x: 0, y: 0, width: 460, height: 1200)
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 460, height: 1200),
            styleMask: [.titled],
            backing: .buffered,
            defer: false
        )
        window.contentView = hosting
        settle(hosting)
        return (hosting, window)
    }

    private func settle(_ view: NSView) {
        for _ in 0..<8 {
            view.layoutSubtreeIfNeeded()
            RunLoop.current.run(until: Date().addingTimeInterval(0.05))
        }
        if let bitmap = view.bitmapImageRepForCachingDisplay(in: view.bounds) {
            view.cacheDisplay(in: view.bounds, to: bitmap)
        }
    }

    private func findToggleElement(in root: NSView) -> AccessibilityTarget? {
        func walkView(_ view: NSView) -> AccessibilityTarget? {
            let label = (view as? NSButton)?.accessibilityLabel() ?? view.accessibilityLabel() ?? ""
            if view.accessibilityIdentifier() == "coordinator-chat-message-toggle"
                || label.hasPrefix("Show full message (")
                || label == "Collapse message" {
                return AccessibilityTarget(label: label) {
                    if let button = view as? NSButton {
                        button.performClick(nil)
                    } else {
                        view.accessibilityPerformPress()
                    }
                }
            }
            for child in view.subviews {
                if let found = walkView(child) { return found }
            }
            return nil
        }
        if let found = walkView(root) { return found }

        func walkAccessibility(_ element: AnyObject) -> AccessibilityTarget? {
            guard let node = element as? NSObject else { return nil }
            let id: String
            let label: String
            let children: [Any]
            if let ax = node as? any NSAccessibilityProtocol {
                id = ax.accessibilityIdentifier() ?? ""
                label = ax.accessibilityLabel() ?? ""
                children = ax.accessibilityChildren() ?? []
            } else {
                id = property("accessibilityIdentifier", of: node) as? String ?? ""
                label = property("accessibilityLabel", of: node) as? String
                    ?? property("accessibilityTitle", of: node) as? String
                    ?? ""
                children = property("accessibilityChildren", of: node) as? [Any] ?? []
            }
            if id == "coordinator-chat-message-toggle"
                || label.hasPrefix("Show full message (")
                || label == "Collapse message" {
                return AccessibilityTarget(label: label) {
                    if let ax = node as? any NSAccessibilityProtocol {
                        _ = ax.accessibilityPerformPress()
                    } else {
                        let selector = NSSelectorFromString("accessibilityPerformPress")
                        if node.responds(to: selector) {
                            typealias Press = @convention(c) (AnyObject, Selector) -> Bool
                            let performPress = unsafeBitCast(node.method(for: selector), to: Press.self)
                            _ = performPress(node, selector)
                        }
                    }
                }
            }
            for child in children {
                if let found = walkAccessibility(child as AnyObject) {
                    return found
                }
            }
            return nil
        }
        return walkAccessibility(root)
    }

    // SwiftUI virtual nodes implement accessibility selectors without declaring
    // conformance to the complete AppKit protocol.
    private func property(_ name: String, of node: NSObject) -> Any? {
        let selector = NSSelectorFromString(name)
        guard node.responds(to: selector) else { return nil }
        return node.perform(selector)?.takeUnretainedValue()
    }

    private func visibleText(in root: NSView) -> String {
        var chunks: [String] = []
        func walkView(_ view: NSView) {
            if let textView = view as? NSTextView {
                chunks.append(textView.string)
            } else if let textField = view as? NSTextField {
                chunks.append(textField.stringValue)
            }
            if let value = view.accessibilityValue() as? String, !value.isEmpty {
                chunks.append(value)
            }
            for child in view.subviews {
                walkView(child)
            }
        }
        walkView(root)

        func walkAccessibility(_ element: AnyObject) {
            guard let node = element as? NSObject else { return }
            let value: String?
            let label: String?
            let children: [Any]
            if let ax = node as? any NSAccessibilityProtocol {
                value = ax.accessibilityValue() as? String
                label = ax.accessibilityLabel()
                children = ax.accessibilityChildren() ?? []
            } else {
                value = property("accessibilityValue", of: node) as? String
                label = property("accessibilityLabel", of: node) as? String
                    ?? property("accessibilityTitle", of: node) as? String
                children = property("accessibilityChildren", of: node) as? [Any] ?? []
            }
            if let value, !value.isEmpty {
                chunks.append(value)
            }
            if let label, !label.isEmpty {
                chunks.append(label)
            }
            for child in children {
                walkAccessibility(child as AnyObject)
            }
        }
        walkAccessibility(root)
        return chunks.joined(separator: "\n")
    }
}
