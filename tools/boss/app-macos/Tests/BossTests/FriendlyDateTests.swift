import Foundation
import XCTest

@testable import Boss

final class FriendlyDateTests: XCTestCase {
    func testScheduledResumeUsesRelativeLocalAndElapsedPhrasing() {
        let now = Date(timeIntervalSince1970: 1_797_294_480)
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = TimeZone(secondsFromGMT: -6 * 3600)!
        func caption(_ offset: Int64) -> String {
            FriendlyDate.scheduledAction(
                reason: "waiting on Kiro rate limit",
                epochSeconds: Int64(now.timeIntervalSince1970) + offset,
                action: "resumes", now: now, calendar: calendar
            )
        }
        XCTAssertEqual(caption(1500), "waiting on Kiro rate limit; resumes in 25 min")
        XCTAssertEqual(caption(30), "waiting on Kiro rate limit; resumes in less than a minute")
        XCTAssertEqual(caption(0), "waiting on Kiro rate limit; resuming now")
        XCTAssertEqual(caption(-300), "waiting on Kiro rate limit; resuming now")
        let later = now.addingTimeInterval(7200)
        XCTAssertEqual(caption(7200), "waiting on Kiro rate limit; resumes at " + FriendlyDate.format(later, now: now, calendar: calendar))
        XCTAssertEqual(FriendlyDate.scheduledAction(reason: "recovering", epochSeconds: nil, action: "resumes"), "recovering")
    }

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
