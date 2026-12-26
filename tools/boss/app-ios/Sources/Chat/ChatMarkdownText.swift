import Foundation
import SwiftUI
import Textual

/// A reply rendered as Markdown. `Equatable` so a streaming turn re-parses only
/// the message whose text actually changed, not every message above it.
struct ChatMarkdownText: View, Equatable {
    let text: String

    var body: some View {
        StructuredText(markdown: Self.phoneMarkdown(text))
            .textual.textSelection(.enabled)
            .textual.codeBlockStyle(PhoneCodeBlockStyle())
            .textual.tableStyle(PhoneTableStyle())
            .frame(maxWidth: .infinity, alignment: .leading)
    }

    /// Images the phone API cannot serve become italic caption or alt text.
    static func phoneMarkdown(_ source: String) -> String {
        PhoneMarkdown.replacingUnservedImages(source)
    }
}

/// `![alt](url)` and `![alt](url "title")` become visible text. Serving the
/// bytes is out of scope for the phone API.
enum PhoneMarkdown {
    static func replacingUnservedImages(_ source: String) -> String {
        let pattern = #"!\[([^\]]*)\]\(([^)\s]+)(?:\s+\"([^\"]*)\")?\)"#
        guard let regex = try? NSRegularExpression(pattern: pattern) else { return source }
        let ns = source as NSString
        let matches = regex.matches(in: source, range: NSRange(location: 0, length: ns.length))
        var result = source
        for match in matches.reversed() {
            let alt = range(at: 1, in: match, of: ns)
            let title = range(at: 3, in: match, of: ns)
            let replacement: String
            if !title.isEmpty {
                replacement = "*\(title)*"
            } else if !alt.isEmpty {
                replacement = "*\(alt)*"
            } else {
                replacement = "*Image*"
            }
            if let range = Range(match.range, in: result) {
                result.replaceSubrange(range, with: replacement)
            }
        }
        return result
    }

    private static func range(at index: Int, in match: NSTextCheckingResult, of ns: NSString) -> String {
        guard index < match.numberOfRanges else { return "" }
        let range = match.range(at: index)
        guard range.location != NSNotFound else { return "" }
        return ns.substring(with: range)
    }
}

/// Horizontal-only scroll so a wide fence stays readable without clipping.
struct PhoneCodeBlockStyle: StructuredText.CodeBlockStyle {
    func makeBody(configuration: Configuration) -> some View {
        ScrollView(.horizontal, showsIndicators: true) {
            configuration.label
                .monospaced()
                .textual.fontScale(0.85)
                .textual.lineSpacing(.fontScaled(0.225))
                .padding(12)
                .fixedSize(horizontal: true, vertical: true)
        }
        .background(
            RoundedRectangle(cornerRadius: 8)
                .fill(Color.secondary.opacity(0.12))
        )
        .overlay(
            RoundedRectangle(cornerRadius: 8)
                .stroke(Color.secondary.opacity(0.25), lineWidth: 0.5)
        )
        .textual.blockSpacing(.init(top: 0, bottom: 12))
    }
}

/// Wide tables scroll inside the block; wrapping cells still wrap.
struct PhoneTableStyle: StructuredText.TableStyle {
    func makeBody(configuration: Configuration) -> some View {
        ScrollView(.horizontal, showsIndicators: true) {
            configuration.label
                .fixedSize(horizontal: false, vertical: true)
        }
        .textual.blockSpacing(.init(top: 0, bottom: 12))
    }
}
