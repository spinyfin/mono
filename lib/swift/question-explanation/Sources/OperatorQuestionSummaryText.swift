import Foundation

/// Short-form inline markdown text for compact question headlines and row
/// previews. A question headline is written by the engine or a worker and may
/// carry markdown (`**bold**`, `` `code` ``, a leading `- ` bullet); compact
/// cards must never show that syntax literally. This turns it into
/// inline-styled text and drops block markers, so a summary stays one
/// paragraph.
public enum OperatorQuestionSummaryText {
    /// `markdown` with block markers removed and lines joined into one paragraph.
    public static func inlineSource(_ markdown: String) -> String {
        markdown
            .components(separatedBy: .newlines)
            .map { stripBlockMarker($0.trimmingCharacters(in: .whitespaces)) }
            .filter { !$0.isEmpty }
            .joined(separator: " ")
    }

    /// Inline-styled text with no markdown syntax left in it. When the markdown
    /// does not parse, the marker-stripped source is shown instead.
    public static func attributed(_ markdown: String) -> AttributedString {
        let source = inlineSource(markdown)
        let options = AttributedString.MarkdownParsingOptions(
            interpretedSyntax: .inlineOnly,
            failurePolicy: .returnPartiallyParsedIfPossible
        )
        return (try? AttributedString(markdown: source, options: options)) ?? AttributedString(source)
    }

    /// The characters the card draws, for accessibility labels and tests.
    public static func plain(_ markdown: String) -> String {
        String(attributed(markdown).characters)
    }

    private static func stripBlockMarker(_ line: String) -> String {
        var rest = Substring(line)
        // Blockquote, then heading, then list marker: `> ## - text` is unusual
        // but each marker is independent in markdown, so strip them in turn.
        while rest.hasPrefix(">") {
            rest = rest.dropFirst().drop(while: { $0 == " " })
        }
        if rest.hasPrefix("#") {
            let hashes = rest.prefix(while: { $0 == "#" })
            let after = rest.dropFirst(hashes.count)
            if hashes.count <= 6, after.first == " " {
                rest = after.drop(while: { $0 == " " })
            }
        }
        for bullet in ["- ", "* ", "+ "] where rest.hasPrefix(bullet) {
            return String(rest.dropFirst(bullet.count)).trimmingCharacters(in: .whitespaces)
        }
        let digits = rest.prefix(while: { $0.isASCII && $0.isNumber })
        if !digits.isEmpty, digits.count <= 9 {
            let after = rest.dropFirst(digits.count)
            if after.hasPrefix(". ") || after.hasPrefix(") ") {
                return String(after.dropFirst(2)).trimmingCharacters(in: .whitespaces)
            }
        }
        return String(rest)
    }
}
