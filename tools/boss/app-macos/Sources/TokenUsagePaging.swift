import AppKit
import SwiftUI

// Paging for the Token Usage rows request: the wire shapes, the rows fetched so
// far, and when the window re-reads them.

// MARK: - Wire

enum UsageSortColumn: String, Hashable, Sendable {
    case name, driver, model, effort, reasoning, status, runs, input, output
    case cacheWrite = "cache_write"
    case cacheRead = "cache_read"
    case total, credits, active, usd, rounds
    case tokensPerRound = "tokens_per_round"
    case firstContext = "first_context"
    case medianPeak = "median_peak"
    case peakContext = "peak_context"
    case compactions
    case inboundTurns = "inbound_turns"
    case coverage
}

struct UsageDriverRef: Codable, Equatable, Hashable, Sendable {
    var driver: String?
    var source: DriverSource
}

/// What the engine says about the runs under a row, so a row whose runs have
/// not been fetched reads the same as one whose runs have.
struct UsageRowDigest: Codable, Equatable, Hashable, Sendable {
    var drivers: [UsageDriverRef] = []
    var models: [String] = []
    var inputConvention: InputConvention?
    var conventions: [InputConvention] = []
    var containsGross: Bool = false
    var hasCredits: Bool = false
    var caveatRuns: [UsageCaveatCount] = []
    /// Distinct unpriceable causes of the runs, `""` for a run with none.
    var runCauses: [String] = []

    var driverLabel: String {
        Self.label(Set(drivers.map { TokenUsageFormatter.driverLabel($0.driver, source: $0.source) }))
    }

    var modelLabel: String { Self.label(Set(models)) }

    var dominantCaveat: String? { TokenUsageFormatter.dominantCaveatCode(from: caveatRuns) }

    /// The one cause every run shares, if there is one.
    var sharedRunCause: String? {
        guard runCauses.count == 1, let cause = runCauses.first, !cause.isEmpty else { return nil }
        return cause
    }

    /// The caveats and input side of this row together with `others`.
    func including(_ others: [UsageRowDigest]) -> UsageRowDigest {
        var result = self
        var caveats: [String: UInt32] = [:]
        for digest in [self] + others {
            result.containsGross = result.containsGross || digest.containsGross
            for count in digest.caveatRuns {
                caveats[count.code, default: 0] += count.runs
            }
        }
        result.caveatRuns = caveats.keys.sorted().map { UsageCaveatCount(code: $0, runs: caveats[$0] ?? 0) }
        return result
    }

    private static func label(_ values: Set<String>) -> String {
        values.count > 1 ? "mixed" : values.first ?? ""
    }
}

/// The executions of one kind that have no task, before they are fetched.
struct UsageKindStub: Codable, Equatable, Hashable, Sendable {
    var kind: String
    var total: UInt32
    var active: Bool
    var digest: UsageRowDigest
}

/// What an overview left out, for a group or for the ungrouped report.
struct UsageListing: Codable, Equatable, Hashable, Sendable {
    var tasksTotal: UInt32
    var digest: UsageRowDigest
    var kinds: [UsageKindStub] = []
    /// The engine build the overview was cut from.
    var snapshot: UInt64? = nil
}

/// A row whose children can be fetched. `group` is the key values of the leaf
/// group the row sits under, empty for an ungrouped report.
enum UsageNodeRef: Codable, Equatable, Hashable, Sendable {
    case tasks(group: [String])
    case executions(group: [String], taskId: String)
    case kind(group: [String], executionKind: String)
    case run(runId: String)

    private enum CodingKeys: String, CodingKey {
        case type, group, taskId, executionKind, runId
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let group = try c.decodeIfPresent([String].self, forKey: .group) ?? []
        switch try c.decode(String.self, forKey: .type) {
        case "tasks":
            self = .tasks(group: group)
        case "executions":
            self = .executions(group: group, taskId: try c.decode(String.self, forKey: .taskId))
        case "kind":
            self = .kind(group: group, executionKind: try c.decode(String.self, forKey: .executionKind))
        case "run":
            self = .run(runId: try c.decode(String.self, forKey: .runId))
        case let other:
            throw DecodingError.dataCorruptedError(forKey: .type, in: c, debugDescription: "unknown node \(other)")
        }
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case .tasks(let group):
            try c.encode("tasks", forKey: .type)
            try c.encode(group, forKey: .group)
        case .executions(let group, let taskId):
            try c.encode("executions", forKey: .type)
            try c.encode(group, forKey: .group)
            try c.encode(taskId, forKey: .taskId)
        case .kind(let group, let executionKind):
            try c.encode("kind", forKey: .type)
            try c.encode(group, forKey: .group)
            try c.encode(executionKind, forKey: .executionKind)
        case .run(let runId):
            try c.encode("run", forKey: .type)
            try c.encode(runId, forKey: .runId)
        }
    }

    var wireValue: [String: Any] {
        switch self {
        case .tasks(let group):
            return ["type": "tasks", "group": group]
        case .executions(let group, let taskId):
            return ["type": "executions", "group": group, "task_id": taskId]
        case .kind(let group, let executionKind):
            return ["type": "kind", "group": group, "execution_kind": executionKind]
        case .run(let runId):
            return ["type": "run", "run_id": runId]
        }
    }
}

