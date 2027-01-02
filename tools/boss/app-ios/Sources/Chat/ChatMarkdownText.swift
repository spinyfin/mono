import BossChatPresentation
import BossQuestionExplanation
import BossTableLayout
import Foundation
import SwiftUI
import Textual

/// A reply rendered as Markdown. `Equatable` so a streaming turn re-parses only
/// the message whose text actually changed, not every message above it.
struct ChatMarkdownText: View, Equatable {
    let text: String
    /// Review-guide markdown cannot fetch URL images on the phone API.
    /// Chat replies keep Textual's default image loader.
    var replaceUnservedImages: Bool = false
    /// Repository documents link to other files by relative path, which the
    /// phone cannot open. Those links render as plain text.
    var plainTextUnopenableLinks: Bool = false
    /// Review-guide headings stay no larger than the page title.
    var compactGuideHeadings: Bool = false
    /// Question text keeps a single newline as a line break rather than
    /// Markdown's joining space.
    var preservesLineBreaks: Bool = false
    var linksTasks: Bool = false

    var body: some View {
        StructuredText(
            Self.displayedMarkdown(
                linksTasks ? CoordinatorChatLinks.linkify(text, qualifiedTasksOnly: true) : text,
                replaceUnservedImages: replaceUnservedImages),
            parser: PhoneMarkdownParser(
                plainTextUnopenableLinks: plainTextUnopenableLinks,
                preservesLineBreaks: preservesLineBreaks)
        )
            .textual.textSelection(.enabled)
            .textual.headingStyle(PhoneGuideHeadingStyle(compact: compactGuideHeadings))
            .textual.codeBlockStyle(PhoneCodeBlockStyle())
            .textual.tableStyle(PhoneTableStyle())
            .frame(maxWidth: .infinity, alignment: .leading)
    }

    static func displayedMarkdown(_ source: String, replaceUnservedImages: Bool) -> String {
        replaceUnservedImages ? phoneMarkdown(source) : source
    }

    /// Images the phone API cannot serve become italic caption or alt text.
    static func phoneMarkdown(_ source: String) -> String {
        PhoneMarkdown.replacingUnservedImages(source)
    }
}

/// Textual's Markdown parser, optionally leaving only what a phone can open:
/// web and mail links stay, anything else keeps its text and loses the link.
/// Images written in forms the source rewrite misses lose their URL too.
struct PhoneMarkdownParser: MarkupParser {
    let plainTextUnopenableLinks: Bool
    var preservesLineBreaks: Bool = false

    func attributedString(for input: String) throws -> AttributedString {
        var parsed = try AttributedStringMarkdownParser(baseURL: nil).attributedString(for: input)
        if preservesLineBreaks {
            parsed = QuestionLineBreaks.preserving(parsed)
        }
        return plainTextUnopenableLinks ? PhoneMarkdown.removingUnopenableLinks(parsed) : parsed
    }
}

/// `![alt](url)` and `![alt](url "title")` become visible text. Serving the
/// bytes is out of scope for the phone API. Fenced blocks and inline code
/// keep the literal syntax so chat and review-guide samples stay intact.
enum PhoneMarkdown {
    static func removingUnopenableLinks(_ source: AttributedString) -> AttributedString {
        source
            .transformingAttributes(\.link) { link in
                if let url = link.value, !["http", "https", "mailto"].contains(url.scheme?.lowercased() ?? "") {
                    link.value = nil
                }
            }
            .transformingAttributes(\.imageURL) { image in
                image.value = nil
            }
    }

