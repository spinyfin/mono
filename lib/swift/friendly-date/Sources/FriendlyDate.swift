import Foundation

/// Sole user-facing date and time formatter for the Boss macOS and iOS apps.
///
/// Every user-visible timestamp renders in the user's local calendar and time
/// zone, omits the current year, and pairs with ``absolute(_:calendar:)`` in a
/// `.help(...)` tooltip so the exact local instant (seconds + UTC offset) is
/// always one hover away. See `tools/boss/app-macos/AGENTS.md`.
public enum FriendlyDate {
    private struct FormatterKey: Hashable {
        let format: String
        let calendarIdentifier: Calendar.Identifier
        let timeZone: TimeZone
        let isLenient: Bool
    }

    private static let formatterLock = NSLock()
    private nonisolated(unsafe) static var formatterCache: [FormatterKey: DateFormatter] = [:]
    private nonisolated(unsafe) static var formatterCreations = 0

    /// Number of `DateFormatter` instances created so far. Reuse means this
    /// stays bounded by the distinct format/calendar combinations in use.
    public static var formatterCreationCount: Int {
        formatterLock.lock()
        defer { formatterLock.unlock() }
        return formatterCreations
    }

    // MARK: - Parsing

    public static func parse(epochSeconds: Int) -> Date? {
        guard epochSeconds > 0 else { return nil }
        return Date(timeIntervalSince1970: TimeInterval(epochSeconds))
    }

    public static func parse(epochSeconds: Int64) -> Date? {
        guard epochSeconds > 0 else { return nil }
        return Date(timeIntervalSince1970: TimeInterval(epochSeconds))
    }

    /// Parses decimal epoch seconds (integer or fractional) or ISO-8601 / RFC 3339
    /// strings (with or without fractional seconds), as well as SQLite UTC
    /// `"YYYY-MM-DD HH:MM:SS"` strings.
    public static func parse(_ raw: String) -> Date? {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return nil }

        if isDecimalEpochString(trimmed),
           let seconds = TimeInterval(trimmed),
           seconds.isFinite,
           seconds > 0
        {
            return Date(timeIntervalSince1970: seconds)
        }

        let normalized = normalizeFractionalSeconds(trimmed)
        if let date = fractionalISOParser.date(from: normalized) {
            return date
        }

        if let date = plainISOParser.date(from: trimmed) {
            return date
        }

        if let date = parseSQLiteUTC(trimmed) {
            return date
        }