/// Ask for part of the usage tree: an overview when `node` is nil, else one
/// page of the rows under it.
struct UsagePageRequest: Equatable, Sendable {
    var node: UsageNodeRef? = nil
    var offset: UInt32 = 0
    /// Zero in an overview asks for aggregates only.
    var limit: UInt32 = 0
    var sort: UsageSortColumn = .name
    var ascending: Bool = true
    var focusWorkItemId: String? = nil
    /// Set by a re-sort: the build on screen, which the engine may re-order.
    var snapshot: UInt64? = nil

    var wireValue: [String: Any] {
        var value: [String: Any] = [
            "offset": offset,
            "limit": limit,
            "sort": sort.rawValue,
            "ascending": ascending,
        ]
        if let node { value["node"] = node.wireValue }
        if let focusWorkItemId { value["focus_work_item_id"] = focusWorkItemId }
        if let snapshot { value["snapshot"] = snapshot }
        return value
    }
}

struct UsagePage: Codable, Equatable, Hashable, Sendable {
    var node: UsageNodeRef
    var offset: UInt32
    /// Rows under the node, on every page.
    var total: UInt32
    /// The engine build the rows were cut from.
    var snapshot: UInt64? = nil
    var tasks: [TaskUsageNode] = []
    var executions: [ExecutionUsageNode] = []
}

// MARK: - Fetched rows

/// The rows of one node fetched so far: a contiguous slice from `start`.
struct UsageLoadedRows: Equatable, Sendable {
    var start: Int
    var total: Int
    var tasks: [TaskUsageNode] = []
    var executions: [ExecutionUsageNode] = []

    var count: Int { tasks.count + executions.count }
}

/// Which rows the window holds beyond its overview, and which it is waiting for.
struct TokenUsagePaging: Equatable, Sendable {
    static let pageSize = 50
    static let maxPageSize = 500

    private(set) var loaded: [UsageNodeRef: UsageLoadedRows] = [:]
    private(set) var failed: Set<UsageNodeRef> = []
    /// Bumped on every change the tree should be rebuilt for.
    private(set) var revision: UInt64 = 0
    /// Bumped when the rows are dropped, so a placeholder loads again.
    private(set) var epoch: UInt64 = 0
    /// Nodes the window has shown rows for, re-read after each overview.
    private(set) var wanted: Set<UsageNodeRef> = []
    /// The query of the overview on screen; nil while there is none to page.
    private(set) var acceptedQuery: TokenUsageQuery?
    private var issuedQuery: TokenUsageQuery?
    private var pending: [String: Pending] = [:]
    /// Next pages asked for and not yet sent, sent once their node is free.
    private var owedNext: Set<UsageNodeRef> = []
    /// Re-reads longer than one request, gathered here until they cover the
    /// rows held, which stay on screen meanwhile.
    private var staged: [UsageNodeRef: UsageLoadedRows] = [:]
    /// The work item every overview must carry, whichever page it sorts on.
    private var focusWorkItemId: String?

    private struct Pending: Equatable, Sendable {
        var node: UsageNodeRef
        var refreshing: Bool
    }

    private var keepsRows = false
    /// The engine build the overview on screen came from.
    private var snapshot: UInt64?
    private var needsReload = false
    /// A reload has been asked for and no page has matched since.
    private var reloaded = false
    private(set) var hidden = false
    /// Reads not sent because the window was hidden, and whether each is a re-read.
    private var skipped: [UsageNodeRef: Bool] = [:]

    /// The query or the sort changed: the fetched rows belong to the old one.
    mutating func queryChanged() {
        keepsRows = false
        acceptedQuery = nil
        pending = [:]
        owedNext = []
        staged = [:]
        needsReload = false
        skipped = [:]
    }

    /// An overview was sent; page replies still in flight are superseded.
    mutating func overviewIssued(_ query: TokenUsageQuery) {
        issuedQuery = query
        focusWorkItemId = query.page?.focusWorkItemId
        pending = [:]
        staged = [:]
    }

