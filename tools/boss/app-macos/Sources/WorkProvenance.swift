import Foundation

/// The engine owns classification and wording. Unknown creator/source kinds
/// remain readable when the app and engine are upgraded independently.
@dynamicMemberLookup
struct WorkProvenance: Decodable, Hashable, Sendable {
    // Keep this growing record out of WorkTask/EngineEvent's inline layout.
    // Large unoptimized event frames can exhaust the socket decoder's Dispatch stack.
    private indirect enum Storage: Hashable, Sendable { case record(Record) }
    private let storage: Storage

    struct Record: Decodable, Hashable, Sendable {
        let creatorKind: String
        let creatorLabel: String
        let createdAt: String
        let summary: String
        let availability: String?
        let parts: [Part]?
        let sources: [Source]?
        let creatorActor: String?
        let createdVia: String?
        let reason: String?
    }

    init(from decoder: Decoder) throws {
        storage = .record(try Record(from: decoder))
    }

    subscript<Value>(dynamicMember keyPath: KeyPath<Record, Value>) -> Value {
        switch storage { case .record(let record): return record[keyPath: keyPath] }
    }

    struct Part: Decodable, Hashable, Sendable {
        let kind: String
        var text: String?
        var sourceIndex: Int?
        var label: String?
        var value: String?
    }

    /// Additive wire references, including chat and thread identities even
    /// while those surfaces cannot yet reveal an individual message.
    struct Source: Decodable, Hashable, Sendable {
        let kind: String
        var id: String?
        var name: String?
        var unavailable: Bool?
        var url: String?
        var number: Int?
        var repo: String?
        var eventId: String?
        var handledWorkItemId: String?
        var handledWorkItemName: String?
        var handledWorkItemUnavailable: Bool?
        var automationId: String?
        var phase: String?
        var findingCount: Int?
        var originWorkItemId: String?
        var originName: String?
        var ideaId: String?
        var sessionId: String?
        var generationId: String?
        var messageId: String?
        var sentAt: String?
        var transport: String?
        var threadId: String?
        var label: String?
        var executionId: String?
        var workItemId: String?
        var webUrl: String?
        var path: String?
        var canonicalId: String?

        var target: WorkOriginTarget? {
            guard unavailable != true else { return nil }
            switch kind {
            case "work_item": return id.map(WorkOriginTarget.workItem)
            case "project": return id.map(WorkOriginTarget.project)
            case "split_followup":
                return originWorkItemId.map(WorkOriginTarget.workItem) ?? ideaId.map(WorkOriginTarget.idea)
            case "pull_request":
                if let url = Self.webURL(url) { return .web(url) }
                guard let repo, let number, repo.split(separator: "/").count == 2,
                      let url = Self.webURL("https://github.com/\(repo)/pull/\(number)") else { return nil }
                return .web(url)
            case "pr_comment": return Self.webURL(url).map(WorkOriginTarget.web)
            case "external_tracker", "design_doc": return Self.webURL(webUrl).map(WorkOriginTarget.web)
            case "ci_build": return Self.webURL(url).map(WorkOriginTarget.web)
            case "automation": return automationId.map(WorkOriginTarget.automation)
            case "digest_event":
                if let handledWorkItemId, handledWorkItemUnavailable != true { return .workItem(handledWorkItemId) }
                return nil
            case "worker_execution":
                guard let executionId, let workItemId else { return workItemId.map(WorkOriginTarget.workItem) }
                return .execution(executionId, workItemId: workItemId)
            case "coordinator_chat":
                return Self.coordinatorTarget(sessionId: sessionId, generationId: generationId,
                                              messageId: messageId, sentAt: sentAt, transport: transport)
            case "thread":
                return Self.coordinatorTarget(threadId: threadId, messageId: messageId)
            default: return nil
            }
        }

        private static func coordinatorTarget(
            sessionId: String? = nil, generationId: String? = nil, messageId: String? = nil,
            sentAt: String? = nil, transport: String? = nil, threadId: String? = nil
        ) -> WorkOriginTarget? {
            var payload: [String: String] = [:]
            if let sessionId { payload["session_id"] = sessionId }
            if let generationId { payload["generation_id"] = generationId }
            if let messageId { payload["message_id"] = messageId }
            if let sentAt { payload["sent_at"] = sentAt }
            if let transport { payload["transport"] = transport }
            if let threadId { payload["thread_id"] = threadId }
            guard !payload.isEmpty,
                  let data = try? JSONSerialization.data(withJSONObject: payload, options: [.sortedKeys]),
                  let text = String(data: data, encoding: .utf8) else { return nil }
            return .coordinatorChat(text)
        }

        var displayLabel: String? {
            switch kind {
            case "work_item": return name ?? "Source work item"
            case "project": return name ?? "Source project"
            case "split_followup": return originName ?? (ideaId == nil ? "Source work item" : "Source idea")
            case "pull_request": return number.map { "PR #\($0)" } ?? "Pull request"
            case "pr_comment": return "PR comment"
            case "external_tracker": return canonicalId ?? "Source issue"
            case "automation": return name ?? "Automation"
            case "digest_event": return handledWorkItemName ?? "Digest entry"
            case "worker_execution": return "Worker run"
            case "design_doc": return path ?? "Design document"
            case "ci_build": return number.map { "Build \($0)" } ?? "CI build"
            case "coordinator_chat": return "Chat request"
            case "thread": return label ?? "Source thread"
            default: return nil
            }
        }

