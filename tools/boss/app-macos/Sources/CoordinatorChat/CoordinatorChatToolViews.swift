import SwiftUI

// MARK: - Bounded Text

/// Tool input or output as the engine delivers it: already bounded, with a
/// trailing `… truncated: N of M characters shown` line when it was cut.
/// The marker is split off so the row can show it as its own caption.
struct CoordinatorChatBoundedText: Equatable, Sendable {
    let body: String
    /// The engine's truncation line, without its leading ellipsis.
    let truncationNote: String?

    /// Prefix the engine's bounding step puts on its truncation line.
    private static let markerPrefix = "… truncated: "

    init(_ text: String) {
        if let range = text.range(of: "\n" + Self.markerPrefix, options: .backwards),
           !text[range.upperBound...].contains("\n") {
            body = String(text[..<range.lowerBound])
            truncationNote = "truncated: " + text[range.upperBound...]
        } else if text.hasPrefix(Self.markerPrefix), !text.contains("\n") {
            body = ""
            truncationNote = "truncated: " + text.dropFirst(Self.markerPrefix.count)
        } else {
            body = text
            truncationNote = nil
        }
    }

    /// True when the body already carries markdown code fences. Tool output
    /// arrives fenced, so it renders as markdown as is; fencing it again would
    /// nest the fences.
    var isFencedMarkdown: Bool {
        body.split(separator: "\n", omittingEmptySubsequences: true).contains { line in
            line.trimmingCharacters(in: .whitespaces).hasPrefix("```")
        }
    }
}

// MARK: - Expansion Default

private struct CoordinatorChatDetailsStartExpandedKey: EnvironmentKey {
    static let defaultValue = false
}

extension EnvironmentValues {
    /// Opens tool and thinking rows when they first appear. Used by quiet
    /// screenshot captures; rows start collapsed otherwise.
    var coordinatorChatDetailsStartExpanded: Bool {
        get { self[CoordinatorChatDetailsStartExpandedKey.self] }
        set { self[CoordinatorChatDetailsStartExpandedKey.self] = newValue }
    }
}

// MARK: - Presentation

/// How the status of a tool call is told apart at a glance.
enum CoordinatorChatToolTone: Equatable, Sendable {
    case neutral
    case active
    case success
    case failure
    case notRun

    var color: Color {
        switch self {
        case .neutral: .secondary
        case .active: .accentColor
        case .success: .green
        case .failure: .red
        case .notRun: .orange
        }
    }
}

/// What a tool row shows, derived from the item so it can be tested without
/// rendering.
struct CoordinatorChatToolPresentation: Equatable, Sendable {
    let title: String
    let kindLabel: String
    let kindIcon: String
    let statusLabel: String
    let statusIcon: String
    let tone: CoordinatorChatToolTone
    /// Show a spinner: the call has been started and has not finished.
    let isRunning: Bool
    /// Set when the call was refused or aborted before it ran, from the
    /// `nonExecutionKind` Claude Code reports. It does not name a cause beyond
    /// that value; the auto-mode classifier's own denial shape has not been
    /// observed, so nothing here claims to recognise it.
    let notRunLabel: String?
    let toolName: String?
    let input: CoordinatorChatBoundedText?
    let output: CoordinatorChatBoundedText?
    let isNested: Bool