        return nil
    }

    /// RFC 3339 form of an instant, for app-composed prose that
    /// `FriendlyDateProse.engine` localizes when it is rendered.
    public static func rfc3339(_ date: Date) -> String {
        plainISOParser.string(from: date)
    }

    // MARK: - Friendly date + time

    /// Formats a local instant into friendly buckets relative to `now`:
    /// - Today: `"7:16 PM"` (or `"Today 7:16 PM"` when `includeTodayLabel` is true)
    /// - Yesterday / Tomorrow (same year): `"Yesterday 7:16 PM"` / `"Tomorrow 2 PM"`
    /// - Within ±6 calendar days (same year): `"Thursday 2 PM"`
    /// - Beyond ±6 calendar days (same year): `"Dec 28, 2 PM"`
    /// - Different calendar year: `"Jan 2, 2027, 2 PM"`
    ///
    /// Calendar-day buckets remain stable across daylight-saving transitions.
    public static func format(
        _ date: Date,
        now: Date = Date(),
        calendar: Calendar = .current,
        includeTodayLabel: Bool = false
    ) -> String {
        let dayDelta = calendar.dateComponents(
            [.day],
            from: calendar.startOfDay(for: now),
            to: calendar.startOfDay(for: date)
        ).day ?? 0
        let sameYear = calendar.component(.year, from: date) == calendar.component(.year, from: now)
        if dayDelta == 0 {
            let format = includeTodayLabel ? "'Today' h:mm a" : "h:mm a"
            return formatter(format: format, calendar: calendar).string(from: date)
        }

        let time = calendar.component(.minute, from: date) == 0 ? "h a" : "h:mm a"
        let format: String
        if !sameYear {
            format = "MMM d, yyyy, " + time
        } else if dayDelta == -1 {
            format = "'Yesterday' " + time
        } else if dayDelta == 1 {
            format = "'Tomorrow' " + time
        } else if (-6 ... -2).contains(dayDelta) || (2 ... 6).contains(dayDelta) {
            format = "EEEE " + time
        } else {
            format = "MMM d, " + time
        }
        return formatter(format: format, calendar: calendar).string(from: date)
    }

    public static func format(
        epochSeconds: Int?,
        now: Date = Date(),
        calendar: Calendar = .current,
        includeTodayLabel: Bool = false
    ) -> String? {
        guard let epochSeconds, let date = parse(epochSeconds: epochSeconds) else { return nil }
        return format(date, now: now, calendar: calendar, includeTodayLabel: includeTodayLabel)
    }

    public static func format(
        epochSeconds: Int64?,
        now: Date = Date(),
        calendar: Calendar = .current,
        includeTodayLabel: Bool = false
    ) -> String? {
        guard let epochSeconds, let date = parse(epochSeconds: epochSeconds) else { return nil }
        return format(date, now: now, calendar: calendar, includeTodayLabel: includeTodayLabel)
    }

    public static func format(
        _ raw: String?,
        now: Date = Date(),
        calendar: Calendar = .current,
        includeTodayLabel: Bool = false
    ) -> String? {
        guard let raw, let date = parse(raw) else { return nil }
        return format(date, now: now, calendar: calendar, includeTodayLabel: includeTodayLabel)
    }

    /// Formats a raw timestamp string for display, falling back to `raw` only if
    /// the input cannot be parsed as an instant.
    public static func display(
        _ raw: String,
        now: Date = Date(),
        calendar: Calendar = .current,
        includeTodayLabel: Bool = false
    ) -> String {
        format(raw, now: now, calendar: calendar, includeTodayLabel: includeTodayLabel) ?? raw
    }

    // MARK: - Date-only

    /// Short local date omitting the current year (`"Dec 28"`), adding the year
    /// only when it differs from `now`'s year (`"Jan 2, 2027"`).
    public static func dateOnly(
        _ date: Date,
        now: Date = Date(),
        calendar: Calendar = .current
    ) -> String {
        let sameYear = calendar.component(.year, from: date) == calendar.component(.year, from: now)
        let format = sameYear ? "MMM d" : "MMM d, yyyy"
        return formatter(format: format, calendar: calendar).string(from: date)
    }

    /// Day-section header omitting the current year: `"Today"`, `"Yesterday"`,
    /// `"Tomorrow"`, `"December 10"` (same year), or `"December 10, 2025"`
    /// (different year).
    public static func dayHeader(
        _ date: Date,
        now: Date = Date(),
        calendar: Calendar = .current
    ) -> String {
        let dayDelta = calendar.dateComponents(
            [.day],
            from: calendar.startOfDay(for: now),
            to: calendar.startOfDay(for: date)
        ).day ?? 0
        if dayDelta == 0 { return "Today" }
        if dayDelta == -1 { return "Yesterday" }
        if dayDelta == 1 { return "Tomorrow" }
        let sameYear = calendar.component(.year, from: date) == calendar.component(.year, from: now)
        let format = sameYear ? "MMMM d" : "MMMM d, yyyy"
        return formatter(format: format, calendar: calendar).string(from: date)
    }

    /// Local clock time without a date prefix (`"7:16 PM"`). Pair with
    /// ``absolute(_:calendar:)`` in `.help(...)`.
    public static func timeOnly(
        _ date: Date,
        calendar: Calendar = .current
    ) -> String {
        formatter(format: "h:mm a", calendar: calendar).string(from: date)
    }

    /// Millisecond-precision clock time for diagnostic timelines (engine log,
    /// activity log, UI stalls): `"7:16:05.123 PM"` today, `"Dec 9, 7:16:05.123 PM"`
    /// otherwise. Pair with ``absolute(_:calendar:)`` in `.help(...)`.
    public static func logTime(
        _ date: Date,
        now: Date = Date(),
        calendar: Calendar = .current
    ) -> String {
        let time = formatter(format: "h:mm:ss.SSS a", calendar: calendar).string(from: date)
        if calendar.isDate(date, inSameDayAs: now) { return time }
        return "\(dateOnly(date, now: now, calendar: calendar)), \(time)"
    }

    /// Full weekday name (`"Thursday"`) for day-section headers.
    public static func weekdayName(_ date: Date, calendar: Calendar = .current) -> String {
        formatter(format: "EEEE", calendar: calendar).string(from: date)
    }

    public static func dateOnly(
        epochSeconds: Int?,
        now: Date = Date(),
        calendar: Calendar = .current
    ) -> String? {
        guard let epochSeconds, let date = parse(epochSeconds: epochSeconds) else { return nil }
        return dateOnly(date, now: now, calendar: calendar)
    }

    public static func dateOnly(
        epochSeconds: Int64?,
        now: Date = Date(),
        calendar: Calendar = .current
    ) -> String? {
        guard let epochSeconds, let date = parse(epochSeconds: epochSeconds) else { return nil }
        return dateOnly(date, now: now, calendar: calendar)
    }

    public static func dateOnly(
        _ raw: String?,
        now: Date = Date(),
        calendar: Calendar = .current
    ) -> String? {
        guard let raw, let date = parse(raw) else { return nil }
        return dateOnly(date, now: now, calendar: calendar)
    }

    /// Formats a calendar-date string (`"YYYY-MM-DD"`) without time-zone day
    /// shifting, omitting the current year (`"Nov 27"`) and showing different
    /// years (`"Nov 27, 2025"`).
    public static func dateOnly(
        calendarDate raw: String?,
        now: Date = Date(),
        calendar: Calendar = .current
    ) -> String? {
        guard let raw else { return nil }
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard trimmed.count == 10 else { return nil }
        let parser = formatter(format: "yyyy-MM-dd", calendar: calendar)
        guard let date = parser.date(from: trimmed) else { return nil }
        return dateOnly(date, now: now, calendar: calendar)
    }

    /// Exact calendar date for prose hover detail, without inventing an instant.
    public static func calendarDateDetail(_ raw: String, calendar: Calendar = .current) -> String? {
        let parser = formatter(format: "yyyy-MM-dd", calendar: calendar, isLenient: false)
        guard let date = parser.date(from: raw), parser.string(from: date) == raw else { return nil }
        return formatter(format: "MMM d, yyyy", calendar: calendar).string(from: date)
    }

    /// Formats a local month label, omitting the current year (`"November"` or
    /// `"Nov"`) and showing the year only when it differs (`"November 2027"` or
    /// `"Nov 2027"`).
    public static func monthYear(
        _ date: Date,
        now: Date = Date(),
        calendar: Calendar = .current,
        abbreviated: Bool = false
    ) -> String {
        let sameYear = calendar.component(.year, from: date) == calendar.component(.year, from: now)
        let format: String
        if abbreviated {
            format = sameYear ? "MMM" : "MMM yyyy"
        } else {
            format = sameYear ? "MMMM" : "MMMM yyyy"
        }
        return formatter(format: format, calendar: calendar).string(from: date)
    }

    // MARK: - Relative (past and future)

    /// Relative phrasing for recency (`"just now"`, `"4 min ago"`, `"2h ago"`,
    /// `"3d ago"`) and countdowns (`"in 30s"`, `"in 15 min"`, `"in 3 hours"`,
    /// `"in 2 days"`).
    public static func relative(_ date: Date, now: Date = Date()) -> String {
        relative(elapsedSeconds: Int(now.timeIntervalSince(date)))
    }

    /// Formats an elapsed-seconds delta (`now - date`): positive for past
    /// instants, negative for future instants.
    public static func relative(elapsedSeconds seconds: Int) -> String {
        if abs(seconds) < 5 { return "just now" }
        if seconds > 0 {
            if seconds < 90 { return "\(seconds)s ago" }
            let minutes = seconds / 60
            if minutes < 60 { return "\(minutes) min ago" }
            let hours = minutes / 60
            if hours < 24 { return "\(hours)h ago" }
            return "\(hours / 24)d ago"
        }
        let ahead = -seconds
        if ahead < 90 { return "in \(ahead)s" }
        let minutes = ahead / 60
        if minutes < 60 { return "in \(minutes) min" }
        let hours = minutes / 60
        if hours < 24 {
            return hours == 1 ? "in 1 hour" : "in \(hours) hours"
        }
        let days = hours / 24
        return days == 1 ? "in 1 day" : "in \(days) days"
    }

    /// A fixed backoff, as opposed to a countdown: `"shortly"` below five
    /// seconds, otherwise `"after a 40s delay"`.
    public static func retryDelay(seconds: Int) -> String {
        if seconds < 5 { return "shortly" }
        if seconds < 90 { return "after a \(seconds)s delay" }
        return "after a \(seconds / 60) min delay"
    }

    public static func relative(epochSeconds: Int?, now: Date = Date()) -> String? {
        guard let epochSeconds, let date = parse(epochSeconds: epochSeconds) else { return nil }
        return relative(date, now: now)
    }

    public static func relative(epochSeconds: Int64?, now: Date = Date()) -> String? {
        guard let epochSeconds, let date = parse(epochSeconds: epochSeconds) else { return nil }
        return relative(date, now: now)
    }

    public static func relative(_ raw: String?, now: Date = Date()) -> String? {
        guard let raw, let date = parse(raw) else { return nil }
        return relative(date, now: now)
    }

    /// A scheduled action stays truthful even while the engine is still retrying.
    public static func scheduledAction(
        reason: String, epochSeconds: Int64?, action: String,
        now: Date = Date(), calendar: Calendar = .current
    ) -> String {
        guard let epochSeconds, let date = parse(epochSeconds: epochSeconds) else { return reason }
        let ahead = date.timeIntervalSince(now)
        if ahead <= 0 {
            return "\(reason); \(action == "resumes" ? "resuming now" : "retrying now")"
        }
        if ahead < 60 { return "\(reason); \(action) in less than a minute" }
        let prefix = calendar.isDate(date, inSameDayAs: now) ? "at " : ""
        let when = ahead < 3600 ? relative(date, now: now) : prefix + format(date, now: now, calendar: calendar)
        return "\(reason); \(action) \(when)"
    }

    // MARK: - Exact local hover tooltip

    /// Exact local timestamp for `.help(...)` tooltips, including year, seconds,
    /// and UTC offset: `"Dec 17, 2026 at 2:05:37 PM GMT-06:00"`.
    public static func absolute(_ date: Date, calendar: Calendar = .current) -> String {
        formatter(format: "MMM d, yyyy 'at' h:mm:ss a OOOO", calendar: calendar).string(from: date)
    }

    public static func absolute(epochSeconds: Int?, calendar: Calendar = .current) -> String? {
        guard let epochSeconds, let date = parse(epochSeconds: epochSeconds) else { return nil }
        return absolute(date, calendar: calendar)
    }

    public static func absolute(epochSeconds: Int64?, calendar: Calendar = .current) -> String? {
        guard let epochSeconds, let date = parse(epochSeconds: epochSeconds) else { return nil }
        return absolute(date, calendar: calendar)
    }

    public static func absolute(_ raw: String?, calendar: Calendar = .current) -> String? {
        guard let raw, let date = parse(raw) else { return nil }
        return absolute(date, calendar: calendar)
    }

    // MARK: - Helpers

    // ISO8601DateFormatter parsing is thread-safe. Keep immutable configured
    // instances: board sorting parses many timestamps and constructing an ICU
    // formatter per comparison makes large boards unresponsive.
    private nonisolated(unsafe) static let fractionalISOParser: ISO8601DateFormatter = {
        let parser = ISO8601DateFormatter()
        parser.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        return parser
    }()

    private nonisolated(unsafe) static let plainISOParser: ISO8601DateFormatter = {
        let parser = ISO8601DateFormatter()
        parser.formatOptions = [.withInternetDateTime]
        return parser
    }()

    private static func formatter(
        format: String,
        calendar: Calendar,
        isLenient: Bool = false
    ) -> DateFormatter {
        let key = FormatterKey(
            format: format,
            calendarIdentifier: calendar.identifier,
            timeZone: calendar.timeZone,
            isLenient: isLenient
        )
        formatterLock.lock()
        defer { formatterLock.unlock() }
        if let cached = formatterCache[key] { return cached }
        let formatter = DateFormatter()
        formatter.locale = Locale(identifier: "en_US_POSIX")
        formatter.calendar = calendar
        formatter.timeZone = calendar.timeZone
        formatter.dateFormat = format
        formatter.isLenient = isLenient
        formatterCache[key] = formatter
        formatterCreations += 1
        return formatter
    }

    private static func isDecimalEpochString(_ value: String) -> Bool {
        var sawDigit = false
        var sawDot = false
        for scalar in value.unicodeScalars {
            if scalar >= "0" && scalar <= "9" {
                sawDigit = true
            } else if scalar == ".", !sawDot, sawDigit {
                sawDot = true
            } else {
                return false
            }
        }
        return sawDigit && !value.hasSuffix(".")
    }

    /// Truncates sub-millisecond fractional digits (e.g. Rust chrono nanosecond
    /// RFC 3339 strings) to 3 digits so `ISO8601DateFormatter` parses them reliably.
    private static func normalizeFractionalSeconds(_ raw: String) -> String {
        guard let dotIndex = raw.firstIndex(of: ".") else { return raw }
        let afterDot = raw.index(after: dotIndex)
        var endDigits = afterDot
        while endDigits < raw.endIndex, raw[endDigits].isASCII, raw[endDigits].isNumber {
            endDigits = raw.index(after: endDigits)
        }
        let digitCount = raw.distance(from: afterDot, to: endDigits)
        guard digitCount > 3 else { return raw }
        let truncatedEnd = raw.index(afterDot, offsetBy: 3)
        return String(raw[..<truncatedEnd]) + String(raw[endDigits...])
    }

    private static func parseSQLiteUTC(_ raw: String) -> Date? {
        guard raw.count == 19 || raw.count == 23 else { return nil }
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = TimeZone(secondsFromGMT: 0) ?? .gmt
        let format = raw.count == 23 ? "yyyy-MM-dd HH:mm:ss.SSS" : "yyyy-MM-dd HH:mm:ss"
        return formatter(format: format, calendar: calendar).date(from: raw)
    }
}
