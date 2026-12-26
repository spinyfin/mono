import OSLog
import SwiftUI

/// Presentation of an inbound message, using the same names as agent activity cards.
struct CoordinatorChatTurnSource: Equatable {
    let label: String
    let content: String
    let isRecognized: Bool

    private static let internalProducers: Set<String> = ["session-task"]

    static func isExternal(_ boundary: CoordinatorChatTurnBoundaryItem) -> Bool {
        boundary.origin == .peer || boundary.origin == .taskNotification || boundary.origin == .unknown
            || (boundary.agentInitiated && boundary.origin == nil)
    }

    static func isPendingOrigin(_ boundary: CoordinatorChatTurnBoundaryItem) -> Bool {
        boundary.origin == nil
    }

    init(peerMessage: CoordinatorChatMessageItem, agent: CoordinatorChatAgentItem? = nil) {
        var payload: [String: Any] = [
            "name": agent?.name ?? peerMessage.sender ?? "",
            "body": peerMessage.text,
        ]
        if let agentId = agent?.sessionId {
            payload["agentId"] = agentId
        }
        let detail = (try? JSONSerialization.data(withJSONObject: payload, options: [.sortedKeys]))
            .flatMap { String(data: $0, encoding: .utf8) }
        self.init(boundary: CoordinatorChatTurnBoundaryItem(
            agentInitiated: true,
            error: nil,
            origin: .peer,
            stopReason: nil,
            originDetail: detail
        ))
    }

