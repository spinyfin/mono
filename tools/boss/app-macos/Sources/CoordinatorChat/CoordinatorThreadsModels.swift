import Foundation

// MARK: - Wire Vocabulary (mirrors `tools/boss/protocol/src/types/coordinator_threads.rs`)

/// Lifecycle status of a coordinator thread. Only `active` and `reported`
/// threads appear in the Threads pane; the rest are reachable through the
/// "Closed" popover.
enum CoordinatorThreadStatus: Equatable, Sendable {
    case active
    case reported
    case resolved
    case closed
    case expired
    /// A status this app version does not know. Never shown in the pane.
    case unknown(String)

    init(wire: String) {
        switch wire {
        case "active": self = .active
        case "reported": self = .reported
        case "resolved": self = .resolved
        case "closed": self = .closed
        case "expired": self = .expired
        default: self = .unknown(wire)
        }
    }

    /// Shown in the primary Threads pane.
    var isOpen: Bool {
        switch self {
        case .active, .reported: true
        case .resolved, .closed, .expired, .unknown: false
        }
    }

    /// Searchable and reopenable from the "Closed" popover.
    var isArchived: Bool {
        switch self {
        case .resolved, .closed, .expired: true
        case .active, .reported, .unknown: false
        }
    }

    var archivedLabel: String {
        switch self {
        case .resolved: "Resolved"
        case .expired: "Expired"
        default: "Closed"
        }
    }
}

enum CoordinatorThreadCreationTrigger: Equatable, Sendable {
    case subagent
    case workItem
    case followup
    case ongoingEffort
    case manual
    case unknown(String)

    init(wire: String) {
        switch wire {
        case "subagent": self = .subagent
        case "work_item": self = .workItem
        case "followup": self = .followup
        case "ongoing_effort": self = .ongoingEffort
        case "manual": self = .manual
        default: self = .unknown(wire)
        }
    }
}

enum CoordinatorThreadLinkKind: Equatable, Hashable, Sendable {
    case project
    case workItem
    case subagent
    case unknown(String)

    init(wire: String) {
        switch wire {
        case "project": self = .project
        case "work_item": self = .workItem
        case "subagent": self = .subagent
        default: self = .unknown(wire)
        }
    }
}

/// A durable link from a thread to a project, work item, or background agent.
struct CoordinatorThreadLink: Equatable, Hashable, Sendable {
    let kind: CoordinatorThreadLinkKind
    /// Canonical project or revision-chain-root id, or a generation-qualified
    /// subagent id.
    let targetId: String
    var productId: String? = nil
}

/// One coordinator thread as projected by the engine.
struct CoordinatorThreadSummary: Identifiable, Equatable, Sendable {
    /// Prefix the engine writes on a thread's status line while a human
    /// question is open on a linked work item.
    static let needsAttentionPrefix = "Needs attention"

    let id: String
    let primaryProductId: String
    var title: String
    var statusLine: String = ""
    var status: CoordinatorThreadStatus = .active
    var creationTrigger: CoordinatorThreadCreationTrigger = .manual
    var primaryProjectId: String? = nil
    /// Every timestamp is Unix epoch milliseconds.
    var createdAtMs: UInt64 = 0
    var updatedAtMs: UInt64 = 0
    var lastActivityAtMs: UInt64 = 0
    var reportedAtMs: UInt64? = nil
    var lastSeenAtMs: UInt64? = nil
    var closedAtMs: UInt64? = nil
    var closeReason: String? = nil
    var productIds: [String] = []
    var links: [CoordinatorThreadLink] = []
    /// The coordinator asked something in this thread's chat and the owner
    /// has not answered yet. Board question cards are not this.
    var awaitingOwnerReply = false

    /// A linked work item has an open human question.
    var needsAttention: Bool {
        statusLine.hasPrefix(Self.needsAttentionPrefix)
    }

    /// Pane rank: awaiting a chat reply, then running, then an unread result.
    var paneGroup: Int {
        if awaitingOwnerReply { return 0 }
        if status == .active { return 1 }
        if hasUnreadReport { return 2 }
        return 3
    }

    /// The thread finished and the owner has not looked at its report yet.
    var hasUnreadReport: Bool {
        guard status == .reported else { return false }
        guard let lastSeenAtMs else { return true }
        return lastSeenAtMs < (reportedAtMs ?? 0)
    }

    /// Follows a project-scale effort rather than a single deliverable.
    var isProjectBacked: Bool {
        creationTrigger == .ongoingEffort || primaryProjectId != nil
    }

    /// Products the thread appears under: its primary product plus every
    /// product a linked project or work item belongs to.
    var memberProductIds: [String] {
        var seen = Set<String>()
        return ([primaryProductId] + productIds).filter { !$0.isEmpty && seen.insert($0).inserted }
    }

    func belongs(toProduct productId: String) -> Bool {
        memberProductIds.contains(productId)
    }

    /// Other products to badge as `+ <slug>` when shown under `productId`.
    func otherProductIds(besides productId: String?) -> [String] {
        memberProductIds.filter { $0 != productId }
    }

    /// Projects first, then work items, each id once. Background agents have
    /// no place to reveal.
    var revealTargets: [CoordinatorThreadLink] {
        var seen = Set<String>()
        let revealable = links.filter { $0.kind == .project || $0.kind == .workItem }
        return (revealable.filter { $0.kind == .project } + revealable.filter { $0.kind == .workItem })
            .filter { seen.insert($0.targetId).inserted }
    }

    /// Case-insensitive match over the same fields the engine searches.
    func matches(search: String) -> Bool {
        let needle = search.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !needle.isEmpty else { return true }
        return "\(title) \(statusLine)".localizedCaseInsensitiveContains(needle)
    }
}

/// The threads one durable history item is tagged with.
struct CoordinatorChatItemThreadTags: Equatable, Sendable {
    /// Durable history identity (`<session_id>:<item_id>`).
    let itemUid: String
    let threadIds: [String]
}
