import AppKit
import SwiftUI
import XCTest
@testable import Boss

final class CoordinatorChatCodeBlockCopyTests: XCTestCase {
    func testCopiedStringMatchesFencedBlockSourceWithQuotesVarsHeredocAndTrailingSpaces() {
        let expectedSource = [
            #"export BUILDKITE_TOKEN="quoted 'value'""#,
            #"echo "Path is $HOME/$VARS and \$LITERAL""#,
            "cat <<'EOF' > /tmp/nativelink.conf",
            "endpoint = \"https://$VARS.example:443\"   ",
            "trailing_spaces_here    ",
            "EOF",
        ].joined(separator: "\n")

        let markdown = [
            "Run this command:",
            "",
            "```bash",
            expectedSource,
            "```",
            "",
            "Then verify.",
        ].joined(separator: "\n")

        let segments = CoordinatorChatMarkdownSegments.split(markdown)
        guard segments.count == 3,
              case .markdown(let lead) = segments[0],
              case .codeBlock(let block) = segments[1],
              case .markdown(let tail) = segments[2]
        else {
            XCTFail("Expected [.markdown, .codeBlock, .markdown], got \(segments)")
            return
        }

        XCTAssertEqual(lead, "Run this command:\n\n")
        XCTAssertEqual(tail, "\nThen verify.")
        XCTAssertEqual(block.rawCode, expectedSource)

        let pasteboard = NSPasteboard.withUniqueName()
        defer { pasteboard.releaseGlobally() }

        CoordinatorChatCodeBlockCopy.copy(block.rawCode, to: pasteboard)
        XCTAssertEqual(pasteboard.string(forType: .string), expectedSource)
        assertPlainStringPasteboard(pasteboard)
    }

    func testPreservesTrailingNewlineOnlyWhenPresentInSource() {
        let withTrailingBlankLine = "```sh\necho one\n\n```"
        let withoutTrailingBlankLine = "```sh\necho one\n```"

        let withSegments = CoordinatorChatMarkdownSegments.split(withTrailingBlankLine)
        let withoutSegments = CoordinatorChatMarkdownSegments.split(withoutTrailingBlankLine)

        guard case .codeBlock(let withBlock) = withSegments.first,
              case .codeBlock(let withoutBlock) = withoutSegments.first
        else {
            XCTFail("Expected .codeBlock segments")
            return
        }

        XCTAssertEqual(withBlock.rawCode, "echo one\n")
        XCTAssertEqual(withoutBlock.rawCode, "echo one")
    }

    func testLinkifyAndSplitPreserveCoordinatorCodeBlockVerbatim() {
        let token = "T" + String(42)
        let raw = "sudo install -d -o nativelink-publisher -m 0700 /etc/buildkite-agent-nativelink-cache # \(token) $VARS   "
        let markdown = "Check \(token):\n\n```bash\n\(raw)\n```"
        let linked = CoordinatorChatLinks.linkify(markdown)
        let segments = CoordinatorChatMarkdownSegments.split(linked)

        guard segments.count == 2,
              case .codeBlock(let block) = segments[1]
        else {
            XCTFail("Expected 2 segments with codeBlock, got \(segments)")
            return
        }

        XCTAssertEqual(block.rawCode, raw)
    }

    func testTildeLongerFenceAndUnclosedStreamingFence() {
        let markdown = """
        ~~~~markdown
        ```sh
        echo "$VARS"
        ```
        ~~~~

        ```python
        print("streaming")
        """

        let segments = CoordinatorChatMarkdownSegments.split(markdown)
        guard segments.count == 2,
              case .codeBlock(let first) = segments[0],
              case .codeBlock(let second) = segments[1]
        else {
            XCTFail("Expected 2 codeBlock segments, got \(segments)")
            return
        }

        XCTAssertEqual(first.rawCode, "```sh\necho \"$VARS\"\n```")
        XCTAssertEqual(second.rawCode, "print(\"streaming\")")
    }

    func testNestedFenceInsideListStaysInMarkdownSegment() {
        let markdown = """
        - Item:
            ```sh
            echo nested
            ```
        """
        let segments = CoordinatorChatMarkdownSegments.split(markdown)
        XCTAssertEqual(segments, [.markdown(markdown)])
    }

    func testListItemFenceAtContentColumnStaysInMarkdownSegment() {
        let markdown = "- item\n  ```sh\n  echo hi\n  ```"
        let segments = CoordinatorChatMarkdownSegments.split(markdown)
        XCTAssertEqual(segments, [.markdown(markdown)])
        let sources = CoordinatorChatMarkdownSegments.fencedSources(in: markdown)
        XCTAssertEqual(sources.map(\.rawCode), ["echo hi"])
        XCTAssertEqual(sources.first?.language, "sh")
    }

