import AppKit
import SwiftUI
import Textual

/// The prototype uses the same inline renderer as Boss, without importing the app.
struct ReviewMarkdown: View {
    let source: String
    var size: CGFloat = ReviewStyle.bodySize
    var weight: Font.Weight = .regular
    var leading: CGFloat = ReviewStyle.leading
    var selectable = true
    @Environment(\.colorScheme) private var colorScheme

    var body: some View {
        if selectable {
            styled.textual.textSelection(.enabled)
        } else {
            styled.textual.textSelection(.disabled)
        }
    }

    private var styled: some View {
        InlineText(source, parser: ReviewMarkdownParser())
            .font(.system(size: size, weight: weight))
            .textual.inlineStyle(InlineStyle()
                .code(.font(.system(size: codeSize, design: .monospaced)),
                      .foregroundColor(colorScheme == .dark ? color(0xE8EAF0) : color(0x14161C)),
                      .backgroundColor(colorScheme == .dark ? color(0x252B38) : color(0xE7E9F1)))
                .strong(.fontWeight(.semibold))
                .link(.foregroundColor(colorScheme == .dark ? color(0x93A2E4) : color(0x3D4E8F)),
                      .underlineStyle(.single)))
            .textual.lineSpacing(.fontScaled(leading / size))
            .fixedSize(horizontal: false, vertical: true)
    }

    private var codeSize: CGFloat {
        size * NSFont.preferredFont(forTextStyle: .callout).pointSize
            / NSFont.preferredFont(forTextStyle: .body).pointSize
    }

    private func color(_ value: UInt) -> Color {
        Color(red: Double((value >> 16) & 255) / 255,
              green: Double((value >> 8) & 255) / 255, blue: Double(value & 255) / 255)
    }
}

struct ReviewMarkdownParser: MarkupParser {
    nonisolated func attributedString(for source: String) throws -> AttributedString {
        try AttributedString(markdown: source, options: .init(interpretedSyntax: .inlineOnlyPreservingWhitespace))
    }

    static func plain(_ source: String) -> String {
        String(((try? Self().attributedString(for: source)) ?? AttributedString(source)).characters)
    }
}
