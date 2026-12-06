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
        XCTAssertEqual(pasteboard.types, [.string])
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
        let raw = "sudo install -d -o nativelink-publisher -m 0700 /etc/buildkite-agent-nativelink-cache # T42 $VARS   "
        let markdown = "Check T42:\n\n```bash\n\(raw)\n```"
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

            let hosting = NSHostingView(rootView: CoordinatorChatItemRow(item: item).frame(width: 420))
            let window = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 420, height: 300),
                styleMask: [.titled],
                backing: .buffered,
                defer: false
            )
            window.contentView = hosting
            hosting.layoutSubtreeIfNeeded()

            let copyButtons = findViews(in: hosting) { view in
                (view as? NSButton)?.accessibilityLabel() == "Copy code block"
                    || view.accessibilityLabel() == "Copy code block"
            }
            XCTAssertFalse(copyButtons.isEmpty, "Expected Copy code block button for role \(role)")
        }
    }

    private func findViews(in root: NSView, matching predicate: (NSView) -> Bool) -> [NSView] {
        var matches: [NSView] = []
        if predicate(root) {
            matches.append(root)
        }
        for child in root.subviews {
            matches.append(contentsOf: findViews(in: child, matching: predicate))
        }
        return matches
    }
}