    init(_ tool: CoordinatorChatToolCallItem) {
        let trimmedTitle = tool.title.trimmingCharacters(in: .whitespacesAndNewlines)
        title = trimmedTitle.isEmpty ? (tool.toolName ?? tool.toolKind.displayLabel) : trimmedTitle
        kindLabel = tool.toolKind.displayLabel
        kindIcon = Self.icon(for: tool.toolKind)
        isNested = tool.parentToolCallId != nil
        toolName = tool.toolName.flatMap { $0.isEmpty ? nil : $0 }
        input = Self.bounded(tool.input)
        output = Self.bounded(tool.output)

        let notRun = tool.nonExecutionKind.flatMap { $0.isEmpty ? nil : $0 }
        notRunLabel = notRun.map { "Not run · \($0)" }

        if notRun != nil {
            statusLabel = "not run"
            statusIcon = "nosign"
            tone = .notRun
            isRunning = false
            return
        }
        switch tool.status {
        case .pending:
            statusLabel = "pending"
            statusIcon = "circle.dotted"
            tone = .neutral
            isRunning = false
        case .inProgress:
            statusLabel = "running"
            statusIcon = "arrow.triangle.2.circlepath"
            tone = .active
            isRunning = true
        case .completed:
            statusLabel = "completed"
            statusIcon = "checkmark.circle.fill"
            tone = .success
            isRunning = false
        case .failed:
            statusLabel = "failed"
            statusIcon = "xmark.octagon.fill"
            tone = .failure
            isRunning = false
        case .unknown:
            statusLabel = "unknown"
            statusIcon = "questionmark.circle"
            tone = .neutral
            isRunning = false
        }
    }

    var isExpandable: Bool {
        input != nil || output != nil || toolName != nil
    }

    private static func bounded(_ text: String?) -> CoordinatorChatBoundedText? {
        guard let text, !text.isEmpty else { return nil }
        return CoordinatorChatBoundedText(text)
    }

    static func icon(for kind: CoordinatorChatToolKind) -> String {
        switch kind {
        case .read: "doc.text"
        case .edit: "pencil"
        case .delete: "trash"
        case .move: "arrow.right.doc.on.clipboard"
        case .search: "magnifyingglass"
        case .execute: "terminal"
        case .think: "brain"
        case .fetch: "arrow.down.circle"
        case .switchMode: "arrow.left.arrow.right"
        case .other: "wrench.and.screwdriver"
        }
    }
}

// MARK: - Tool Row

/// One tool call: title, kind, status and a spinner while it runs, expanding to
/// its bounded input and output.
struct CoordinatorChatToolRow: View {
    let tool: CoordinatorChatToolCallItem
    var isNested: Bool? = nil

    @Environment(\.coordinatorChatDetailsStartExpanded) private var startsExpanded
    @State private var isExpanded = false

    private var presentation: CoordinatorChatToolPresentation {
        CoordinatorChatToolPresentation(tool)
    }

    var body: some View {
        let model = presentation
        VStack(alignment: .leading, spacing: 0) {
            Button {
                guard model.isExpandable else { return }
                withAnimation(.easeInOut(duration: 0.12)) { isExpanded.toggle() }
            } label: {
                header(model)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityIdentifier("coordinator-chat-tool-row")
            .accessibilityLabel("\(model.title), \(model.kindLabel), \(model.statusLabel)")

            if isExpanded {
                CoordinatorChatToolDetails(model: model)
                    .padding(.top, 6)
            }
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 7)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .fill(Color.secondary.opacity(0.07))
        )
        .overlay(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .stroke(model.tone.color.opacity(model.tone == .neutral ? 0.16 : 0.30), lineWidth: 1)
        )
        .padding(.leading, (isNested ?? model.isNested) ? 16 : 0)
        .onAppear {
            if startsExpanded, model.isExpandable { isExpanded = true }
        }
    }

    private func header(_ model: CoordinatorChatToolPresentation) -> some View {
        HStack(spacing: 6) {
            if model.isExpandable {
                Image(systemName: "chevron.right")
                    .font(.system(size: 9, weight: .semibold))
                    .foregroundStyle(.secondary)
                    .rotationEffect(.degrees(isExpanded ? 90 : 0))
                    .frame(width: 10)
            }
            Image(systemName: model.kindIcon)
                .font(.caption)
                .foregroundStyle(.secondary)
                .help(model.kindLabel)
            Text(model.title)
                .font(.system(.caption, design: .monospaced).weight(.medium))
                .foregroundStyle(.primary)
                .lineLimit(1)
                .truncationMode(.middle)
            Spacer(minLength: 6)
            if model.isRunning {
                ProgressView()
                    .controlSize(.mini)
                    .scaleEffect(0.7)
                    .frame(width: 14, height: 14)
                    .accessibilityIdentifier("coordinator-chat-tool-running")
            } else {
                Image(systemName: model.statusIcon)
                    .font(.caption)
                    .foregroundStyle(model.tone.color)
            }
            Text(model.statusLabel)
                .font(.caption2)
                .foregroundStyle(model.tone == .neutral ? Color.secondary : model.tone.color)
                .lineLimit(1)
        }
    }
}

