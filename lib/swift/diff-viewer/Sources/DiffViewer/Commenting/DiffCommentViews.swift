import AppKit
import DiffCommenting
import DiffModel
import SwiftUI

// MARK: Shared pieces

package enum DiffCommentText {
    /// "Line 3", "Lines 3–5", or the same with "Old" for the old side.
    static func lines(_ range: DiffLineRange) -> String {
        let numbers = range.firstLine == range.lastLine
            ? "\(range.firstLine)" : "\(range.firstLine)–\(range.lastLine)"
        let noun = range.firstLine == range.lastLine ? "line" : "lines"
        return range.side == .old ? "Old \(noun) \(numbers)" : "\(noun.capitalized) \(numbers)"
    }

    static func messages(_ count: Int) -> String {
        count == 1 ? "1 message" : "\(count) messages"
    }

    /// VoiceOver name of the header control that hides or shows the messages.
    package static func collapseControl(_ isCollapsed: Bool) -> String {
        isCollapsed ? "Expand conversation" : "Collapse conversation"
    }
}

private extension DiffTheme {
    func color(_ keyPath: KeyPath<DiffTheme, NSColor>) -> Color { Color(nsColor: self[keyPath: keyPath]) }
    var prose: Font { .system(size: fontSize + 1) }
    var small: Font { .system(size: fontSize) }
    var code: Font { .system(size: fontSize, design: .monospaced) }
}

/// The border and background every commenting box shares.
private struct DiffCommentChrome: ViewModifier {
    let theme: DiffTheme
    var highlighted = false

    func body(content: Content) -> some View {
        content
            .background(theme.color(\.background))
            .clipShape(RoundedRectangle(cornerRadius: 6))
            .overlay(
                RoundedRectangle(cornerRadius: 6)
                    .strokeBorder(theme.color(highlighted ? \.commentAccent : \.border),
                                  lineWidth: highlighted ? 1.5 : 1))
            .padding(.horizontal, 10)
            .padding(.vertical, 6)
            .frame(minWidth: 280, maxWidth: 760, alignment: .leading)
    }
}

private struct DiffCommentButtonStyle: ButtonStyle {
    enum Kind {
        case prominent
        case bordered
        case link
    }

    let theme: DiffTheme
    var kind = Kind.bordered
    @Environment(\.isEnabled) private var isEnabled

    func makeBody(configuration: Configuration) -> some View {
        let accent = theme.color(\.commentAccent)
        let label = configuration.label.font(theme.small.weight(kind == .prominent ? .semibold : .regular))
        return Group {
            switch kind {
            case .prominent:
                label.foregroundStyle(Color.white)
                    .padding(.horizontal, 10).padding(.vertical, 4)
                    .background(accent, in: RoundedRectangle(cornerRadius: 5))
            case .bordered:
                label.foregroundStyle(theme.color(\.text))
                    .padding(.horizontal, 10).padding(.vertical, 4)
                    .background(theme.color(\.headerBackground), in: RoundedRectangle(cornerRadius: 5))
                    .overlay(RoundedRectangle(cornerRadius: 5).strokeBorder(theme.color(\.border)))
            case .link:
                label.foregroundStyle(accent)
            }
        }
        .opacity(isEnabled ? (configuration.isPressed ? 0.7 : 1) : 0.45)
        .contentShape(Rectangle())
    }
}

/// The small diff between a place's lines and an edited copy of them.
struct DiffCommentEditView: View {
    let lines: [DiffCommentEditLine]
    let theme: DiffTheme

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            ForEach(Array(lines.enumerated()), id: \.offset) { _, line in
                HStack(alignment: .firstTextBaseline, spacing: 6) {
                    Text(marker(line.kind))
                        .foregroundStyle(theme.color(\.secondaryText))
                    Text(line.text.isEmpty ? " " : line.text)
                        .foregroundStyle(foreground(line.kind))
                        .fixedSize(horizontal: false, vertical: true)
                    Spacer(minLength: 0)
                }
                .font(theme.code)
                .padding(.horizontal, 6)
                .padding(.vertical, 1)
                .background(background(line.kind))
                .accessibilityElement(children: .ignore)
                .accessibilityLabel("\(spoken(line.kind)): \(line.text)")
            }
        }
        .clipShape(RoundedRectangle(cornerRadius: 4))
        .overlay(RoundedRectangle(cornerRadius: 4).strokeBorder(theme.color(\.border)))
    }

    private func marker(_ kind: DiffCommentEditLine.Kind) -> String {
        switch kind {
        case .unchanged: " "
        case .removed: "-"
        case .added: "+"
        }
    }

    private func spoken(_ kind: DiffCommentEditLine.Kind) -> String {
        switch kind {
        case .unchanged: "Unchanged"
        case .removed: "Removed"
        case .added: "Added"
        }
    }

    private func foreground(_ kind: DiffCommentEditLine.Kind) -> Color {
        switch kind {
        case .unchanged: theme.color(\.text)
        case .removed: theme.color(\.deletionText)
        case .added: theme.color(\.additionText)
        }
    }

    private func background(_ kind: DiffCommentEditLine.Kind) -> Color {
        switch kind {
        case .unchanged: theme.color(\.background)
        case .removed: theme.color(\.deletionBackground)
        case .added: theme.color(\.additionBackground)
        }
    }
}

