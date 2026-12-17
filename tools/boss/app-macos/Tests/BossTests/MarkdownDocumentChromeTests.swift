import AppKit
import SwiftUI
import XCTest

@testable import Boss

/// Covers the reconciled markdown chrome that File ▸ Open, the kanban
/// "Read full description", the async design-doc viewer, and the Designs-tab
/// reader all render through, plus the collapsed-by-default comment rail's
/// expand-reachability rule.
///
/// These are the chrome's only guardrails: no test instantiates the individual
/// viewers with color/background assertions, so the hosting tests below are the
/// canary that the merged view still builds and lays out, and the unit tests pin
/// the one piece of branch logic (does the collapsed rail always let you reach
/// resolved comments?).
@MainActor
final class MarkdownDocumentChromeTests: XCTestCase {
    private static let representative = """
    # Incident review

    Some intro paragraph with **bold**, *italic*, `inline code`, and a
    [link](https://example.com) for the document treatment.

    ## Context

    This heading carries the document rule that separates the following prose.

    ### Findings

    #### Evidence

    ##### Supporting detail

    ###### Footnote

    ```swift
    struct Greeter {
        let name: String
    }
    ```

    | Observed at | Build ID | Outcome |
    | ----------- | -------- | ------- |
    | 2026-08-18 15:42:00 | run-abc123 | completed |

    > This callout preserves a warning-colored rail and a readable body.

    - top level
      - nested one
    - another top

    1. first ordered item
    2. second ordered item

    ---
    """

    // MARK: - Editorial opt-in

    /// The editorial treatment is opt-in. The environment default must stay
    /// false so transcript bubbles, comment cards, release notes, and the
    /// find bar keep compact system-font markdown unless a caller sets the
    /// key (only the document-column chunk ForEach does).
    func testEditorialStyleDefaultsOff() {
        XCTAssertFalse(EnvironmentValues().markdownEditorialStyle)
    }

    /// Hosting the column exercises its actual appearance refresh path.
    func testAppearHighlightNudgeOnlyForUnpreparedDocuments() {
        let source = "# Heading\n\nBody."
        let prepared = PreparedMarkdownDocument.prepare(
            source: source, collapsedHeadings: [], baseURL: nil, automaticBriefFolding: true
        )
        for usePrepared in [false, true] {
            let probe = MarkdownChunkAppearProbe()
            let view = MarkdownDocumentChrome(
                title: "Brief", source: source, commentsEnabled: false,
                preparedDocument: usePrepared ? prepared : nil
            ).environment(\.markdownChunkAppearProbe, probe)
            let hosting = NSHostingView(rootView: view)
            hosting.frame = NSRect(x: 0, y: 0, width: 760, height: 400)
            let window = NSWindow(contentRect: hosting.frame, styleMask: [], backing: .buffered, defer: false)
            window.contentView = hosting
            hosting.layoutSubtreeIfNeeded()
            let deadline = Date().addingTimeInterval(2)
            while probe.columnAppearGenerations.isEmpty, Date() < deadline {
                RunLoop.current.run(until: Date().addingTimeInterval(0.01))
            }
            XCTAssertEqual(probe.columnAppearGenerations, [usePrepared ? 0 : 1])
            window.contentView = nil
        }
    }

    func testEditorialTypographyAndCollapsedHeadingMetrics() {
        XCTAssertEqual(
            MarkdownEditorialMetrics.headingScales[0], 3.08, accuracy: 0.0001)
        XCTAssertEqual(
            MarkdownEditorialMetrics.codeBlockScale, 0.9184, accuracy: 0.0001)
        XCTAssertEqual(MarkdownEditorialMetrics.compactHeadingSpacing.top, 16)
        XCTAssertEqual(MarkdownEditorialMetrics.compactHeadingSpacing.bottom, 8)
        XCTAssertEqual(BossHeadingStyle.bodyPointSize * BossHeadingStyle.compactFontScales[1], 22, accuracy: 0.0001)
        XCTAssertEqual(BossHeadingStyle.bodyPointSize * MarkdownEditorialMetrics.headingScales[1], 24.752, accuracy: 0.0001)
        XCTAssertGreaterThan(MarkdownEditorialMetrics.headingScales[1], BossHeadingStyle.compactFontScales[1])
        XCTAssertEqual(MarkdownEditorialMetrics.editorialH2Spacing.top, 3)
        XCTAssertEqual(MarkdownEditorialMetrics.editorialH2Spacing.bottom, 0.75)
    }

    // MARK: - Document measure selection

    /// A wide table gets the extra document width; the delimiter row (e.g.
    /// `| -------- | -------- |`) is what's detected, not a bare `|`, which
    /// also shows up in prose and inline code without forming a table.
    func testMeasureWidensForDocumentsContainingATable() {
        XCTAssertEqual(
            MarkdownDocumentMeasure.forSource(Self.representative),
            MarkdownDocumentMeasure.wide)
        XCTAssertTrue(MarkdownDocumentMeasure.containsTable(Self.representative))
    }

    /// Prose-only documents keep today's centered reading column.
    func testMeasureStaysReadableForProseOnlyDocuments() {
        let prose = """
        # Title

        A paragraph with **bold** text and a | pipe | that is not a table.

        - a list item
        - another item

        > a blockquote
        """
        XCTAssertEqual(MarkdownDocumentMeasure.forSource(prose), MarkdownDocumentMeasure.readable)
        XCTAssertFalse(MarkdownDocumentMeasure.containsTable(prose))
    }

    /// A thematic break (`---`) alone must not be mistaken for a one-column
    /// table delimiter row.
    func testThematicBreakAloneIsNotATable() {
        let prose = """
        Some prose.

        ---

        More prose.
        """
        XCTAssertFalse(MarkdownDocumentMeasure.containsTable(prose))
    }

