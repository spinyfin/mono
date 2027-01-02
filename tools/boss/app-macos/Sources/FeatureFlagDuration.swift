import Foundation

/// Pure formatting helpers for how long an engine feature flag has been in
/// its current effective state. Kept free of SwiftUI so duration and local
/// time-zone formatting can be unit-tested deterministically.
enum FeatureFlagDuration {
    /// Incremented whenever ``tooltip(enabled:sinceEpochS:exact:timeZone:)``
    /// runs. Hosted tests assert row evaluation does not format tooltips.
    nonisolated(unsafe) static var tooltipCallCount = 0
    static func resetTooltipCallCount() { tooltipCallCount = 0 }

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
        timeZone: TimeZone = .current
    ) -> String? {
        guard let sinceEpochS else { return nil }
        let state = enabled ? "On" : "Off"
        let sinceDate = Date(timeIntervalSince1970: TimeInterval(sinceEpochS))
        if exact {
            let elapsed = max(0, Int(now.timeIntervalSince(sinceDate)))
            return "\(state) for \(formatElapsed(seconds: elapsed))"
        }
        let dateText = FriendlyDate.dateOnly(sinceDate, now: now, calendar: calendar(timeZone))
        return "\(state) since at least \(dateText)"
    }

    static func label(
        for flag: FeatureFlag,
        now: Date = Date(),
        timeZone: TimeZone = .current
    ) -> String? {
        label(
            enabled: flag.enabled,
            sinceEpochS: flag.stateSinceEpochS,
            exact: flag.stateSinceExact,
            now: now,
            timeZone: timeZone
        )
    }

    /// Exact timestamp tooltip in the user's local time zone.
    static func tooltip(
        enabled: Bool,
        sinceEpochS: Int64?,
        exact: Bool,
        timeZone: TimeZone = .current
    ) -> String? {
        tooltipCallCount += 1
        guard let sinceEpochS else { return nil }
        let sinceDate = Date(timeIntervalSince1970: TimeInterval(sinceEpochS))
        let state = enabled ? "ON" : "OFF"
        let formatted = FriendlyDate.absolute(sinceDate, calendar: calendar(timeZone))
        if exact {
            return "Last changed to \(state) on \(formatted)"
        }
        return "First seen \(state) on \(formatted) (no change recorded since)"
    }

    static func tooltip(
        for flag: FeatureFlag,
        timeZone: TimeZone = .current
    ) -> String? {
        tooltip(
            enabled: flag.enabled,
            sinceEpochS: flag.stateSinceEpochS,
            exact: flag.stateSinceExact,
            timeZone: timeZone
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

    private static func calendar(_ timeZone: TimeZone) -> Calendar {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = timeZone
        return calendar
    }
}