/// The text a place was written against, for lines no longer in the diff.
struct DiffCommentOriginalLines: View {
    let text: String
    let theme: DiffTheme

    var body: some View {
        Text(text.isEmpty ? " " : text)
            .font(theme.code)
            .foregroundStyle(theme.color(\.text))
            .fixedSize(horizontal: false, vertical: true)
            .padding(6)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(theme.color(\.headerBackground), in: RoundedRectangle(cornerRadius: 4))
            .accessibilityLabel("Original lines: \(text)")
    }
}

/// A message's Markdown: inline styles and links in prose, and fenced code
/// blocks in the code font.
struct DiffCommentMarkdown: View {
    let text: String
    let theme: DiffTheme

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            ForEach(Array(DiffCommentTextBlock.blocks(of: text).enumerated()), id: \.offset) { _, block in
                switch block {
                case let .prose(prose):
                    Text(Self.attributed(prose))
                        .font(theme.prose)
                        .foregroundStyle(theme.color(\.text))
                        .tint(theme.color(\.commentAccent))
                        .fixedSize(horizontal: false, vertical: true)
                case let .code(code):
                    Text(code.isEmpty ? " " : code)
                        .font(theme.code)
                        .foregroundStyle(theme.color(\.text))
                        .fixedSize(horizontal: false, vertical: true)
                        .padding(6)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(theme.color(\.headerBackground), in: RoundedRectangle(cornerRadius: 4))
                }
            }
        }
    }

    private static func attributed(_ prose: String) -> AttributedString {
        let options = AttributedString.MarkdownParsingOptions(
            interpretedSyntax: .inlineOnlyPreservingWhitespace, failurePolicy: .returnPartiallyParsedIfPossible)
        return (try? AttributedString(markdown: prose, options: options)) ?? AttributedString(prose)
    }
}

// MARK: Writing

