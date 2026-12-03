import OSLog
import SwiftUI

/// Presentation of an inbound message, using the same names as agent activity cards.
struct CoordinatorChatTurnSource: Equatable {
    let label: String
    let content: String

    static func isExternal(_ boundary: CoordinatorChatTurnBoundaryItem) -> Bool {
        boundary.origin == .peer || boundary.origin == .taskNotification || boundary.origin == .unknown
            || (boundary.agentInitiated && boundary.origin == nil)
    }

    init(boundary: CoordinatorChatTurnBoundaryItem) {
        let raw = boundary.originDetail ?? ""
        let fields = raw.data(using: .utf8)
            .flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String: Any] } ?? [:]
        let body = fields["body"] as? String ?? fields["text"] as? String ?? ""
        let name = [fields["description"], fields["name"], fields["sender"], fields["producer"], fields["server"], fields["from"]]
            .compactMap { $0 as? String }.first { !$0.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty }
        let summary = Self.tag("summary", in: body)
        let description = summary ?? name
        if fields["handback"] as? Bool == true || body.trimmingCharacters(in: .whitespacesAndNewlines).hasPrefix("<task-notification>") {
            let status = Self.tag("status", in: body)
            let action: String
            switch status {
            case "completed": action = "finished"
            case "failed": action = "failed"
            case "stopped", "cancelled", "killed": action = "stopped"
            default: action = fields["handback"] as? Bool == true ? "finished" : "update"
            }
            let isAgent = fields["handback"] as? Bool == true || fields["agentId"] != nil
                || fields["agent_id"] != nil || Self.tag("task-type", in: body) == "local_agent"
            let subject = isAgent ? "Background agent" : "Background task"
            label = description.map { "\(subject) \(action): \($0)" } ?? "\(subject) \(action)"
        } else if boundary.origin == .taskNotification {
            label = description.map { "Background task notification: \($0)" } ?? "Background task notification"
        } else if let name {
            label = fields["agentId"] != nil || fields["agent_id"] != nil
                ? "Report from background agent: \(name)" : "Message from \(name)"
        } else {
            label = "Message from another agent"
        }
        content = body.isEmpty ? (raw.isEmpty ? "Message content unavailable in this transcript." : raw) : body
    }

    private static func tag(_ name: String, in text: String) -> String? {
        guard let start = text.range(of: "<\(name)>"),
              let end = text.range(of: "</\(name)>", range: start.upperBound..<text.endIndex)
        else { return nil }
        let value = String(text[start.upperBound..<end.lowerBound]).trimmingCharacters(in: .whitespacesAndNewlines)
        return value.isEmpty ? nil : value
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
            if let peerIndex = result.indices.dropFirst(start).prefix(while: { $0 < firstResponse }).last(where: {
                if case let .message(message) = result[$0].kind { return message.role == .peer }
                return false
            }), case let .message(peer) = result[peerIndex].kind {
                let data = boundary.originDetail?.data(using: .utf8)
                var fields = data.flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String: Any] } ?? [:]
                let sourceBody = fields["body"] as? String ?? ""
                let sourceName = fields["name"] as? String ?? ""
                let sameSender = sourceName.isEmpty || sourceName == peer.sender || agents
                    .contains { $0.sessionId == sourceName && $0.name == peer.sender }
                // Reports received during a reply, or from another sender,
                // are independent activity and must retain their own content.
                if sameSender && (sourceBody.isEmpty || sourceBody == peer.text) {
                    if sourceName.isEmpty { fields["name"] = peer.sender }
                    if sourceBody.isEmpty { fields["body"] = peer.text }
                    boundary.originDetail = (try? JSONSerialization.data(withJSONObject: fields, options: [.sortedKeys]))
                        .flatMap { String(data: $0, encoding: .utf8) }
                    result.remove(at: peerIndex)
                }
            }
            if let raw = boundary.originDetail, let data = raw.data(using: .utf8),
               var fields = try? JSONSerialization.jsonObject(with: data) as? [String: Any] {
                let identities = [fields["agentId"] as? String, fields["agent_id"] as? String,
                    fields["runId"] as? String, Self.tag("task-id", in: fields["body"] as? String ?? ""),
                    Self.tag("tool-use-id", in: fields["body"] as? String ?? ""), fields["name"] as? String]
                let identity = identities.compactMap { $0 }.first
                if let agent = agents.first(where: { $0.sessionId == identity || $0.name == identity }) {
                    fields["name"] = agent.name
                    fields["agentId"] = agent.sessionId
                    boundary.originDetail = (try? JSONSerialization.data(withJSONObject: fields, options: [.sortedKeys]))
                        .flatMap { String(data: $0, encoding: .utf8) }
                }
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
        guard isExternal(boundary), Self(boundary: boundary).label == "Message from another agent" else { return }
        // Content stays private in unified logging; no raw reports in public logs.
        Logger(subsystem: "dev.spinyfin.bossmacapp", category: "coordinator-chat")
            .warning("Unrecognized agent message source: \(boundary.originDetail ?? "missing source metadata", privacy: .private)")
    }
}

struct CoordinatorChatTurnSourceView: View {
    let source: CoordinatorChatTurnSource
    var hasResponse = true
    @Environment(\.coordinatorChatDetailsStartExpanded) private var startsExpanded
    @State private var expansion: Bool?
    private var expanded: Bool { expansion ?? startsExpanded }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Button { expansion = !expanded } label: {
                HStack(spacing: 6) {
                    Image(systemName: expanded ? "chevron.down" : "chevron.right")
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
            .help("\(source.label)\n\n\(source.content)")
            if expanded {
                Text(source.content)
                    .font(.callout)
                    .textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(.quaternary.opacity(0.5), in: RoundedRectangle(cornerRadius: 8))
    }
}