    /// GFM only requires one-or-more dashes per cell, not the three this
    /// detector used to require — `|-|-|` is common generator output and is
    /// a real table.
    func testMinimalSingleDashDelimiterRowIsATable() {
        let doc = """
        | A | B |
        |-|-|
        | one | two |
        """
        XCTAssertTrue(MarkdownDocumentMeasure.containsTable(doc))
    }

    /// A legal single-column GFM table must be detected too.
    func testSingleColumnTableIsATable() {
        let doc = """
        | A |
        | --- |
        | one |
        """
        XCTAssertTrue(MarkdownDocumentMeasure.containsTable(doc))
    }

    /// Table syntax shown as an example inside a fenced code block (common
    /// in this repo's own docs) must not widen a prose-only document.
    func testTableSyntaxInsideFencedCodeBlockIsNotATable() {
        let doc = """
        Some prose describing table syntax:

        ```
        | A | B |
        |---|---|
        | one | two |
        ```

        More prose.
        """
        XCTAssertFalse(MarkdownDocumentMeasure.containsTable(doc))
    }

    // MARK: - Collapsed rail expand-reachability rule

    /// An engine-backed doc must always offer the expand button, even at zero
    /// listed comments: its comments may all be resolved (and thus filtered out
    /// of the count) yet still be reachable only by expanding to the "Show
    /// resolved" toggle. This is the trap the collapse-by-default change had to
    /// avoid.
    func testEngineBackedRailAlwaysOffersExpand() {
        XCTAssertTrue(
            CollapsedCommentRail.shouldOfferExpand(commentCount: 0, isEngineBacked: true))
        XCTAssertTrue(
            CollapsedCommentRail.shouldOfferExpand(commentCount: 3, isEngineBacked: true))
    }

    /// An in-memory (artifact-less) doc has no resolved comments to hide, so the
    /// expand button appears only once there is at least one comment to reveal.
    func testInMemoryRailOffersExpandOnlyWithComments() {
        XCTAssertFalse(
            CollapsedCommentRail.shouldOfferExpand(commentCount: 0, isEngineBacked: false))
        XCTAssertTrue(
            CollapsedCommentRail.shouldOfferExpand(commentCount: 1, isEngineBacked: false))
    }

    // MARK: - Hosting

    func testStringBackedChromeRenders() {
        let view = MarkdownDocumentChrome(title: "Read full description", source: Self.representative)
        let hosting = NSHostingView(rootView: view)
        hosting.frame = NSRect(x: 0, y: 0, width: 760, height: 640)
        hosting.layoutSubtreeIfNeeded()
        XCTAssertGreaterThan(hosting.fittingSize.height, 0)
        XCTAssertGreaterThan(hosting.fittingSize.width, 0)
    }

    func testDiskStyleChromeWithRichHeaderRenders() {
        let view = MarkdownDocumentChrome(
            title: "Design doc",
            repoLabel: "spinyfin/mono",
            subtitle: "/workspaces/mono/docs/design.md",
            webURL: "https://github.com/spinyfin/mono/blob/main/docs/design.md",
            source: Self.representative,
            baseURL: URL(fileURLWithPath: "/workspaces/mono/docs/")
        )
        let hosting = NSHostingView(rootView: view)
        hosting.frame = NSRect(x: 0, y: 0, width: 880, height: 700)
        hosting.layoutSubtreeIfNeeded()
        XCTAssertGreaterThan(hosting.fittingSize.height, 0)
    }

    func testErrorStateRenders() {
        let view = MarkdownDocumentChrome(
            title: "Broken",
            webURL: "https://github.com/spinyfin/mono/blob/main/docs/design.md",
            source: "",
            loadError: "Failed to read /nope.md: no such file"
        )
        let hosting = NSHostingView(rootView: view)
        hosting.frame = NSRect(x: 0, y: 0, width: 760, height: 640)
        hosting.layoutSubtreeIfNeeded()
        XCTAssertGreaterThanOrEqual(hosting.fittingSize.height, 0)
    }

    func testCommentsDisabledChromeRenders() {
        let view = MarkdownDocumentChrome(
            title: "Designs tab doc",
            subtitle: "docs/x.md @ abc1234",
            source: Self.representative,
            commentsEnabled: false
        )
        let hosting = NSHostingView(rootView: view)
        hosting.frame = NSRect(x: 0, y: 0, width: 760, height: 640)
        hosting.layoutSubtreeIfNeeded()
        XCTAssertGreaterThan(hosting.fittingSize.height, 0)
    }

    func testCollapsedRailRenders() {
        let view = CollapsedCommentRail(
            commentCount: 2,
            isEngineBacked: true,
            onExpand: {},
            onAddComment: {}
        )
        let hosting = NSHostingView(rootView: view)
        hosting.frame = NSRect(x: 0, y: 0, width: 36, height: 600)
        hosting.layoutSubtreeIfNeeded()
        XCTAssertGreaterThan(hosting.fittingSize.height, 0)
    }

    func testCollapsedRailAddDisablesWhenReadOnly() {
        XCTAssertTrue(CollapsedCommentRail.addCommentDisabled(readOnly: true))
        XCTAssertFalse(CollapsedCommentRail.addCommentDisabled(readOnly: false))
        let view = CollapsedCommentRail(
            commentCount: 0,
            isEngineBacked: true,
            onExpand: {},
            onAddComment: {}
        )
        .environment(\.commentsReadOnly, true)
        let hosting = NSHostingView(rootView: view)
        hosting.frame = NSRect(x: 0, y: 0, width: 36, height: 600)
        hosting.layoutSubtreeIfNeeded()
        XCTAssertGreaterThan(hosting.fittingSize.height, 0)
    }

    // MARK: - Collapsible sections

