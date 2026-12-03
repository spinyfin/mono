import SwiftUI
import Textual

// MARK: - Completed Item Row

/// Renders one completed or in-place-updated `CoordinatorChatItem`.
///
/// Conforms to `Equatable` so `.equatable()` inside the `LazyVStack` skips
/// body evaluation and markdown reparsing for completed rows while a later
/// coordinator reply streams.
struct CoordinatorChatItemRow: View, @MainActor Equatable {
    let item: CoordinatorChatItem
    var generation: String? = nil
    let isPeerAttributedTurn: Bool
    /// This app's in-flight or failed answer to the item's permission request.
    var permissionAnswer: CoordinatorChatPermissionAnswerState?
    /// Whether an answer could reach the engine right now.
    var canAnswerPermission = false
    /// Sends the chosen option for a permission request: (requestId, optionId).
    /// Not part of equality: the closure only forwards to the model.
    var onAnswerPermission: (String, String) -> Void = { _, _ in }

    static func == (lhs: Self, rhs: Self) -> Bool {
        guard lhs.item == rhs.item
            && lhs.generation == rhs.generation
            && lhs.isPeerAttributedTurn == rhs.isPeerAttributedTurn
            && lhs.permissionAnswer == rhs.permissionAnswer
        else { return false }
        if case .permissionRequest = lhs.item.kind {
            return lhs.canAnswerPermission == rhs.canAnswerPermission
        }
        return true
    }

    var body: some View {
        switch item.kind {
        case let .message(message):
            CoordinatorChatMessageCard(
                message: message,
                generation: generation,
                isPeerAttributedTurn: isPeerAttributedTurn
            )
        case let .turnBoundary(boundary):
            CoordinatorChatTurnBoundaryView(boundary: boundary)
        case let .notice(notice):
            CoordinatorChatNoticeView(notice: notice)
        case let .toolCall(tool):
            CoordinatorChatToolRow(tool: tool)
        case let .thought(thought):
            CoordinatorChatThoughtRow(thought: thought)
        case let .permissionRequest(request):
            CoordinatorChatPermissionCard(
                request: request,
                answer: permissionAnswer,
                canAnswer: canAnswerPermission,
                onAnswer: { onAnswerPermission(request.requestId, $0) }
            )
        case let .usage(usage):
            CoordinatorChatGenericCollapsedRow(
                icon: "chart.bar",
                iconColor: .secondary,
                title: "Context usage",
                subtitle: Self.usageSubtitle(usage),
                detailSections: Self.usageDetailSections(usage)
            )
        case let .unknown(rawType):
            CoordinatorChatGenericCollapsedRow(
                icon: "ellipsis.circle",
                iconColor: .secondary,
                title: rawType.isEmpty ? "Activity" : "Activity (\(rawType))",
                subtitle: "item #\(item.seq)",
                detailSections: [("Metadata", "id: \(item.id)\nseq: \(item.seq)\nupdated_seq: \(item.updatedSeq)")]
            )
        }
    }

    private static func usageSubtitle(_ usage: CoordinatorChatUsage) -> String {
        guard usage.size > 0 else { return "\(usage.used) tokens" }
        let percent = Int((Double(usage.used) / Double(usage.size) * 100.0).rounded())
        return "\(percent)% (\(usage.used) / \(usage.size))"
    }

    private static func usageDetailSections(_ usage: CoordinatorChatUsage) -> [(String, String)] {
        var lines = ["Used: \(usage.used)", "Window: \(usage.size)"]
        if let model = usage.model, !model.isEmpty {
            lines.append("Model: \(model)")
        }
        if let cost = usage.costAmount {
            let currency = usage.costCurrency ?? "USD"
            lines.append(String(format: "Cost: %.4f %@", cost, currency))
        }
        return [("Usage", lines.joined(separator: "\n"))]
    }
}

// MARK: - Message Card

