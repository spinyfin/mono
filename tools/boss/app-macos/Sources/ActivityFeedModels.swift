import Foundation

// The engine owns which events are significant, how they are grouped, how
// important they are and how they are worded. Everything here only carries the
// engine's answer to the Activity window, keeps paging bookkeeping, and arranges
// the engine's rows under day headings with the per-item history's day grouping.

struct ActivityFeedProduct: Decodable, Equatable, Sendable {
    let id: String
    let name: String
    let slug: String
}

struct ActivityFeedCursor: Decodable, Equatable, Sendable {
    let epochId: String
    let seq: Int64

    var wire: [String: Any] { ["epoch_id": epochId, "seq": seq] }
}

/// One feed entry: the shared history event plus the cross-item context.
struct ActivityFeedEvent: Decodable, Equatable, Sendable, Identifiable {
    let event: WorkItemHistoryEvent
    let ledgerId: Int64
    /// `key` or `normal`, as the engine decided.
    let importance: String
    let product: ActivityFeedProduct

    var id: String { event.id }

    private enum CodingKeys: String, CodingKey { case ledgerId, importance, product }

    init(event: WorkItemHistoryEvent, ledgerId: Int64, importance: String, product: ActivityFeedProduct) {
        self.event = event
        self.ledgerId = ledgerId
        self.importance = importance
        self.product = product
    }

    /// The engine flattens the history event into the same object.
    init(from decoder: Decoder) throws {
        event = try WorkItemHistoryEvent(from: decoder)
        let container = try decoder.container(keyedBy: CodingKeys.self)
        ledgerId = try container.decode(Int64.self, forKey: .ledgerId)
        importance = try container.decode(String.self, forKey: .importance)
        product = try container.decode(ActivityFeedProduct.self, forKey: .product)
    }

    /// The engine labels the item's own link with its name.
    var itemName: String? {
        event.links.first { $0.kind == "work_item" && $0.target == event.workItemId }?.label
    }

    var itemIDLabel: String? {
        event.workItemShortId.map { "T\($0)" }
    }
}

struct ActivityFeedPage: Decodable, Equatable, Sendable {
    var events: [ActivityFeedEvent] = []
    var nextCursor: ActivityFeedCursor?

    static func parse(_ value: Any) -> Self? { UsageWireDecoder.decode(Self.self, from: value) }
}

/// Event types offered by the type filter. Each passes its kinds to the engine
/// unchanged; the engine decides what the feed contains.
enum ActivityEventType: String, CaseIterable, Identifiable, Sendable {
    case created, started, failed, attention, pullRequest, review, merge, removed

    var id: String { rawValue }

    var title: String {
        switch self {
        case .created: "Created"
        case .started: "Started"
        case .failed: "Failed"
        case .attention: "Needs attention"
        case .pullRequest: "Pull request"
        case .review: "Review"
        case .merge: "Merge"
        case .removed: "Deleted or archived"
        }
    }

    var kinds: [String] {
        switch self {
        case .created: ["work_item_created"]
        case .started: ["work_item_started", "work_item_resumed"]
        case .failed: ["work_item_failed"]
        case .attention: ["attention_raised", "decision_recorded", "ci_result"]
        case .pullRequest: ["pr_opened", "pr_drafted", "pr_published", "pr_returned_to_draft"]
        case .review: ["review_started", "review_completed"]
        case .merge: ["merge_requested", "merge_queued", "merge_deferred", "merge_dequeued", "merge_ended", "pr_merged"]
        case .removed: ["work_item_archived", "work_item_deleted", "work_item_restored"]
        }
    }
}

/// What the person chose in the window.
struct ActivityFeedFilters: Equatable, Sendable {
    enum Scope: Equatable, Sendable { case selectedProduct, allProducts }

    var scope: Scope = .selectedProduct
    var keyOnly = false
    var types: Set<ActivityEventType> = []

    var isNarrowed: Bool { keyOnly || !types.isEmpty }

    func requestKey(selectedProductID: String?) -> ActivityFeedRequestKey {
        ActivityFeedRequestKey(
            productID: scope == .selectedProduct ? selectedProductID : nil,
            keyOnly: keyOnly,
            kinds: ActivityEventType.allCases.filter(types.contains).flatMap(\.kinds)
        )
    }
}

/// The filters exactly as sent to the engine; two reads with the same key page
/// through the same feed.
struct ActivityFeedRequestKey: Equatable, Sendable {
    var productID: String?
    var keyOnly: Bool
    var kinds: [String]

    func wire(limit: Int, cursor: ActivityFeedCursor?) -> [String: Any] {
        var payload: [String: Any] = ["type": "get_activity_feed", "limit": limit]
        if let productID { payload["product"] = productID }
        if !kinds.isEmpty { payload["kinds"] = kinds }
        if keyOnly { payload["importance"] = "key" }
        if let cursor { payload["cursor"] = cursor.wire }
        return payload
    }
}