    init(boundary: CoordinatorChatTurnBoundaryItem) {
        let raw = boundary.originDetail ?? ""
        let fields = raw.data(using: .utf8)
            .flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String: Any] } ?? [:]
        let rawBody = fields["body"] as? String ?? fields["text"] as? String ?? ""
        let trimmedBody = rawBody.trimmingCharacters(in: .whitespacesAndNewlines)
        let isTaskNotificationEnvelope = trimmedBody.hasPrefix("<task-notification>")
        let summary = Self.tag("summary", in: rawBody)
        let resultText = isTaskNotificationEnvelope ? Self.tag("result", in: rawBody) : nil
        let rawDescription = Self.nonEmpty(fields["description"] as? String)
        let producer = Self.nonInternalProducer(fields["producer"] as? String)
        let senderName = [
            fields["name"] as? String,
            fields["sender"] as? String,
            producer,
            fields["server"] as? String,
            fields["from"] as? String,
        ].compactMap(Self.nonEmpty).first
        let titleName = summary ?? senderName
        let hasAgentId = fields["agentId"] != nil || fields["agent_id"] != nil || fields["toolCallId"] != nil
        let sourceStatus = Self.tag("status", in: rawBody)
            ?? Self.nonEmpty(fields["status"] as? String)
            ?? Self.nonEmpty(fields["agentStatus"] as? String)

        if fields["handback"] as? Bool == true || isTaskNotificationEnvelope {
            let action: String
            switch sourceStatus {
            case "completed": action = "finished"
            case "failed": action = "failed"
            case "stopped", "cancelled", "killed": action = "stopped"
            default: action = fields["handback"] as? Bool == true ? "finished" : "update"
            }
            let isAgent = fields["handback"] as? Bool == true || hasAgentId
                || Self.tag("task-type", in: rawBody) == "local_agent"
            let subject = isAgent ? "Background agent" : "Background task"
            label = titleName.map { "\(subject) \(action): \($0)" } ?? "\(subject) \(action)"
            isRecognized = true
        } else if boundary.origin == .taskNotification {
            if hasAgentId {
                let action: String
                switch sourceStatus {
                case "completed": action = "finished"
                case "failed": action = "failed"
                case "stopped", "cancelled", "killed": action = "stopped"
                default: action = "notification"
                }
                label = titleName.map { "Background agent \(action): \($0)" } ?? "Background agent \(action)"
                isRecognized = true
            } else {
                label = titleName.map { "Background task notification: \($0)" } ?? "Background task notification"
                isRecognized = titleName != nil
            }
        } else if let name = senderName {
            label = hasAgentId ? "Report from background agent: \(name)" : "Message from \(name)"
            isRecognized = true
        } else if boundary.agentInitiated && boundary.origin == nil {
            label = "Background task"
            isRecognized = false
        } else {
            label = "Message from another agent"
            isRecognized = false
        }

        if isTaskNotificationEnvelope {
            content = resultText ?? summary ?? rawBody
        } else if !rawBody.isEmpty {
            content = rawBody
        } else if let rawDescription {
            content = rawDescription
        } else if !raw.isEmpty {
            content = raw
        } else {
            content = "Message content unavailable in this transcript."
        }
    }

    private static func nonEmpty(_ value: String?) -> String? {
        guard let trimmed = value?.trimmingCharacters(in: .whitespacesAndNewlines), !trimmed.isEmpty else {
            return nil
        }
        return trimmed
    }

    private static func nonInternalProducer(_ value: String?) -> String? {
        guard let trimmed = nonEmpty(value), !internalProducers.contains(trimmed.lowercased()) else {
            return nil
        }
        return trimmed
    }

    private static func tag(_ name: String, in text: String) -> String? {
        guard let start = text.range(of: "<\(name)>"),
              let end = text.range(of: "</\(name)>", range: start.upperBound..<text.endIndex)
        else { return nil }
        let value = String(text[start.upperBound..<end.lowerBound]).trimmingCharacters(in: .whitespacesAndNewlines)
        return value.isEmpty ? nil : value
    }

    private static func resolveAgent(in fields: inout [String: Any], agents: [CoordinatorChatAgentItem]) -> Bool {
        let body = fields["body"] as? String ?? fields["text"] as? String ?? ""
        let candidates = [
            fields["agentId"] as? String,
            fields["agent_id"] as? String,
            fields["toolCallId"] as? String,
            fields["runId"] as? String,
            Self.tag("task-id", in: body),
            Self.tag("tool-use-id", in: body),
            fields["name"] as? String,
            fields["sender"] as? String,
            Self.nonInternalProducer(fields["producer"] as? String),
        ].compactMap(Self.nonEmpty)
        for candidate in candidates {
            if let agent = agents.first(where: { $0.sessionId == candidate || $0.name == candidate }) {
                var changed = false
                if fields["name"] as? String != agent.name {
                    fields["name"] = agent.name
                    changed = true
                }
                if fields["agentId"] as? String != agent.sessionId {
                    fields["agentId"] = agent.sessionId
                    changed = true
                }
                let terminalStatus: String? = switch agent.status {
                case .completed: "completed"
                case .failed: "failed"
                case .stopped: "stopped"
                case .running, .unknown: nil
                }
                if let terminalStatus, fields["agentStatus"] as? String != terminalStatus {
                    fields["agentStatus"] = terminalStatus
                    changed = true
                }
                return changed
            }
        }
        return false
    }

    private static func isCoordinatorResponse(_ item: CoordinatorChatItem) -> Bool {
        switch item.kind {
        case let .message(message): message.role == .coordinator
        case .thought, .toolCall, .permissionRequest: true
        default: false
        }
    }

    /// Origin arrives after the reply. Move its row above the first response,
    /// without crossing an earlier turn or a new human/engine prompt.
    static func transcript(_ items: [CoordinatorChatItem], agents: [CoordinatorChatAgentItem]) -> [CoordinatorChatItem] {
        var result: [CoordinatorChatItem] = []
        var previousTurnEnd = 0
        for item in items {
            if case let .message(message) = item.kind, message.role == .coordinator,
               message.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
               message.images.isEmpty { continue }

            guard case var .turnBoundary(boundary) = item.kind, isExternal(boundary) else {
                result.append(item)
                if case .turnBoundary = item.kind { previousTurnEnd = result.count }
                continue
            }
            let start = max(previousTurnEnd, result.lastIndex { candidate in
                if case .turnBoundary = candidate.kind { return true }
                if case let .message(message) = candidate.kind {
                    return message.role == .operator || message.role == .engine
                }
                return false
            }.map { $0 + 1 } ?? 0)
            let firstResponse = result.indices.dropFirst(start).first {
                isCoordinatorResponse(result[$0])
            } ?? result.endIndex

            let rawOriginDetail = boundary.originDetail
            var fields = rawOriginDetail?.data(using: .utf8)
                .flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String: Any] } ?? [:]
            var fieldsChanged = Self.resolveAgent(in: &fields, agents: agents)

            if let peerIndex = result.indices.dropFirst(start).prefix(while: { $0 < firstResponse }).last(where: {
                if case let .message(message) = result[$0].kind { return message.role == .peer }
                return false
            }), case let .message(peer) = result[peerIndex].kind {
                let sourceBody = Self.nonEmpty(fields["body"] as? String ?? fields["text"] as? String) ?? ""
                let sourceIdentities = Set([
                    fields["name"] as? String,
                    fields["agentId"] as? String,
                    fields["agent_id"] as? String,
                    fields["sender"] as? String,
                    fields["producer"] as? String,
                    fields["runId"] as? String,
                    fields["server"] as? String,
                    fields["from"] as? String,
                ].compactMap(Self.nonEmpty))
                let peerSender = Self.nonEmpty(peer.sender) ?? ""
                let peerText = peer.text.trimmingCharacters(in: .whitespacesAndNewlines)
                let senderMatches = !peerSender.isEmpty && (
                    sourceIdentities.contains(peerSender)
                        || agents.contains { $0.name == peerSender && sourceIdentities.contains($0.sessionId) }
                )
                let senderConflicts = !sourceIdentities.isEmpty && !senderMatches
                let bodyMatches = !sourceBody.isEmpty && sourceBody == peerText
                let bodyConflicts = !sourceBody.isEmpty && sourceBody != peerText
                let barePeerBoundary = boundary.origin == .peer && rawOriginDetail == nil

                // Require positive correlation (matching identity or content), or a bare
                // peer turn boundary with no origin metadata, to merge and remove the peer row.
                if !senderConflicts && !bodyConflicts && (senderMatches || bodyMatches || barePeerBoundary) {
                    if Self.nonEmpty(fields["name"] as? String) == nil, !peerSender.isEmpty {
                        fields["name"] = peerSender
                    }
                    if sourceBody.isEmpty, !peer.text.isEmpty {
                        fields["body"] = peer.text
                    }
                    if fields["agentId"] == nil {
                        _ = Self.resolveAgent(in: &fields, agents: agents)
                    }
                    fieldsChanged = true
                    result.remove(at: peerIndex)
                }
            }

            if fieldsChanged {
                boundary.originDetail = (try? JSONSerialization.data(withJSONObject: fields, options: [.sortedKeys]))
                    .flatMap { String(data: $0, encoding: .utf8) }
            }
            let response = result.indices.dropFirst(start).first {
                isCoordinatorResponse(result[$0])
            }
            boundary.sourceHasResponse = response != nil
            let row = CoordinatorChatItem(id: item.id, seq: item.seq, updatedSeq: item.updatedSeq,
                tsMs: item.tsMs, kind: .turnBoundary(boundary))
            result.insert(row, at: response ?? result.endIndex)
            previousTurnEnd = result.count
        }
        return result
    }

    static func logUnrecognized(_ boundary: CoordinatorChatTurnBoundaryItem) {
        guard isExternal(boundary), !isPendingOrigin(boundary), !Self(boundary: boundary).isRecognized else { return }
        // Content stays private in unified logging; no raw reports in public logs.
        Logger(subsystem: "dev.spinyfin.bossmacapp", category: "coordinator-chat")
            .warning("Unrecognized agent message source: \(boundary.originDetail ?? "missing source metadata", privacy: .private)")
    }
}

