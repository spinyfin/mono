import SwiftUI
import Textual

/// A reply rendered as Markdown. `Equatable` so a streaming turn re-parses only
/// the message whose text actually changed, not every message above it.
struct ChatMarkdownText: View, Equatable {
    let text: String

    var body: some View {
        StructuredText(markdown: text)
            .textual.textSelection(.enabled)
            .frame(maxWidth: .infinity, alignment: .leading)
    }
}