struct ActivityFeedRow: Identifiable, Equatable {
    let event: ActivityFeedEvent
    /// The item's own link is shown as the row's item line, not repeated as a chip.
    let presentation: WorkHistoryRowPresentation
    var id: String { event.id }

    static func == (lhs: Self, rhs: Self) -> Bool { lhs.event == rhs.event }

    init(_ event: ActivityFeedEvent) {
        self.event = event
        var shown = event.event
        shown.links.removeAll { $0.kind == "work_item" && $0.target == shown.workItemId }
        presentation = WorkHistoryRowPresentation(event: shown)
    }
}

struct ActivityFeedSection: Identifiable, Equatable {
    let date: Date?
    let rows: [ActivityFeedRow]
    var id: Date? { date }
}

enum ActivityFeedPurpose: Equatable, Sendable {
    /// The first page for new filters; replaces the content.
    case reload
    /// The newest page again; new rows are inserted. When `pinVisibleRow`
    /// is set, the row being read stays put.
    case refresh
    /// The next older page; appends below what is on screen.
    case older
}

struct ActivityFeedPendingRequest: Equatable, Sendable {
    let id: String
    let purpose: ActivityFeedPurpose
    let generation: UInt64
}

/// Everything the Activity window shows, with the rules that keep rendering
/// bounded and keep the row being read where it is.
struct ActivityFeedState {
    /// The most rows kept and rendered in memory at once. As older pages arrive
    /// past this limit, the newest rows are dropped from the front so scrolling
    /// continues through the full history without unbounded growth.
    static let displayLimit = 1_000
    static let pageSize = 50
    static let disabledErrorPrefix = "activity feed is disabled"

    var filters = ActivityFeedFilters()
    /// The filters the shown events were read with.
    private(set) var key: ActivityFeedRequestKey?
    private(set) var events: [ActivityFeedEvent] = []
    private(set) var sections: [ActivityFeedSection] = []
    private(set) var nextCursor: ActivityFeedCursor?
    private(set) var hasLoaded = false
    private(set) var droppedNewerCount = 0
    private(set) var pending: ActivityFeedPendingRequest?
    /// True while the person has scrolled away from the newest row, so a
    /// refresh inserts above without moving the row they are reading.
    var pinVisibleRow = false
    /// How many newly inserted events sit above the pinned row. Zero when
    /// the list is following the head.
    private(set) var newAboveCount = 0
    /// The ledger position of the newest event this feed has shown. Kept apart
    /// from `events`, whose newest rows the sliding window may drop.
    private var newestSeenLedgerID: Int64 = 0
    /// Counts the times the list jumped to the newest events, so the view
    /// starts again at the top instead of holding its place.
    private(set) var headRevision = 0
    var error: String?
    var olderError: String?
    private(set) var disabled = false
    private var generation: UInt64 = 0

    var loading: Bool { pending != nil }
    var loadingFirstPage: Bool { pending?.purpose == .reload }
    var loadingOlder: Bool { pending?.purpose == .older }
    var isEmpty: Bool { events.isEmpty }
    var hasDroppedNewer: Bool { droppedNewerCount > 0 }

    /// How many newly inserted events sit above the row being read.
    var waitingCount: Int { newAboveCount }

    private func unseenCount(in page: ActivityFeedPage) -> Int {
        page.events.count { $0.ledgerId > newestSeenLedgerID }
    }

    var canLoadOlder: Bool {
        hasLoaded && nextCursor != nil && !loading && olderError == nil
    }

    /// True when the feed has no visible rows yet but the engine still has
    /// older ledger rows to scan.
    var needsOlderPageToFill: Bool {
        isEmpty && canLoadOlder
    }

    /// Start a request. Returns the generation to watch for a timeout, or nil
    /// when the request could not be sent.
    @discardableResult
    mutating func begin(
        requestID: String?, purpose: ActivityFeedPurpose, key requested: ActivityFeedRequestKey
    ) -> UInt64? {
        generation += 1
        if purpose == .reload {
            key = requested
            events = []
            sections = []
            nextCursor = nil
            hasLoaded = false
            droppedNewerCount = 0
            newestSeenLedgerID = 0
            newAboveCount = 0
            olderError = nil
            disabled = false
        }
        if purpose == .older { olderError = nil }
        guard let requestID, !requestID.isEmpty else {
            pending = nil
            report("Could not request activity. Try again when connected.", purpose: purpose)
            return nil
        }
        error = purpose == .refresh ? error : nil
        pending = ActivityFeedPendingRequest(id: requestID, purpose: purpose, generation: generation)
        return generation
    }

    @discardableResult
    mutating func receive(_ page: ActivityFeedPage, requestID: String?) -> Bool {
        guard let request = pending, request.id == requestID else { return false }
        pending = nil
        error = nil
        disabled = false
        switch request.purpose {
        case .reload:
            setEvents(page.events, cursor: page.nextCursor)
            hasLoaded = true
        case .older:
            appendOlder(page)
        case .refresh:
            refreshed(page)
        }
        return true
    }

