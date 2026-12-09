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

        XCTAssertTrue(CoordinatorChatCodeBlockCopy.copy(block.rawCode, to: pasteboard))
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
        XCTAssertEqual(
            CoordinatorChatMarkdownSegments.fencedSources(in: markdown).map(\.rawCode),
            ["echo nested"]
        )
    }

    func testListItemFenceAtContentColumnStaysInMarkdownSegment() {
        let markdown = "- item\n  ```sh\n  echo hi\n  ```"
        let segments = CoordinatorChatMarkdownSegments.split(markdown)
        XCTAssertEqual(segments, [.markdown(markdown)])
        let sources = CoordinatorChatMarkdownSegments.fencedSources(in: markdown)
        XCTAssertEqual(sources.map(\.rawCode), ["echo hi"])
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

    func testReferenceDefinitionAfterFenceIsAvailableToLeadingProse() throws {
        let markdown = """
        See the [guide][setup].

        ```sh
        echo hi
        ```

        [setup]:
          https://example.com/setup
          "Setup title"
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
        XCTAssertTrue(tail.contains("[setup]:"))
        let definitions = CoordinatorChatMarkdownSegments.linkReferenceDefinitions(in: markdown)
        XCTAssertTrue(definitions.contains("https://example.com/setup"))
        XCTAssertTrue(definitions.contains("Setup title"))
        let rendered = CoordinatorChatMarkdownSegments.proseByInsertingReferenceDefinitions(
            lead,
            definitions: definitions
        )
        let parsed = try AttributedString(markdown: rendered)
        XCTAssertEqual(
            parsed.runs.compactMap(\.link).map(\.absoluteString),
            ["https://example.com/setup"]
        )
        XCTAssertFalse(String(parsed.characters).contains("[setup]:"))
        XCTAssertTrue(String(parsed.characters).contains("guide"))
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
        XCTAssertTrue(CoordinatorChatCodeBlockCopy.copy(block.rawCode, to: pasteboard))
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
        assertExactCopy(of: expectedSource, in: quotedMarkdown)

        let listBody = expectedSource.split(separator: "\n", omittingEmptySubsequences: false)
            .map { "  \($0)" }
            .joined(separator: "\n")
        let listMarkdown = "- Item:\n  ```bash\n\(listBody)\n  ```"
        assertExactCopy(of: expectedSource, in: listMarkdown)
    }

    @MainActor
    func testNestedFenceRendersCopyButtonWithoutFormattedFallback() {
        let pasteboard = NSPasteboard.withUniqueName()
        defer { pasteboard.releaseGlobally() }
        pasteboard.clearContents()
        pasteboard.setString("stale", forType: .string)
        let hosted = hostedMarkdown(
            "> ```bash\n> echo \"hello $VARS\"   \n> ```",
            pasteboard: pasteboard
        )
        let copyButtons = findCopyButtons(in: hosted.hosting)
        XCTAssertEqual(copyButtons.count, 1, dumpViewTree(hosted.hosting))
        clickCopy(copyButtons[0])
        XCTAssertEqual(pasteboard.string(forType: .string), #"echo "hello $VARS"   "#)
        assertPlainStringPasteboard(pasteboard)
        hosted.window.orderOut(nil)
    }

    func testListMarkerLineFencesExtractSeparateSlices() {
        let bullet = "- ```sh\n  echo hi\n  ```"
        XCTAssertEqual(
            CoordinatorChatMarkdownSegments.fencedSources(in: bullet).map(\.rawCode),
            ["echo hi"]
        )
        let ordered = "1. ```sh\n   echo hi\n   ```"
        XCTAssertEqual(
            CoordinatorChatMarkdownSegments.fencedSources(in: ordered).map(\.rawCode),
            ["echo hi"]
        )
        let twoItems = "- ```sh\n  echo one\n  ```\n- Then:\n  ```sh\n  echo two\n  ```"
        XCTAssertEqual(
            CoordinatorChatMarkdownSegments.fencedSources(in: twoItems).map(\.rawCode),
            ["echo one", "echo two"]
        )
    }

    func testQuotedFencePreservesLiteralRedirectOperator() {
        let markdown = "> ```sh\n> > output.txt\n> ```"
        XCTAssertEqual(
            CoordinatorChatMarkdownSegments.fencedSources(in: markdown).map(\.rawCode),
            ["> output.txt"]
        )
        let indentedQuote = " > ```sh\n > echo hi\n > ```"
        XCTAssertEqual(
            CoordinatorChatMarkdownSegments.fencedSources(in: indentedQuote).map(\.rawCode),
            ["echo hi"]
        )
        let nested = "> - ```sh\n>   echo nested\n>   ```"
        XCTAssertEqual(
            CoordinatorChatMarkdownSegments.fencedSources(in: nested).map(\.rawCode),
            ["echo nested"]
        )
    }

    func testResolvedRawCodeMatchesByContentNotLanguageOrder() {
        let markdown = """
        ```sh
        echo first
        ```

        ```sh
        echo second
        ```
        """
        let sources = CoordinatorChatMarkdownSegments.fencedSources(in: markdown)
        XCTAssertEqual(sources.map(\.rawCode), ["echo first", "echo second"])
        XCTAssertEqual(
            CoordinatorChatMarkdownSegments.resolvedRawCode(
                parsedCode: "echo second\n",
                sources: sources
            ),
            "echo second"
        )
        XCTAssertEqual(
            CoordinatorChatMarkdownSegments.resolvedRawCode(
                parsedCode: "echo first",
                sources: sources
            ),
            "echo first"
        )
        XCTAssertNil(
            CoordinatorChatMarkdownSegments.resolvedRawCode(
                parsedCode: "echo missing",
                sources: sources
            )
        )
    }

    func testNewlineDistinctQuotedFencesKeepSeparateSlices() {
        let markdown = "> ```sh\n> echo hi\n> ```\n>\n> ```sh\n> echo hi\n>\n> ```"
        let sources = CoordinatorChatMarkdownSegments.fencedSources(in: markdown)
        XCTAssertEqual(sources.map(\.rawCode), ["echo hi", "echo hi\n"])
        XCTAssertEqual(
            CoordinatorChatMarkdownSegments.resolvedRawCode(
                parsedCode: "echo hi",
                sourceStartLine: sources[0].openingLine + 1,
                sources: sources
            ),
            "echo hi"
        )
        XCTAssertEqual(
            CoordinatorChatMarkdownSegments.resolvedRawCode(
                parsedCode: "echo hi",
                sourceStartLine: sources[1].openingLine + 1,
                sources: sources
            ),
            "echo hi\n"
        )
        XCTAssertEqual(
            CoordinatorChatMarkdownSegments.resolvedRawCode(
                parsedCode: "echo hi",
                sources: sources
            ),
            "echo hi"
        )
        XCTAssertEqual(
            CoordinatorChatMarkdownSegments.resolvedRawCode(
                parsedCode: "echo hi\n",
                sources: sources
            ),
            "echo hi\n"
        )
    }

    func testNormalizeCopyTextDropsOneNewlineCharacterIncludingCRLF() {
        XCTAssertEqual(
            CoordinatorChatMarkdownSegments.normalizeCopyText("echo hi\r\n"),
            "echo hi"
        )
        XCTAssertEqual(
            CoordinatorChatMarkdownSegments.normalizeCopyText("echo hi\n"),
            "echo hi"
        )
        XCTAssertEqual(
            CoordinatorChatMarkdownSegments.normalizeCopyText("echo hi\r"),
            "echo hi"
        )
        XCTAssertEqual(
            CoordinatorChatMarkdownSegments.normalizeCopyText("echo hi"),
            "echo hi"
        )
        XCTAssertEqual(
            CoordinatorChatMarkdownSegments.normalizeCopyText("echo hi\r\n\r\n"),
            "echo hi\n"
        )
        XCTAssertEqual(
            CoordinatorChatMarkdownSegments.normalizeCopyText("echo\r\nhi\n"),
            "echo\nhi"
        )
    }

    func testOrderedListThenQuoteFenceExtractsPayload() {
        let markdown = "10. > ```sh\n    > echo hi\n    > ```"
        XCTAssertEqual(
            CoordinatorChatMarkdownSegments.fencedSources(in: markdown).map(\.rawCode),
            ["echo hi"]
        )
        XCTAssertEqual(
            CoordinatorChatMarkdownFence.parseOpening("10. > ```sh")?.containers,
            [.indent(4), .quote]
        )
    }

    func testFencedSourcesIgnoresDocumentLevelIndentedCodeLookingLikeFence() {
        let markdown = "Example:\n\n    ```sh\n    echo hi\n    ```"
        XCTAssertTrue(CoordinatorChatMarkdownSegments.fencedSources(in: markdown).isEmpty)

        let overIndentedInList = "- item\n      ```sh\n      echo hi\n      ```"
        XCTAssertTrue(CoordinatorChatMarkdownSegments.fencedSources(in: overIndentedInList).isEmpty)
    }

    func testFencedSourcesClosesImplicitlyWhenContainerEnds() {
        let quoteImplicitClose = "> ```sh\n> cmd\nplain prose..."
        let quoteSources = CoordinatorChatMarkdownSegments.fencedSources(in: quoteImplicitClose)
        XCTAssertEqual(quoteSources, [
            CoordinatorChatFencedSource(rawCode: "cmd", openingLine: 1, closingLine: 2),
        ])

        let quoteBlankLineBreak = "> ```sh\n> cmd\n\n> next"
        XCTAssertEqual(
            CoordinatorChatMarkdownSegments.fencedSources(in: quoteBlankLineBreak),
            [CoordinatorChatFencedSource(rawCode: "cmd", openingLine: 1, closingLine: 2)]
        )

        let listImplicitClose = "- item\n  ```sh\n  cmd\nplain prose..."
        XCTAssertEqual(
            CoordinatorChatMarkdownSegments.fencedSources(in: listImplicitClose),
            [CoordinatorChatFencedSource(rawCode: "cmd", openingLine: 2, closingLine: 3)]
        )

        let listMarkerImplicitClose = "- ```sh\n  cmd\nplain prose..."
        XCTAssertEqual(
            CoordinatorChatMarkdownSegments.fencedSources(in: listMarkerImplicitClose),
            [CoordinatorChatFencedSource(rawCode: "cmd", openingLine: 1, closingLine: 2)]
        )

        let listWithBlankLineStaysOpen = "- item\n  ```sh\n  one\n\n  two\n  ```"
        XCTAssertEqual(
            CoordinatorChatMarkdownSegments.fencedSources(in: listWithBlankLineStaysOpen).map(\.rawCode),
            ["one\n\ntwo"]
        )

        let quoteThenTopLevelFence = "> ```sh\n> first\n```sh\nsecond\n```"
        XCTAssertEqual(
            CoordinatorChatMarkdownSegments.fencedSources(in: quoteThenTopLevelFence),
            [
                CoordinatorChatFencedSource(rawCode: "first", openingLine: 1, closingLine: 2),
                CoordinatorChatFencedSource(rawCode: "second", openingLine: 3, closingLine: 5),
            ]
        )
    }

    @MainActor
    func testIndentedFenceSyntaxDoesNotBindCopyButtonAndImplicitQuoteCloseCopiesOnlyCode() {
        let pasteboard = NSPasteboard.withUniqueName()
        defer { pasteboard.releaseGlobally() }

        let indentedFence = "Example:\n\n    ```sh\n    echo hi\n    ```"
        let hostedIndented = hostedMarkdown(indentedFence, pasteboard: pasteboard)
        XCTAssertTrue(
            findCopyButtons(in: hostedIndented.hosting).isEmpty,
            dumpViewTree(hostedIndented.hosting)
        )
        hostedIndented.window.orderOut(nil)

        let implicitQuote = "> ```sh\n> cmd\nplain prose..."
        let hostedQuote = hostedMarkdown(implicitQuote, pasteboard: pasteboard)
        let quoteButtons = findCopyButtons(in: hostedQuote.hosting)
        XCTAssertEqual(quoteButtons.count, 1, dumpViewTree(hostedQuote.hosting))
        clickCopy(quoteButtons[0])
        XCTAssertEqual(pasteboard.string(forType: .string), "cmd")
        hostedQuote.window.orderOut(nil)
    }

    func testQuotedAndPaddedListFenceSources() {
        let examples: [(String, String)] = [
            ("> - item\n>   ```sh\n>   cmd\n> prose", "cmd"),
            ("-    item\n      ```sh\n      cmd\n      ```", "cmd"),
            ("10.    item\n        ```sh\n        cmd\n        ```", "cmd"),
            ("-\titem\n    ```sh\n    cmd\n    ```", "cmd"),
            ("- Run this:\nthen check.\n\n    ```sh\n    make\n    ```", "make"),
            ("-    item\n     ```sh\n     cmd\n  after", "cmd"),
            ("- item\n\n> ```sh\n> cmd\n> ```", "cmd"),
            ("- item\n> ```sh\n> cmd\n> ```", "cmd"),
            ("- item\n  > ```sh\n  > cmd\n  > ```", "cmd"),
            ("> - item\n>\n> > ```sh\n> > cmd\n> > ```", "cmd"),
            ("> - Run this:\nthen check.\n>\n>     ```sh\n>     make\n>     ```", "make"),
        ]
        for (markdown, expected) in examples {
            XCTAssertEqual(
                CoordinatorChatMarkdownSegments.fencedSources(in: markdown).map(\.rawCode),
                [expected], markdown
            )
        }
        XCTAssertTrue(CoordinatorChatMarkdownSegments.fencedSources(
            in: ">     ```sh\n>     echo hi\n>     ```"
        ).isEmpty)
        for rule in ["***", "---"] {
            XCTAssertTrue(CoordinatorChatMarkdownSegments.fencedSources(
                in: "- item\n\(rule)\n\n    ```sh\n    echo hi\n    ```"
            ).isEmpty, rule)
        }
    }

    @MainActor
    func testQuotedAndPaddedListCopyButtons() {
        let pasteboard = NSPasteboard.withUniqueName()
        defer { pasteboard.releaseGlobally() }
        let examples: [(String, String?)] = [
            ("> - item\n>   ```sh\n>   cmd\n> prose", "cmd"),
            (">     ```sh\n>     echo hi\n>     ```", nil),
            ("- item\n***\n\n    ```sh\n    echo hi\n    ```", nil),
            ("-    item\n      ```sh\n      cmd\n      ```", "cmd"),
            ("10.    item\n        ```sh\n        cmd\n        ```", "cmd"),
            ("-\titem\n    ```sh\n    cmd\n    ```", "cmd"),
            ("- Run this:\nthen check.\n\n    ```sh\n    make\n    ```", "make"),
            ("-    item\n     ```sh\n     cmd\n  after", "cmd"),
            ("- item\n\n> ```sh\n> cmd\n> ```", "cmd"),
            ("- item\n> ```sh\n> cmd\n> ```", "cmd"),
            ("- item\n  > ```sh\n  > cmd\n  > ```", "cmd"),
            ("> - item\n>\n> > ```sh\n> > cmd\n> > ```", "cmd"),
            ("> - Run this:\nthen check.\n>\n>     ```sh\n>     make\n>     ```", "make"),
        ]
        for (markdown, expected) in examples {
            let hosted = hostedMarkdown(markdown, pasteboard: pasteboard)
            defer { hosted.window.orderOut(nil) }
            let buttons = findCopyButtons(in: hosted.hosting)
            XCTAssertEqual(buttons.count, expected == nil ? 0 : 1, markdown)
            if let expected, let button = buttons.first {
                clickCopy(button)
                XCTAssertEqual(pasteboard.string(forType: .string), expected, markdown)
            }
        }
    }

    func testQuoteThenListFenceExtractsPayload() {
        let markdown = "> - ```sh\n>   echo nested\n>   ```"
        XCTAssertEqual(
            CoordinatorChatMarkdownSegments.fencedSources(in: markdown).map(\.rawCode),
            ["echo nested"]
        )
    }

    func testSpacedThematicBreakDoesNotOpenListItemForIndentedFence() {
        for rule in ["* * *", "- - -"] {
            let markdown = "\(rule)\n\n    ```sh\n    echo hi\n    ```"
            XCTAssertTrue(
                CoordinatorChatMarkdownSegments.fencedSources(in: markdown).isEmpty,
                "markdown: \(markdown)"
            )
        }
    }

    func testHashNumberLineIsParagraphContinuationNotHeading() {
        let markdown = "- Run this:\n#123 tracks this\n\n    ```sh\n    echo hi\n    ```"
        XCTAssertEqual(
            CoordinatorChatMarkdownSegments.fencedSources(in: markdown).map(\.rawCode),
            ["echo hi"]
        )
    }

    func testReferenceCollectorStopsBeforeFollowingProse() {
        let markdown = """
        See [guide][setup].

        ```sh
        echo hi
        ```

        [setup]: https://example.com/setup
        Run this next.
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
        let definitions = CoordinatorChatMarkdownSegments.linkReferenceDefinitions(in: markdown)
        XCTAssertTrue(definitions.contains("https://example.com/setup"))
        XCTAssertFalse(definitions.contains("Run this next."))
        let prepended = CoordinatorChatMarkdownSegments.proseByInsertingReferenceDefinitions(
            lead,
            definitions: definitions
        )
        XCTAssertFalse(prepended.contains("Run this next."))
        XCTAssertEqual(tail.components(separatedBy: "Run this next.").count - 1, 1)
        let combined = prepended + tail
        XCTAssertEqual(combined.components(separatedBy: "Run this next.").count - 1, 1)
    }

    func testLogStyleBracketLineIsNotCollectedAsReferenceDefinition() {
        let markdown = """
        Intro.

        ```sh
        echo hi
        ```

        [ERROR]: build failed on step 3
        Retrying now.
        """
        let definitions = CoordinatorChatMarkdownSegments.linkReferenceDefinitions(in: markdown)
        XCTAssertFalse(definitions.contains("[ERROR]"))
        XCTAssertFalse(definitions.contains("build failed"))
        let segments = CoordinatorChatMarkdownSegments.split(markdown)
        guard case .markdown(let lead) = segments.first else {
            XCTFail("Expected a leading markdown segment, got \(segments)")
            return
        }
        let prepended = CoordinatorChatMarkdownSegments.proseByInsertingReferenceDefinitions(
            lead,
            definitions: definitions
        )
        XCTAssertFalse(prepended.contains("[ERROR]: build failed"))
        XCTAssertFalse(prepended.contains("Retrying now."))
    }

    func testThanksAfterDefinitionIsNotPrependedOntoOtherSegments() {
        let markdown = """
        See [a][a].

        ```sh
        echo hi
        ```

        [a]: https://a.com
        Thanks.
        """
        let segments = CoordinatorChatMarkdownSegments.split(markdown)
        guard segments.count == 3,
              case .markdown(let lead) = segments[0],
              case .markdown(let tail) = segments[2]
        else {
            XCTFail("Expected [.markdown, .codeBlock, .markdown], got \(segments)")
            return
        }
        let definitions = CoordinatorChatMarkdownSegments.linkReferenceDefinitions(in: markdown)
        XCTAssertTrue(definitions.contains("https://a.com"))
        XCTAssertFalse(definitions.contains("Thanks."))
        let prepended = CoordinatorChatMarkdownSegments.proseByInsertingReferenceDefinitions(
            lead,
            definitions: definitions
        )
        XCTAssertFalse(prepended.contains("Thanks."))
        XCTAssertEqual(tail.components(separatedBy: "Thanks.").count - 1, 1)
        let combined = prepended + tail
        XCTAssertEqual(combined.components(separatedBy: "Thanks.").count - 1, 1)
    }

    @MainActor
    func testCopyButtonsPasteExactTextForSameLanguageAndIndentedNeighbor() {
        let pasteboard = NSPasteboard.withUniqueName()
        defer { pasteboard.releaseGlobally() }
        let markdown = "    echo first\n\n> ```sh\n> echo second\n> ```"
        let hosted = hostedMarkdown(markdown, pasteboard: pasteboard)
        let buttons = findCopyButtons(in: hosted.hosting)
        XCTAssertEqual(buttons.count, 1, dumpViewTree(hosted.hosting))
        clickCopy(buttons[0])
        XCTAssertEqual(pasteboard.string(forType: .string), "echo second")
        hosted.window.orderOut(nil)

        let twoFences = """
        - ```sh
          echo one
          ```
        - Then:
          ```sh
          echo two
          ```
        """
        let hostedTwo = hostedMarkdown(twoFences, pasteboard: pasteboard)
        let twoButtons = findCopyButtons(in: hostedTwo.hosting)
        XCTAssertEqual(twoButtons.count, 2, dumpViewTree(hostedTwo.hosting))
        let copied = twoButtons.map { button -> String in
            pasteboard.clearContents()
            clickCopy(button)
            return pasteboard.string(forType: .string) ?? ""
        }
        XCTAssertEqual(Set(copied), Set(["echo one", "echo two"]))
        hostedTwo.window.orderOut(nil)

        let languageless = "```\necho a\n```\n\n```\necho b\n```"
        let hostedBare = hostedMarkdown(languageless, pasteboard: pasteboard)
        let bareButtons = findCopyButtons(in: hostedBare.hosting)
        XCTAssertEqual(bareButtons.count, 2, dumpViewTree(hostedBare.hosting))
        let bareCopied = bareButtons.map { button -> String in
            pasteboard.clearContents()
            clickCopy(button)
            return pasteboard.string(forType: .string) ?? ""
        }
        XCTAssertEqual(Set(bareCopied), Set(["echo a", "echo b"]))
        hostedBare.window.orderOut(nil)
    }

    @MainActor
    func testCopyButtonsPasteExactTextForNewlineDistinctQuotedFences() {
        let markdown = "> ```sh\n> echo hi\n> ```\n>\n> ```sh\n> echo hi\n>\n> ```"
        let pasteboard = NSPasteboard.withUniqueName()
        defer { pasteboard.releaseGlobally() }
        let hosted = hostedMarkdown(markdown, pasteboard: pasteboard)
        let buttons = findCopyButtons(in: hosted.hosting)
        XCTAssertEqual(buttons.count, 2, dumpViewTree(hosted.hosting))
        let copied = buttons.map { button -> String in
            pasteboard.clearContents()
            clickCopy(button)
            return pasteboard.string(forType: .string) ?? ""
        }
        XCTAssertEqual(copied, ["echo hi", "echo hi\n"])
        hosted.window.orderOut(nil)
    }

    @MainActor
    func testCopyButtonsPasteExactTextForListThenQuoteAndQuoteThenList() {
        let pasteboard = NSPasteboard.withUniqueName()
        defer { pasteboard.releaseGlobally() }

        let listThenQuote = "10. > ```sh\n    > echo hi\n    > ```"
        let hostedListQuote = hostedMarkdown(listThenQuote, pasteboard: pasteboard)
        let listQuoteButtons = findCopyButtons(in: hostedListQuote.hosting)
        XCTAssertEqual(listQuoteButtons.count, 1, dumpViewTree(hostedListQuote.hosting))
        clickCopy(listQuoteButtons[0])
        XCTAssertEqual(pasteboard.string(forType: .string), "echo hi")
        hostedListQuote.window.orderOut(nil)

        let quoteThenList = "> - ```sh\n>   echo nested\n>   ```"
        let hostedQuoteList = hostedMarkdown(quoteThenList, pasteboard: pasteboard)
        let quoteListButtons = findCopyButtons(in: hostedQuoteList.hosting)
        XCTAssertEqual(quoteListButtons.count, 1, dumpViewTree(hostedQuoteList.hosting))
        clickCopy(quoteListButtons[0])
        XCTAssertEqual(pasteboard.string(forType: .string), "echo nested")
        hostedQuoteList.window.orderOut(nil)
    }

    @MainActor
    func testNestedCRLFFenceCopyKeepsInternalCRLFAndTrailingBlankLine() {
        let expectedSource = "echo one\r\necho two\r\n"
        let markdown = ["> ```sh", "> echo one", "> echo two", "> ", "> ```"]
            .joined(separator: "\r\n")
        XCTAssertEqual(
            CoordinatorChatMarkdownSegments.fencedSources(in: markdown).map(\.rawCode),
            [expectedSource]
        )
        let pasteboard = NSPasteboard.withUniqueName()
        defer { pasteboard.releaseGlobally() }
        let hosted = hostedMarkdown(markdown, pasteboard: pasteboard)
        let buttons = findCopyButtons(in: hosted.hosting)
        XCTAssertEqual(buttons.count, 1, dumpViewTree(hosted.hosting))
        clickCopy(buttons[0])
        XCTAssertEqual(pasteboard.string(forType: .string), expectedSource)
        hosted.window.orderOut(nil)
    }

    @MainActor
    func testCopyButtonHiddenWhenNoSliceResolves() {
        let pasteboard = NSPasteboard.withUniqueName()
        defer { pasteboard.releaseGlobally() }
        pasteboard.setString("stale", forType: .string)
        let hosted = hostedMarkdown("    echo only indented\n", pasteboard: pasteboard)
        XCTAssertTrue(
            findCopyButtons(in: hosted.hosting).isEmpty,
            dumpViewTree(hosted.hosting)
        )
        XCTAssertEqual(pasteboard.string(forType: .string), "stale")
        hosted.window.orderOut(nil)
    }

    @MainActor
    func testStreamingNestedFenceCopyUsesLatestSource() {
        let pasteboard = NSPasteboard.withUniqueName()
        defer { pasteboard.releaseGlobally() }
        let holder = CoordinatorChatMarkdownHolder(markdown: "> ```sh\n> echo hi")
        let hosted = hostedHolder(holder, pasteboard: pasteboard)
        var buttons = findCopyButtons(in: hosted.hosting)
        XCTAssertEqual(buttons.count, 1, dumpViewTree(hosted.hosting))
        clickCopy(buttons[0])
        XCTAssertEqual(pasteboard.string(forType: .string), "echo hi")

        holder.markdown = "> ```sh\n> echo hi\n> echo there\n> ```"
        layout(hosted.hosting)
        buttons = findCopyButtons(in: hosted.hosting)
        XCTAssertEqual(buttons.count, 1, dumpViewTree(hosted.hosting))
        clickCopy(buttons[0])
        XCTAssertEqual(pasteboard.string(forType: .string), "echo hi\necho there")
        hosted.window.orderOut(nil)
    }

    @MainActor
    func testNestedFenceCopyButtonsMatchQuotesVarsHeredocTrailingSpacesAndNewlines() {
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
        let pasteboard = NSPasteboard.withUniqueName()
        defer { pasteboard.releaseGlobally() }
        let hosted = hostedMarkdown(quotedMarkdown, pasteboard: pasteboard)
        let buttons = findCopyButtons(in: hosted.hosting)
        XCTAssertEqual(buttons.count, 1, dumpViewTree(hosted.hosting))
        clickCopy(buttons[0])
        XCTAssertEqual(pasteboard.string(forType: .string), expectedSource)
        assertPlainStringPasteboard(pasteboard)
        hosted.window.orderOut(nil)
    }

    private func assertExactCopy(of expectedSource: String, in markdown: String) {
        let sources = CoordinatorChatMarkdownSegments.fencedSources(in: markdown)
        XCTAssertEqual(sources.count, 1, "markdown: \(markdown)")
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
        hostedView(
            row
                .frame(width: 420, height: 300, alignment: .topLeading)
                .background(Color(nsColor: .windowBackgroundColor))
        )
    }

    @MainActor
    private func hostedMarkdown(
        _ markdown: String,
        pasteboard: NSPasteboard
    ) -> (hosting: NSHostingView<some View>, window: NSWindow) {
        hostedView(markdownView(markdown, pasteboard: pasteboard))
    }

    @MainActor
    private func hostedHolder(
        _ holder: CoordinatorChatMarkdownHolder,
        pasteboard: NSPasteboard
    ) -> (hosting: NSHostingView<some View>, window: NSWindow) {
        hostedView(holderView(holder, pasteboard: pasteboard))
    }

    @MainActor
    private func markdownView(_ markdown: String, pasteboard: NSPasteboard) -> some View {
        CoordinatorChatMarkdownBlockView(markdown: markdown)
            .environment(\.codeBlockCopyPasteboardBox, CoordinatorChatCopyPasteboardBox(pasteboard))
            .frame(width: 420, height: 360, alignment: .topLeading)
            .background(Color(nsColor: .windowBackgroundColor))
    }

    @MainActor
    private func holderView(
        _ holder: CoordinatorChatMarkdownHolder,
        pasteboard: NSPasteboard
    ) -> some View {
        CoordinatorChatMarkdownHolderView(holder: holder, pasteboard: pasteboard)
            .frame(width: 420, height: 360, alignment: .topLeading)
            .background(Color(nsColor: .windowBackgroundColor))
    }

    @MainActor
    private func hostedView<V: View>(
        _ root: V
    ) -> (hosting: NSHostingView<some View>, window: NSWindow) {
        let hosting = NSHostingView(rootView: root)
        hosting.appearance = NSAppearance(named: .aqua)
        hosting.frame = NSRect(x: 0, y: 0, width: 420, height: 360)
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 420, height: 360),
            styleMask: [.titled],
            backing: .buffered,
            defer: false
        )
        window.contentView = hosting
        layout(hosting)
        return (hosting, window)
    }

    @MainActor
    private func layout(_ hosting: NSView) {
        for _ in 0..<8 {
            hosting.layoutSubtreeIfNeeded()
            RunLoop.current.run(until: Date().addingTimeInterval(0.05))
        }
        if let bitmap = hosting.bitmapImageRepForCachingDisplay(in: hosting.bounds) {
            hosting.cacheDisplay(in: hosting.bounds, to: bitmap)
        }
    }

    private func clickCopy(_ view: NSView) {
        if let button = view as? NSButton {
            button.performClick(nil)
            return
        }
        func walk(_ node: NSView) -> NSButton? {
            if let button = node as? NSButton { return button }
            for child in node.subviews {
                if let button = walk(child) { return button }
            }
            return nil
        }
        walk(view)?.performClick(nil)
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

@MainActor
final class CoordinatorChatMarkdownHolder: ObservableObject {
    @Published var markdown: String
    init(markdown: String) {
        self.markdown = markdown
    }
}

private struct CoordinatorChatMarkdownHolderView: View {
    @ObservedObject var holder: CoordinatorChatMarkdownHolder
    let pasteboard: NSPasteboard

    var body: some View {
        CoordinatorChatMarkdownBlockView(markdown: holder.markdown)
            .environment(\.codeBlockCopyPasteboardBox, CoordinatorChatCopyPasteboardBox(pasteboard))
    }
}
