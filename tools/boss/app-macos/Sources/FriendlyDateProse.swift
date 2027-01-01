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

    /// Full instants only: RFC 3339 with a zone, which the engine writes, the
    /// `YYYY-MM-DD HH:MM UTC` form older engine builds persisted, and the
    /// `[tag] epoch N:` stamp on audit lines appended to descriptions. The
    /// lookarounds leave paths, URLs, query strings, and filenames alone.
    private static let instantPattern = try! NSRegularExpression(
        pattern: #"(?<![\w/=.-])\d{4}-\d{2}-\d{2}(?:[Tt]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:[Zz]|[+-]\d{2}:\d{2})| \d{2}:\d{2}(?::\d{2}(?:\.\d+)?)? UTC)(?![\w/-]|\.\w)|(?<=\] )epoch \d{9,11}(?=:)"#
    )

    /// One date found in a string, with its friendly and exact renderings.
    struct Match {
        let range: Range<String.Index>
        let display: String
        let detail: String
    }

    init(_ raw: String, now: Date = Date(), calendar: Calendar = .current) {
        self.init(raw, replacing: Self.matches(of: Self.dates, in: raw, now: now, calendar: calendar))
    }

    /// Engine-composed display text (attention bodies, status tooltips,
    /// condition evidence, error strings) that the app shows as written. The
    /// engine writes instants as RFC 3339; this localizes them, and the older
    /// forms still in persisted text, for the viewer. Bare calendar dates and anything inside
    /// Markdown code stay verbatim. Surfaces that render Markdown use
    /// ``LocalizedMarkdown`` instead.
    static func engine(_ raw: String, now: Date = Date(), calendar: Calendar = .current) -> FriendlyDateProse {
        var matches = instants(in: raw, now: now, calendar: calendar)
        if !matches.isEmpty {
            let code = MarkdownCodeRanges.ranges(in: raw)
            matches.removeAll { match in code.contains { $0.overlaps(match.range) } }
        }
        return FriendlyDateProse(raw, replacing: matches)
    }

    /// The instants in `text`, in order, with no regard to Markdown structure.
    static func instants(in text: String, now: Date = Date(), calendar: Calendar = .current) -> [Match] {
        // Cheap rejection: these strings are re-rendered often and rarely carry a date.
        guard text.contains("-") || text.contains("] epoch ") else { return [] }
        return matches(of: instantPattern, in: text, now: now, calendar: calendar)
    }

    /// The hover text for a set of exact renderings: each once, in order.
    static func help(_ details: [String]) -> String {
        var seen = Set<String>()
        return details.filter { seen.insert($0).inserted }.joined(separator: "\n")
    }

    private init(_ raw: String, replacing matches: [Match]) {
        var text = raw
        // Replace from the end to preserve the ranges in the original prose.
        for match in matches.reversed() {
            text.replaceSubrange(match.range, with: match.display)
        }
        self.text = text
        help = Self.help(matches.map(\.detail))
    }

    private static func matches(
        of pattern: NSRegularExpression, in text: String, now: Date, calendar: Calendar
    ) -> [Match] {
        pattern.matches(in: text, range: NSRange(text.startIndex..., in: text)).compactMap { result in
            guard let range = Range(result.range, in: text) else { return nil }
            let value = String(text[range])
            if value.count == 10 {
                guard let date = FriendlyDate.dateOnly(calendarDate: value, now: now, calendar: calendar),
                      let exact = FriendlyDate.calendarDateDetail(value, calendar: calendar) else { return nil }
                return Match(range: range, display: date, detail: exact)
            }
            guard let date = instant(value) else { return nil }
            return Match(
                range: range,
                display: FriendlyDate.format(date, now: now, calendar: calendar),
                detail: FriendlyDate.absolute(date, calendar: calendar))
        }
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
    private let timestamp: Int64?

    init(_ raw: String, timestamp: Int64? = nil) {
        prose = .engine(raw)
        self.timestamp = timestamp
    }

    var body: some View {
        let help = [prose.help, FriendlyDate.absolute(epochSeconds: timestamp) ?? ""]
            .filter { !$0.isEmpty }.joined(separator: "\n")
        if help.isEmpty {
            Text(prose.text)
        } else {
            Text(prose.text).help(help)
        }
    }
}