    @discardableResult
    mutating func fail(message: String, requestID: String?) -> Bool {
        guard let request = pending, request.id == requestID else { return false }
        pending = nil
        if message.hasPrefix(Self.disabledErrorPrefix) {
            disabled = true
            error = nil
        } else {
            report(message, purpose: request.purpose)
        }
        return true
    }

    @discardableResult
    mutating func failOnTimeout(generation expected: UInt64) -> Bool {
        guard let request = pending, request.generation == expected else { return false }
        pending = nil
        report("The engine did not answer in time.", purpose: request.purpose)
        return true
    }

    @discardableResult
    mutating func failOnDisconnect() -> Bool {
        guard let request = pending else { return false }
        pending = nil
        report("Connection lost while loading activity.", purpose: request.purpose)
        return true
    }

    /// Jump to the newest rows already inserted above the pinned position.
    mutating func jumpToNewHead() {
        guard newAboveCount > 0 else { return }
        newAboveCount = 0
        pinVisibleRow = false
        headRevision += 1
    }

    /// The list is back at the newest row, so the jump indicator can clear.
    mutating func clearNewAbove() {
        newAboveCount = 0
    }

    private mutating func report(_ message: String, purpose: ActivityFeedPurpose) {
        if purpose == .older { olderError = message } else { error = message }
    }

    private mutating func refreshed(_ page: ActivityFeedPage) {
        guard hasLoaded, !events.isEmpty else {
            // Do not rewind the cursor to the first page while scanning sparse empty pages.
            if hasLoaded && events.isEmpty && page.events.isEmpty {
                return
            }
            droppedNewerCount = 0
            newAboveCount = 0
            setEvents(page.events, cursor: page.nextCursor)
            hasLoaded = true
            return
        }
        let unseen = unseenCount(in: page)
        guard unseen > 0 else { return }
        applyNewHead(page, unseen: unseen)
    }

    /// Insert a newer first page. Contiguous pages prepend; a gap of more
    /// than one page replaces so the list has no silent hole.
    private mutating func applyNewHead(_ page: ActivityFeedPage, unseen: Int) {
        let shown = Set(events.map(\.id))
        if !hasDroppedNewer, page.events.contains(where: { shown.contains($0.id) }) {
            let incoming = Set(page.events.map(\.id))
            let floor = page.events.last?.ledgerId ?? Int64.max
            let older = events.filter { !incoming.contains($0.id) && $0.ledgerId < floor }
            if pinVisibleRow {
                newAboveCount += unseen
            } else {
                newAboveCount = 0
                headRevision += 1
            }
            setEvents(page.events + older, cursor: nextCursor ?? page.nextCursor)
        } else {
            droppedNewerCount = 0
            newAboveCount = 0
            headRevision += 1
            if pending?.purpose == .older { pending = nil }
            setEvents(page.events, cursor: page.nextCursor)
        }
    }

    private mutating func appendOlder(_ page: ActivityFeedPage) {
        var seen = Set<String>()
        var kept = (events + page.events).filter { seen.insert($0.id).inserted }
        if kept.count > Self.displayLimit {
            let dropCount = kept.count - Self.displayLimit
            kept.removeFirst(dropCount)
            droppedNewerCount += dropCount
        }
        events = kept
        sections = Self.sections(kept)
        nextCursor = page.nextCursor
    }

    /// Replace the rows with `incoming`, whose first row is the newest event.
    /// `cursor` continues after the last incoming row; when rows are trimmed
    /// it moves back to continue after the last one kept (the engine's cursor
    /// is the ledger position to read before).
    private mutating func setEvents(_ incoming: [ActivityFeedEvent], cursor: ActivityFeedCursor?) {
        var seen = Set<String>()
        var kept = incoming.filter { seen.insert($0.id).inserted }
        var next = cursor
        if kept.count > Self.displayLimit {
            kept.removeLast(kept.count - Self.displayLimit)
            if let cursor, let last = kept.last {
                next = ActivityFeedCursor(epochId: cursor.epochId, seq: last.ledgerId)
            }
        }
        newestSeenLedgerID = max(newestSeenLedgerID, kept.first?.ledgerId ?? 0)
        events = kept
        sections = Self.sections(kept)
        nextCursor = next
    }

    /// The per-item history's day grouping, applied to the newest-first feed.
    static func sections(_ events: [ActivityFeedEvent], calendar: Calendar = .current) -> [ActivityFeedSection] {
        let byID = Dictionary(events.map { ($0.id, ActivityFeedRow($0)) }, uniquingKeysWith: { first, _ in first })
        // `days` expects oldest first and reverses; the feed is already newest first.
        return WorkItemHistoryPresentation.days(events.reversed().map(\.event), calendar: calendar).map { day in
            ActivityFeedSection(date: day.date, rows: day.events.compactMap { byID[$0.id] })
        }
    }
}