/// Shared bounded launch and tool details, including failures before execution.
struct CoordinatorChatToolDetails: View {
    let model: CoordinatorChatToolPresentation

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            if let notRun = model.notRunLabel {
                Text(notRun)
                    .font(.caption2.weight(.semibold))
                    .foregroundStyle(.orange)
                    .textSelection(.enabled)
                    .accessibilityIdentifier("coordinator-chat-tool-not-run")
            }
            if let name = model.toolName {
                detailSection("Tool") {
                    Text(name)
                        .font(.system(.caption, design: .monospaced))
                        .textSelection(.enabled)
                }
            }
            if let input = model.input {
                detailSection("Input") {
                    CoordinatorChatBoundedBlock(text: input, rendersMarkdown: false)
                }
            }
            if let output = model.output {
                detailSection("Output") {
                    CoordinatorChatBoundedBlock(text: output, rendersMarkdown: output.isFencedMarkdown)
                }
            }
        }
    }

    private func detailSection<Content: View>(
        _ title: String,
        @ViewBuilder content: () -> Content
    ) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(title)
                .font(.caption2.weight(.semibold))
                .foregroundStyle(.secondary)
            content()
        }
    }
}

/// Bounded input or output: scrolls inside a fixed maximum height and shows the
/// engine's truncation marker as its own line.
struct CoordinatorChatBoundedBlock: View {
    let text: CoordinatorChatBoundedText
    /// True for tool output that already contains markdown fences. Rendered
    /// as is, never fenced a second time.
    let rendersMarkdown: Bool

    static let maxHeight: CGFloat = 220

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            if !text.body.isEmpty {
                ScrollView(.vertical) {
                    content
                        .frame(maxWidth: .infinity, alignment: .leading)
                }
                .frame(maxHeight: Self.maxHeight)
                .fixedSize(horizontal: false, vertical: true)
            }
            if let note = text.truncationNote {
                Label(note, systemImage: "scissors")
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .textSelection(.enabled)
                    .accessibilityIdentifier("coordinator-chat-truncation-marker")
            }
        }
    }

    @ViewBuilder
    private var content: some View {
        if rendersMarkdown {
            CoordinatorChatMarkdownBlockView(markdown: text.body)
                .equatable()
        } else {
            Text(text.body)
                .font(.system(.caption, design: .monospaced))
                .foregroundStyle(.primary)
                .textSelection(.enabled)
        }
    }
}

// MARK: - Thinking

/// A reasoning block, collapsed until opened. Nothing is shown to open when the
/// agent sent no text.
struct CoordinatorChatThoughtRow: View {
    let thought: CoordinatorChatThoughtItem

    @Environment(\.coordinatorChatDetailsStartExpanded) private var startsExpanded
    @State private var isExpanded = false

    private var hasText: Bool {
        !thought.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            Button {
                guard hasText else { return }
                withAnimation(.easeInOut(duration: 0.12)) { isExpanded.toggle() }
            } label: {
                HStack(spacing: 6) {
                    if hasText {
                        Image(systemName: "chevron.right")
                            .font(.system(size: 9, weight: .semibold))
                            .foregroundStyle(.secondary)
                            .rotationEffect(.degrees(isExpanded ? 90 : 0))
                            .frame(width: 10)
                    }
                    Image(systemName: "sparkles")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    Text("Thinking")
                        .font(.caption.weight(.medium))
                        .italic()
                        .foregroundStyle(.secondary)
                    Spacer(minLength: 6)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityIdentifier("coordinator-chat-thought-row")

            if isExpanded, hasText {
                Text(thought.text)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(.top, 6)
            }
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 6)
        .frame(maxWidth: .infinity, alignment: .leading)
        .onAppear {
            if startsExpanded, hasText { isExpanded = true }
        }
    }
}