    /// A revision brief's exact shape: a summary paragraph, the
    /// `## HARD RULE ...` boilerplate heading, then findings rendered as
    /// `### [severity] ...` headings with no intervening heading. The
    /// literal text this test builds mirrors `render_revision_instructions`
    /// in `tools/boss/engine/pr-review/src/render.rs`.
    private static let revisionBrief = """
    Automated PR review of PR #5 found 1 finding(s) requiring attention.
    Address ALL findings before finalising this revision.

    ## HARD RULE: no punting — do the actual work

    Each finding below requires a real code change that resolves it.
    The following are FORBIDDEN — they do NOT count as addressing a finding:

    - Filing a follow-up task, chore, or issue in lieu of fixing the finding.

    ### [high] Null pointer dereference

    **File:** `src/main.rs`

    The handle function dereferences without a null check; add a guard.

    **Review summary:** One bug found.
    """

    /// Must stay byte-for-byte identical to the heading text
    /// `render_revision_instructions` emits (after stripping `## `) — see
    /// that function's doc comment in `render.rs` for the matching half of
    /// this cross-language contract.
    func testRevisionBriefHardRuleHeadingTextIsPinned() {
        XCTAssertEqual(
            RevisionBriefCollapsibleHeadings.hardRule,
            "HARD RULE: no punting — do the actual work"
        )
    }

    /// `collapsedByDefault(in:)` is the structural gate `openTaskDescription`
    /// uses: it reports the heading present only when it is a real heading
    /// line — through the same scan `chunks(in:collapsibleHeadings:)` folds
    /// with — so "detected" and "will fold" can never disagree.
    func testCollapsedByDefaultKeysOnTheHeadingLineOnly() {
        XCTAssertEqual(
            RevisionBriefCollapsibleHeadings.collapsedByDefault(in: Self.revisionBrief),
            [RevisionBriefCollapsibleHeadings.hardRule]
        )
        let withPreamble = "**Provenance:** found in post-merge review of https://example.test/pull/1.\n\n" + Self.revisionBrief
        XCTAssertEqual(
            RevisionBriefCollapsibleHeadings.collapsedByDefault(in: withPreamble),
            [RevisionBriefCollapsibleHeadings.hardRule]
        )
        XCTAssertEqual(
            RevisionBriefCollapsibleHeadings.collapsedByDefault(in: "   ## HARD RULE: no punting — do the actual work  \nbody"),
            [RevisionBriefCollapsibleHeadings.hardRule],
            "up to three leading spaces and trailing whitespace are still the same heading"
        )
        XCTAssertTrue(RevisionBriefCollapsibleHeadings.collapsedByDefault(in: "").isEmpty)
        XCTAssertTrue(
            RevisionBriefCollapsibleHeadings.collapsedByDefault(in: "Mind the HARD RULE: no punting — do the actual work.").isEmpty,
            "prose mentioning the heading text is not a heading"
        )
        XCTAssertTrue(
            RevisionBriefCollapsibleHeadings.collapsedByDefault(in: "## HARD RULE: no punting\n").isEmpty,
            "a different heading text does not match"
        )
        XCTAssertTrue(
            RevisionBriefCollapsibleHeadings.collapsedByDefault(in: "```\n## HARD RULE: no punting — do the actual work\n```\n").isEmpty,
            "a look-alike inside a fenced code block is not a heading"
        )
    }

    /// An empty collapsible set still splits on every heading so each
    /// section is its own `StructuredText`. Concatenating the `.plain`
    /// chunks must reconstruct the source exactly.
    func testHeadingSectionsSplitsOnHeadingsEvenWithoutCollapsibleSet() {
        let chunks = MarkdownHeadingSections.chunks(in: Self.revisionBrief, collapsibleHeadings: [])
        XCTAssertEqual(chunks.count, 3, "prefix + HARD RULE heading + finding heading: \(chunks)")
        XCTAssertTrue(chunks.allSatisfy { if case .plain = $0 { return true }; return false })
        XCTAssertEqual(chunks.map(\.renderedText).joined(), Self.revisionBrief)
        guard case .plain(let hardRule) = chunks[1] else {
            return XCTFail("expected the HARD RULE heading as a .plain chunk")
        }
        XCTAssertTrue(hardRule.hasPrefix("## HARD RULE"))
        guard case .plain(let finding) = chunks[2] else {
            return XCTFail("expected the finding heading as a .plain chunk")
        }
        XCTAssertTrue(finding.contains("### [high]"))
    }

    /// A heading set that names no heading actually present in the source
    /// still splits on real headings; it just never produces a `.collapsible`
    /// chunk.
    func testHeadingSectionsWithNonMatchingHeadingStillSplitsOnRealHeadings() {
        let chunks = MarkdownHeadingSections.chunks(in: Self.revisionBrief, collapsibleHeadings: ["Not present anywhere"])
        XCTAssertEqual(chunks.count, 3)
        XCTAssertTrue(chunks.allSatisfy { if case .plain = $0 { return true }; return false })
    }

    /// A document with no ATX headings stays a single `.plain` chunk.
    func testHeadingSectionsWithNoHeadingsIsSinglePlainChunk() {
        let source = "Just a paragraph.\n\nAnd another.\n"
        let chunks = MarkdownHeadingSections.chunks(in: source, collapsibleHeadings: [])
        XCTAssertEqual(chunks, [.plain(source)])
    }

    /// Default-collapsed boilerplate stops at the next heading of any level,
    /// so findings stay visible outside the fold.
    func testHeadingSectionsKeepsFindingsOutsideBoilerplate() {
        let chunks = MarkdownHeadingSections.chunks(
            in: Self.revisionBrief,
            collapsibleHeadings: [RevisionBriefCollapsibleHeadings.hardRule]
        )
        XCTAssertEqual(chunks.count, 3)
        guard case .plain(let prefix) = chunks[0] else { return XCTFail("expected preamble") }
        XCTAssertTrue(prefix.contains("Automated PR review of PR #5"))
        guard case .collapsible(let heading, let body) = chunks[1] else { return XCTFail("expected fold") }
        XCTAssertEqual(heading, RevisionBriefCollapsibleHeadings.hardRule)
        XCTAssertTrue(body.contains("FORBIDDEN"))
        XCTAssertFalse(body.contains("### [high]"))
        guard case .plain(let finding) = chunks[2] else { return XCTFail("expected finding") }
        XCTAssertTrue(finding.contains("### [high]"))
        XCTAssertTrue(finding.contains("**Review summary:**"))
    }

