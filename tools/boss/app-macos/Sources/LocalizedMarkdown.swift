import Foundation
import SwiftUI
import Textual

/// Parsed Markdown with its instants shown in the viewer's local terms. This is
/// presentation only: the source, and the comment anchors stored against it,
/// keep the text the engine wrote. Code spans and code blocks stay verbatim.
struct LocalizedMarkdown {
    /// One localized instant, as character offsets into the source projection
    /// plus the length of what replaced it.
    struct Replacement {
        let source: Range<Int>
        let shownLength: Int
    }

    private(set) var content: AttributedString
    let replacements: [Replacement]
    /// Exact local times for the localized instants; empty when there are none.
    let help: String

    /// Work-item descriptions are the documents that embed engine instants.
    static func applies(toArtifactKind kind: String?) -> Bool {
        kind == WireArtifactKind.workItem
    }

    init(_ parsed: AttributedString, now: Date = Date(), calendar: Calendar = .current) {
        var found: [(source: Range<Int>, match: FriendlyDateProse.Match)] = []
        var blockStart = 0
        // Match block by block: the flattened document has no separators between
        // blocks, so one block's last word would otherwise abut the next's first.
        for (intent, range) in parsed.runs[\.presentationIntent] {
            let block = String(parsed[range].characters)
            defer { blockStart += block.count }
            let isCodeBlock = intent?.components.contains { component in
                if case .codeBlock = component.kind { return true }
                return false
            } ?? false
            if isCodeBlock { continue }
            for match in FriendlyDateProse.instants(in: block, now: now, calendar: calendar) {
                let lower = blockStart + block.distance(from: block.startIndex, to: match.range.lowerBound)
                let upper = lower + block.distance(from: match.range.lowerBound, to: match.range.upperBound)
                let isCode = parsed[Self.range(lower..<upper, in: parsed)].runs.contains {
                    $0.inlinePresentationIntent?.contains(.code) == true
                }
                if !isCode { found.append((lower..<upper, match)) }
            }
        }

        var content = parsed
        // Replace from the end so earlier offsets stay valid.
        for item in found.reversed() {
            let target = Self.range(item.source, in: content)
            let runs = content[target].runs
            // A comment highlight may start partway through the stamp.
            let attributes = (runs.first { $0.backgroundColor != nil } ?? runs.first)?.attributes
                ?? AttributeContainer()
            content.replaceSubrange(target, with: AttributedString(item.match.display, attributes: attributes))
        }
        self.content = content
        replacements = found.map { Replacement(source: $0.source, shownLength: $0.match.display.count) }
        help = FriendlyDateProse.help(found.map(\.match.detail))
    }

    private static func range(
        _ offsets: Range<Int>, in string: AttributedString
    ) -> Range<AttributedString.Index> {
        let start = string.characters.index(string.startIndex, offsetBy: offsets.lowerBound)
        let end = string.characters.index(start, offsetBy: offsets.count)
        return start..<end
    }

    /// The source range behind a range of the localized text. An end that falls
    /// inside a localized instant widens to take in the whole source stamp.
    func sourceRange(forShown shown: Range<Int>) -> Range<Int> {
        sourceOffset(shown.lowerBound, isUpperBound: false)..<sourceOffset(shown.upperBound, isUpperBound: true)
    }

    private func sourceOffset(_ offset: Int, isUpperBound: Bool) -> Int {
        // How far the shown text has drifted from the source so far.
        var drift = 0
        for replacement in replacements {
            let start = replacement.source.lowerBound + drift
            let end = start + replacement.shownLength
            if offset < start || (isUpperBound && offset == start) { break }
            if offset < end || (isUpperBound && offset == end) {
                return isUpperBound ? replacement.source.upperBound : replacement.source.lowerBound
            }
            drift += replacement.shownLength - replacement.source.count
        }
        return offset - drift
    }
}

/// Localizes the instants in whatever `inner` produces, so comment highlights
/// are resolved against the source text first.
@MainActor
struct LocalizingMarkdownParser: MarkupParser {
    var inner: any MarkupParser

    func attributedString(for input: String) throws -> AttributedString {
        LocalizedMarkdown(try inner.attributedString(for: input)).content
    }
}

/// Exact local times on hover, when a view shows any localized instant.
struct ExactDateHelp: ViewModifier {
    private let help: String

    init(_ help: String) {
        self.help = help
    }

    func body(content: Content) -> some View {
        if help.isEmpty {
            content
        } else {
            content.help(help)
        }
    }
}