private struct CoordinatorChatMessageCard: View {
    let message: CoordinatorChatMessageItem
    var generation: String? = nil
    let isPeerAttributedTurn: Bool

    var body: some View {
        switch message.role {
        case .operator:
            VStack(alignment: .leading, spacing: 6) {
                roleHeader(label: "You", icon: "person.fill", tint: .accentColor)
                if !message.text.isEmpty {
                    CoordinatorChatMarkdownBlockView(markdown: message.text)
                }
                CoordinatorChatSentImageStrip(urls: storedImageURLs)
            }
            .padding(10)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(
                RoundedRectangle(cornerRadius: 8, style: .continuous)
                    .fill(Color.accentColor.opacity(0.09))
            )
            .overlay(
                RoundedRectangle(cornerRadius: 8, style: .continuous)
                    .stroke(Color.accentColor.opacity(0.22), lineWidth: 1)
            )

        case .coordinator:
            VStack(alignment: .leading, spacing: 6) {
                HStack(spacing: 6) {
                    roleHeader(label: "Coordinator", icon: "sparkles", tint: .secondary)
                    if isPeerAttributedTurn {
                        peerBadge("Peer turn")
                    }
                }
                CoordinatorChatMarkdownBlockView(
                    markdown: CoordinatorChatLinks.linkify(message.text)
                )
            }
            .padding(.vertical, 4)
            .frame(maxWidth: .infinity, alignment: .leading)

        case .engine:
            VStack(alignment: .leading, spacing: 6) {
                roleHeader(label: "Engine", icon: "gearshape", tint: .secondary)
                CoordinatorChatMarkdownBlockView(markdown: message.text)
            }
            .padding(10)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(
                RoundedRectangle(cornerRadius: 8, style: .continuous)
                    .fill(Color.secondary.opacity(0.07))
            )
            .overlay(
                RoundedRectangle(cornerRadius: 8, style: .continuous)
                    .stroke(Color.secondary.opacity(0.18), lineWidth: 1)
            )

        case .peer:
            let label = message.sender.flatMap { $0.isEmpty ? nil : "Peer · \($0)" } ?? "Peer"
            VStack(alignment: .leading, spacing: 6) {
                roleHeader(label: label, icon: "person.2.fill", tint: .indigo)
                CoordinatorChatMarkdownBlockView(markdown: message.text)
            }
            .padding(10)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(
                RoundedRectangle(cornerRadius: 8, style: .continuous)
                    .fill(Color.indigo.opacity(0.08))
            )
            .overlay(
                RoundedRectangle(cornerRadius: 8, style: .continuous)
                    .stroke(Color.indigo.opacity(0.24), lineWidth: 1)
            )

        case .unknown:
            VStack(alignment: .leading, spacing: 6) {
                roleHeader(label: "Message", icon: "text.bubble", tint: .secondary)
                CoordinatorChatMarkdownBlockView(markdown: message.text)
            }
            .padding(10)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(
                RoundedRectangle(cornerRadius: 8, style: .continuous)
                    .fill(Color.secondary.opacity(0.06))
            )
        }
    }

    private var storedImageURLs: [URL] {
        guard let generation else { return [] }
        return message.images.compactMap {
            CoordinatorChatImagePaths.fileURL(generation: generation, relativePath: $0.path)
        }
    }

    private func roleHeader(label: String, icon: String, tint: Color) -> some View {
        HStack(spacing: 4) {
            Image(systemName: icon)
                .font(.caption2.weight(.semibold))
                .foregroundStyle(tint)
            Text(label)
                .font(.caption.weight(.semibold))
                .foregroundStyle(tint)
        }
    }

    private func peerBadge(_ text: String) -> some View {
        HStack(spacing: 3) {
            Image(systemName: "person.2.fill")
                .font(.system(size: 9, weight: .semibold))
            Text(text)
                .font(.caption2.weight(.medium))
        }
        .foregroundStyle(.indigo)
        .padding(.horizontal, 6)
        .padding(.vertical, 2)
        .background(
            Capsule(style: .continuous)
                .fill(Color.indigo.opacity(0.12))
        )
    }
}