    /// The window's selection moved to another work item, or to none.
    mutating func focus(_ workItemId: String?) {
        focusWorkItemId = workItemId
    }

    /// The overview arrived. `paged` is false when the engine sent every row.
    mutating func overviewAccepted(paged: Bool, snapshot: UInt64? = nil) {
        self.snapshot = snapshot
        needsReload = false
        // Rows skipped before this overview are now re-reads against it.
        skipped = skipped.mapValues { _ in true }
        acceptedQuery = paged ? issuedQuery : nil
        if !keepsRows || !paged {
            loaded = [:]
            wanted = []
            owedNext = []
            epoch &+= 1
        }
        keepsRows = true
        failed = []
        revision &+= 1
    }

    mutating func want(_ node: UsageNodeRef) {
        wanted.insert(node)
        if failed.remove(node) != nil { revision &+= 1 }
    }

    /// The window reached the end of the rows held under `node`. Remembered
    /// until the next page is sent: a re-read in the way would otherwise
    /// swallow it, as the placeholder that asked keeps its identity.
    mutating func askedForNext(_ node: UsageNodeRef) {
        guard loaded[node] != nil, !pending.values.contains(Pending(node: node, refreshing: false)) else { return }
        owedNext.insert(node)
    }

    /// The read to send after a page for `node`: true to carry on re-reading,
    /// false for an owed next page, nil for neither.
    func followUp(for node: UsageNodeRef) -> Bool? {
        if staged[node] != nil { return true }
        guard owedNext.contains(node), let rows = loaded[node], rows.start + rows.count < rows.total else {
            return nil
        }
        return false
    }

    /// The request for rows under `node`: the next page, or with `refreshing`
    /// the ones already held. `base` is the offset of the first row the
    /// overview did not carry. Nil when nothing should be sent now.
    mutating func request(for node: UsageNodeRef, base: Int, refreshing: Bool) -> TokenUsageQuery? {
        guard var query = acceptedQuery, let overview = query.page,
              !pending.values.contains(where: { $0.node == node }),
              refreshing || staged[node] == nil
        else {
            return nil
        }
        guard !hidden else {
            skipped[node] = refreshing
            return nil
        }
        let rows = loaded[node]
        let offset: Int
        let limit: Int
        if refreshing, let part = staged[node] {
            offset = part.start + part.count
            limit = min(max((rows?.count ?? 0) - part.count, 1), Self.maxPageSize)
        } else if refreshing {
            offset = rows?.start ?? base
            limit = min(max(rows?.count ?? 0, Self.pageSize), Self.maxPageSize)
        } else {
            offset = rows.map { $0.start + $0.count } ?? base
            limit = Self.pageSize
        }
        query.page = UsagePageRequest(
            node: node,
            offset: UInt32(offset),
            limit: UInt32(limit),
            sort: overview.sort,
            ascending: overview.ascending
        )
        return query
    }

    mutating func sent(_ node: UsageNodeRef, requestId: String, refreshing: Bool = false) {
        pending[requestId] = Pending(node: node, refreshing: refreshing)
        if !refreshing { owedNext.remove(node) }
    }

    /// Keep the rows of a reply this window is waiting for.
    @discardableResult
    mutating func receive(_ page: UsagePage, requestId: String?) -> Bool {
        guard let requestId, let read = pending[requestId], read.node == page.node else { return false }
        pending[requestId] = nil
        // The engine rebuilt since the overview, so these rows are ranked and
        // totalled differently: start again from a new overview. Once only, so
        // another client replacing the engine's build cannot make this loop.
        if let cut = page.snapshot, let snapshot, cut != snapshot, !reloaded {
            staged[page.node] = nil
            if hidden {
                skipped[page.node] = true
            } else {
                needsReload = true
                reloaded = true
                keepsRows = false
                pending = [:]
                staged = [:]
            }
            return true
        }
        reloaded = false
        let offset = Int(page.offset)
        var rows = UsageLoadedRows(start: offset, total: Int(page.total))
        let before = read.refreshing ? staged[page.node] : loaded[page.node]
        if let before, offset == before.start + before.count {
            rows = before
            rows.total = Int(page.total)
        }
        rows.tasks += page.tasks
        rows.executions += page.executions
        let gotRows = !page.tasks.isEmpty || !page.executions.isEmpty
        if read.refreshing, gotRows, let held = loaded[page.node],
           rows.count < held.count, rows.start + rows.count < rows.total {
            staged[page.node] = rows
            return true
        }
        staged[page.node] = nil
        loaded[page.node] = rows
        if page.total == 0 { wanted.remove(page.node) }
        revision &+= 1
        return true
    }