/// The fields and buttons of a composer, without a box round them.
struct DiffCommentComposerForm: View {
    @ObservedObject var composer: DiffCommentComposer
    let theme: DiffTheme

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            if !composer.actions.isEmpty { actionRow }
            field(.message, placeholder: messagePlaceholder, label: messageLabel)
            if composer.collectsEditedLines, let place = composer.place {
                Text("Edit the lines to show the change")
                    .font(theme.small)
                    .foregroundStyle(theme.color(\.secondaryText))
                field(.lines, placeholder: "", label: "Edited lines")
                if composer.editedLines != nil {
                    DiffCommentEditView(
                        lines: DiffCommentEdit.lines(from: place.text, to: composer.linesText), theme: theme)
                }
            }
            if let error = composer.error {
                Label(error, systemImage: "exclamationmark.triangle.fill")
                    .font(theme.small)
                    .foregroundStyle(theme.color(\.deletionText))
                    .fixedSize(horizontal: false, vertical: true)
                    .accessibilityLabel("Not sent: \(error)")
            }
            HStack(spacing: 8) {
                if composer.isSubmitting {
                    ProgressView().controlSize(.small)
                    Text("Sending…").font(theme.small).foregroundStyle(theme.color(\.secondaryText))
                } else if composer.error != nil {
                    Text("Your text is kept.").font(theme.small).foregroundStyle(theme.color(\.secondaryText))
                }
                Spacer(minLength: 0)
                Button("Cancel") { composer.cancel() }
                    .buttonStyle(DiffCommentButtonStyle(theme: theme))
                    .disabled(composer.isSubmitting)
                Button(submitTitle) { composer.submit() }
                    .buttonStyle(DiffCommentButtonStyle(theme: theme, kind: .prominent))
                    .disabled(!composer.canSubmit)
                    .help("Command-Return")
            }
        }
        .padding(10)
    }

    private var actionRow: some View {
        HStack(spacing: 6) {
            ForEach(composer.actions) { action in
                let selected = action.id == composer.actionID
                Button {
                    composer.actionID = action.id
                } label: {
                    Label(action.title, systemImage: action.symbol)
                        .font(theme.small.weight(selected ? .semibold : .regular))
                        .foregroundStyle(theme.color(selected ? \.commentAccent : \.secondaryText))
                        .padding(.horizontal, 8).padding(.vertical, 3)
                        .background(
                            theme.color(\.commentAccent).opacity(selected ? 0.14 : 0),
                            in: Capsule())
                        .overlay(Capsule().strokeBorder(
                            theme.color(selected ? \.commentAccent : \.border)))
                        .contentShape(Capsule())
                }
                .buttonStyle(.plain)
                .disabled(composer.isSubmitting)
                .accessibilityLabel(action.title)
                .accessibilityAddTraits(selected ? .isSelected : [])
            }
            Spacer(minLength: 8)
            if let place = composer.place {
                Text(DiffCommentText.lines(place.range))
                    .font(theme.small)
                    .foregroundStyle(theme.color(\.secondaryText))
            }
        }
    }

    private func field(_ field: DiffCommentTextField.Field, placeholder: String, label: String) -> some View {
        DiffCommentTextField(composer: composer, field: field, theme: theme,
                             placeholder: placeholder, label: label)
            .background(theme.color(\.background), in: RoundedRectangle(cornerRadius: 5))
            .overlay(RoundedRectangle(cornerRadius: 5).strokeBorder(theme.color(\.border)))
    }

    private var messagePlaceholder: String {
        switch composer.target {
        case .place: composer.action?.placeholder ?? ""
        case .reply: "Reply"
        case .edit: "Message"
        }
    }

    private var messageLabel: String {
        switch composer.target {
        case .place: composer.action?.title ?? "Message"
        case .reply: "Reply"
        case .edit: "Edit message"
        }
    }

    private var submitTitle: String {
        if composer.error != nil { return "Retry" }
        switch composer.target {
        case .place: return composer.action?.title ?? "Send"
        case .reply: return "Reply"
        case .edit: return "Save"
        }
    }
}

/// The box under the picked lines.
struct DiffCommentComposerBox: View {
    @ObservedObject var composer: DiffCommentComposer
    @ObservedObject var style: DiffCommentStyle

    var body: some View {
        DiffCommentComposerForm(composer: composer, theme: style.theme)
            .id(ObjectIdentifier(composer))
            .modifier(DiffCommentChrome(theme: style.theme, highlighted: true))
            .accessibilityElement(children: .contain)
            .accessibilityLabel(composer.place.map { "Write on \(DiffCommentText.lines($0.range))" } ?? "Write")
    }
}

// MARK: Reading

/// One conversation, in place under its lines or in the list of those whose
/// lines are gone.
struct DiffConversationCard: View {
    @ObservedObject var model: DiffConversationModel
    @ObservedObject var style: DiffCommentStyle