// MARK: - Streaming Row (Split Settled Blocks + Rate-Bounded Tail)

/// Renders the in-progress streaming coordinator message.
///
/// Already-complete top-level markdown blocks live in `settledBlocks` as
/// individually `Equatable` views so only `activeTail` is re-parsed on each
/// rate-bounded publish tick.
struct CoordinatorChatStreamingRow: View, @MainActor Equatable {
    let display: CoordinatorChatStreamingDisplay

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.display == rhs.display
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 6) {
                Image(systemName: "sparkles")
                    .font(.caption2.weight(.semibold))
                    .foregroundStyle(.secondary)
                Text("Coordinator")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                ProgressView()
                    .controlSize(.mini)
                    .scaleEffect(0.75)
                Text("streaming")
                    .font(.caption2)
                    .foregroundStyle(.orange)
            }

            ForEach(display.settledBlocks) { block in
                CoordinatorChatMarkdownBlockView(markdown: block.markdown)
                    .equatable()
            }

            if !display.activeTail.isEmpty {
                CoordinatorChatMarkdownBlockView(markdown: display.activeTail)
            }
        }
        .padding(.vertical, 4)
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

/// Reusable `Equatable` wrapper around `StructuredText(markdown:).bossMarkdown()`.
struct CoordinatorChatMarkdownBlockView: View, @MainActor Equatable {
    let markdown: String

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.markdown == rhs.markdown
    }

    var body: some View {
        StructuredText(markdown: markdown)
            .bossMarkdown()
            .textual.textSelection(.enabled)
            .frame(maxWidth: .infinity, alignment: .leading)
    }
}

// MARK: - Turn Boundary

private struct CoordinatorChatTurnBoundaryView: View {
    let boundary: CoordinatorChatTurnBoundaryItem

    private var label: String {
        var parts: [String] = []
        switch boundary.origin {
        case .peer:
            parts.append("Peer turn")
        case .taskNotification:
            parts.append("Background task")
        case .engine:
            parts.append("Engine turn")
        case .human:
            parts.append("Turn ended")
        case .unknown, nil:
            parts.append(boundary.agentInitiated ? "Autonomous turn" : "Turn ended")
        }

        if let stop = boundary.stopReason,
           !stop.isEmpty,
           stop != "end_turn",
           stop != "completed" {
            parts.append(stop.replacingOccurrences(of: "_", with: " "))
        }
        return parts.joined(separator: " · ")
    }

    private var isPeer: Bool {
        boundary.origin == .peer
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 8) {
                VStack { Divider() }
                HStack(spacing: 4) {
                    if isPeer {
                        Image(systemName: "person.2.fill")
                            .font(.system(size: 9, weight: .semibold))
                    }
                    Text(label)
                        .font(.caption2.weight(isPeer ? .semibold : .regular))
                }
                .foregroundStyle(isPeer ? AnyShapeStyle(Color.indigo) : AnyShapeStyle(.secondary))
                .fixedSize()
                VStack { Divider() }
            }
            if let error = boundary.error, !error.isEmpty {
                Text(error)
                    .font(.caption)
                    .foregroundStyle(.red)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
        }
        .padding(.vertical, 2)
    }
}

// MARK: - Notices

private struct CoordinatorChatNoticeView: View {
    let notice: CoordinatorChatNoticeItem

