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

/// A character the engine recorded as behind an entry.
struct ActivityActor: Decodable, Equatable, Sendable {
    let name: String
    /// What they did here, in the engine's words.
    let role: String
    /// Combined the reviews of the actors before them.
    var reconciler = false
    var agentType: String?
    /// The run whose transcript shows the work, when there is one.
    var run: Run?

    struct Run: Decodable, Equatable, Sendable {
        let workItemId: String
        let executionId: String
        let runId: String
    }

    private enum CodingKeys: String, CodingKey { case name, role, reconciler, agentType, run }

    init(name: String, role: String, reconciler: Bool = false, agentType: String? = nil, run: Run? = nil) {
        self.name = name
        self.role = role
        self.reconciler = reconciler
        self.agentType = agentType
        self.run = run
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        name = try container.decode(String.self, forKey: .name)
        role = try container.decode(String.self, forKey: .role)
        reconciler = try container.decodeIfPresent(Bool.self, forKey: .reconciler) ?? false
        agentType = try container.decodeIfPresent(String.self, forKey: .agentType)
        run = try container.decodeIfPresent(Run.self, forKey: .run)
    }
}

/// One feed entry: the shared history event plus the cross-item context.
struct ActivityFeedEvent: Decodable, Equatable, Sendable, Identifiable {
    let event: WorkItemHistoryEvent
    let ledgerId: Int64
    /// `key` or `normal`, as the engine decided.
    let importance: String
    let product: ActivityFeedProduct
    var actors: [ActivityActor] = []

    var id: String { event.id }

    private enum CodingKeys: String, CodingKey { case ledgerId, importance, product, actors }

    init(event: WorkItemHistoryEvent, ledgerId: Int64, importance: String, product: ActivityFeedProduct,
         actors: [ActivityActor] = []) {
        self.event = event
        self.ledgerId = ledgerId
        self.importance = importance
        self.product = product
        self.actors = actors
    }

    /// The engine flattens the history event into the same object.
    init(from decoder: Decoder) throws {
        event = try WorkItemHistoryEvent(from: decoder)
        let container = try decoder.container(keyedBy: CodingKeys.self)
        ledgerId = try container.decode(Int64.self, forKey: .ledgerId)
        importance = try container.decode(String.self, forKey: .importance)
        product = try container.decode(ActivityFeedProduct.self, forKey: .product)
        // Absent when the engine has nobody to show.
        actors = try container.decodeIfPresent([ActivityActor].self, forKey: .actors) ?? []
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

/// Event categories offered by the type filter. The raw value is the engine's
/// category id; the engine decides which event kinds each category contains.
enum ActivityEventType: String, CaseIterable, Identifiable, Sendable {
    case created, started, failed, attention
    case pullRequest = "pull_request"
    case review, merge, removed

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
            categories: ActivityEventType.allCases.filter(types.contains).map(\.id)
        )
    }
}

/// The filters exactly as sent to the engine; two reads with the same key page
/// through the same feed.
struct ActivityFeedRequestKey: Equatable, Sendable {
    var productID: String?
    var keyOnly: Bool
    var categories: [String]

    func wire(limit: Int, cursor: ActivityFeedCursor?) -> [String: Any] {
        var payload: [String: Any] = ["type": "get_activity_feed", "limit": limit]
        if let productID { payload["product"] = productID }
        if !categories.isEmpty { payload["categories"] = categories }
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
    /// Older pages from a newer head down until they overlap the shown rows.
    case bridge
}

struct ActivityFeedPendingRequest: Equatable, Sendable {
    let id: String
    let purpose: ActivityFeedPurpose
    let generation: UInt64
}

/// Which rows are in the viewport. Scrolling rewrites this continuously and
/// nothing draws from it, so it is a plain reference: writing through it does
/// not publish the state that holds it. A pinned trim reads it.
final class ActivityFeedViewport {
    /// The row at the top of the viewport, used so a pinned trim cannot
    /// drop the range being read.
    var anchorRowID: String?
    /// Rows currently intersecting the viewport. A pinned trim cannot drop
    /// these, including rows below the topmost visible one.
    var visibleRowIDs: Set<String> = []

    func noteRowVisibility(_ id: String, isVisible: Bool) {
        if isVisible {
            visibleRowIDs.insert(id)
        } else {
            visibleRowIDs.remove(id)
        }
    }

