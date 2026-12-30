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
/// Tool metadata without scanning or bounding input and output text.
struct CoordinatorChatToolHeading: Equatable, Sendable {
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
    let isNested: Bool

    init(_ tool: CoordinatorChatToolCallItem) {
        let trimmedTitle = tool.title.trimmingCharacters(in: .whitespacesAndNewlines)
        title = trimmedTitle.isEmpty ? (tool.toolName ?? tool.toolKind.displayLabel) : trimmedTitle
        kindLabel = tool.toolKind.displayLabel
        kindIcon = Self.icon(for: tool.toolKind)
        isNested = tool.parentToolCallId != nil
        toolName = tool.toolName.flatMap { $0.isEmpty ? nil : $0 }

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

struct CoordinatorChatToolPresentation: Equatable, Sendable {
    private let heading: CoordinatorChatToolHeading
    let input: CoordinatorChatBoundedText?
    let output: CoordinatorChatBoundedText?
    var title: String { heading.title }
    var kindLabel: String { heading.kindLabel }
    var kindIcon: String { heading.kindIcon }
    var statusLabel: String { heading.statusLabel }
    var statusIcon: String { heading.statusIcon }
    var tone: CoordinatorChatToolTone { heading.tone }
    var isRunning: Bool { heading.isRunning }
    var notRunLabel: String? { heading.notRunLabel }
    var toolName: String? { heading.toolName }
    var isNested: Bool { heading.isNested }

    init(_ tool: CoordinatorChatToolCallItem) {
        heading = CoordinatorChatToolHeading(tool)
        input = Self.bounded(tool.input)
        output = Self.bounded(tool.output)
    }

    var isExpandable: Bool {
        input != nil || output != nil || toolName != nil
    }

    private static func bounded(_ text: String?) -> CoordinatorChatBoundedText? {
        guard let text, !text.isEmpty else { return nil }
        return CoordinatorChatBoundedText(text)
    }

    static func icon(for kind: CoordinatorChatToolKind) -> String {
        CoordinatorChatToolHeading.icon(for: kind)
    }
}

// MARK: - Tool Row

/// One tool call as a compact line: title, and a status only when there is
/// something to say, expanding to its bounded input and output.
struct CoordinatorChatToolRow: View {
    let tool: CoordinatorChatToolCallItem
    var isNested: Bool? = nil
    /// When the call started. Given for a call still running in front of the
    /// reader, to show how long it has been.
    var startedAtMs: UInt64? = nil
    /// Open state kept by the conversation; the row keeps its own without it.
    var expansion: Binding<Bool>? = nil
    /// Listed under a run or an agent, where calls pack tighter.
    var isListed = false

    /// Vertical padding of a call, or a run of calls, that is a transcript row
    /// of its own. The lazy transcript estimates the rows it has not built from
    /// the ones it has, and shorter rows here left long transcripts blank at the
    /// tail after a reply (`testAppendedMarkdownRepliesRemainVisibleWithoutResize`).
    static let rowPadding: CGFloat = 7
    static let listedPadding: CGFloat = 2

    @Environment(\.coordinatorChatDetailsStartExpanded) private var startsExpanded
    @State private var localExpanded = false

    private var presentation: CoordinatorChatToolPresentation {
        CoordinatorChatToolPresentation(tool)
    }

    var body: some View {
        let model = presentation
        let isExpanded = expansion ?? $localExpanded
        VStack(alignment: .leading, spacing: 0) {
            FullRowDisclosureHeader(isExpanded: isExpanded, isExpandable: model.isExpandable) {
                header(model)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityIdentifier("coordinator-chat-tool-row")
            .accessibilityLabel("\(model.title), \(model.kindLabel), \(model.statusLabel)")

            if isExpanded.wrappedValue {
                CoordinatorChatToolDetails(model: model)
                    .padding(.leading, 16)
                    .padding(.vertical, 4)
            }
        }
        .padding(.horizontal, 10)
        .padding(.vertical, isListed ? Self.listedPadding : Self.rowPadding)
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(.leading, (isNested ?? model.isNested) ? 16 : 0)
        .onAppear {
            if expansion == nil, startsExpanded, model.isExpandable { localExpanded = true }
        }
    }

    private func header(_ model: CoordinatorChatToolPresentation) -> some View {
        HStack(spacing: 6) {
            Image(systemName: model.kindIcon)
                .font(.caption2)
                .foregroundStyle(model.isRunning ? Color.accentColor : .secondary)
                .frame(width: 14)
                .help(model.kindLabel)
            Text(model.title)
                .font(.system(.caption, design: .monospaced))
                .foregroundStyle(.secondary)
                .lineLimit(1)
                .truncationMode(.middle)
            Spacer(minLength: 6)
            status(model)
        }
    }

    /// A finished call that worked says nothing. The running one counts its
    /// time once a second; nothing here animates.
    @ViewBuilder
    private func status(_ model: CoordinatorChatToolPresentation) -> some View {
        if model.isRunning, let startedAtMs {
            TimelineView(.periodic(from: .now, by: 1)) { context in
                let seconds = max(0, context.date.timeIntervalSince1970 - Double(startedAtMs) / 1_000)
                statusText("running · \(CoordinatorChatAgentItem.formatDuration(seconds: UInt64(seconds)))", model)
                    .monospacedDigit()
            }
            .accessibilityIdentifier("coordinator-chat-tool-running")
        } else if model.tone != .success {
            statusText(model.statusLabel, model)
        }
    }

    private func statusText(_ text: String, _ model: CoordinatorChatToolPresentation) -> some View {
        Text(text)
            .font(.caption2)
            .foregroundStyle(model.tone == .neutral || model.tone == .active ? Color.secondary : model.tone.color)
            .lineLimit(1)
            .fixedSize()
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
    /// Open state kept by the conversation; the row keeps its own without it.
    var expansion: Binding<Bool>? = nil
    /// Listed under a run, where it packs tighter.
    var isListed = false

    @Environment(\.coordinatorChatDetailsStartExpanded) private var startsExpanded
    @State private var localExpanded = false

    private var hasText: Bool {
        !thought.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    var body: some View {
        let isExpanded = expansion ?? $localExpanded
        return VStack(alignment: .leading, spacing: 0) {
            FullRowDisclosureHeader(isExpanded: isExpanded, isExpandable: hasText) {
                HStack(spacing: 6) {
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

            if isExpanded.wrappedValue, hasText {
                Text(thought.text)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(.top, 6)
            }
        }
        .padding(.horizontal, 10)
        .padding(.vertical, isListed ? CoordinatorChatToolRow.listedPadding : 6)
        .frame(maxWidth: .infinity, alignment: .leading)
        .onAppear {
            if expansion == nil, startsExpanded, hasText { localExpanded = true }
        }
    }
}