    func testOrderedListFenceAtContentColumnStaysInMarkdownSegment() {
        let markdown = "1. step\n   ```sh\n   echo hi\n   ```"
        let segments = CoordinatorChatMarkdownSegments.split(markdown)
        XCTAssertEqual(segments, [.markdown(markdown)])
        XCTAssertEqual(
            CoordinatorChatMarkdownSegments.fencedSources(in: markdown).map(\.rawCode),
            ["echo hi"]
        )
    }

    func testOneSpaceIndentedTopLevelFenceSplitsAndStripsIndent() {
        let markdown = " ```sh\n echo hi\n ```"
        let segments = CoordinatorChatMarkdownSegments.split(markdown)
        guard segments.count == 1, case .codeBlock(let block) = segments[0] else {
            XCTFail("Expected a top-level codeBlock, got \(segments)")
            return
        }
        XCTAssertEqual(block.rawCode, "echo hi")
    }

    func testReferenceDefinitionAfterFenceIsAvailableToLeadingProse() {
        let markdown = """
        See the [guide][setup].

        ```sh
        echo hi
        ```

        [setup]: https://example.com/setup
        """
        let segments = CoordinatorChatMarkdownSegments.split(markdown)
        guard segments.count == 3,
              case .markdown(let lead) = segments[0],
              case .codeBlock = segments[1],
              case .markdown(let tail) = segments[2]
        else {
            XCTFail("Expected [.markdown, .codeBlock, .markdown], got \(segments)")
            return
        }
        XCTAssertTrue(lead.contains("[guide][setup]"))
        XCTAssertTrue(tail.contains("[setup]: https://example.com/setup"))
        let definitions = CoordinatorChatMarkdownSegments.linkReferenceDefinitions(in: markdown)
        XCTAssertEqual(definitions, "[setup]: https://example.com/setup")
        let rendered = CoordinatorChatMarkdownSegments.proseByInsertingReferenceDefinitions(
            lead,
            definitions: definitions
        )
        XCTAssertTrue(rendered.contains("[setup]: https://example.com/setup"))
        XCTAssertTrue(rendered.contains("[guide][setup]"))
    }

    func testCRLFFencesSplitAndCopyExactSource() {
        let expectedSource = "echo \"quoted $VARS\"   "
        let markdown = ["Run:", "```bash", expectedSource, "```"].joined(separator: "\r\n")
        let segments = CoordinatorChatMarkdownSegments.split(markdown)
        guard case .codeBlock(let block) = segments.last else {
            XCTFail("Expected a codeBlock in \(segments)")
            return
        }
        XCTAssertEqual(block.rawCode, expectedSource)

        let pasteboard = NSPasteboard.withUniqueName()
        defer { pasteboard.releaseGlobally() }
        CoordinatorChatCodeBlockCopy.copy(block.rawCode, to: pasteboard)
        XCTAssertEqual(pasteboard.string(forType: .string), expectedSource)
        assertPlainStringPasteboard(pasteboard)
    }

    func testNestedFenceCopyMatchesSourceQuotesVarsHeredocTrailingSpacesAndNewlines() {
        let expectedSource = [
            #"export BUILDKITE_TOKEN="quoted 'value'""#,
            #"echo "Path is $HOME/$VARS and \$LITERAL""#,
            "cat <<'EOF' > /tmp/nativelink.conf",
            "endpoint = \"https://$VARS.example:443\"   ",
            "trailing_spaces_here    ",
            "EOF",
            "",
        ].joined(separator: "\n")

        let quotedBody = expectedSource.split(separator: "\n", omittingEmptySubsequences: false)
            .map { "> \($0)" }
            .joined(separator: "\n")
        let quotedMarkdown = "> ```bash\n\(quotedBody)\n> ```"
        assertExactCopy(of: expectedSource, in: quotedMarkdown, language: "bash")

        let listBody = expectedSource.split(separator: "\n", omittingEmptySubsequences: false)
            .map { "  \($0)" }
            .joined(separator: "\n")
        let listMarkdown = "- Item:\n  ```bash\n\(listBody)\n  ```"
        assertExactCopy(of: expectedSource, in: listMarkdown, language: "bash")
    }