/// Where the code is in a Markdown string that is shown as written rather than
/// rendered: fenced blocks (backtick or tilde), indented blocks, and inline
/// spans delimited by any number of backticks. Rendered Markdown does not need
/// this; its parse already says what is code.
private enum MarkdownCodeRanges {
    static func ranges(in text: String) -> [Range<String.Index>] {
        var code: [Range<String.Index>] = []
        /// The open fence, if inside one.
        var fence: (character: Character, count: Int, start: String.Index)?
        /// Lines of the current paragraph; inline spans may wrap across them.
        var paragraph: Range<String.Index>?
        var inList = false
        var canStartIndentedBlock = true

        func endParagraph() {
            if let paragraph { code += spans(in: text, paragraph) }
            paragraph = nil
        }

        var lineStart = text.startIndex
        while lineStart < text.endIndex {
            let lineEnd = text[lineStart...].firstIndex(where: \.isNewline).map { text.index(after: $0) }
                ?? text.endIndex
            let line = lineStart..<lineEnd
            defer { lineStart = lineEnd }

            let body = text[line].drop { $0 == " " || $0 == "\t" || $0 == ">" }
            let isBlank = body.allSatisfy(\.isWhitespace)

            // Fence detection takes a line without its terminator.
            let content = text[line].prefix { !$0.isNewline }

            if let open = fence {
                if CoordinatorChatMarkdownFence.isClosing(content, char: open.character, minLength: open.count) {
                    code.append(open.start..<lineEnd)
                    fence = nil
                    canStartIndentedBlock = true
                }
                continue
            }

            // Indentation after any blockquote markers.
            var rest = text[line]
            while let marker = rest.drop(while: { $0 == " " }).first, marker == ">",
                  rest.prefix(while: { $0 == " " }).count < 4
            {
                rest = rest.drop { $0 == " " }.dropFirst()
                if rest.first == " " { rest = rest.dropFirst() }
            }
            let indent = rest.prefix { $0 == " " || $0 == "\t" }
                .reduce(0) { $0 + ($1 == "\t" ? 4 : 1) }

            if isBlank {
                endParagraph()
                canStartIndentedBlock = true
                continue
            }
            if canStartIndentedBlock, indent >= (inList ? 8 : 4) {
                code.append(line)
                continue
            }

            let listMarker = body.range(of: #"^(?:[-*+]|\d{1,9}[.)])\s+"#, options: .regularExpression)
            if listMarker != nil {
                endParagraph()
                inList = true
            } else if indent == 0, canStartIndentedBlock {
                inList = false
            }
            canStartIndentedBlock = false

            if let opening = CoordinatorChatMarkdownFence.opening(content) {
                endParagraph()
                fence = (opening.char, opening.length, lineStart)
                continue
            }
            paragraph = (paragraph?.lowerBound ?? lineStart)..<lineEnd
        }
        endParagraph()
        // An unclosed fence runs to the end of the document.
        if let fence { code.append(fence.start..<text.endIndex) }
        return code
    }

    /// Inline spans: a run of N backticks closes at the next run of exactly N.
    private static func spans(in text: String, _ paragraph: Range<String.Index>) -> [Range<String.Index>] {
        var runs: [Range<String.Index>] = []
        var index = paragraph.lowerBound
        while index < paragraph.upperBound {
            guard text[index] == "`" else {
                index = text.index(after: index)
                continue
            }
            var end = index
            while end < paragraph.upperBound, text[end] == "`" { end = text.index(after: end) }
            runs.append(index..<end)
            index = end
        }

        var spans: [Range<String.Index>] = []
        var opener = 0
        while opener < runs.count {
            var start = runs[opener].lowerBound
            var length = text.distance(from: start, to: runs[opener].upperBound)
            // An escaped backtick is literal text, not part of the opener.
            if text[..<start].reversed().prefix(while: { $0 == "\\" }).count % 2 == 1 {
                start = text.index(after: start)
                length -= 1
            }
            let closer = runs.indices.dropFirst(opener + 1).first {
                text.distance(from: runs[$0].lowerBound, to: runs[$0].upperBound) == length
            }
            if length > 0, let closer {
                spans.append(start..<runs[closer].upperBound)
                opener = closer + 1
            } else {
                opener += 1
            }
        }
        return spans
    }
}
