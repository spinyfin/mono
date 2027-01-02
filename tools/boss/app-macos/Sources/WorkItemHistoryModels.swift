import Foundation

struct WorkItemHistory: Decodable, Equatable, Sendable {
    let workItemId: String
    let rootWorkItemId: String
    let events: [WorkItemHistoryEvent]
    let generatedAtEpochS: Int64
    let name: String
    let summary: WorkItemHistorySummary
    let prUrl: String?

    static func parse(_ value: Any) -> Self? { UsageWireDecoder.decode(Self.self, from: value) }
}

struct WorkItemHistorySummary: Decodable, Equatable, Sendable {
    let cost: TaskCostReport
    let currentStatus: String
    let deleted: Bool
    let runCount: Int
    let elapsedSecs: Int64?
}

struct WorkItemHistoryEvent: Decodable, Equatable, Sendable, Identifiable {
    let id: String
    let workItemId: String
    let kind: String
    let title: String
    var links: [WorkItemHistoryLink] = []
    var metadata: [String: HistoryDetailValue] = [:]
    var timestampIsLowerBound = false
    var actor: String?
    var detail: String?
    var durationSecs: Int64?
    var occurredAtEpochS: Int64?
    var outcome: String?
    /// Present on Activity-feed events, which span many items.
    var workItemShortId: Int64?
}

struct WorkItemHistoryLink: Decodable, Equatable, Sendable, Hashable {
    let kind: String
    let label: String
    let target: String

    struct TranscriptTarget: Equatable, Sendable {
        let executionId: String
        let workItemId: String?
    }

    struct DocumentTarget: Equatable, Sendable {
        let path: String
        let repoRemoteURL: String?
        let gitRef: String?
    }

    func transcriptTarget(requireJSON: Bool = false) -> TranscriptTarget? {
        if let data = target.data(using: .utf8),
           let payload = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
           let execId = (payload["execution_id"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines),
           !execId.isEmpty {
            let itemId = (payload["work_item_id"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
            return TranscriptTarget(
                executionId: execId,
                workItemId: (itemId?.isEmpty == false) ? itemId : nil
            )
        }
        if requireJSON { return nil }
        let trimmed = target.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return nil }
        return TranscriptTarget(executionId: trimmed, workItemId: nil)
    }

    func documentTarget() -> DocumentTarget {
        if let data = target.data(using: .utf8),
           let payload = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
           let path = (payload["path"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines),
           !path.isEmpty {
            let repo = (payload["repo_remote_url"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
            let gitRef = (payload["git_ref"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
            return DocumentTarget(
                path: path,
                repoRemoteURL: (repo?.isEmpty == false) ? repo : nil,
                gitRef: (gitRef?.isEmpty == false) ? gitRef : nil
            )
        }
        return DocumentTarget(path: target, repoRemoteURL: nil, gitRef: nil)
    }
}

/// Preserves heterogeneous engine metadata, including future nested fields.
indirect enum HistoryDetailValue: Decodable, Equatable, Sendable {
    case string(String), number(Double), bool(Bool), null
    case array([Self]), object([String: Self])

    init(from decoder: Decoder) throws {
        let value = try decoder.singleValueContainer()
        if value.decodeNil() { self = .null }
        else if let text = try? value.decode(String.self) { self = .string(text) }
        else if let bool = try? value.decode(Bool.self) { self = .bool(bool) }
        else if let number = try? value.decode(Double.self) { self = .number(number) }
        else if let array = try? value.decode([Self].self) { self = .array(array) }
        else { self = .object(try value.decode([String: Self].self)) }
    }

    var text: String {
        switch self {
        case .string(let text): text
        case .number(let number): number.formatted(.number.grouping(.never))
        case .bool(let value): value ? "Yes" : "No"
        case .null: "Not recorded"
        case .array(let values): values.map(\.text).joined(separator: ", ")
        case .object(let values): values.keys.sorted().map { "\($0): \(values[$0]!.text)" }.joined(separator: ", ")
        }
    }

    var string: String? {
        if case .string(let text) = self { return text }
        return nil
    }

    var int64: Int64? {
        switch self {
        case .number(let number): Int64(number)
        case .string(let text): Int64(text)
        default: nil
        }
    }
}

typealias WorkItemHistoryState = UsageRequestState<WorkItemHistory>

extension UsageRequestState where Report == WorkItemHistory {
    static let historyDisabledErrorPrefix = "work-item history RPC is disabled"

    var historyDisabled: Bool {
        error?.hasPrefix(Self.historyDisabledErrorPrefix) == true
    }
}