    /// Concatenating the chunks (re-adding back the `## ` marker and
    /// heading-line newline the collapsible chunk strips) must reconstruct
    /// the original source exactly — chunking must never drop or duplicate
    /// text, since this same text is what the app shows the reader.
    func testHeadingSectionsChunksReassembleToOriginalSource() {
        let chunks = MarkdownHeadingSections.chunks(
            in: Self.revisionBrief,
            collapsibleHeadings: [RevisionBriefCollapsibleHeadings.hardRule]
        )
        var reassembled = ""
        for chunk in chunks {
            switch chunk {
            case .plain(let text):
                reassembled += text
            case .collapsible(let heading, let body):
                reassembled += "## \(heading)\n\(body)"
            }
        }
        XCTAssertEqual(reassembled, Self.revisionBrief)
    }

    func testChromeWithCollapsedByDefaultHeadingRenders() {
        let view = MarkdownDocumentChrome(
            title: "Revision brief",
            source: Self.revisionBrief,
            collapsedByDefaultHeadings: [RevisionBriefCollapsibleHeadings.hardRule]
        )
        let hosting = NSHostingView(rootView: view)
        hosting.frame = NSRect(x: 0, y: 0, width: 760, height: 640)
        hosting.layoutSubtreeIfNeeded()
        XCTAssertGreaterThan(hosting.fittingSize.height, 0)
        XCTAssertGreaterThan(hosting.fittingSize.width, 0)
    }

    /// A '#' line inside a fenced code block must not be mistaken for a
    /// heading/section boundary, matching the fence-aware convention
    /// `MarkdownDocumentMeasure.containsTable` already establishes in this
    /// same file.
    func testHeadingLinesIgnoreHeadingsInsideFencedCodeBlocks() {
        let doc = """
        # Title

        ```
        # not a heading
        ```

        ## Real heading

        body
        """
        let chunks = MarkdownHeadingSections.chunks(in: doc, collapsibleHeadings: ["not a heading"])
        XCTAssertFalse(
            chunks.contains(where: {
                if case .collapsible(let heading, _) = $0 { return heading == "not a heading" }
                return false
            }),
            "a '#' line inside a fence must not be treated as a heading/section boundary"
        )
        XCTAssertEqual(chunks.map(\.renderedText).joined(), doc)
        XCTAssertEqual(chunks.count, 2, "expected Title + Real heading chunks, not a split on the fenced '#': \(chunks)")
    }

    /// CommonMark permits up to three leading spaces before an ATX heading's
    /// `#` markers.
    func testHeadingTextRecognizesUpToThreeLeadingSpaces() {
        let doc = """
        Intro

           ## Indented heading

        body

        ### Next
        """
        let chunks = MarkdownHeadingSections.chunks(in: doc, collapsibleHeadings: ["Indented heading"])
        XCTAssertEqual(chunks.count, 3, "expected prefix, fold, and next heading: \(chunks)")
        guard case .collapsible(let heading, let body) = chunks[1] else { return XCTFail("expected a .collapsible chunk") }
        XCTAssertEqual(heading, "Indented heading")
        XCTAssertFalse(body.contains("### Next"))
        XCTAssertTrue(chunks[2].renderedText.contains("### Next"))
    }

    // MARK: - Find-in-document over a chunked document

    /// The invariant the index-shift bug violated: the sum of per-chunk
    /// match counts must equal `MarkdownFindState`'s global `matches.count`
    /// for the same source, and every global index must map to exactly one
    /// in-range local index across the chunks. Before chunk-aware search,
    /// `matches` was computed once over the whole source — including the
    /// collapsible heading's own text, which no chunk's parser ever renders —
    /// so the global index space and the sum of per-chunk match counts could
    /// disagree.
    @MainActor
    func testFindStateEveryGlobalMatchIndexMapsToExactlyOneChunkLocalIndex() {
        let state = MarkdownFindState()
        let heading = RevisionBriefCollapsibleHeadings.hardRule
        state.updateSource(Self.revisionBrief, baseURL: nil, collapsibleHeadings: [heading])
        state.query = "the"

        let chunkCount = MarkdownHeadingSections.chunks(in: Self.revisionBrief, collapsibleHeadings: [heading]).count
        XCTAssertGreaterThan(
            state.matches.count, 1,
            "fixture must have more than one match, spanning more than one chunk, to exercise the mapping")

        for global in 0..<state.matches.count {
            if global > 0 { state.selectNext() }
            XCTAssertEqual(state.currentIndex, global)

            var chunksReportingCurrent: [Int] = []
            for index in 0..<chunkCount {
                let (matches, currentLocal) = state.chunkMatches(index)
                if let currentLocal {
                    XCTAssertTrue(matches.indices.contains(currentLocal), "chunk \(index) reported an out-of-range local index")
                    chunksReportingCurrent.append(index)
                }
            }
            XCTAssertEqual(
                chunksReportingCurrent.count, 1,
                "global match \(global) must map to exactly one chunk's local index, got \(chunksReportingCurrent)")
        }

        let summedLocalMatches = (0..<chunkCount).reduce(0) { $0 + state.chunkMatches($1).matches.count }
        XCTAssertEqual(summedLocalMatches, state.matches.count)
    }

