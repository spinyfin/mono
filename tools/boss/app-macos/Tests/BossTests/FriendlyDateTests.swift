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

    func testScheduledActionUsesRelativeAndGrammaticalLocalDays() {
        let now = dateFrom("2026-12-14T09:00:00-06:00")
        let cases = [
            ("2026-12-14T08:59:00-06:00", "retrying now"),
            ("2026-12-14T09:00:30-06:00", "retries in less than a minute"),
            ("2026-12-14T09:25:00-06:00", "retries in 25 min"),
            ("2026-12-14T14:00:00-06:00", "retries at 2:00 PM"),
            ("2026-12-15T14:00:00-06:00", "retries Tomorrow 2 PM"),
            ("2026-12-17T14:00:00-06:00", "retries Thursday 2 PM"),
            ("2026-12-28T14:00:00-06:00", "retries Dec 28, 2 PM"),
        ]
        for (instant, expected) in cases {
            XCTAssertEqual(FriendlyDate.scheduledAction(
                reason: "Provider wait", epochSeconds: Int64(dateFrom(instant).timeIntervalSince1970),
                action: "retries", now: now, calendar: chicagoCalendar()
            ), "Provider wait; " + expected)
        }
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

    func testLogTimeKeepsMillisecondsAndDatesOlderEntries() {
        let calendar = chicagoCalendar()
        let now = dateFrom("2026-12-15T18:00:00Z")
        XCTAssertEqual(
            FriendlyDate.logTime(dateFrom("2026-12-15T17:05:09Z"), now: now, calendar: calendar),
            "11:05:09.000 AM")
        XCTAssertEqual(
            FriendlyDate.logTime(dateFrom("2026-12-09T17:05:09Z"), now: now, calendar: calendar),
            "Dec 9, 11:05:09.000 AM")
    }

    // MARK: - Friendly buckets

    func testFriendlyDateBucketsCoverTodayYesterdayTomorrowWeekdaysAndBeyond() {
        let calendar = chicagoCalendar()
        // Monday, Dec 14, 2026 at 9:00 AM CST
        let now = dateFrom("2026-12-14T09:00:00-06:00")

        let cases: [(String, String)] = [
            ("2026-12-14T19:16:00-06:00", "7:16 PM"),
            ("2026-12-14T10:55:00-06:00", "10:55 AM"),
            ("2026-12-13T19:16:00-06:00", "Yesterday 7:16 PM"),
            ("2026-12-13T14:00:00-06:00", "Yesterday 2 PM"),
            ("2026-12-15T14:00:00-06:00", "Tomorrow 2 PM"),
            ("2026-12-15T14:05:00-06:00", "Tomorrow 2:05 PM"),
            // Within +2..+6 days -> weekday
            ("2026-12-17T14:00:00-06:00", "Thursday 2 PM"),
            ("2026-12-20T14:00:00-06:00", "Sunday 2 PM"),
            // +7 days -> short date (never ambiguous with today's weekday)
            ("2026-12-21T14:00:00-06:00", "Dec 21, 2 PM"),
            // Within -6..-2 days -> weekday
            ("2026-12-12T16:30:00-06:00", "Saturday 4:30 PM"),
            ("2026-12-08T14:00:00-06:00", "Tuesday 2 PM"),
            // -7 days -> short date (never ambiguous with today's weekday)
            ("2026-12-07T14:00:00-06:00", "Dec 7, 2 PM"),
            // Beyond +/-6 days in same year -> short date without year
            ("2026-12-22T14:05:00-06:00", "Dec 22, 2:05 PM"),
            ("2026-12-28T14:00:00-06:00", "Dec 28, 2 PM"),
            // Different year -> includes year
            ("2027-01-02T14:00:00-06:00", "Jan 2, 2027, 2 PM"),
            ("2025-12-14T14:00:00-06:00", "Dec 14, 2025, 2 PM"),
        ]

        for (instant, expected) in cases {
            XCTAssertEqual(
                FriendlyDate.format(dateFrom(instant), now: now, calendar: calendar),
                expected,
                instant
            )
        }
    }

    func testIncludeTodayLabelAddsTodayPrefixOnlyForToday() {
        let calendar = chicagoCalendar()
        let now = dateFrom("2026-12-14T09:00:00-06:00")
        XCTAssertEqual(
            FriendlyDate.format(dateFrom("2026-12-14T19:16:00-06:00"), now: now, calendar: calendar, includeTodayLabel: true),
            "Today 7:16 PM"
        )
        XCTAssertEqual(
            FriendlyDate.format(dateFrom("2026-12-13T19:16:00-06:00"), now: now, calendar: calendar, includeTodayLabel: true),
            "Yesterday 7:16 PM"
        )
    }

    func testLocalCalendarAcrossMidnightAndDaylightSavingAndYearBoundary() {
        let calendar = chicagoCalendar()
        // Spring forward in America/Chicago on 2026-03-08: 23-hour day is still Tomorrow.
        XCTAssertEqual(
            FriendlyDate.format(
                dateFrom("2026-03-09T04:30:00Z"),
                now: dateFrom("2026-03-07T23:30:00-06:00"),
                calendar: calendar
            ),
            "Tomorrow 11:30 PM"
        )
        // Cross-year tomorrow shows year.
        XCTAssertEqual(
            FriendlyDate.format(
                dateFrom("2027-01-01T14:00:00-06:00"),
                now: dateFrom("2026-12-31T09:00:00-06:00"),
                calendar: calendar
            ),
            "Jan 1, 2027, 2 PM"
        )
        // Cross-year yesterday shows year.
        XCTAssertEqual(
            FriendlyDate.format(
                dateFrom("2026-12-31T20:00:00-06:00"),
                now: dateFrom("2027-01-01T09:00:00-06:00"),
                calendar: calendar
            ),
            "Dec 31, 2026, 8 PM"
        )
    }

    // MARK: - Date-only

    func testDateOnlyOmitsCurrentYearAndShowsDifferentYear() {
        let calendar = chicagoCalendar()
        let now = dateFrom("2026-12-14T09:00:00-06:00")
        XCTAssertEqual(FriendlyDate.dateOnly(dateFrom("2026-12-28T14:00:00-06:00"), now: now, calendar: calendar), "Dec 28")
        XCTAssertEqual(FriendlyDate.dateOnly(dateFrom("2027-01-02T14:00:00-06:00"), now: now, calendar: calendar), "Jan 2, 2027")
        XCTAssertEqual(FriendlyDate.dateOnly(dateFrom("2025-07-04T12:00:00-05:00"), now: now, calendar: calendar), "Jul 4, 2025")
    }

    func testCalendarDateAndMonthYearOmitCurrentYearAndShowDifferentYear() {
        let calendar = chicagoCalendar()
        let now = dateFrom("2026-12-14T09:00:00-06:00")
        XCTAssertEqual(FriendlyDate.dateOnly(calendarDate: "2026-11-27", now: now, calendar: calendar), "Nov 27")
        XCTAssertEqual(FriendlyDate.dateOnly(calendarDate: "2025-11-27", now: now, calendar: calendar), "Nov 27, 2025")
        XCTAssertNil(FriendlyDate.dateOnly(calendarDate: "not-a-date", now: now, calendar: calendar))

        XCTAssertEqual(FriendlyDate.monthYear(dateFrom("2026-11-02T12:00:00-06:00"), now: now, calendar: calendar), "November")
        XCTAssertEqual(FriendlyDate.monthYear(dateFrom("2026-11-02T12:00:00-06:00"), now: now, calendar: calendar, abbreviated: true), "Nov")
        XCTAssertEqual(FriendlyDate.monthYear(dateFrom("2027-01-15T12:00:00-06:00"), now: now, calendar: calendar), "January 2027")
        XCTAssertEqual(FriendlyDate.monthYear(dateFrom("2027-01-15T12:00:00-06:00"), now: now, calendar: calendar, abbreviated: true), "Jan 2027")
    }

    // MARK: - Relative (past and future)

    func testRelativePastAndFuturePhrasing() {
        let now = Date(timeIntervalSince1970: 1_787_000_000)

        // Around now (including minor clock skew)
        XCTAssertEqual(FriendlyDate.relative(now, now: now), "just now")
        XCTAssertEqual(FriendlyDate.relative(now.addingTimeInterval(-4), now: now), "just now")
        XCTAssertEqual(FriendlyDate.relative(now.addingTimeInterval(4), now: now), "just now")

        // Past
        XCTAssertEqual(FriendlyDate.relative(now.addingTimeInterval(-30), now: now), "30s ago")
        XCTAssertEqual(FriendlyDate.relative(now.addingTimeInterval(-240), now: now), "4 min ago")
        XCTAssertEqual(FriendlyDate.relative(now.addingTimeInterval(-7200), now: now), "2h ago")
        XCTAssertEqual(FriendlyDate.relative(now.addingTimeInterval(-48 * 3600), now: now), "2d ago")

        // Future
        XCTAssertEqual(FriendlyDate.relative(now.addingTimeInterval(30), now: now), "in 30s")
        XCTAssertEqual(FriendlyDate.relative(now.addingTimeInterval(240), now: now), "in 4 min")
        XCTAssertEqual(FriendlyDate.relative(now.addingTimeInterval(3600), now: now), "in 1 hour")
        XCTAssertEqual(FriendlyDate.relative(now.addingTimeInterval(90 * 60), now: now), "in 1 hour")
        XCTAssertEqual(FriendlyDate.relative(now.addingTimeInterval(3 * 3600), now: now), "in 3 hours")
        XCTAssertEqual(FriendlyDate.relative(now.addingTimeInterval(36 * 3600), now: now), "in 1 day")
        XCTAssertEqual(FriendlyDate.relative(now.addingTimeInterval(72 * 3600), now: now), "in 3 days")
    }

    func testRelativeUnitBoundariesForPastAndFuture() {
        let cases: [(Int, String, String)] = [
            (59 * 60, "59 min ago", "in 59 min"),
            (60 * 60, "1h ago", "in 1 hour"),
            (89 * 60, "1h ago", "in 1 hour"),
            (90 * 60, "1h ago", "in 1 hour"),
            (119 * 60, "1h ago", "in 1 hour"),
            (120 * 60, "2h ago", "in 2 hours"),
            (23 * 3600, "23h ago", "in 23 hours"),
            (24 * 3600, "1d ago", "in 1 day"),
            (35 * 3600, "1d ago", "in 1 day"),
            (36 * 3600, "1d ago", "in 1 day"),
            (48 * 3600, "2d ago", "in 2 days"),
        ]
        for (seconds, past, future) in cases {
            XCTAssertEqual(FriendlyDate.relative(elapsedSeconds: seconds), past)
            XCTAssertEqual(FriendlyDate.relative(elapsedSeconds: -seconds), future)
        }
    }

    // MARK: - Exact local tooltip

    func testAbsoluteTooltipIncludesYearSecondsAndTimeZoneOffset() {
        let calendar = chicagoCalendar()
        let date = dateFrom("2026-12-17T14:05:37-06:00")
        let epochInt = Int(date.timeIntervalSince1970)
        let epochInt64 = Int64(epochInt)

        let expected = "Dec 17, 2026 at 2:05:37 PM GMT-06:00"
        XCTAssertEqual(FriendlyDate.absolute(date, calendar: calendar), expected)
        XCTAssertEqual(FriendlyDate.absolute(epochSeconds: epochInt, calendar: calendar), expected)
        XCTAssertEqual(FriendlyDate.absolute(epochSeconds: epochInt64, calendar: calendar), expected)
        XCTAssertEqual(FriendlyDate.absolute("\(epochInt)", calendar: calendar), expected)
        XCTAssertEqual(FriendlyDate.absolute("2026-12-17T20:05:37Z", calendar: calendar), expected)
        XCTAssertNil(FriendlyDate.absolute(epochSeconds: Int?(0), calendar: calendar))
        XCTAssertNil(FriendlyDate.absolute(epochSeconds: Int64?(0), calendar: calendar))
        XCTAssertNil(FriendlyDate.absolute(epochSeconds: Int?(nil), calendar: calendar))
        XCTAssertNil(FriendlyDate.absolute("not-a-timestamp", calendar: calendar))
    }

    // MARK: - Input parsing (Int, Int64, decimal String, ISO-8601 / RFC 3339, SQLite UTC)

    func testParsesAllSupportedInputFormats() {
        let calendar = chicagoCalendar()
        let now = dateFrom("2026-12-14T09:00:00-06:00")
        let target = dateFrom("2026-12-17T14:05:37-06:00")
        let epochInt = Int(target.timeIntervalSince1970)
        let epochInt64 = Int64(epochInt)

        XCTAssertEqual(FriendlyDate.format(epochSeconds: epochInt, now: now, calendar: calendar), "Thursday 2:05 PM")
        XCTAssertEqual(FriendlyDate.format(epochSeconds: epochInt64, now: now, calendar: calendar), "Thursday 2:05 PM")
        XCTAssertEqual(FriendlyDate.format("\(epochInt)", now: now, calendar: calendar), "Thursday 2:05 PM")
        XCTAssertEqual(FriendlyDate.format("\(epochInt).456", now: now, calendar: calendar), "Thursday 2:05 PM")
        XCTAssertEqual(FriendlyDate.format("2026-12-17T20:05:37Z", now: now, calendar: calendar), "Thursday 2:05 PM")
        XCTAssertEqual(FriendlyDate.format("2026-12-17T20:05:37.123456789Z", now: now, calendar: calendar), "Thursday 2:05 PM")
        XCTAssertEqual(FriendlyDate.format("2026-12-17 20:05:37", now: now, calendar: calendar), "Thursday 2:05 PM")

        // Invalid / zero inputs return nil; display(_:) falls back to raw input.
        XCTAssertNil(FriendlyDate.parse(""))
        XCTAssertNil(FriendlyDate.parse("0"))
        XCTAssertNil(FriendlyDate.parse("-5"))
        XCTAssertNil(FriendlyDate.parse("abc"))
        XCTAssertEqual(FriendlyDate.display("not-a-date", now: now, calendar: calendar), "not-a-date")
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
