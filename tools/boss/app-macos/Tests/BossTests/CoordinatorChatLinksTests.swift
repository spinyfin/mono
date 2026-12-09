import XCTest
@testable import Boss

final class CoordinatorChatLinksTests: XCTestCase {
    func testDetectsAndLinkifiesStandaloneTaskAndProjectIDs() {
        let bigTask = "T" + "412"
        let bigProject = "P" + "108"
        let input = "Reviewed P7, \(bigProject), and found T42 (\(bigTask)) ready. See also T1!"

        XCTAssertEqual(
            CoordinatorChatLinks.detectIDs(in: input),
            ["P7", bigProject, "T42", bigTask, "T1"]
        )

        let linked = CoordinatorChatLinks.linkify(input)
        XCTAssertEqual(
            linked,
            "Reviewed [P7](boss-work-item://reveal/P7), [\(bigProject)](boss-work-item://reveal/\(bigProject)), and found [T42](boss-work-item://reveal/T42) ([\(bigTask)](boss-work-item://reveal/\(bigTask))) ready. See also [T1](boss-work-item://reveal/T1)!"
        )
        // Idempotent when called on already-linkified markdown.
        XCTAssertEqual(CoordinatorChatLinks.linkify(linked), linked)
    }

    func testLinkifiesAroundMarkdownEmphasisAndTaskLists() {
        let input = """
        - [ ] **T42** depends on *P7*
        - [x] ~~T18~~ complete
        """
        XCTAssertEqual(CoordinatorChatLinks.detectIDs(in: input), ["T42", "P7", "T18"])
        let linked = CoordinatorChatLinks.linkify(input)
        XCTAssertTrue(linked.contains("- [ ] **[T42](boss-work-item://reveal/T42)** depends on *[P7](boss-work-item://reveal/P7)*"))
        XCTAssertTrue(linked.contains("- [x] ~~[T18](boss-work-item://reveal/T18)~~ complete"))
    }

    func testSkipsInvalidFormsAndIdentifierEmbeddedTokens() {
        let input = "Ignore T0, P0, T01, t42, p7, 2026-12-01T16:12:29Z, my_T42, T42_var, itemT42, T42x, and P7/sub."
        XCTAssertEqual(CoordinatorChatLinks.detectIDs(in: input), [])
        XCTAssertEqual(CoordinatorChatLinks.linkify(input), input)
    }

    func testLinkifiesProductQualifiedShortIDs() {
        let input = "See isse/T42 and flunge/P7, not P7/sub or isse/T0."
        XCTAssertEqual(CoordinatorChatLinks.detectIDs(in: input), ["isse/T42", "flunge/P7"])
        let linked = CoordinatorChatLinks.linkify(input)
        XCTAssertEqual(
            linked,
            "See [isse/T42](boss-work-item://reveal/isse/T42) and [flunge/P7](boss-work-item://reveal/flunge/P7), not P7/sub or isse/T0."
        )
        XCTAssertEqual(CoordinatorChatLinks.linkify(linked), linked)

        let numericSlugs = "Check 3d-tools/T42, 3d/P7, and 42/T9."
        XCTAssertEqual(CoordinatorChatLinks.detectIDs(in: numericSlugs), ["3d-tools/T42", "3d/P7", "42/T9"])
        XCTAssertEqual(
            CoordinatorChatLinks.linkify(numericSlugs),
            "Check [3d-tools/T42](boss-work-item://reveal/3d-tools/T42), [3d/P7](boss-work-item://reveal/3d/P7), and [42/T9](boss-work-item://reveal/42/T9)."
        )

        let filePaths = "Ignore designs/T12.md, docs/P7.txt, a/b/T42, a/b-c/T42, /dir/T42, and v1.0-tools/T42."
        XCTAssertEqual(CoordinatorChatLinks.detectIDs(in: filePaths), [])
        XCTAssertEqual(CoordinatorChatLinks.linkify(filePaths), filePaths)
    }