    /// A match inside a still-collapsed section must be identified so the
    /// viewer can auto-expand it — otherwise the find bar counts a hit whose
    /// highlight is never in the view hierarchy to paint.
    @MainActor
    func testFindStateIdentifiesCollapsedChunkForAutoExpand() {
        let state = MarkdownFindState()
        let heading = RevisionBriefCollapsibleHeadings.hardRule
        state.updateSource(Self.revisionBrief, baseURL: nil, collapsibleHeadings: [heading])
        state.query = "FORBIDDEN"
        XCTAssertEqual(state.matches.count, 1)
        XCTAssertEqual(state.currentCollapsibleHeadingToExpand, heading)
        state.query = "null check"
        XCTAssertEqual(state.matches.count, 1)
        XCTAssertNil(state.currentCollapsibleHeadingToExpand)
    }

    /// A match outside any collapsible chunk must not report a heading to
    /// expand.
    @MainActor
    func testFindStateReportsNoHeadingToExpandForAPlainChunkMatch() {
        let state = MarkdownFindState()
        let heading = RevisionBriefCollapsibleHeadings.hardRule
        state.updateSource(Self.revisionBrief, baseURL: nil, collapsibleHeadings: [heading])
        state.query = "Automated PR review"
        XCTAssertEqual(state.matches.count, 1)
        XCTAssertNil(state.currentCollapsibleHeadingToExpand)
    }

    // MARK: - Highlight refresh (no .id() remount)

    func testHighlightRefreshTagIsStrippedBeforeParse() {
        let source = "# Title\n\nHello."
        XCTAssertEqual(MarkdownHighlightRefreshParser.stripNonce(from: source), source)
        let tagged = MarkdownHighlightRefreshParser.tagged(source, generation: 7)
        XCTAssertNotEqual(tagged, source)
        XCTAssertEqual(MarkdownHighlightRefreshParser.stripNonce(from: tagged), source)
        XCTAssertEqual(MarkdownHighlightRefreshParser.tagged(source, generation: 0), source)
    }

    // MARK: - Comment anchors across heading chunks

    /// An `exact` that recurs in two heading sections must paint once in the
    /// whole document — the occurrence disambiguated by prefix/suffix —
    /// not once per chunk that happens to contain the same words.
    func testCommentAnchorRecurringExactHighlightsOnceAcrossHeadingChunks() throws {
        let source = """
        # Alpha

        run checkleft run here please

        # Beta

        run checkleft run there instead
        """
        let chunks = MarkdownHeadingSections.chunks(in: source, collapsibleHeadings: [])
        XCTAssertEqual(chunks.count, 2)
        let anchor = CommentAnchor(exact: "checkleft run", prefix: "run ", suffix: " here")
        let partitioned = MarkdownCommentAnchorMap.partition(
            chunks: chunks,
            highlighted: [anchor],
            flashing: nil,
            baseURL: nil
        )
        let nonempty = partitioned.enumerated().filter { !$0.element.highlighted.isEmpty }
        XCTAssertEqual(nonempty.count, 1, "exactly one chunk should receive the recurring exact")
        XCTAssertEqual(nonempty.first?.offset, 0, "prefix/suffix must pick the Alpha occurrence")

        var highlightedChunks = 0
        for (index, chunk) in chunks.enumerated() {
            let parser = HighlightingMarkdownParser(
                highlightedAnchors: partitioned[index].highlighted
            )
            let result = try parser.attributedString(for: chunk.renderedText)
            if Self.containsHighlight(in: result) { highlightedChunks += 1 }
        }
        XCTAssertEqual(highlightedChunks, 1)
    }

    /// A selection whose `exact` straddles a heading boundary must still
    /// paint — clipped onto each overlapping chunk — rather than vanishing
    /// because no single chunk contains the whole quote.
    func testCommentAnchorStraddlingAHeadingHighlightsOverlappingChunks() throws {
        let source = """
        # Alpha

        starts here
        # Beta
        and continues
        """
        let chunks = MarkdownHeadingSections.chunks(in: source, collapsibleHeadings: [])
        XCTAssertEqual(chunks.count, 2)
        let plains = chunks.map { CommentProjection.plainText(for: $0.renderedText) }
        let concat = plains.joined()
        let boundary = plains[0].count
        XCTAssertGreaterThan(boundary, 4)
        XCTAssertLessThan(boundary, concat.count - 4)
        let start = concat.index(concat.startIndex, offsetBy: boundary - 4)
        let end = concat.index(concat.startIndex, offsetBy: boundary + 4)
        let needle = String(concat[start..<end])
        let range = concat.range(of: needle)!
        let prefixStart = concat.index(range.lowerBound, offsetBy: -6, limitedBy: concat.startIndex) ?? concat.startIndex
        let suffixEnd = concat.index(range.upperBound, offsetBy: 4, limitedBy: concat.endIndex) ?? concat.endIndex
        let anchor = CommentAnchor(
            exact: needle,
            prefix: String(concat[prefixStart..<range.lowerBound]),
            suffix: String(concat[range.upperBound..<suffixEnd])
        )
        let partitioned = MarkdownCommentAnchorMap.partition(
            chunks: chunks,
            highlighted: [anchor],
            flashing: nil,
            baseURL: nil
        )
        let nonempty = partitioned.enumerated().filter { !$0.element.highlighted.isEmpty }
        XCTAssertEqual(nonempty.count, 2, "a heading-straddling exact must clip onto both chunks")

        var highlightedChunks = 0
        for (index, chunk) in chunks.enumerated() {
            let parser = HighlightingMarkdownParser(
                highlightedAnchors: partitioned[index].highlighted
            )
            let result = try parser.attributedString(for: chunk.renderedText)
            if Self.containsHighlight(in: result) { highlightedChunks += 1 }
        }
        XCTAssertEqual(highlightedChunks, 2)
    }

