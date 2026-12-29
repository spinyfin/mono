import SwiftUI
import Textual

/// Block-level markdown for the full-question window: bold, bullet lists, code
/// spans and fenced blocks, through the same renderer the transcript, comments,
/// and release notes use.
struct OperatorQuestionMarkdown: View {
    let markdown: String
    /// Relative to the 13pt system body, like `GatekeeperCoordinatorNotesMarkdown`.
    var fontScale: CGFloat = 12.0 / 13.0

    private var dateHelp: String {
        guard let parsed = try? AttributedStringMarkdownParser.markdown().attributedString(for: markdown)
        else { return "" }
        return LocalizedMarkdown(parsed).help
    }

    var body: some View {
        StructuredText(markdown, parser: LocalizingMarkdownParser(inner: AttributedStringMarkdownParser.markdown()))
            .bossMarkdown()
            .textual.fontScale(fontScale)
            .textual.textSelection(.enabled)
            .frame(maxWidth: .infinity, alignment: .leading)
            .fixedSize(horizontal: false, vertical: true)
            .modifier(ExactDateHelp(dateHelp))
    }
}
