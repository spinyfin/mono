import Foundation
import Textual
import XCTest

@testable import Boss

final class FriendlyDateTests: XCTestCase {
    private func chicagoCalendar() -> Calendar {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = TimeZone(identifier: "America/Chicago")!
        return calendar
    }

    private func dateFrom(_ iso: String) -> Date {
        let formatter = ISO8601DateFormatter()
        formatter.formatOptions = [.withInternetDateTime]
        return formatter.date(from: iso)!
    }

    func testEmbeddedEngineProseDatesAndExactDetails() {
        let calendar = chicagoCalendar()
        let now = dateFrom("2026-12-15T18:00:00Z")
        let cutoff = "2026-12-03T17:50:39Z"
        let note = FriendlyDateProse("Qualification before \(cutoff); select a window after \(cutoff).", now: now, calendar: calendar)
        XCTAssertEqual(note.text, "Qualification before Dec 3, 11:50 AM; select a window after Dec 3, 11:50 AM.")
        XCTAssertEqual(note.help, "Dec 3, 2026 at 11:50:39 AM GMT-06:00")
        let pricing = FriendlyDateProse("pricing table (as of 2026-12-06)", now: now, calendar: calendar)
        XCTAssertEqual(pricing.text, "pricing table (as of Dec 6)")
        XCTAssertEqual(pricing.help, "Dec 6, 2026")
        let predicate = FriendlyDateProse("Predicate recording began \(cutoff).", now: now, calendar: calendar)
        XCTAssertEqual(predicate.text, "Predicate recording began Dec 3, 11:50 AM.")
        XCTAssertEqual(predicate.help, note.help)
        let undated = FriendlyDateProse("No qualifying runs.", now: now, calendar: calendar)
        XCTAssertEqual(undated.text, "No qualifying runs.")
        XCTAssertEqual(undated.help, "")
        let multiple = FriendlyDateProse("From 2026-12-03T23:50:39.123+05:30 to 2026-12-04T00:00:00Z.", now: now, calendar: calendar)
        XCTAssertEqual(multiple.text, "From Dec 3, 12:20 PM to Dec 3, 6 PM.")
        XCTAssertEqual(multiple.help, "Dec 3, 2026 at 12:20:39 PM GMT-06:00\nDec 3, 2026 at 6:00:00 PM GMT-06:00")
    }

    func testEngineTextLocalizesInstantsAndLeavesCodePathsAndCalendarDates() {
        let calendar = chicagoCalendar()
        let now = dateFrom("2026-12-15T18:00:00Z")

        let tooltip = FriendlyDateProse.engine(
            "Last reviewed 1a2b3c4, 2026-12-15T01:16:00Z: 2 findings.", now: now, calendar: calendar)
        XCTAssertEqual(tooltip.text, "Last reviewed 1a2b3c4, Yesterday 7:16 PM: 2 findings.")
        XCTAssertEqual(tooltip.help, "Dec 14, 2026 at 7:16:00 PM GMT-06:00")

        // Audit lines appended to task descriptions are stamped in epoch seconds.
        let audit = FriendlyDateProse.engine(
            "[deferred-scope] epoch 1797297360: parked, see run epoch 3", now: now, calendar: calendar)
        XCTAssertEqual(audit.text, "[deferred-scope] Yesterday 7:16 PM: parked, see run epoch 3")

        // Text persisted by older engine builds.
        let utc = FriendlyDateProse.engine(
            "## Recorded answer (2026-12-15 19:16 UTC)", now: now, calendar: calendar)
        XCTAssertEqual(utc.text, "## Recorded answer (1:16 PM)")

        let verbatim = """
        Ran `date -u 2026-12-15T01:16:00Z` as of 2026-12-06.
        See logs/2026-12-15T01:16:00Z.log and ?since=2026-12-15T01:16:00Z
        ```
        started 2026-12-15T01:16:00Z
        ```
        """
        let untouched = FriendlyDateProse.engine(verbatim, now: now, calendar: calendar)
        XCTAssertEqual(untouched.text, verbatim)
        XCTAssertEqual(untouched.help, "")

        let sentence = FriendlyDateProse.engine(
            "Quota resets at 2026-12-17T20:00:00+00:00.", now: now, calendar: calendar)
        XCTAssertEqual(sentence.text, "Quota resets at Thursday 2 PM.")
    }