    private var theme: DiffTheme { style.theme }
    private var conversation: DiffConversation { model.conversation }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            header
            if let error = model.error { separator; errorRow(error) }
            if !model.isCollapsed {
                if !model.isPlaced { originalText }
                ForEach(conversation.messages) { message in
                    separator
                    DiffCommentMessageRow(model: model, style: style, message: message)
                }
                separator
                footer
            }
        }
        .modifier(DiffCommentChrome(theme: theme, highlighted: model.isCurrent))
        .accessibilityElement(children: .contain)
        .accessibilityLabel(summary)
    }

    private var summary: String {
        var parts = ["Conversation on \(DiffCommentText.lines(conversation.place.range))",
                     DiffCommentText.messages(conversation.messages.count)]
        if let state = conversation.state { parts.append(state.label) }
        if model.isCollapsed { parts.append("collapsed") }
        return parts.joined(separator: ", ")
    }

    private var separator: some View {
        Rectangle().fill(theme.color(\.border)).frame(height: 1)
    }

    private var header: some View {
        HStack(spacing: 8) {
            Button {
                model.toggleCollapsed()
            } label: {
                HStack(spacing: 6) {
                    Image(systemName: model.isCollapsed ? "chevron.right" : "chevron.down")
                        .font(.system(size: theme.fontSize - 2, weight: .semibold))
                        .foregroundStyle(theme.color(\.secondaryText))
                        .frame(width: 10)
                    Image(systemName: conversation.isResolved ? "checkmark.bubble" : "bubble.left")
                        .font(theme.small)
                        .foregroundStyle(theme.color(\.secondaryText))
                    Text(DiffCommentText.messages(conversation.messages.count))
                        .font(theme.small.weight(.semibold))
                        .foregroundStyle(theme.color(\.text))
                    if !model.isPlaced {
                        Text(DiffCommentText.lines(conversation.place.range))
                            .font(theme.small)
                            .foregroundStyle(theme.color(\.secondaryText))
                    }
                    if let state = conversation.state { badge(state) }
                    if model.isCollapsed, let first = conversation.messages.first {
                        Text(preview(of: first))
                            .font(theme.small)
                            .foregroundStyle(theme.color(\.secondaryText))
                            .lineLimit(1)
                            .truncationMode(.tail)
                    }
                    Spacer(minLength: 0)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityLabel(DiffCommentText.collapseControl(model.isCollapsed))
            if model.isBusy { ProgressView().controlSize(.small) }
            if model.canResolve {
                Button(conversation.isResolved ? "Reopen" : "Resolve") {
                    model.setResolved(!conversation.isResolved)
                }
                .buttonStyle(DiffCommentButtonStyle(theme: theme, kind: .link))
                .disabled(model.isBusy)
            }
            if model.isPlaced {
                Button { model.showNeighbour(forward: false) } label: { Image(systemName: "chevron.up") }
                    .buttonStyle(DiffCommentButtonStyle(theme: theme, kind: .link))
                    .accessibilityLabel("Previous conversation")
                    .help("Previous conversation (T)")
                Button { model.showNeighbour(forward: true) } label: { Image(systemName: "chevron.down") }
                    .buttonStyle(DiffCommentButtonStyle(theme: theme, kind: .link))
                    .accessibilityLabel("Next conversation")
                    .help("Next conversation (t)")
            }
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 6)
        .background(theme.color(\.headerBackground))
    }

    private func badge(_ state: DiffConversationState) -> some View {
        let color = style.color(state.tone)
        return Label(state.label, systemImage: state.symbol)
            .font(.system(size: theme.fontSize - 1, weight: .medium))
            .foregroundStyle(color)
            .padding(.horizontal, 6).padding(.vertical, 1)
            .background(color.opacity(0.14), in: Capsule())
            .accessibilityLabel(state.label)
    }

    private func preview(of message: DiffCommentMessage) -> String {
        let line = message.markdown.splitOnAnyNewline(omittingEmptySubsequences: true).first ?? ""
        return "\(message.author): \(line)"
    }

    private var originalText: some View {
        VStack(alignment: .leading, spacing: 4) {
            separator
            Text("Written on these lines, which are no longer in the diff:")
                .font(theme.small)
                .foregroundStyle(theme.color(\.secondaryText))
                .padding(.horizontal, 10)
                .padding(.top, 4)
            DiffCommentOriginalLines(text: conversation.place.text, theme: theme)
                .padding(.horizontal, 10)
                .padding(.bottom, 8)
        }
    }

    private func errorRow(_ error: String) -> some View {
        HStack(spacing: 8) {
            Label(error, systemImage: "exclamationmark.triangle.fill")
                .font(theme.small)
                .foregroundStyle(theme.color(\.deletionText))
                .fixedSize(horizontal: false, vertical: true)
            Spacer(minLength: 0)
            Button("Dismiss") { model.dismissError() }
                .buttonStyle(DiffCommentButtonStyle(theme: theme, kind: .link))
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 6)
        .accessibilityElement(children: .combine)
        .accessibilityLabel(error)
    }

    @ViewBuilder private var footer: some View {
        if let reply = model.reply {
            DiffCommentComposerForm(composer: reply, theme: theme)
                .id(ObjectIdentifier(reply))
        } else {
            HStack {
                Button("Reply") { model.startReply() }
                    .buttonStyle(DiffCommentButtonStyle(theme: theme))
                    .help("Reply (r)")
                Spacer(minLength: 0)
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 6)
        }
    }
}

/// One message: who wrote it and when, its text, and the controls the
/// backend supports for it.
struct DiffCommentMessageRow: View {
    @ObservedObject var model: DiffConversationModel
    @ObservedObject var style: DiffCommentStyle
    let message: DiffCommentMessage

    private var theme: DiffTheme { style.theme }

    var body: some View {
        let operations = model.operations(for: message)
        let editing = model.editing.flatMap { composer -> DiffCommentComposer? in
            if case let .edit(_, id) = composer.target, id == message.id { return composer }
            return nil
        }
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 6) {
                Text(message.author)
                    .font(theme.small.weight(.semibold))
                    .foregroundStyle(theme.color(\.text))
                Text(message.date.formatted(date: .abbreviated, time: .shortened))
                    .font(theme.small)
                    .foregroundStyle(theme.color(\.secondaryText))
                if message.isStreaming {
                    ProgressView().controlSize(.mini)
                    Text("Writing…").font(theme.small).foregroundStyle(theme.color(\.secondaryText))
                }
                Spacer(minLength: 0)
                if editing == nil, !message.isStreaming {
                    if operations.contains(.edit) {
                        Button("Edit") { model.startEditing(message) }
                            .buttonStyle(DiffCommentButtonStyle(theme: theme, kind: .link))
                            .disabled(model.isBusy)
                    }
                    if operations.contains(.delete) {
                        Button("Delete") { model.askToDelete(message) }
                            .buttonStyle(DiffCommentButtonStyle(theme: theme, kind: .link))
                            .disabled(model.isBusy)
                    }
                }
            }
            if let editing {
                DiffCommentComposerForm(composer: editing, theme: theme)
                    .id(ObjectIdentifier(editing))
                    .padding(-10)
                    .padding(.top, 10)
            } else if let custom = style.messageContent {
                custom(message, model.conversation)
            } else {
                if !message.markdown.isEmpty {
                    DiffCommentMarkdown(text: message.markdown, theme: theme)
                }
                if let edited = message.editedLines {
                    DiffCommentEditView(
                        lines: DiffCommentEdit.lines(from: model.conversation.place.text, to: edited),
                        theme: theme)
                }
            }
            if model.confirmingDelete == message.id {
                HStack(spacing: 8) {
                    Text("Delete this message?")
                        .font(theme.small)
                        .foregroundStyle(theme.color(\.text))
                    Button("Delete") { model.delete(message) }
                        .buttonStyle(DiffCommentButtonStyle(theme: theme, kind: .prominent))
                    Button("Keep") { model.cancelDelete() }
                        .buttonStyle(DiffCommentButtonStyle(theme: theme))
                    Spacer(minLength: 0)
                }
            }
        }
        .padding(10)
    }
}