struct CoordinatorChatTurnSourceView: View {
    let source: CoordinatorChatTurnSource
    var hasResponse = true
    var entryID: String? = nil
    var threadBadges: [CoordinatorChatThreadBadge] = []
    var showsJumpToFullChat = false
    var isExpanded: Bool? = nil
    var onSetExpanded: ((Bool) -> Void)? = nil
    var onSelectThread: (String) -> Void = { _ in }
    var onShowInFullChat: () -> Void = {}
    @Environment(\.coordinatorChatDetailsStartExpanded) private var startsExpanded
    @Environment(\.coordinatorChatTailFollowControl) private var tailFollowControl
    @State private var expansion: Bool?

    private var presentation: CoordinatorChatLargeMessagePresentation {
        CoordinatorChatLargeMessagePresentation(text: source.content, role: .peer)
    }

    private var expanded: Bool {
        if let isExpanded { return isExpanded }
        if let expansion { return expansion }
        if presentation.isCompactAutomatic && onSetExpanded != nil {
            return false
        }
        return startsExpanded
    }

    private func setExpanded(_ next: Bool) {
        guard next != expanded else { return }
        if next {
            tailFollowControl?.willExpandMessage(entryID)
        } else {
            tailFollowControl?.willCollapseMessage(entryID)
        }
        onSetExpanded?(next)
        if isExpanded == nil {
            expansion = next
        }
    }

