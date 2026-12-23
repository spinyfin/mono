import Foundation

/// User-facing date and time formatter for the Boss iOS app.
///
/// Every visible timestamp uses the user's local calendar and time zone and
/// omits the current year. Pair ``format`` with ``absolute`` when a longer
/// exact instant is useful.
enum FriendlyDate {
    static func parse(epochSeconds: Int) -> Date? {
        guard epochSeconds > 0 else { return nil }
        return Date(timeIntervalSince1970: TimeInterval(epochSeconds))
    }

    static func parse(epochSeconds: Int64) -> Date? {
        guard epochSeconds > 0 else { return nil }
        return Date(timeIntervalSince1970: TimeInterval(epochSeconds))
    }

    /// Decimal epoch seconds, ISO-8601 / RFC 3339, or SQLite UTC
    /// `"YYYY-MM-DD HH:MM:SS"`.
    static func parse(_ raw: String) -> Date? {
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
        return parseSQLiteUTC(trimmed)
    }

    /// Local buckets relative to `now`: `"7:16 PM"`, `"Yesterday 7:16 PM"`,
    /// `"Thursday 2 PM"`, `"Dec 28, 2 PM"`, or `"Jan 2, 2027, 2 PM"`.
    static func format(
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
        let formatter = makeFormatter(calendar: calendar)

        if dayDelta == 0 {
            formatter.dateFormat = includeTodayLabel ? "'Today' h:mm a" : "h:mm a"
            return formatter.string(from: date)
        }

        let time = calendar.component(.minute, from: date) == 0 ? "h a" : "h:mm a"
        if !sameYear {
            formatter.dateFormat = "MMM d, yyyy, " + time
        } else if dayDelta == -1 {
            formatter.dateFormat = "'Yesterday' " + time
        } else if dayDelta == 1 {
            formatter.dateFormat = "'Tomorrow' " + time
        } else if (-6 ... -2).contains(dayDelta) || (2 ... 6).contains(dayDelta) {
            formatter.dateFormat = "EEEE " + time
        } else {
            formatter.dateFormat = "MMM d, " + time
        }
        return formatter.string(from: date)
    }

    static func format(
        epochSeconds: Int64?,
        now: Date = Date(),
        calendar: Calendar = .current,
        includeTodayLabel: Bool = false
    ) -> String? {
        guard let epochSeconds, let date = parse(epochSeconds: epochSeconds) else { return nil }
        return format(date, now: now, calendar: calendar, includeTodayLabel: includeTodayLabel)
    }

    static func format(
        _ raw: String?,
        now: Date = Date(),
        calendar: Calendar = .current,
        includeTodayLabel: Bool = false
    ) -> String? {
        guard let raw, let date = parse(raw) else { return nil }
        return format(date, now: now, calendar: calendar, includeTodayLabel: includeTodayLabel)
    }

    static func dateOnly(
        _ date: Date,
        now: Date = Date(),
        calendar: Calendar = .current
    ) -> String {
        let sameYear = calendar.component(.year, from: date) == calendar.component(.year, from: now)
        let formatter = makeFormatter(calendar: calendar)
        formatter.dateFormat = sameYear ? "MMM d" : "MMM d, yyyy"
        return formatter.string(from: date)
    }

    /// `"just now"`, `"4 min ago"`, `"2h ago"`, `"in 15 min"`.
    static func relative(_ date: Date, now: Date = Date()) -> String {
        relative(elapsedSeconds: Int(now.timeIntervalSince(date)))
    }

    static func relative(elapsedSeconds seconds: Int) -> String {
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

    static func relative(epochSeconds: Int64?, now: Date = Date()) -> String? {
        guard let epochSeconds, let date = parse(epochSeconds: epochSeconds) else { return nil }
        return relative(date, now: now)
    }

    /// Exact local instant including year, seconds, and UTC offset.
    static func absolute(_ date: Date, calendar: Calendar = .current) -> String {
        let formatter = makeFormatter(calendar: calendar)
        formatter.dateFormat = "MMM d, yyyy 'at' h:mm:ss a OOOO"
        return formatter.string(from: date)
    }

    static func absolute(epochSeconds: Int64?, calendar: Calendar = .current) -> String? {
        guard let epochSeconds, let date = parse(epochSeconds: epochSeconds) else { return nil }
        return absolute(date, calendar: calendar)
    }

    static func absolute(_ raw: String?, calendar: Calendar = .current) -> String? {
        guard let raw, let date = parse(raw) else { return nil }
        return absolute(date, calendar: calendar)
    }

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

    private static func makeFormatter(calendar: Calendar) -> DateFormatter {
        let formatter = DateFormatter()
        formatter.locale = Locale(identifier: "en_US_POSIX")
        formatter.calendar = calendar
        formatter.timeZone = calendar.timeZone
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
        let formatter = DateFormatter()
        formatter.locale = Locale(identifier: "en_US_POSIX")
        formatter.timeZone = TimeZone(secondsFromGMT: 0)
        formatter.dateFormat = raw.count == 23 ? "yyyy-MM-dd HH:mm:ss.SSS" : "yyyy-MM-dd HH:mm:ss"
        return formatter.date(from: raw)
    }
}