    var body: some View {
        switch notice.noticeKind {
        case .sessionStarted:
            dividerNotice(
                icon: "play.circle",
                text: notice.text.isEmpty ? "Coordinator session started" : notice.text,
                tint: .secondary
            )
        case .compaction:
            dividerNotice(
                icon: "scissors",
                text: compactionText,
                tint: .accentColor
            )
        case .error:
            calloutNotice(
                icon: "exclamationmark.triangle.fill",
                title: "Error",
                detail: notice.text,
                hint: nil,
                tint: .red
            )
        case .loginRequired:
            calloutNotice(
                icon: "person.crop.circle.badge.exclamationmark",
                title: "Claude login required",
                detail: notice.text,
                hint: "Run `claude login` in a terminal, then reset the coordinator.",
                tint: .orange
            )
        case .info, .unknown:
            dividerNotice(
                icon: "info.circle",
                text: notice.text,
                tint: .secondary
            )
        }
    }

    private var compactionText: String {
        if !notice.text.isEmpty { return notice.text }
        if let pre = notice.preTokens, let post = notice.postTokens {
            return "Context compacted (\(pre) → \(post) tokens)"
        }
        return "Context compacted"
    }

    private func dividerNotice(icon: String, text: String, tint: Color) -> some View {
        HStack(spacing: 8) {
            VStack { Divider() }
            HStack(spacing: 5) {
                Image(systemName: icon)
                    .font(.caption2.weight(.semibold))
                Text(text)
                    .font(.caption2.weight(.medium))
                    .lineLimit(2)
            }
            .foregroundStyle(tint)
            .padding(.horizontal, 8)
            .padding(.vertical, 3)
            .background(
                Capsule(style: .continuous)
                    .fill(tint.opacity(0.08))
            )
            VStack { Divider() }
        }
        .padding(.vertical, 2)
    }

    private func calloutNotice(
        icon: String,
        title: String,
        detail: String,
        hint: String?,
        tint: Color
    ) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 6) {
                Image(systemName: icon)
                    .foregroundStyle(tint)
                Text(title)
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(tint)
            }
            if !detail.isEmpty {
                Text(detail)
                    .font(.caption)
                    .foregroundStyle(.primary)
                    .fixedSize(horizontal: false, vertical: true)
                    .textSelection(.enabled)
            }
            if let hint {
                Text(hint)
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .fill(tint.opacity(0.10))
        )
        .overlay(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .stroke(tint.opacity(0.32), lineWidth: 1)
        )
    }
}

// MARK: - Generic Collapsed Row

/// Generic collapsed disclosure row used for usage snapshots and any
/// unrecognized future item kind.
private struct CoordinatorChatGenericCollapsedRow: View {
    let icon: String
    let iconColor: Color
    let title: String
    let subtitle: String?
    let detailSections: [(String, String)]

    @State private var isExpanded = false

    var body: some View {
        DisclosureGroup(isExpanded: $isExpanded) {
            if detailSections.isEmpty {
                Text("No details")
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(.top, 4)
            } else {
                VStack(alignment: .leading, spacing: 6) {
                    ForEach(Array(detailSections.enumerated()), id: \.offset) { _, section in
                        VStack(alignment: .leading, spacing: 2) {
                            Text(section.0)
                                .font(.caption2.weight(.semibold))
                                .foregroundStyle(.secondary)
                            Text(section.1)
                                .font(.system(.caption, design: .monospaced))
                                .foregroundStyle(.primary)
                                .textSelection(.enabled)
                                .frame(maxWidth: .infinity, alignment: .leading)
                        }
                    }
                }
                .padding(.top, 6)
            }
        } label: {
            HStack(spacing: 6) {
                Image(systemName: icon)
                    .font(.caption)
                    .foregroundStyle(iconColor)
                Text(title)
                    .font(.caption.weight(.medium))
                    .foregroundStyle(.primary)
                    .lineLimit(1)
                    .truncationMode(.tail)
                Spacer(minLength: 6)
                if let subtitle, !subtitle.isEmpty {
                    Text(subtitle)
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                }
            }
            .contentShape(Rectangle())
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
                .stroke(Color.secondary.opacity(0.16), lineWidth: 1)
        )
    }
}