    /// The list is about to be replaced, so none of its rows are on screen.
    func clear() {
        anchorRowID = nil
        visibleRowIDs = []
    }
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
    let viewport = ActivityFeedViewport()
    /// How many newly inserted events sit above the pinned row. Zero when
    /// the list is following the head.
    private(set) var newAboveCount = 0
    /// The ids of the newest events this feed has shown. Kept apart from
    /// `events`, whose newest rows the sliding window may drop. Newness is
    /// decided by id, not ledger position, because the engine can surface an
    /// event anchored at an earlier ledger row after a later one was shown.
    private var seenIDs: Set<String> = []
    /// Counts the times the list was replaced with a different page, so the
    /// view starts again at the top instead of holding its place.
    private(set) var headRevision = 0
    /// Counts contiguous prepends while following the head, so the view can
    /// scroll to the content's top edge without recreating the list.
    private(set) var followHeadGeneration = 0
    /// Newer-head pages waiting to meet the shown rows while the list is pinned.
    private var bridging: [ActivityFeedEvent] = []
    private var bridgingCursor: ActivityFeedCursor?
    var error: String?
    var olderError: String?
    private(set) var disabled = false
    private var generation: UInt64 = 0

    var loading: Bool { pending != nil }
    var loadingFirstPage: Bool { pending?.purpose == .reload }
    var loadingOlder: Bool { pending?.purpose == .older }
    var isEmpty: Bool { events.isEmpty }
    var hasDroppedNewer: Bool { droppedNewerCount > 0 }
    var bridgingPageCursor: ActivityFeedCursor? { bridgingCursor }
    /// True when a pinned refresh must page older from the new head until
    /// the shown rows overlap, so the list has no silent hole.
    var needsBridgePage: Bool {
        hasLoaded && !loading && bridgingCursor != nil && !bridging.isEmpty
    }

    private func unseenCount(in page: ActivityFeedPage) -> Int {
        page.events.count { !seenIDs.contains($0.id) }
    }

    var canLoadOlder: Bool {
        hasLoaded && nextCursor != nil && !loading && olderError == nil && bridging.isEmpty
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
            seenIDs = []
            newAboveCount = 0
            pinVisibleRow = false
            viewport.clear()
            bridging = []
            bridgingCursor = nil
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
        case .bridge:
            applyBridge(page)
        }
        return true
    }

    @discardableResult
    mutating func fail(message: String, requestID: String?) -> Bool {
        guard let request = pending, request.id == requestID else { return false }
        pending = nil
        abandonBridge(purpose: request.purpose)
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
        abandonBridge(purpose: request.purpose)
        report("The engine did not answer in time.", purpose: request.purpose)
        return true
    }

    @discardableResult
    mutating func failOnDisconnect() -> Bool {
        guard let request = pending else { return false }
        pending = nil
        abandonBridge(purpose: request.purpose)
        report("Connection lost while loading activity.", purpose: request.purpose)
        return true
    }

    /// Jump to the newest rows already inserted above the pinned position.
    mutating func jumpToNewHead() {
        guard newAboveCount > 0 else { return }
        newAboveCount = 0
        pinVisibleRow = false
    }

    /// The list is back at the newest row, so the jump indicator can clear.
    mutating func clearNewAbove() {
        newAboveCount = 0
    }

    /// The window closed or the list is about to start again at the top.
    mutating func resetVisibleFollow() {
        pinVisibleRow = false
        newAboveCount = 0
        viewport.clear()
    }

    private mutating func report(_ message: String, purpose: ActivityFeedPurpose) {
        if purpose == .older { olderError = message } else { error = message }
    }

    private mutating func abandonBridge(purpose: ActivityFeedPurpose) {
        guard purpose == .bridge else { return }
        bridging = []
        bridgingCursor = nil
        // The head stays unseen until its rows are inserted, so Retry and
        // catch-up restart the fill.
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
        guard unseen > 0 else {
            applyUpdatedPayloads(page)
            return
        }
        applyNewHead(page)
    }

    /// Same-id pages can change actor payloads without a new ledger id.
    /// Keep order, pagination and the scroll pin; only replace the rows.
    private mutating func applyUpdatedPayloads(_ page: ActivityFeedPage) {
        let incoming = Dictionary(
            page.events.map { ($0.id, $0) }, uniquingKeysWith: { first, _ in first })
        var changed = false
        let updated = events.map { event -> ActivityFeedEvent in
            guard let next = incoming[event.id], next != event else { return event }
            changed = true
            return next
        }
        guard changed else { return }
        events = updated
        sections = Self.sections(updated)
    }