    static func replacingUnservedImages(_ source: String) -> String {
        let protected = protectedCodeRanges(in: source)
        let pattern = #"!\[([^\]]*)\]\(([^)\s]+)(?:\s+\"([^\"]*)\")?\)"#
        guard let regex = try? NSRegularExpression(pattern: pattern) else { return source }
        let ns = source as NSString
        let matches = regex.matches(in: source, range: NSRange(location: 0, length: ns.length))
        var result = source
        for match in matches.reversed() {
            if protected.contains(where: { NSIntersectionRange($0, match.range).length > 0 }) {
                continue
            }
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

    /// Fenced blocks (` ``` ` / `~~~`) and matching inline code spans.
    static func protectedCodeRanges(in source: String) -> [NSRange] {
        let fences = fencedCodeRanges(in: source)
        let inline = inlineCodeRanges(in: source, excluding: fences)
        return fences + inline
    }

    private static func fencedCodeRanges(in source: String) -> [NSRange] {
        let utf16 = Array(source.utf16)
        let n = utf16.count
        var ranges: [NSRange] = []
        var i = 0
        var atLineStart = true
        while i < n {
            if atLineStart, let fence = openingFence(in: utf16, start: i) {
                let end = closingFenceEnd(in: utf16, after: fence.contentStart, char: fence.char, length: fence.length)
                    ?? n
                ranges.append(NSRange(location: i, length: end - i))
                i = end
                atLineStart = true
                continue
            }
            if utf16[i] == 0x0A {
                atLineStart = true
            } else {
                atLineStart = false
            }
            i += 1
        }
        return ranges
    }

    private struct Fence {
        let char: UInt16
        let length: Int
        let contentStart: Int
    }

    private static func openingFence(in utf16: [UInt16], start: Int) -> Fence? {
        let n = utf16.count
        var j = start
        var spaces = 0
        while j < n, spaces < 3, utf16[j] == 0x20 {
            j += 1
            spaces += 1
        }
        guard j < n else { return nil }
        let char = utf16[j]
        guard char == 0x60 || char == 0x7E else { return nil }
        var k = j
        while k < n, utf16[k] == char {
            k += 1
        }
        let length = k - j
        guard length >= 3 else { return nil }
        while k < n, utf16[k] != 0x0A {
            k += 1
        }
        let contentStart = k < n ? k + 1 : k
        return Fence(char: char, length: length, contentStart: contentStart)
    }

    private static func closingFenceEnd(in utf16: [UInt16], after: Int, char: UInt16, length: Int) -> Int? {
        let n = utf16.count
        var search = after
        while search < n {
            var c = search
            var spaces = 0
            while c < n, spaces < 3, utf16[c] == 0x20 {
                c += 1
                spaces += 1
            }
            if c < n, utf16[c] == char {
                var d = c
                while d < n, utf16[d] == char {
                    d += 1
                }
                if d - c >= length {
                    var e = d
                    while e < n, utf16[e] == 0x20 || utf16[e] == 0x09 {
                        e += 1
                    }
                    if e == n || utf16[e] == 0x0A {
                        return e < n ? e + 1 : e
                    }
                }
            }
            while search < n, utf16[search] != 0x0A {
                search += 1
            }
            if search < n {
                search += 1
            }
        }
        return nil
    }

    private static func inlineCodeRanges(in source: String, excluding fences: [NSRange]) -> [NSRange] {
        let utf16 = Array(source.utf16)
        let n = utf16.count
        var ranges: [NSRange] = []
        var i = 0
        while i < n {
            if fences.contains(where: { NSLocationInRange(i, $0) }) {
                i += 1
                continue
            }
            guard utf16[i] == 0x60 else {
                i += 1
                continue
            }
            var k = i
            while k < n, utf16[k] == 0x60 {
                k += 1
            }
            let tickLen = k - i
            var search = k
            var closed: Int?
            while search < n {
                if fences.contains(where: { NSLocationInRange(search, $0) }) {
                    break
                }
                if utf16[search] == 0x60 {
                    var d = search
                    while d < n, utf16[d] == 0x60 {
                        d += 1
                    }
                    if d - search == tickLen {
                        closed = d
                        break
                    }
                    search = d
                } else {
                    search += 1
                }
            }
            if let closed {
                ranges.append(NSRange(location: i, length: closed - i))
                i = closed
            } else {
                i = k
            }
        }
        return ranges
    }

    private static func range(at index: Int, in match: NSTextCheckingResult, of ns: NSString) -> String {
        guard index < match.numberOfRanges else { return "" }
        let range = match.range(at: index)
        guard range.location != NSNotFound else { return "" }
        return ns.substring(with: range)
    }
}

/// Horizontal-only scroll so a wide fence stays readable without clipping.
/// Built on Textual's `Overflow` container: with text selection enabled the
/// selection overlay claims every touch except the frames `Overflow`
/// publishes, so a bare horizontal `ScrollView` could not be swiped.
struct PhoneCodeBlockStyle: StructuredText.CodeBlockStyle {
    func makeBody(configuration: Configuration) -> some View {
        Overflow {
            configuration.label
                .monospaced()
                .textual.fontScale(0.85)
                .textual.lineSpacing(.fontScaled(0.225))
                .padding(12)
                .fixedSize(horizontal: false, vertical: true)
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

/// Wide tables scroll when they cannot fit. Wrapping cells wrap because the
/// table is proposed the container width that `Overflow` measures: a bare
/// horizontal `ScrollView` proposes `nil`, which makes every cell take its
/// full single-line width. Keeps the default style's cell spacing, dividers
/// and padding.
struct PhoneTableStyle: StructuredText.TableStyle {
    private static let borderWidth: CGFloat = 1

    func makeBody(configuration: Configuration) -> some View {
        Overflow { state in
            ProposeWidthLayout(width: state.containerWidth) {
                configuration.label
                    .fixedSize(horizontal: false, vertical: true)
                    .textual.tableOverlay { layout in
                        TableDividers(dividers: layout.dividers())
                    }
                    .padding(Self.borderWidth)
            }
        }
        .textual.tableCellSpacing(horizontal: Self.borderWidth, vertical: Self.borderWidth)
        .textual.blockSpacing(.init(top: 0, bottom: 12))
    }
}

/// Draws each grid line as its own solid view rather than all of them in one
/// `Canvas`. A `Canvas` renders into a single image the size of the table, and
/// on iPhone one much over 8000 pixels long (about 2700 points at 3x) silently
/// keeps the last image that fit: the lines from before the cells wrapped.
/// Solid color views need no image, so a table of any length is correct.
private struct TableDividers: View {
    let dividers: [CGRect]

    var body: some View {
        ZStack(alignment: .topLeading) {
            ForEach(dividers.indices, id: \.self) { index in
                let divider = dividers[index]
                Color.secondary.opacity(0.3)
                    .frame(width: divider.width, height: divider.height)
                    .offset(x: divider.minX, y: divider.minY)
            }
        }
        .allowsHitTesting(false)
    }
}

/// Review guides use the page title's semantic size, retaining Dynamic Type.
struct PhoneGuideHeadingStyle: StructuredText.HeadingStyle {
    let compact: Bool

    @ViewBuilder
    func makeBody(configuration: Configuration) -> some View {
        if compact {
            configuration.label
                .font(configuration.headingLevel == 1 ? .title3 : .headline)
                .fontWeight(.semibold)
                .textual.blockSpacing(.fontScaled(top: 1, bottom: 0.5))
        } else {
            StructuredText.DefaultHeadingStyle.default.makeBody(configuration: configuration)
        }
    }
}