    func testSkipsInlineCodeSpansAndFencedCodeBlocks() {
        let input = """
        Outside T12.
        Inline `boss task show T42` and double-tick ``code `T18` end``.

        ```swift
        let task = "T99"
        let project = "P12"
        ```

        ~~~text
        T55 inside tilde fence
        ~~~

        - Nested fenced block inside a list:
            ```sh
            boss work show T77
            ```

        > ```
        > T88 inside blockquote fence
        > ```

        Back outside P7.
        """
        XCTAssertEqual(CoordinatorChatLinks.detectIDs(in: input), ["T12", "P7"])
        let linked = CoordinatorChatLinks.linkify(input)
        XCTAssertTrue(linked.contains("Outside [T12](boss-work-item://reveal/T12)."))
        XCTAssertTrue(linked.contains("Inline `boss task show T42` and double-tick ``code `T18` end``."))
        XCTAssertTrue(linked.contains(#"let task = "T99""#))
        XCTAssertTrue(linked.contains("T55 inside tilde fence"))
        XCTAssertTrue(linked.contains("boss work show T77"))
        XCTAssertTrue(linked.contains("T88 inside blockquote fence"))
        XCTAssertTrue(linked.contains("Back outside [P7](boss-work-item://reveal/P7)."))
    }

    func testSkipsIndentedCodeBlocks() {
        let input = "Intro T1.\n\n    let a = \"T2\"\n\n\tP3 after tab and blank\n\nAfter T4.\n\n- item T5\n\n    continuation T6\nwrapped T7"
        XCTAssertEqual(CoordinatorChatLinks.detectIDs(in: input), ["T1", "T4", "T5", "T6", "T7"])
        let linked = CoordinatorChatLinks.linkify(input)
        XCTAssertTrue(linked.contains("    let a = \"T2\"\n"))
        XCTAssertTrue(linked.contains("\tP3 after tab and blank"))
        XCTAssertTrue(linked.contains("After [T4](boss-work-item://reveal/T4)."))
        XCTAssertTrue(linked.contains("continuation [T6](boss-work-item://reveal/T6)"))
        // A paragraph continuation indented four spaces is not code.
        XCTAssertEqual(CoordinatorChatLinks.detectIDs(in: "text\n    T8 continues"), ["T8"])
    }

    func testSkipsIndentedCodeBlocksAfterHeadingFenceAndThematicBreak() {
        let heading = "# Status\n    boss task show T42\nAfter T1."
        XCTAssertEqual(CoordinatorChatLinks.detectIDs(in: heading), ["T1"])
        let headingLinked = CoordinatorChatLinks.linkify(heading)
        XCTAssertTrue(headingLinked.contains("    boss task show T42"))
        XCTAssertFalse(headingLinked.contains("[T42]"))
        XCTAssertTrue(headingLinked.contains("[T1](boss-work-item://reveal/T1)"))

        let afterFence = "```\ncode\n```\n    let x = T42\nAfter T1."
        XCTAssertEqual(CoordinatorChatLinks.detectIDs(in: afterFence), ["T1"])
        let fenceLinked = CoordinatorChatLinks.linkify(afterFence)
        XCTAssertTrue(fenceLinked.contains("    let x = T42"))
        XCTAssertFalse(fenceLinked.contains("[T42]"))

        let afterBreak = "***\n    P7 secret\nAfter T1."
        XCTAssertEqual(CoordinatorChatLinks.detectIDs(in: afterBreak), ["T1"])
        let breakLinked = CoordinatorChatLinks.linkify(afterBreak)
        XCTAssertTrue(breakLinked.contains("    P7 secret"))
        XCTAssertFalse(breakLinked.contains("[P7]"))
    }

    func testSkipsExistingLinksImagesReferenceDefsAutolinksBareURLsAndEscapes() {
        let input = """
        Existing [T10](https://example.com/T10), ref [T11][ref-1], image ![P3](https://example.com/P3.png),
        autolink <https://example.com/T12>, html <span data-id="T13">ok</span>,
        bare https://example.com/issues/T14 and HTTPS://example.com/P15 and boss-work-item://reveal/T16,
        escaped \\T17, and live T42.

        [ref-1]: https://example.com/T19
        """
        XCTAssertEqual(CoordinatorChatLinks.detectIDs(in: input), ["T42"])
        let linked = CoordinatorChatLinks.linkify(input)
        XCTAssertTrue(linked.contains("[T10](https://example.com/T10)"))
        XCTAssertTrue(linked.contains("[T11][ref-1]"))
        XCTAssertTrue(linked.contains("![P3](https://example.com/P3.png)"))
        XCTAssertTrue(linked.contains("<https://example.com/T12>"))
        XCTAssertTrue(linked.contains(#"<span data-id="T13">"#))
        XCTAssertTrue(linked.contains("https://example.com/issues/T14"))
        XCTAssertTrue(linked.contains("HTTPS://example.com/P15"))
        XCTAssertTrue(linked.contains("boss-work-item://reveal/T16"))
        XCTAssertTrue(linked.contains("\\T17"))
        XCTAssertTrue(linked.contains("[ref-1]: https://example.com/T19"))
        XCTAssertTrue(linked.contains("and live [T42](boss-work-item://reveal/T42)."))
    }

    func testURLRoundTripAndValidation() throws {
        let url = try XCTUnwrap(CoordinatorChatLinks.url(forWorkItemID: "T42"))
        XCTAssertEqual(url.absoluteString, "boss-work-item://reveal/T42")
        XCTAssertEqual(CoordinatorChatLinks.workItemID(from: url), "T42")

        let projectURL = try XCTUnwrap(CoordinatorChatLinks.url(forWorkItemID: "P7"))
        XCTAssertEqual(CoordinatorChatLinks.workItemID(from: projectURL), "P7")

        let qualified = try XCTUnwrap(CoordinatorChatLinks.url(forWorkItemID: "isse/T42"))
        XCTAssertEqual(qualified.absoluteString, "boss-work-item://reveal/isse/T42")
        XCTAssertEqual(CoordinatorChatLinks.workItemID(from: qualified), "isse/T42")

        let numericSlug = try XCTUnwrap(CoordinatorChatLinks.url(forWorkItemID: "3d/P7"))
        XCTAssertEqual(numericSlug.absoluteString, "boss-work-item://reveal/3d/P7")
        XCTAssertEqual(CoordinatorChatLinks.workItemID(from: numericSlug), "3d/P7")

        let numericHyphenSlug = try XCTUnwrap(CoordinatorChatLinks.url(forWorkItemID: "3d-tools/T42"))
        XCTAssertEqual(numericHyphenSlug.absoluteString, "boss-work-item://reveal/3d-tools/T42")
        XCTAssertEqual(CoordinatorChatLinks.workItemID(from: numericHyphenSlug), "3d-tools/T42")

        XCTAssertNil(CoordinatorChatLinks.url(forWorkItemID: "-tools/T42"))
        XCTAssertNil(CoordinatorChatLinks.url(forWorkItemID: "tools-/T42"))

        XCTAssertNil(CoordinatorChatLinks.url(forWorkItemID: "T0"))
        XCTAssertNil(CoordinatorChatLinks.url(forWorkItemID: "t42"))
        XCTAssertNil(CoordinatorChatLinks.url(forWorkItemID: "X42"))
        XCTAssertNil(CoordinatorChatLinks.workItemID(from: try XCTUnwrap(URL(string: "https://example.com/T42"))))
        XCTAssertNil(CoordinatorChatLinks.workItemID(from: try XCTUnwrap(URL(string: "boss-work-item://other/T42"))))
        XCTAssertNil(CoordinatorChatLinks.workItemID(from: try XCTUnwrap(URL(string: "boss-work-item://reveal/T0"))))
    }

    func testSharedFenceHelperAgreesOnOpeningAndClosingMarkers() {
        let backtick = CoordinatorChatMarkdownFence.opening("```swift")
        XCTAssertEqual(backtick?.char, "`")
        XCTAssertEqual(backtick?.length, 3)
        XCTAssertTrue(CoordinatorChatMarkdownFence.isClosing("```", char: "`", minLength: 3))
        XCTAssertTrue(CoordinatorChatMarkdownFence.isClosing("````", char: "`", minLength: 3))
        XCTAssertFalse(CoordinatorChatMarkdownFence.isClosing("``", char: "`", minLength: 3))

        let tilde = CoordinatorChatMarkdownFence.opening("~~~~text")
        XCTAssertEqual(tilde?.char, "~")
        XCTAssertEqual(tilde?.length, 4)
        XCTAssertTrue(CoordinatorChatMarkdownFence.isClosing("~~~~", char: "~", minLength: 4))
        XCTAssertFalse(CoordinatorChatMarkdownFence.isClosing("~~~", char: "~", minLength: 4))

        let quoted = CoordinatorChatMarkdownFence.opening(">   ```")
        XCTAssertEqual(quoted?.char, "`")
        XCTAssertEqual(quoted?.length, 3)
        XCTAssertTrue(CoordinatorChatMarkdownFence.isClosing("    ```", char: "`", minLength: 3))

        XCTAssertNil(CoordinatorChatMarkdownFence.opening("``swift"))
        XCTAssertNil(CoordinatorChatMarkdownFence.opening("```info `nested`"))
        XCTAssertNotNil(CoordinatorChatMarkdownFence.opening("~~~info `ok`"))
        XCTAssertEqual(
            String(CoordinatorChatMarkdownFence.stripBlockPrefix("> \t```")),
            "```"
        )
        XCTAssertEqual(CoordinatorChatMarkdownFence.opening("- ```sh")?.char, "`")
        XCTAssertEqual(CoordinatorChatMarkdownFence.opening("1. ```sh")?.char, "`")
        XCTAssertEqual(CoordinatorChatMarkdownFence.parseOpening("- ```sh")?.containers, [.indent(2)])
        XCTAssertEqual(CoordinatorChatMarkdownFence.parseOpening("1. ```sh")?.containers, [.indent(3)])
        XCTAssertEqual(CoordinatorChatMarkdownFence.parseOpening("    ```sh")?.containers, [.indent(4)])
        XCTAssertEqual(CoordinatorChatMarkdownFence.parseOpening("    - ```sh")?.containers, [.indent(6)])

        XCTAssertEqual(CoordinatorChatMarkdownFence.listMarkerWidth("- item"), 2)
        XCTAssertEqual(CoordinatorChatMarkdownFence.listMarkerWidth("10. item"), 4)
        XCTAssertNil(CoordinatorChatMarkdownFence.listMarkerWidth("plain"))
        XCTAssertTrue(CoordinatorChatMarkdownFence.startsListItem("  * bullet"))
        XCTAssertFalse(CoordinatorChatMarkdownFence.startsListItem("not a list"))
        XCTAssertTrue(CoordinatorChatMarkdownFence.isLinkReferenceDefinition("   [ref]: https://example.com"))
        XCTAssertFalse(CoordinatorChatMarkdownFence.isLinkReferenceDefinition("    [ref]: https://example.com"))
    }
}