    func testCommentAnchorStraddlingAHeadingDropsWhitespaceOnlyFragment() {
        let headingBoundaryNewline = CommentAnchor(
            exact: "\n",
            prefix: "ends here",
            suffix: "starts there"
        )
        XCTAssertFalse(MarkdownCommentAnchorMap.isAnchorable(headingBoundaryNewline))
    }

    private static func containsHighlight(in result: AttributedString) -> Bool {
        result.runs.contains { $0.swiftUI.backgroundColor != nil }
    }

    // MARK: - Layout cost

    /// Pins that a multi-heading document still hosts. Chunking cost is
    /// recorded in the PR description, not asserted here.
    func testLargeDocumentChunksAndHosts() {
        let source = Self.largeHeadedDocument(sections: 24)
        let chunks = MarkdownHeadingSections.chunks(in: source, collapsibleHeadings: [])
        XCTAssertEqual(chunks.count, 25, "title + 24 sections: \(chunks.count)")

        let view = MarkdownDocumentChrome(
            title: "Large doc",
            source: source,
            commentsEnabled: false
        )
        let hosting = NSHostingView(rootView: view)
        hosting.frame = NSRect(x: 0, y: 0, width: 760, height: 640)
        hosting.layoutSubtreeIfNeeded()
        XCTAssertGreaterThan(hosting.fittingSize.height, 0)
    }