    func testCardStatusAndReviewBadgeLocalizeEnginePhrases() throws {
        let instant = "2026-12-17T20:00:00Z"
        let now = dateFrom("2026-12-15T18:00:00Z")
        let local = FriendlyDate.format(dateFrom(instant), now: now)
        let task = WorkTask(
            id: "excluded", productID: "product", projectID: nil, kind: "chore",
            name: "Waiting on a driver", description: "", status: "in_review",
            priority: "medium", ordinal: nil, prURL: nil, deletedAt: nil, createdAt: "", updatedAt: ""
        )
        let snapshot = WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(
            column: .review, liveStatus: "codex excluded: quota exhausted until \(instant)"
        ))
        let row = try XCTUnwrap(WorkBoardCardLiveStatusRowSlice(snapshot: snapshot))
        XCTAssertEqual(row.caption(now: now), "codex excluded: quota exhausted until \(local)")
        XCTAssertFalse(row.tooltip.contains(instant))
        XCTAssertTrue(row.tooltip.contains(FriendlyDate.absolute(dateFrom(instant))))

        let badge = AIReviewStateBadge(state: "reviewed_all_clear", presentation: AIReviewBadgePresentation(
            label: "AI review: clean", systemImage: "checkmark.seal",
            tooltip: "Last reviewed abc1234, \(instant): clean."
        ))
        XCTAssertFalse(badge.tooltip.contains(instant))
        XCTAssertTrue(badge.tooltip.contains(FriendlyDate.absolute(dateFrom(instant))))

        let guide = try XCTUnwrap(ReviewGuideCardPresentation.from(
            lifecycle: "failed", readableVersionId: nil, error: "quota exhausted until \(instant)"
        ))
        XCTAssertFalse(guide.tooltip.contains(instant))
        XCTAssertTrue(guide.tooltip.contains(FriendlyDate.absolute(dateFrom(instant))))

        var blocked = task
        blocked.status = "blocked"
        blocked.blockedDetail = "quota exhausted until \(instant)"
        let blockedTooltip = try XCTUnwrap(WorkBlockedBadge.badgeTooltip(for: blocked))
        XCTAssertFalse(blockedTooltip.contains(instant))
        XCTAssertTrue(blockedTooltip.contains(FriendlyDate.absolute(dateFrom(instant))))
    }

    func testAIReviewBadgeComposesLastReviewLineFromStructuredFields() throws {
        let instant = "2026-12-17T20:00:00Z"
        let presentation = try XCTUnwrap(AIReviewBadgePresentation.parse([
            "label": "AI review: clean", "system_image": "checkmark.seal",
            "tooltip": "AI review passed.",
            "last_review": [
                "reviewed_sha": "abc1234def", "reviewed_at": Int(dateFrom(instant).timeIntervalSince1970),
                "finding_count": 1, "completed_clean": true,
            ] as [String: Any],
            "tooltip_after_review": "Current head 9f8e7d6 differs from the reviewed commit.",
        ]))
        XCTAssertEqual(
            presentation.composedTooltip,
            "AI review passed.\nLast reviewed abc1234, \(instant): 1 non-blocking finding.\n"
                + "Current head 9f8e7d6 differs from the reviewed commit.")
        let badge = AIReviewStateBadge(state: "reviewed_all_clear", presentation: presentation)
        XCTAssertFalse(badge.tooltip.contains(instant))
        XCTAssertTrue(badge.tooltip.contains(FriendlyDate.absolute(dateFrom(instant))))

        XCTAssertEqual(
            AIReviewLastReview(reviewedSha: "abc1234def").line,
            "Last reviewed abc1234; review time and verdict unavailable.")
        XCTAssertEqual(
            AIReviewLastReview(reviewedSha: "abc1234", findingCount: 0, completedClean: true).line,
            "Last reviewed abc1234: clean.")
    }
}

@MainActor
final class LocalizedMarkdownTests: XCTestCase {
    private let stamp = "2026-12-15T01:16:00Z"

    private func calendar(_ zone: String) -> Calendar {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = TimeZone(identifier: zone)!
        return calendar
    }

    private func date(_ iso: String) -> Date {
        ISO8601DateFormatter().date(from: iso)!
    }

    private func parse(_ markdown: String) throws -> AttributedString {
        try AttributedStringMarkdownParser.markdown().attributedString(for: markdown)
    }

    private func localized(_ parsed: AttributedString, now: String, zone: String) -> LocalizedMarkdown {
        LocalizedMarkdown(parsed, now: date(now), calendar: calendar(zone))
    }