/// The conversations of one file whose lines are no longer in the diff.
struct DiffMissingCommentsList: View {
    @ObservedObject var model: DiffMissingCommentsModel
    @ObservedObject var style: DiffCommentStyle

    var body: some View {
        let theme = style.theme
        let count = model.conversations.count
        let draftCount = model.drafts.count
        VStack(alignment: .leading, spacing: 0) {
            if count > 0 {
                Label(count == 1 ? "1 conversation on lines no longer in this diff"
                        : "\(count) conversations on lines no longer in this diff",
                      systemImage: "questionmark.bubble")
                    .font(theme.small.weight(.semibold))
                    .foregroundStyle(theme.color(\.secondaryText))
                    .padding(.horizontal, 12)
                    .padding(.top, 8)
                    .padding(.bottom, 2)
                ForEach(model.conversations) { conversation in
                    DiffConversationCard(model: conversation, style: style)
                }
            }
            if draftCount > 0 {
                Label(draftCount == 1 ? "1 unsent comment on lines no longer in this diff"
                        : "\(draftCount) unsent comments on lines no longer in this diff",
                      systemImage: "square.and.pencil")
                    .font(theme.small.weight(.semibold))
                    .foregroundStyle(theme.color(\.secondaryText))
                    .padding(.horizontal, 12)
                    .padding(.top, count > 0 ? 4 : 8)
                    .padding(.bottom, 2)
                ForEach(model.drafts, id: \.target) { composer in
                    if let place = composer.place {
                        DiffCommentOriginalLines(text: place.text, theme: theme)
                            .frame(maxWidth: 760)
                            .padding(.horizontal, 10)
                            .padding(.top, 4)
                    }
                    DiffCommentComposerBox(composer: composer, style: style)
                }
            }
        }
        .accessibilityElement(children: .contain)
        .accessibilityLabel("Comments on lines no longer in this diff")
    }
}
