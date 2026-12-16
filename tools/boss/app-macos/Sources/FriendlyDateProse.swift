import Foundation

/// Dates embedded in engine-authored prose, with hover detail for only the
/// values present in that prose. Calendar dates retain their day in every zone.
struct FriendlyDateProse {
    let text: String
    let help: String

    private static let dates = try! NSRegularExpression(
        pattern: #"\b\d{4}-\d{2}-\d{2}(?:[Tt]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:[Zz]|[+-]\d{2}:\d{2}))?\b"#
    )

    init(_ raw: String, now: Date = Date(), calendar: Calendar = .current) {
        var text = raw
        var details: [String] = []
        let matches = Self.dates.matches(in: raw, range: NSRange(raw.startIndex..., in: raw))
        // Replace from the end to preserve the ranges in the original prose.
        for match in matches.reversed() {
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
                guard let date = FriendlyDate.parse(value) else { continue }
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
}
