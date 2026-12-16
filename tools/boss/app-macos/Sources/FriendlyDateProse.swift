import Foundation
import SwiftUI

/// Dates embedded in engine-authored prose, with hover detail for only the
/// values present in that prose. Calendar dates retain their day in every zone.
struct FriendlyDateProse {
    let text: String
    let help: String

    private static let dates = try! NSRegularExpression(
        pattern: #"\b\d{4}-\d{2}-\d{2}(?:[Tt]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:[Zz]|[+-]\d{2}:\d{2}))?\b"#
    )

    /// Full instants only: RFC 3339 with a zone, the `YYYY-MM-DD HH:MM UTC`
    /// form older engine builds persisted, and the `[tag] epoch N:` stamp on
    /// audit lines appended to descriptions. The lookarounds leave paths, URLs,
    /// query strings, and filenames alone.
    private static let instants = try! NSRegularExpression(
        pattern: #"(?<![\w/=.-])\d{4}-\d{2}-\d{2}(?:[Tt]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:[Zz]|[+-]\d{2}:\d{2})| \d{2}:\d{2}(?::\d{2}(?:\.\d+)?)? UTC)(?![\w/-]|\.\w)|(?<=\] )epoch \d{9,11}(?=:)"#
    )

    private static let codeSpans = try! NSRegularExpression(pattern: #"```[\s\S]*?```|`[^`\n]*`"#)

    init(_ raw: String, now: Date = Date(), calendar: Calendar = .current) {
        self.init(raw, matching: Self.dates, skipping: [], now: now, calendar: calendar)
    }

    /// Engine-composed display text (attention bodies, status tooltips,
    /// condition evidence, error strings) that the app shows as written. The
    /// engine writes instants as RFC 3339; this localizes them for the viewer.
    /// Bare calendar dates and anything inside Markdown code stay verbatim.
    static func engine(_ raw: String, now: Date = Date(), calendar: Calendar = .current) -> FriendlyDateProse {
        // Cheap rejection: these strings are re-rendered often and rarely carry a date.
        guard raw.contains("-") || raw.contains("] epoch ") else { return FriendlyDateProse(text: raw, help: "") }
        let code = codeSpans.matches(in: raw, range: NSRange(raw.startIndex..., in: raw)).map(\.range)
        return FriendlyDateProse(raw, matching: instants, skipping: code, now: now, calendar: calendar)
    }

    private init(text: String, help: String) {
        self.text = text
        self.help = help
    }

    private init(
        _ raw: String, matching pattern: NSRegularExpression, skipping: [NSRange],
        now: Date, calendar: Calendar
    ) {
        var text = raw
        var details: [String] = []
        let matches = pattern.matches(in: raw, range: NSRange(raw.startIndex..., in: raw))
        // Replace from the end to preserve the ranges in the original prose.
        for match in matches.reversed() {
            if skipping.contains(where: { NSIntersectionRange($0, match.range).length > 0 }) { continue }
            guard let range = Range(match.range, in: text) else { continue }
            let value = String(text[range])
            let display: String
            let detail: String
            if value.count == 10 {
                guard let date = FriendlyDate.dateOnly(calendarDate: value, now: now, calendar: calendar),
                      let exact = FriendlyDate.calendarDateDetail(value, calendar: calendar) else { continue }
                display = date
                detail = exact
            } else {
                guard let date = Self.instant(value) else { continue }
                display = FriendlyDate.format(date, now: now, calendar: calendar)
                detail = FriendlyDate.absolute(date, calendar: calendar)
            }
            text.replaceSubrange(range, with: display)
            details.insert(detail, at: 0)
        }
        self.text = text
        var seen = Set<String>()
        help = details.filter { seen.insert($0).inserted }.joined(separator: "\n")
    }

    private static func instant(_ value: String) -> Date? {
        if value.hasPrefix("epoch ") { return FriendlyDate.parse(String(value.dropFirst(6))) }
        return FriendlyDate.parse(rfc3339(value))
    }

    private static func rfc3339(_ value: String) -> String {
        guard value.hasSuffix(" UTC") else { return value }
        var instant = value.dropLast(4).replacingOccurrences(of: " ", with: "T")
        if instant.count == 16 { instant += ":00" }
        return instant + "Z"
    }
}

/// `Text` for an engine-composed string: instants localized, exact local time
/// on hover. See ``FriendlyDateProse/engine(_:now:calendar:)``.
struct EngineText: View {
    private let prose: FriendlyDateProse

    init(_ raw: String) {
        prose = .engine(raw)
    }

    var body: some View {
        if prose.help.isEmpty {
            Text(prose.text)
        } else {
            Text(prose.text).help(prose.help)
        }
    }
}
