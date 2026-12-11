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

    func testCRLFLinesRespect40LinePreviewLimitAndTrim() {
        // 320 short CRLF lines (< 16 KB, > 300 lines) with trailing blank CRLF lines before line 40.
        var lines = (1...320).map { "L\($0)" }
        lines[38] = ""
        lines[39] = ""
        let text = lines.joined(separator: "\r\n")
        XCTAssertLessThan(text.utf8.count, CoordinatorChatLargeMessagePresentation.byteThreshold)

        let presentation = CoordinatorChatLargeMessagePresentation(text: text)
        XCTAssertEqual(presentation.lineCount, 320)
        XCTAssertTrue(presentation.isCollapsible)

        let previewLines = presentation.previewText.split(whereSeparator: \.isNewline)
        XCTAssertEqual(previewLines.count, 38)
        XCTAssertEqual(String(previewLines.first ?? ""), "L1")
        XCTAssertEqual(String(previewLines.last ?? ""), "L38")
        XCTAssertFalse(presentation.previewText.contains("L41"))
        XCTAssertFalse(presentation.previewText.contains("L320"))
        XCTAssertFalse(presentation.previewText.last?.isNewline == true)

        // Exact 40 non-empty CRLF lines with no trailing blank lines.
        let denseCRLF = (1...320).map { "Row\($0)" }.joined(separator: "\r\n")
        let densePresentation = CoordinatorChatLargeMessagePresentation(text: denseCRLF)
        let densePreviewLines = densePresentation.previewText.split(whereSeparator: \.isNewline)
        XCTAssertEqual(densePreviewLines.count, CoordinatorChatLargeMessagePresentation.previewLineLimit)
        XCTAssertEqual(String(densePreviewLines.last ?? ""), "Row40")
        XCTAssertFalse(densePresentation.previewText.contains("Row41"))

        // CRLF text that hits the 4 KB previewByteLimit before 40 lines breaks cleanly on CRLF.
        let longLinesCRLF = (1...100).map { "Line\($0)_" + String(repeating: "x", count: 300) }
            .joined(separator: "\r\n")
        let boundedPresentation = CoordinatorChatLargeMessagePresentation(text: longLinesCRLF)
        XCTAssertTrue(boundedPresentation.isCollapsible)
        XCTAssertLessThanOrEqual(
            boundedPresentation.previewText.utf8.count,
            CoordinatorChatLargeMessagePresentation.previewByteLimit
        )
        XCTAssertFalse(boundedPresentation.previewText.last?.isNewline == true)
        XCTAssertTrue(boundedPresentation.previewText.hasSuffix(String(repeating: "x", count: 300)))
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
        try AccessibilityTestHelpers.withAccessibilityTree {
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
    }

    func testCollapsedPreviewDisablesCodeBlockCopyUntilExpanded() throws {
        try AccessibilityTestHelpers.withAccessibilityTree {
            let codeLines = (1...320).map { "echo \"step \($0)\"" }.joined(separator: "\n")
            let fencedMessage = "Run this script:\n\n```bash\n\(codeLines)\n```"
            let item = CoordinatorChatItem(
                id: "large-code-fence",
                seq: 1,
                updatedSeq: 1,
                tsMs: 1_000,
                kind: .message(CoordinatorChatMessageItem(
                    role: .coordinator,
                    text: fencedMessage,
                    clientMessageId: nil,
                    messageId: nil,
                    sender: nil
                ))
            )
            let hosted = hostedRow(CoordinatorChatItemRow(item: item))
            defer { hosted.window.orderOut(nil) }

            XCTAssertTrue(
                findCopyButtons(in: hosted.hosting).isEmpty,
                "Collapsed preview must not offer Copy on a truncated code fence"
            )
            XCTAssertNil(
                AccessibilityTestHelpers.findIdentifier("coordinator-chat-copy-code", in: hosted.hosting),
                "Collapsed preview must not expose a Copy accessibility element"
            )

            let toggleElement = try XCTUnwrap(findToggleElement(in: hosted.hosting))
            toggleElement.press()
            settle(hosted.hosting)

            XCTAssertFalse(
                findCopyButtons(in: hosted.hosting).isEmpty,
                "Expanded full message must offer Copy on the complete code block"
            )
        }
    }

    func testExpandingLargeMessageWhileFollowingDoesNotJumpToBottom() throws {
        try AccessibilityTestHelpers.withAccessibilityTree {
            let model = CoordinatorChatModel()
            model.appSessionRegistered()
            let largeLines = (1...320).map { "Brief line \($0): coordinator context detail" }.joined(separator: "\n")
            let briefItem = CoordinatorChatItem(
                id: "brief-1",
                seq: 1,
                updatedSeq: 1,
                tsMs: 1_000,
                kind: .message(CoordinatorChatMessageItem(
                    role: .engine,
                    text: largeLines,
                    clientMessageId: nil,
                    messageId: nil,
                    sender: nil
                ))
            )
            let ackItem = CoordinatorChatItem(
                id: "ack-2",
                seq: 2,
                updatedSeq: 2,
                tsMs: 2_000,
                kind: .message(CoordinatorChatMessageItem(
                    role: .coordinator,
                    text: "Ready to help.",
                    clientMessageId: nil,
                    messageId: nil,
                    sender: nil
                ))
            )
            model.loadFixture(items: [briefItem, ackItem])

            let host = NSHostingView(
                rootView: CoordinatorChatPanel(model: model).frame(width: 460, height: 620)
            )
            let window = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 460, height: 620),
                styleMask: [.titled],
                backing: .buffered,
                defer: false
            )
            window.contentView = host
            defer {
                window.contentView = nil
                window.orderOut(nil)
            }
            settle(host)

            let scroll = try XCTUnwrap(CoordinatorChatFollowFixture.findScroll(in: host))
            let beforeHeight = scroll.documentView?.frame.height ?? 0
            let beforeMinY = scroll.documentVisibleRect.minY

            let toggle = try XCTUnwrap(
                findToggleElement(in: host),
                "Expected collapsed toggle for large brief inside CoordinatorChatPanel"
            )
            toggle.press()
            settle(host)

            let afterHeight = scroll.documentView?.frame.height ?? 0
            XCTAssertGreaterThan(afterHeight, beforeHeight + 500, "Expanding should grow the transcript substantially")

            let visibleRect = scroll.documentVisibleRect
            XCTAssertLessThan(
                visibleRect.maxY,
                afterHeight - 100,
                "Expanding while following must not jump the viewport to the bottom of the expanded message"
            )
            XCTAssertEqual(
                visibleRect.minY,
                beforeMinY,
                accuracy: 40,
                "Viewport top should remain near the expanded message rather than jumping past the revealed text"
            )
            XCTAssertNotNil(
                AccessibilityTestHelpers.findIdentifier("coordinator-chat-jump-to-latest", in: host),
                "Pausing tail-follow on expand should expose the Jump to latest control"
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

    private func findCopyButtons(in root: NSView) -> [NSView] {
        var matches: [NSView] = []
        func walk(_ view: NSView) {
            let label = (view as? NSButton)?.accessibilityLabel() ?? view.accessibilityLabel() ?? ""
            if label == "Copy code block" || view.accessibilityIdentifier() == "coordinator-chat-copy-code" {
                matches.append(view)
            }
            for child in view.subviews {
                walk(child)
            }
        }
        walk(root)
        return matches
    }

    private func findToggleElement(in root: NSView) -> AccessibilityTarget? {
        guard let node = AccessibilityTestHelpers.findFirst(in: root, matching: { element in
            let id = AccessibilityTestHelpers.identifier(of: element) ?? ""
            let label = AccessibilityTestHelpers.label(of: element) ?? ""
            return id == "coordinator-chat-message-toggle"
                || label.hasPrefix("Show full message (")
                || label == "Collapse message"
        }) else {
            return nil
        }
        let label = AccessibilityTestHelpers.label(of: node) ?? ""
        return AccessibilityTarget(label: label) {
            AccessibilityTestHelpers.performPress(node)
        }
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

        AccessibilityTestHelpers.walk(root) { node in
            if let value = AccessibilityTestHelpers.value(of: node) as? String, !value.isEmpty {
                chunks.append(value)
            }
            if let label = AccessibilityTestHelpers.label(of: node), !label.isEmpty {
                chunks.append(label)
            }
        }
        return chunks.joined(separator: "\n")
    }
}