    /// Insert a newer first page. Contiguous pages prepend without recreating
    /// the list. A gap of more than one page pages older from the new head
    /// while pinned, or replaces when following the head so there is no hole.
    private mutating func applyNewHead(_ page: ActivityFeedPage) {
        let shown = Set(events.map(\.id))
        if !hasDroppedNewer, page.events.contains(where: { shown.contains($0.id) }) {
            let incoming = Set(page.events.map(\.id))
            let floor = page.events.last?.ledgerId ?? Int64.max
            let older = events.filter { !incoming.contains($0.id) && $0.ledgerId < floor }
            prependKeepingPin(page.events + older, cursor: nextCursor ?? page.nextCursor)
        } else if pinVisibleRow, hasDroppedNewer {
            rememberUnseenHead(page)
        } else if pinVisibleRow, page.nextCursor != nil, !page.events.isEmpty {
            bridging = page.events
            bridgingCursor = page.nextCursor
        } else if pinVisibleRow {
            rememberUnseenHead(page)
            if droppedNewerCount == 0 { droppedNewerCount = 1 }
        } else {
            droppedNewerCount = 0
            newAboveCount = 0
            pinVisibleRow = false
            viewport.clear()
            bridging = []
            bridgingCursor = nil
            headRevision += 1
            setEvents(page.events, cursor: page.nextCursor)
        }
    }

    private mutating func rememberUnseenHead(_ page: ActivityFeedPage) {
        seenIDs.formUnion(page.events.prefix(Self.pageSize).map(\.id))
    }

    private mutating func applyBridge(_ page: ActivityFeedPage) {
        var seen = Set(bridging.map(\.id))
        bridging.append(contentsOf: page.events.filter { seen.insert($0.id).inserted })
        let shown = Set(events.map(\.id))
        if bridging.contains(where: { shown.contains($0.id) }) {
            finishBridge()
            return
        }
        if let next = page.nextCursor {
            bridgingCursor = next
            return
        }
        bridging = []
        bridgingCursor = nil
        rememberUnseenHead(page)
        if droppedNewerCount == 0 { droppedNewerCount = 1 }
    }

    private mutating func finishBridge() {
        let run = bridging
        bridging = []
        bridgingCursor = nil
        let incoming = Set(run.map(\.id))
        let floor = run.last?.ledgerId ?? Int64.max
        let older = events.filter { !incoming.contains($0.id) && $0.ledgerId < floor }
        prependKeepingPin(run + older, cursor: nextCursor)
    }

    /// Prepend `incoming` (newest first). When pinned, spare the anchored
    /// row rather than trimming it off the tail of a full window.
    private mutating func prependKeepingPin(_ incoming: [ActivityFeedEvent], cursor: ActivityFeedCursor?) {
        let previousIDs = Set(events.map(\.id))
        setEvents(incoming, cursor: cursor)
        if pinVisibleRow {
            newAboveCount += events.count { !previousIDs.contains($0.id) }
        } else {
            newAboveCount = 0
            followHeadGeneration += 1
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
        seenIDs.formUnion(kept.prefix(Self.pageSize).map(\.id))
        var next = cursor
        if kept.count > Self.displayLimit {
            let overflow = kept.count - Self.displayLimit
            if pinVisibleRow, let spareIndex = spareTrimIndex(in: kept) {
                let trimmableFromEnd = max(0, kept.count - 1 - spareIndex)
                let dropEnd = min(overflow, trimmableFromEnd)
                let dropFront = overflow - dropEnd
                if dropEnd > 0 {
                    kept.removeLast(dropEnd)
                    if let cursor, let last = kept.last {
                        next = ActivityFeedCursor(epochId: cursor.epochId, seq: last.ledgerId)
                    }
                }
                if dropFront > 0 {
                    kept.removeFirst(dropFront)
                    droppedNewerCount += dropFront
                }
            } else {
                kept.removeLast(overflow)
                if let cursor, let last = kept.last {
                    next = ActivityFeedCursor(epochId: cursor.epochId, seq: last.ledgerId)
                }
            }
        }
        events = kept
        viewport.visibleRowIDs.formIntersection(kept.map(\.id))
        sections = Self.sections(kept)
        nextCursor = next
    }

    /// The lowest row that must stay: the last visible row, else the topmost
    /// visible (anchor). Rows above this in the newest-first list are newer.
    private func spareTrimIndex(in kept: [ActivityFeedEvent]) -> Int? {
        let visible = viewport.visibleRowIDs.compactMap { id in kept.firstIndex { $0.id == id } }.max()
        let anchor = viewport.anchorRowID.flatMap { id in kept.firstIndex { $0.id == id } }
        return [visible, anchor].compactMap { $0 }.max()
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
