import Foundation

/// Pure formatting helpers for how long an engine feature flag has been in
/// its current effective state. Kept free of SwiftUI so duration and local
/// time-zone formatting can be unit-tested deterministically.
enum FeatureFlagDuration {
    /// Short status phrase rendered next to a flag in Feature Flags settings:
    /// - Exact transition observed: `"On for 12 days"`, `"Off for 3 hours"`,
    ///   `"On for 15 minutes"`, `"Off for <1 minute"`.
    /// - Lower bound (never changed since recorded): `"Off since at least Dec 2"`
    ///   (or `"Off since at least Dec 2, 2025"` when in a different calendar year).
    /// Returns `nil` when talking to an older engine without `state_since_epoch_s`.
    static func label(
        enabled: Bool,
        sinceEpochS: Int64?,
        exact: Bool,
        now: Date = Date(),
        timeZone: TimeZone = .current,
        locale: Locale = Locale(identifier: "en_US_POSIX")
    ) -> String? {
        guard let sinceEpochS else { return nil }
        let state = enabled ? "On" : "Off"
        let sinceDate = Date(timeIntervalSince1970: TimeInterval(sinceEpochS))
        if exact {
            let elapsed = max(0, Int(now.timeIntervalSince(sinceDate)))
            return "\(state) for \(formatElapsed(seconds: elapsed))"
        }
        let dateText = formatShortDate(sinceDate, now: now, timeZone: timeZone, locale: locale)
        return "\(state) since at least \(dateText)"
    }

    static func label(
        for flag: FeatureFlag,
        now: Date = Date(),
        timeZone: TimeZone = .current,
        locale: Locale = Locale(identifier: "en_US_POSIX")
    ) -> String? {
        label(
            enabled: flag.enabled,
            sinceEpochS: flag.stateSinceEpochS,
            exact: flag.stateSinceExact,
            now: now,
            timeZone: timeZone,
            locale: locale
        )
    }

    /// Exact timestamp tooltip in the user's local time zone.
    static func tooltip(
        enabled: Bool,
        sinceEpochS: Int64?,
        exact: Bool,
        timeZone: TimeZone = .current,
        locale: Locale = Locale(identifier: "en_US_POSIX")
    ) -> String? {
        guard let sinceEpochS else { return nil }
        let sinceDate = Date(timeIntervalSince1970: TimeInterval(sinceEpochS))
        let state = enabled ? "ON" : "OFF"
        let formatted = formatFullTimestamp(sinceDate, timeZone: timeZone, locale: locale)
        if exact {
            return "Last changed to \(state) on \(formatted)"
        }
        return "First seen \(state) on \(formatted) (no change recorded since)"
    }

    static func tooltip(
        for flag: FeatureFlag,
        timeZone: TimeZone = .current,
        locale: Locale = Locale(identifier: "en_US_POSIX")
    ) -> String? {
        tooltip(
            enabled: flag.enabled,
            sinceEpochS: flag.stateSinceEpochS,
            exact: flag.stateSinceExact,
            timeZone: timeZone,
            locale: locale
        )
    }

    static func formatElapsed(seconds: Int) -> String {
        let clamped = max(0, seconds)
        if clamped < 60 {
            return "<1 minute"
        }
        let minutes = clamped / 60
        if minutes < 60 {
            return minutes == 1 ? "1 minute" : "\(minutes) minutes"
        }
        let hours = minutes / 60
        if hours < 24 {
            return hours == 1 ? "1 hour" : "\(hours) hours"
        }
        let days = hours / 24
        return days == 1 ? "1 day" : "\(days) days"
    }

    private static func formatShortDate(
        _ date: Date,
        now: Date,
        timeZone: TimeZone,
        locale: Locale
    ) -> String {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = timeZone
        let sameYear = calendar.component(.year, from: date) == calendar.component(.year, from: now)
        let formatter = DateFormatter()
        formatter.calendar = calendar
        formatter.timeZone = timeZone
        formatter.locale = locale
        formatter.dateFormat = sameYear ? "MMM d" : "MMM d, yyyy"
        return formatter.string(from: date)
    }

    private static func formatFullTimestamp(
        _ date: Date,
        timeZone: TimeZone,
        locale: Locale
    ) -> String {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = timeZone
        let formatter = DateFormatter()
        formatter.calendar = calendar
        formatter.timeZone = timeZone
        formatter.locale = locale
        formatter.dateStyle = .medium
        formatter.timeStyle = .long
        return formatter.string(from: date)
    }
}