        func inlineLabel(fallback: String?) -> String {
            let title: String?
            switch kind {
            case "work_item", "project", "automation": title = name
            case "split_followup": title = originName
            case "digest_event": title = handledWorkItemName
            default: title = nil
            }
            return title.flatMap { $0.isEmpty ? nil : $0 } ?? fallback ?? displayLabel ?? "Source unavailable"
        }

        private static func webURL(_ raw: String?) -> URL? {
            guard let raw, let url = URL(string: raw), ["http", "https"].contains(url.scheme?.lowercased()),
                  url.host != nil else { return nil }
            return url
        }
    }

    static func parse(_ value: Any?) -> Self? {
        guard let value else { return nil }
        return UsageWireDecoder.decode(Self.self, from: value)
    }
}

enum WorkOriginTarget: Hashable, Sendable {
    case workItem(String), digest(String), automation(String), idea(String), project(String), web(URL)
    case execution(String, workItemId: String)
    case coordinatorChat(String)
}

struct WorkOriginPresentation: Equatable {
    struct Segment: Equatable {
        var text: String
        var target: WorkOriginTarget?
    }
    let segments: [Segment]
    let createdAt: String
    let reason: String?
    let availability: String?

    init(provenance: WorkProvenance?, createdAt: String, now: Date = Date(), calendar: Calendar = .current) {
        self.createdAt = provenance?.createdAt ?? createdAt
        reason = provenance?.reason
        availability = provenance?.availability
        guard let provenance else {
            segments = [Segment(text: "Origin unavailable")]
            return
        }
        let sources = provenance.sources ?? []
        var result: [Segment] = []
        var used = Set<Int>()
        for part in provenance.parts ?? [] {
            switch part.kind {
            case "text": result.append(Segment(text: part.text ?? ""))
            case "timestamp":
                result.append(Segment(text: FriendlyDate.format(part.value, now: now, calendar: calendar,
                                                                includeTodayLabel: true) ?? "Time not recorded"))
            case "source":
                let index = part.sourceIndex ?? -1
                let source = sources.indices.contains(index) ? sources[index] : nil
                used.insert(index)
                result.append(Segment(text: source?.inlineLabel(fallback: part.label) ?? part.label ?? "Source unavailable",
                                      target: source?.target))
            default: break
            }
        }
        if result.allSatisfy({ $0.text.isEmpty }) { result = [Segment(text: provenance.summary)] }
        var targets = Set(result.compactMap(\.target))
        func append(_ label: String, target: WorkOriginTarget? = nil) {
            if let target, !targets.insert(target).inserted { return }
            result.append(Segment(text: " · "))
            result.append(Segment(text: label, target: target))
        }
        for (index, source) in sources.enumerated() {
            let isConversation = source.kind == "coordinator_chat" || source.kind == "thread"
            if !used.contains(index), !isConversation, let target = source.target, let label = source.displayLabel {
                append(label, target: target)
            }
            if source.kind == "digest_event", let id = source.eventId { append("Digest entry", target: .digest(id)) }
            if source.kind == "coordinator_chat" {
                let isChat = source.transport == "chat" || source.messageId != nil
                if let time = FriendlyDate.format(source.sentAt, now: now, calendar: calendar, includeTodayLabel: true) {
                    append("Request: \(time)", target: source.target)
                } else if isChat {
                    append(source.target == nil ? "Chat message time and link unavailable" : "Chat request",
                           target: source.target)
                }
            }
            if source.kind == "thread" {
                append(source.label?.isEmpty == false ? source.label! : "Thread", target: source.target)
            }
        }
        segments = result
    }

    var text: String { segments.map(\.text).joined() }

    var labelPrefix: String { text.hasPrefix("Origin ") ? "" : "Origin: " }

    /// Keep supplemental History links unless this line already exposes the same destination.
    func supplementalLinks(_ links: [WorkItemHistoryLink]) -> [WorkItemHistoryLink] {
        let targets = Set(segments.compactMap(\.target))
        return links.filter { link in
            let target: WorkOriginTarget?
            switch link.kind {
            case "work_item": target = .workItem(link.target)
            case "origin", "pull_request":
                if let url = URL(string: link.target), ["http", "https"].contains(url.scheme?.lowercased()) {
                    target = .web(url)
                } else { target = .workItem(link.target) }
            default: target = nil
            }
            return target.map { !targets.contains($0) } ?? true
        }
    }

    func tooltip(calendar: Calendar = .current) -> String {
        ([labelPrefix + text, FriendlyDate.absolute(createdAt, calendar: calendar).map { "Created \($0)" }, reason]
            .compactMap { $0 }).joined(separator: "\n")
    }
}