    private var compactTitle: String {
        guard presentation.isCompactAutomatic,
              presentation.title != CoordinatorChatLargeMessagePresentation.fallbackTitle,
              !source.label.localizedCaseInsensitiveContains(presentation.title)
        else {
            return source.label
        }
        return "\(source.label) · \(presentation.title)"
    }

    private var tooltipText: String {
        if presentation.isCompactAutomatic {
            return compactTitle
        }
        let clipped = source.content.count > 400
            ? String(source.content.prefix(400)) + "…"
            : source.content
        return "\(source.label)\n\n\(clipped)"
    }

    var body: some View {
        let isCompact = presentation.isCompactAutomatic
        let isOpen = expanded
        VStack(alignment: .leading, spacing: 6) {
            if isCompact {
                HStack(spacing: 6) {
                    HStack(spacing: 6) {
                        Image(systemName: "person.crop.rectangle.stack")
                        Text(compactTitle)
                            .multilineTextAlignment(.leading)
                            .lineLimit(1)
                            .truncationMode(.tail)
                        if hasResponse { VStack { Divider() } }
                        Spacer(minLength: 4)
                        Text(presentation.sizeLabel)
                            .font(.caption2.monospacedDigit())
                            .foregroundStyle(.secondary)
                            .fixedSize()
                    }
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .contentShape(Rectangle())
                    .onTapGesture {
                        setExpanded(!isOpen)
                    }

                    Button {
                        setExpanded(!isOpen)
                    } label: {
                        HStack(spacing: 3) {
                            Text(isOpen ? "Close" : "Open")
                            Image(systemName: isOpen ? "chevron.up" : "chevron.down")
                                .font(.system(size: 8.5, weight: .semibold))
                        }
                        .font(.caption2.weight(.medium))
                        .foregroundStyle(Color.accentColor)
                        .padding(.horizontal, 7)
                        .padding(.vertical, 2.5)
                        .background(
                            RoundedRectangle(cornerRadius: 5, style: .continuous)
                                .fill(Color.accentColor.opacity(0.09))
                        )
                        .overlay(
                            RoundedRectangle(cornerRadius: 5, style: .continuous)
                                .stroke(Color.accentColor.opacity(0.24), lineWidth: 1)
                        )
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .fixedSize()
                    .accessibilityIdentifier("coordinator-chat-message-toggle")
                    .accessibilityLabel(isOpen ? "Collapse message" : presentation.expandLabel)
                }
                .help(tooltipText)
            } else {
                FullRowDisclosureHeader(isExpanded: Binding(get: { isOpen }, set: { setExpanded($0) })) {
                    HStack(spacing: 6) {
                        Image(systemName: "person.crop.rectangle.stack")
                        Text(source.label)
                            .multilineTextAlignment(.leading)
                            .lineLimit(hasResponse ? 2 : 1)
                        if hasResponse { VStack { Divider() } }
                    }
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .help(tooltipText)
            }

            if isOpen {
                if isCompact {
                    Divider()
                    CoordinatorChatMarkdownBlockView(
                        markdown: source.content,
                        allowCodeBlockCopy: true
                    )
                    .equatable()
                } else {
                    Text(source.content)
                        .font(.callout)
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                }
            }
            CoordinatorChatThreadBadgeStrip(
                badges: threadBadges,
                showsJumpToFullChat: showsJumpToFullChat,
                onSelect: onSelectThread,
                onShowInFullChat: onShowInFullChat
            )
        }
        .padding(.horizontal, 10)
        .padding(.vertical, (isCompact && !isOpen) ? 7 : 10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(.quaternary.opacity(0.5), in: RoundedRectangle(cornerRadius: 8))
    }
}