    @MainActor
    func testNestedFenceRendersCopyButtonWithoutFormattedFallback() {
        let item = CoordinatorChatItem(
            id: "msg-nested",
            seq: 1,
            updatedSeq: 1,
            tsMs: 1_795_000_000_001,
            kind: .message(CoordinatorChatMessageItem(
                role: .coordinator,
                text: "> ```bash\n> echo \"hello $VARS\"   \n> ```",
                clientMessageId: nil,
                messageId: nil,
                sender: nil
            ))
        )
        let hosted = hostedRow(CoordinatorChatItemRow(item: item))
        let copyButtons = findCopyButtons(in: hosted.hosting)
        XCTAssertFalse(
            copyButtons.isEmpty,
            "Expected Copy code block button for nested fence; tree:\n\(dumpViewTree(hosted.hosting))"
        )
        hosted.window.orderOut(nil)
    }

    private func assertExactCopy(of expectedSource: String, in markdown: String, language: String) {
        let sources = CoordinatorChatMarkdownSegments.fencedSources(in: markdown)
        XCTAssertEqual(sources.count, 1, "markdown: \(markdown)")
        XCTAssertEqual(sources.first?.language, language)
        XCTAssertEqual(sources.first?.rawCode, expectedSource)

        let pasteboard = NSPasteboard.withUniqueName()
        defer { pasteboard.releaseGlobally() }
        CoordinatorChatCodeBlockCopy.copy(sources[0].rawCode, to: pasteboard)
        XCTAssertEqual(pasteboard.string(forType: .string), expectedSource)
        assertPlainStringPasteboard(pasteboard)
    }

    private func assertPlainStringPasteboard(_ pasteboard: NSPasteboard) {
        XCTAssertTrue(pasteboard.types?.contains(.string) == true)
        XCTAssertFalse(pasteboard.types?.contains(.html) == true)
    }

    @MainActor
    func testRenderedRolesExposeCopyButtonInAccessibilityTree() {
        let roles: [CoordinatorChatMessageRole] = [.operator, .coordinator, .engine]
        for role in roles {
            let item = CoordinatorChatItem(
                id: "msg-\(role)",
                seq: 1,
                updatedSeq: 1,
                tsMs: 1_795_000_000_001,
                kind: .message(CoordinatorChatMessageItem(
                    role: role,
                    text: "```bash\necho \"hello $VARS\"   \n```",
                    clientMessageId: nil,
                    messageId: nil,
                    sender: nil
                ))
            )

            let hosted = hostedRow(CoordinatorChatItemRow(item: item))
            let copyButtons = findCopyButtons(in: hosted.hosting)
            XCTAssertFalse(
                copyButtons.isEmpty,
                "Expected Copy code block button for role \(role); tree:\n\(dumpViewTree(hosted.hosting))"
            )
            hosted.window.orderOut(nil)
        }
    }

    @MainActor
    private func hostedRow(_ row: CoordinatorChatItemRow) -> (hosting: NSHostingView<some View>, window: NSWindow) {
        let hosting = NSHostingView(
            rootView: row
                .frame(width: 420, height: 300, alignment: .topLeading)
                .background(Color(nsColor: .windowBackgroundColor))
        )
        hosting.appearance = NSAppearance(named: .aqua)
        hosting.frame = NSRect(x: 0, y: 0, width: 420, height: 300)
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 420, height: 300),
            styleMask: [.titled],
            backing: .buffered,
            defer: false
        )
        window.contentView = hosting
        for _ in 0..<8 {
            hosting.layoutSubtreeIfNeeded()
            RunLoop.current.run(until: Date().addingTimeInterval(0.05))
        }
        if let bitmap = hosting.bitmapImageRepForCachingDisplay(in: hosting.bounds) {
            hosting.cacheDisplay(in: hosting.bounds, to: bitmap)
        }
        return (hosting, window)
    }

    private func findCopyButtons(in root: NSView) -> [NSView] {
        var matches: [NSView] = []
        func walk(_ view: NSView) {
            let label = (view as? NSButton)?.accessibilityLabel() ?? view.accessibilityLabel() ?? ""
            let identifier = view.accessibilityIdentifier()
            if label == "Copy code block" || identifier == "coordinator-chat-copy-code" {
                matches.append(view)
            }
            for child in view.subviews {
                walk(child)
            }
        }
        walk(root)
        return matches
    }

    private func dumpViewTree(_ view: NSView, indent: String = "") -> String {
        let label = (view as? NSButton)?.accessibilityLabel() ?? view.accessibilityLabel() ?? ""
        let identifier = view.accessibilityIdentifier()
        var line = "\(indent)\(type(of: view)) id=\(identifier) label=\(label)\n"
        for child in view.subviews {
            line += dumpViewTree(child, indent: indent + "  ")
        }
        return line
    }
}