    /// Every code form, each holding the stamp, between prose that mentions it.
    private var codeForms: [String] {
        [
            "`\(stamp)`",
            "``a ` b \(stamp)``",
            "```x `` \(stamp)```",
            "```\n\(stamp)\n```",
            "~~~\n\(stamp)\n```\n\(stamp)\n~~~",
            "````\n```\n\(stamp)\n```\n````",
            "    \(stamp)",
            "> ~~~\n> \(stamp)\n> ~~~",
            "- item\n\n  ```\n  \(stamp)\n  ```",
        ]
    }

    func testPlainTextLeavesEveryCodeFormByteForByte() {
        for code in codeForms {
            let raw = "Before \(stamp).\n\n\(code)\n\nAfter \(stamp)."
            let prose = FriendlyDateProse.engine(
                raw, now: date("2026-12-15T18:00:00Z"), calendar: calendar("America/Chicago"))
            XCTAssertEqual(prose.text, "Before Yesterday 7:16 PM.\n\n\(code)\n\nAfter Yesterday 7:16 PM.", code)
        }
    }

    func testRenderedMarkdownLeavesEveryCodeFormVerbatim() throws {
        for code in codeForms {
            let parsed = try parse("Before \(stamp).\n\n\(code)\n\nAfter \(stamp).")
            let shown = String(localized(parsed, now: "2026-12-15T18:00:00Z", zone: "America/Chicago")
                .content.characters)
            let original = String(parsed.characters)
            XCTAssertEqual(
                shown,
                original
                    .replacingOccurrences(of: "Before \(stamp)", with: "Before Yesterday 7:16 PM")
                    .replacingOccurrences(of: "After \(stamp)", with: "After Yesterday 7:16 PM"),
                code)
        }
    }

    func testListContinuationIsProseNotCode() {
        let prose = FriendlyDateProse.engine(
            "- item\n\n    finished \(stamp).", now: date("2026-12-15T18:00:00Z"),
            calendar: calendar("America/Chicago"))
        XCTAssertEqual(prose.text, "- item\n\n    finished Yesterday 7:16 PM.")
    }

    func testAnchorOnLocalizedPassageKeepsResolvingAsClockAndZoneChange() throws {
        let markdown = "Queued 2026-12-14T00:00:00Z.\n\nThe run failed at \(stamp) on the second host."
        let parsed = try parse(markdown)
        let source = String(parsed.characters)
        let shownThen = localized(parsed, now: "2026-12-15T18:00:00Z", zone: "America/Chicago")

        let anchor = CommentLayer.captureAnchor(
            quoted: "failed at Yesterday 7:16 PM on", occurrenceIndex: 0, in: shownThen, source: source)
        XCTAssertEqual(anchor.exact, "failed at \(stamp) on")

        // The document is shown differently later and elsewhere; the anchor
        // still lands on the same source passage, and on what stands for it.
        let later = localized(parsed, now: "2027-03-01T12:00:00Z", zone: "Asia/Tokyo")
        XCTAssertNotEqual(String(later.content.characters), String(shownThen.content.characters))
        let range = try XCTUnwrap(HighlightingMarkdownParser.resolveRange(for: anchor, in: source))
        XCTAssertEqual(String(source[range]), "failed at \(stamp) on")
        let highlighted = try HighlightingMarkdownParser(highlightedAnchors: [anchor], parsedContent: parsed)
            .attributedString(for: markdown)
        let shownLater = localized(highlighted, now: "2027-03-01T12:00:00Z", zone: "Asia/Tokyo").content
        let marked = shownLater.runs.filter { $0.backgroundColor != nil }
            .map { String(shownLater[$0.range].characters) }.joined()
        XCTAssertEqual(marked, "failed at Dec 15, 2026, 10:16 AM on")
    }

    func testSelectionInsideALocalizedStampCoversTheWholeSourceStamp() throws {
        let parsed = try parse("At \(stamp) it stopped.")
        let shown = localized(parsed, now: "2026-12-15T18:00:00Z", zone: "America/Chicago")
        let anchor = CommentLayer.captureAnchor(
            quoted: "7:16", occurrenceIndex: 0, in: shown, source: String(parsed.characters))
        XCTAssertEqual(anchor.exact, stamp)
        XCTAssertEqual(anchor.prefix, "At ")
        XCTAssertEqual(anchor.suffix, " it stopped.")
    }
}