    /// The Navigator brief preview has no comment artifact, and must still
    /// show an audit-line stamp as a local date.
    func testBriefPreviewLocalizesAuditLineStamp() {
        let source = "[parking] epoch 1797300000: waiting for review."
        let probe = MarkdownChunkAppearProbe()
        let editor = WorkItemBriefEditor(
            documentID: "brief", title: "Original brief", source: source,
            draft: .constant(source), isEditing: false, remoteChanged: false, readOnly: false,
            onEdit: {}, onCancel: {}, onSave: {}, onReload: {}
        )
        .environment(\.markdownChunkAppearProbe, probe)
        let hosting = NSHostingView(rootView: editor)
        hosting.frame = NSRect(x: 0, y: 0, width: 760, height: 400)
        let window = NSWindow(
            contentRect: hosting.frame, styleMask: [.titled], backing: .buffered, defer: false)
        window.contentView = hosting
        hosting.layoutSubtreeIfNeeded()
        let deadline = Date(timeIntervalSinceNow: 5)
        while probe.shownText.isEmpty, Date() < deadline {
            RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.01))
        }
        let shown = probe.shownText.values.joined()
        XCTAssertTrue(shown.contains("waiting for review"), shown)
        XCTAssertFalse(shown.contains("1797300000"), shown)
        withExtendedLifetime(window) {}
    }

    /// The 24-section fixture in a short viewport must not instantiate every
    /// `DocumentStructuredText` — that is the signal that `ForEach` flattened
    /// into `LazyVStack` rather than wrapping as one non-lazy child.
    func testLargeDocumentLazyStackInstantiatesOnlyOnscreenChunks() {
        let source = Self.largeHeadedDocument(sections: 24)
        let total = MarkdownHeadingSections.chunks(in: source, collapsibleHeadings: []).count
        let probe = MarkdownChunkAppearProbe()
        let view = MarkdownDocumentChrome(
            title: "Large doc",
            source: source,
            commentsEnabled: false
        )
        .environment(\.markdownChunkAppearProbe, probe)
        let hosting = NSHostingView(rootView: view)
        hosting.frame = NSRect(x: 0, y: 0, width: 760, height: 400)
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 760, height: 400),
            styleMask: [.titled, .closable],
            backing: .buffered,
            defer: false
        )
        window.contentView = hosting
        hosting.layoutSubtreeIfNeeded()
        let deadline = Date(timeIntervalSinceNow: 2)
        while probe.appeared.isEmpty, Date() < deadline {
            RunLoop.current.run(until: min(Date(timeIntervalSinceNow: 0.01), deadline))
        }
        XCTAssertGreaterThan(probe.appeared.count, 0, "at least the on-screen chunks must appear")
        XCTAssertLessThanOrEqual(
            probe.appeared.count,
            total / 2,
            "LazyVStack must not instantiate every heading chunk; appeared=\(probe.appeared.count) total=\(total)"
        )
        withExtendedLifetime(window) {}
    }

    // MARK: - Review-guide viewer header (design entry: automatic PR review guides)

    /// No task resolved for the pending root task id (e.g. it scrolled out of
    /// the client's known set) — the header must render nothing rather than
    /// crash on a forced unwrap.
    func testReviewGuideViewerHeaderRendersEmptyWithoutATask() {
        let model = ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        let view = ReviewGuideViewerHeader(chatModel: model, rootTaskId: "missing", generatedAt: nil)
        let hosting = NSHostingView(rootView: view)
        hosting.frame = NSRect(x: 0, y: 0, width: 760, height: 80)
        hosting.layoutSubtreeIfNeeded()
        XCTAssertEqual(hosting.fittingSize.height, 0)
    }

    /// A Review-lane task with a resolved PR URL renders the PR link, the
    /// generated-at label, and the shared merge control — the currentness
    /// banner stays absent while the guide is `"ready"` (current).
    func testReviewGuideViewerHeaderRendersWithReviewTask() {
        let model = ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        var task = Self.makeReviewGuideTestTask(id: "task_1")
        task.reviewGuideLifecycle = "ready"
        task.reviewGuideReadableVersionId = "prgv_1"
        model.taskIndexByID = [task.id: task]

        let view = ReviewGuideViewerHeader(chatModel: model, rootTaskId: task.id, generatedAt: "2026-09-16T00:00:00Z")
        let hosting = NSHostingView(rootView: view)
        hosting.frame = NSRect(x: 0, y: 0, width: 760, height: 100)
        hosting.layoutSubtreeIfNeeded()
        XCTAssertGreaterThan(hosting.fittingSize.height, 0)
    }

    /// A `"queued"` lifecycle with an existing readable version renders the
    /// "Updating explanation…" currentness banner instead of the merge
    /// control's usual quiet state — this is the design's "refreshing with
    /// earlier content" viewer distinction.
    func testReviewGuideViewerHeaderRendersUpdatingBanner() {
        let model = ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        var task = Self.makeReviewGuideTestTask(id: "task_1")
        task.reviewGuideLifecycle = "queued"
        task.reviewGuideReadableVersionId = "prgv_1"
        model.taskIndexByID = [task.id: task]

        let view = ReviewGuideViewerHeader(chatModel: model, rootTaskId: task.id, generatedAt: "2026-09-16T00:00:00Z")
        let hosting = NSHostingView(rootView: view)
        hosting.frame = NSRect(x: 0, y: 0, width: 760, height: 100)
        hosting.layoutSubtreeIfNeeded()
        XCTAssertGreaterThan(hosting.fittingSize.height, 0)
    }

    func testReviewGuideViewerHeaderDisablesMergeControlWhenReviewPhaseBlocked() throws {
        try AccessibilityTestHelpers.withAccessibilityTree {
            let model = ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
            model.engine.onEvent = nil
            model.isConnected = true
            var task = Self.makeReviewGuideTestTask(id: "task_1")
            for blocked in [true, false] {
                task.status = blocked ? "blocked" : "in_review"
                task.blockedReason = blocked ? "review_feedback" : nil
                model.taskIndexByID = [task.id: task]
                let hosting = NSHostingView(rootView: ReviewGuideViewerHeader(
                    chatModel: model, rootTaskId: task.id, generatedAt: nil))
                let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 900, height: 120),
                                      styleMask: [.borderless], backing: .buffered, defer: false)
                window.contentView = hosting
                hosting.frame = window.contentView!.bounds
                hosting.layoutSubtreeIfNeeded()
                RunLoop.current.run(until: Date().addingTimeInterval(0.05))
                let button = try XCTUnwrap(AccessibilityTestHelpers.findButton(labeled: "Merge When Ready", in: hosting))
                let enabled = AccessibilityTestHelpers.isEnabled(button)
                XCTAssertEqual(enabled, !blocked)
                let reason = AccessibilityTestHelpers.findFirst(in: hosting) {
                    AccessibilityTestHelpers.value(of: $0) as? String == "Resolve review feedback before requesting a merge"
                        || AccessibilityTestHelpers.label(of: $0) == "Resolve review feedback before requesting a merge"
                }
                XCTAssertEqual(reason != nil, blocked)
                withExtendedLifetime(window) {}
            }
        }
    }

    func testReviewGuideViewerHeaderShowsNoInternalIds() {
        AccessibilityTestHelpers.withAccessibilityTree {
            let model = ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
            model.engine.onEvent = nil
            var task = Self.makeReviewGuideTestTask(id: "task_1")
            task.reviewGuideLifecycle = "ready"
            task.reviewGuideReadableVersionId = "prgv_1"
            task.reviewGuideSelectedComparisonId = "prgc_new"
            model.taskIndexByID = [task.id: task]

            let inline = InlineReviewGuideHeader(
                versionID: "prgv_1", comparisonID: "prgc_old",
                artifact: .reviewGuide(seriesID: "prgs_1", versionID: "prgv_1"), openVersion: { _ in })
            let hosting = NSHostingView(rootView: ReviewGuideViewerHeader(
                chatModel: model, rootTaskId: task.id, generatedAt: "2026-09-16T00:00:00Z",
                metadataInitiallyExpanded: true, inlineGuide: inline))
            let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 900, height: 500),
                                  styleMask: [.borderless], backing: .buffered, defer: false)
            window.contentView = hosting
            hosting.frame = window.contentView!.bounds
            hosting.layoutSubtreeIfNeeded()
            RunLoop.current.run(until: Date().addingTimeInterval(0.2))

            var texts: [String] = []
            _ = AccessibilityTestHelpers.findFirst(in: hosting) {
                if let label = AccessibilityTestHelpers.label(of: $0) { texts.append(label) }
                if let value = AccessibilityTestHelpers.value(of: $0) as? String { texts.append(value) }
                return false
            }
            let rendered = texts.joined(separator: "\n")
            XCTAssertTrue(rendered.contains("This guide covers an older source revision."), rendered)
            for prefix in ["prgc_", "prgv_", "prgs_", "cand_", "exec_", "task_"] {
                XCTAssertFalse(rendered.contains(prefix), rendered)
            }
            withExtendedLifetime(window) {}
        }
    }

    /// The findings addendum must size to its content: two findings take a
    /// few lines, the 200-point cap only ever caps a long list, and
    /// collapsing the disclosure gives the height back. The probe
    /// hosts the header on top of a flexible sibling in a window far taller
    /// than the header, as the viewer does.
    func testReviewGuideViewerHeaderFindingsPanelFitsItsContent() {
        let model = ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        var task = Self.makeReviewGuideTestTask(id: "task_1")
        task.reviewGuideLifecycle = "ready"
        task.reviewGuideReadableVersionId = "prgv_1"
        model.taskIndexByID = [task.id: task]
        model.pendingReviewGuideVersionId = "prgv_1"
        model.pendingReviewGuideRootTaskId = task.id
        model.asyncMarkdownViewerVM.state = .loaded(
            title: "Review guide",
            markdown: "# Guide",
            artifact: .reviewGuide(seriesID: "prgs_1", versionID: "prgv_1")
        )

        func headerHeight(findings: ReviewGuideFindings?, expanded: Bool?) -> CGFloat {
            model.reviewGuideFindingsBySeriesID["prgs_1"] = findings
            let probe = HeightProbe()
            let header: ReviewGuideViewerHeader
            if let expanded {
                header = ReviewGuideViewerHeader(
                    chatModel: model,
                    rootTaskId: task.id,
                    generatedAt: "2026-09-16T00:00:00Z",
                    findingsInitiallyExpanded: expanded
                )
            } else {
                header = ReviewGuideViewerHeader(
                    chatModel: model,
                    rootTaskId: task.id,
                    generatedAt: "2026-09-16T00:00:00Z"
                )
            }
            let view = VStack(spacing: 0) {
                header
                .onGeometryChange(for: CGFloat.self, of: \.size.height) { probe.height = $0 }
                Color.clear
            }
            let hosting = NSHostingView(rootView: view)
            hosting.frame = NSRect(x: 0, y: 0, width: 760, height: 800)
            let window = NSWindow(
                contentRect: hosting.frame, styleMask: [.titled], backing: .buffered, defer: false
            )
            window.contentView = hosting
            hosting.layoutSubtreeIfNeeded()
            // Let the content measurement feed back into the frame.
            let deadline = Date(timeIntervalSinceNow: 2)
            var settled: CGFloat? = nil
            while Date() < deadline {
                RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.05))
                if let height = probe.height, height == settled { break }
                settled = probe.height
            }
            withExtendedLifetime(window) {}
            return probe.height ?? 0
        }

        let two = ReviewGuideFindings(
            statusText: "2 findings: 0 fixed on PR, 0 in progress, 2 open",
            addendumMarkdown: "- [high] Unchecked index\n- [low] Missing test"
        )
        let fifteen = ReviewGuideFindings(
            statusText: "15 findings: 0 fixed on PR, 0 in progress, 15 open",
            addendumMarkdown: (1...15).map { "- [medium] Finding number \($0)" }.joined(separator: "\n")
        )

        let bare = headerHeight(findings: nil, expanded: true)
        let twoExpanded = headerHeight(findings: two, expanded: true)
        let twoCollapsed = headerHeight(findings: two, expanded: false)
        let twoDefault = headerHeight(findings: two, expanded: nil)
        let fifteenExpanded = headerHeight(findings: fifteen, expanded: true)
        XCTAssertGreaterThan(bare, 0)
        XCTAssertEqual(
            twoDefault, twoCollapsed, accuracy: 1,
            "a guide with no saved expansion starts collapsed"
        )

        // Status line + disclosure row + two one-line bullets: well under
        // the cap.
        XCTAssertLessThan(
            twoExpanded - bare, 120,
            "two findings must not reserve the height cap (bare=\(bare) expanded=\(twoExpanded))"
        )
        XCTAssertGreaterThan(twoExpanded, twoCollapsed, "expanding the addendum must grow the panel")
        XCTAssertLessThan(
            twoCollapsed - bare, 60,
            "collapsed addendum is one status line and one disclosure row (bare=\(bare) collapsed=\(twoCollapsed))"
        )
        // Fifteen bullets overflow the cap: the list scrolls at the cap
        // rather than growing past it, and the cap is still a ceiling only.
        XCTAssertGreaterThan(fifteenExpanded - twoExpanded, 80, "a longer list must grow the panel up to the cap")
        XCTAssertLessThanOrEqual(
            fifteenExpanded - twoCollapsed, ReviewGuideFindingsAddendumList.maxHeight + 8,
            "the list must stop growing at the cap (collapsed=\(twoCollapsed) fifteen=\(fifteenExpanded))"
        )
    }

    func testInitialLayoutTimingLogsOncePerViewIdentity() {
        let start = Date(timeIntervalSinceReferenceDate: 1_000)
        let timing = MarkdownInitialLayoutTiming()
        XCTAssertNil(timing.viewAppeared(canLog: true, at: start))
        XCTAssertEqual(timing.heightMeasured(true, canLog: true, at: start.addingTimeInterval(0.042)), 42)
        XCTAssertTrue(timing.hasLogged)
        // Reappearing with the same view identity must not emit a spurious ~0 ms log.
        XCTAssertNil(timing.viewAppeared(canLog: true, at: start.addingTimeInterval(5)))
        XCTAssertNil(timing.heightMeasured(true, canLog: true, at: start.addingTimeInterval(5.001)))
    }

    func testInitialLayoutTimingHandlesHeightBeforeAppear() {
        let start = Date(timeIntervalSinceReferenceDate: 2_000)
        let timing = MarkdownInitialLayoutTiming()
        XCTAssertNil(timing.heightMeasured(true, canLog: true, at: start))
        XCTAssertEqual(timing.viewAppeared(canLog: true, at: start.addingTimeInterval(0.01)), 0)
        XCTAssertTrue(timing.hasLogged)
        XCTAssertNil(timing.viewAppeared(canLog: true, at: start.addingTimeInterval(10)))
    }

    /// Minimal Review-lane `WorkTask` with a resolved PR URL, for
    /// `ReviewGuideViewerHeader` hosting tests above.
    private static func makeReviewGuideTestTask(id: String) -> WorkTask {
        WorkTask(
            id: id,
            productID: "prod_test",
            projectID: nil,
            kind: "task",
            name: "Test work",
            description: "",
            status: "in_review",
            priority: "medium",
            ordinal: nil,
            prURL: "https://github.com/spinyfin/mono/pull/42",
            deletedAt: nil,
            createdAt: "2026-05-14T00:00:00Z",
            updatedAt: "2026-05-14T00:00:00Z"
        )
    }

    private static func largeHeadedDocument(sections: Int) -> String {
        var parts: [String] = ["# Large document\n\nIntro paragraph with **bold** and a [link](https://example.com).\n"]
        for i in 1...sections {
            parts.append("""

            ## Section \(i)

            Paragraph \(i) with nested structure:

            - top
              - nested
                - deeper still, item \(i)

            ```swift
            let value = \(i)
            ```

            """)
        }
        return parts.joined()
    }
}

/// Captures a hosted view's laid-out height for the findings-panel test.
@MainActor
private final class HeightProbe {
    var height: CGFloat?
}