    /// The overview to read again after a page from a different build.
    mutating func takeReload() -> TokenUsageQuery? {
        guard needsReload, var query = acceptedQuery else { return nil }
        needsReload = false
        query.page?.snapshot = nil
        query.page?.focusWorkItemId = focusWorkItemId
        return query
    }

    /// The window was hidden or came back. Returns the reads to send now, each
    /// with whether it re-reads rows already held.
    mutating func setVisible(_ visible: Bool) -> [UsageNodeRef: Bool] {
        hidden = !visible
        guard visible else { return [:] }
        defer { skipped = [:] }
        return skipped
    }

    /// A re-sort of the report on screen: the query it was read with, so that
    /// rolling ranges do not move, naming its build and carrying the new order.
    static func resortQuery(issued: TokenUsageQuery?, current: TokenUsageQuery, snapshot: UInt64?) -> TokenUsageQuery {
        guard var query = issued else { return current }
        query.page = current.page
        query.page?.snapshot = snapshot
        return query
    }

    /// The id of the request in flight for `node`, if there is one.
    func pendingRequestId(for node: UsageNodeRef?) -> String? {
        pending.first { $0.value.node == node }?.key
    }

    /// A page request failed or timed out.
    @discardableResult
    mutating func fail(requestId: String?) -> Bool {
        guard let requestId, let node = pending.removeValue(forKey: requestId)?.node else { return false }
        owedNext.remove(node)
        staged[node] = nil
        failed.insert(node)
        revision &+= 1
        return true
    }

    mutating func disconnected() {
        pending = [:]
        staged = [:]
    }
}

// MARK: - Refresh

/// When a "token usage changed" notice should become a re-read: only while the
/// window can be seen, one at a time, and no more often than `minimumSpacing`.
struct TokenUsageRefreshGate: Equatable {
    static let minimumSpacing: TimeInterval = 60

    private(set) var dirty = false
    private(set) var lastReadAt: Date?

    mutating func invalidated() {
        dirty = true
    }

    /// A read was issued, for whatever reason.
    mutating func read(now: Date) {
        dirty = false
        lastReadAt = now
    }

    /// A read ended in error or timed out, so the change it was for is still
    /// unread. Retried no sooner than `minimumSpacing` from now.
    mutating func failed(now: Date) {
        dirty = true
        lastReadAt = now
    }

    /// Seconds to wait before re-reading, or nil when nothing is due.
    func delay(visible: Bool, inFlight: Bool, now: Date) -> TimeInterval? {
        guard dirty, visible, !inFlight else { return nil }
        guard let lastReadAt else { return 0 }
        return max(0, Self.minimumSpacing - now.timeIntervalSince(lastReadAt))
    }
}

/// Reports whether the window holding this view can be seen: not hidden,
/// minimised, or entirely covered.
struct TokenUsageWindowVisibility: NSViewRepresentable {
    let onChange: @MainActor (Bool) -> Void

    func makeNSView(context: Context) -> Probe {
        let probe = Probe()
        probe.onChange = onChange
        return probe
    }

    func updateNSView(_ probe: Probe, context: Context) {
        probe.onChange = onChange
    }

    final class Probe: NSView {
        var onChange: (@MainActor (Bool) -> Void)?

        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            NotificationCenter.default.removeObserver(self)
            guard let window else { return }
            for name in [
                NSWindow.didChangeOcclusionStateNotification,
                NSWindow.didMiniaturizeNotification,
                NSWindow.didDeminiaturizeNotification,
            ] {
                NotificationCenter.default.addObserver(self, selector: #selector(report), name: name, object: window)
            }
            // Not during the view update that moved this view.
            DispatchQueue.main.async { [weak self] in self?.report() }
        }

        @objc private func report() {
            guard let window else { return }
            onChange?(
                !NSApp.isHidden
                    && window.isVisible
                    && !window.isMiniaturized
                    && (window.occlusionState.contains(.visible) || window.alphaValue == 0)
            )
        }
    }
}

// MARK: - Placeholder

/// The name cell of a row standing for rows not fetched yet: showing it
/// fetches them.
struct TokenUsagePlaceholderCell: View {
    let name: String
    let node: UsageNodeRef?
    let failed: Bool
    let load: @MainActor (UsageNodeRef) -> Void

    var body: some View {
        HStack(spacing: 6) {
            Text(name)
                .foregroundStyle(.secondary)
                .lineLimit(1)
            if failed, let node {
                Button("Retry") { load(node) }
                    .buttonStyle(.link)
            }
        }
        .onAppear {
            // A failed read waits for Retry.
            if !failed, let node { load(node) }
        }
    }
}
