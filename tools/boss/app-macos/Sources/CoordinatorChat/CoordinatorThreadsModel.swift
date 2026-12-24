import Foundation

/// Product-scoped coordinator thread state behind the Threads pane.
///
/// The engine owns thread inference and lifecycle; this model caches every
/// thread snapshot the engine sends (list answers, `Fetch` overlays, and live
/// `coordinator.chat` pushes) and projects the slice for the product the
/// chooser is on. Because the cache holds threads of every product, switching
/// product re-projects instantly; a `ListThreads` request with closed
/// threads included then refreshes the slice in the background.
///
/// Respects the engine's `coordinator_threads` kill switch: when the engine
/// reports `threads_enabled == false` the cache is dropped and the pane hides.
///
/// Bound to the engine through closures, like `CoordinatorChatModel`.
@MainActor
final class CoordinatorThreadsModel: ObservableObject {
    /// Threads shown in the pane for the selected product: open (`active` or
    /// `reported`), grouped as awaiting a chat reply, then running, then an
    /// unread result, most recently active first within each group.
    @Published private(set) var visibleThreads: [CoordinatorThreadSummary] = []
    /// Resolved, closed, and expired threads of the selected product.
    @Published private(set) var closedThreads: [CoordinatorThreadSummary] = []
    /// The engine's live kill-switch state.
    @Published private(set) var threadsEnabled = true
    @Published private(set) var selectedProductId: String?
    /// Product slug by product id, for the `+ <slug>` badges.
    @Published private(set) var productSlugs: [String: String] = [:]
    /// Short labels (`P3`, `T12`) for reveal chips, keyed by canonical id.
    /// Published so the pane re-renders when the work tree loads after the
    /// threads themselves.
    @Published private(set) var revealLabels: [String: String] = [:]
    /// The last close, reopen, or list request the engine refused.
    @Published private(set) var actionError: String?

    /// `(productId, includeClosed, search)`; returns the request id.
    var listThreads: (String?, Bool, String?) -> String? = { _, _, _ in nil }
    var closeThread: (String) -> String? = { _ in nil }
    var reopenThread: (String) -> String? = { _ in nil }
    /// `(threadId, seenTsMs)`; returns the request id.
    var markThreadSeen: (String?, UInt64) -> String? = { _, _ in nil }
    /// Short label (`T12`, `P3`) for a reveal chip, when the app knows the item.
    var revealLabel: (CoordinatorThreadLink) -> String? = { _ in nil }
    /// Wall clock in epoch milliseconds (overridable in tests).
    var nowMs: () -> UInt64 = { UInt64(max(0, Date().timeIntervalSince1970 * 1_000)) }

    private var threadsById: [String: CoordinatorThreadSummary] = [:]
    /// Item-tag overlay for durable history items, for inline badges.
    private var threadIdsByItemUid: [String: [String]] = [:]
    private var isSessionRegistered = false

    /// Bumped on every cache write so an authoritative list answer never
    /// evicts a thread a newer push already touched.
    private var cacheEpoch = 0
    private var touchedEpoch: [String: Int] = [:]
    private struct PendingList {
        let productId: String
        let epoch: Int
        /// Full product snapshot: missing open and archived rows may be evicted.
        let evictMissing: Bool
    }
    private var pendingLists: [String: PendingList] = [:]
    private var pendingBackgroundRequests: Set<String> = []

    // MARK: - Projection

    /// Pane content exists: open threads, or only closed ones behind the bar.
    var isPaneVisible: Bool {
        threadsEnabled && (!visibleThreads.isEmpty || !closedThreads.isEmpty)
    }

    var closedCount: Int { closedThreads.count }

    func slug(forProduct id: String) -> String {
        productSlugs[id] ?? String(id.prefix(8))
    }

    /// `+ <slug>` badge texts for the products `thread` also belongs to.
    func otherProductSlugs(of thread: CoordinatorThreadSummary) -> [String] {
        thread.otherProductIds(besides: selectedProductId).map(slug(forProduct:))
    }

    func chipLabel(for link: CoordinatorThreadLink) -> String {
        if let label = revealLabels[link.targetId] { return label }
        return link.kind == .project ? "Project" : "Work item"
    }

    /// Closed threads whose title or status line contains `search`.
    func closedThreads(matching search: String) -> [CoordinatorThreadSummary] {
        closedThreads.filter { $0.matches(search: search) }
    }

    /// Thread ids tagged on a durable history item.
    func threadIds(forItemUid itemUid: String) -> [String] {
        threadIdsByItemUid[itemUid] ?? []
    }

    /// Cached summary for `id`, including closed threads.
    func thread(id: String) -> CoordinatorThreadSummary? {
        threadsById[id]
    }

    /// Summaries tagged on `itemUid`, omitting ids the cache does not yet hold.
    func summaries(forItemUid itemUid: String) -> [CoordinatorThreadSummary] {
        threadIds(forItemUid: itemUid).compactMap { threadsById[$0] }
    }

    private func rebuild() {
        guard threadsEnabled, let productId = selectedProductId else {
            setIfChanged(&visibleThreads, [])
            setIfChanged(&closedThreads, [])
            refreshRevealLabels()
            return
        }
        let scoped = threadsById.values.filter { $0.belongs(toProduct: productId) }
        let open = scoped.filter(\.status.isOpen).sorted { lhs, rhs in
            if lhs.paneGroup != rhs.paneGroup { return lhs.paneGroup < rhs.paneGroup }
            if lhs.lastActivityAtMs != rhs.lastActivityAtMs {
                return lhs.lastActivityAtMs > rhs.lastActivityAtMs
            }
            return lhs.id > rhs.id
        }
        setIfChanged(&visibleThreads, open)
        setIfChanged(
            &closedThreads,
            scoped.filter(\.status.isArchived).sorted {
                ($0.lastActivityAtMs, $0.id) > ($1.lastActivityAtMs, $1.id)
            }
        )
        refreshRevealLabels()
    }

    private func setIfChanged<T: Equatable>(_ value: inout T, _ new: T) {
        if value != new { value = new }
    }

    // MARK: - Binding

    /// Re-scopes the pane to `productId` immediately from cached threads, then
    /// refreshes that product from the engine.
    func setSelectedProduct(_ productId: String?) {
        let normalized = productId.flatMap { $0.isEmpty ? nil : $0 }
        guard selectedProductId != normalized else { return }
        selectedProductId = normalized
        rebuild()
        refresh()
    }

    func setProductSlugs(_ slugs: [String: String]) {
        setIfChanged(&productSlugs, slugs)
    }

    /// The app session registered, so thread requests are accepted again.
    func sessionRegistered() {
        isSessionRegistered = true
        refresh()
    }

    func connectionLost() {
        isSessionRegistered = false
        pendingLists.removeAll()
        pendingBackgroundRequests.removeAll()
    }

    /// Asks the engine for the selected product's open and closed threads so
    /// the Closed button is reachable after a product switch or re-enable.
    func refresh() {
        guard isSessionRegistered, let productId = selectedProductId else { return }
        if let requestId = listThreads(productId, true, nil) {
            pendingLists[requestId] = PendingList(productId: productId, epoch: cacheEpoch, evictMissing: true)
        }
    }

    /// Refreshes closed threads for the popover's search box.
    func refreshClosed(search: String) {
        guard isSessionRegistered, let productId = selectedProductId else { return }
        let trimmed = search.trimmingCharacters(in: .whitespacesAndNewlines)
        if let requestId = listThreads(productId, true, trimmed.isEmpty ? nil : trimmed) {
            pendingLists[requestId] = PendingList(productId: productId, epoch: cacheEpoch, evictMissing: false)
            pendingBackgroundRequests.insert(requestId)
        }
    }

    /// Recomputes chip labels from the current work-tree lookup. Call when
    /// projects, tasks, or chores change without a thread update.
    func refreshRevealLabels() {
        guard threadsEnabled else {
            setIfChanged(&revealLabels, [:])
            return
        }
        var labels: [String: String] = [:]
        for thread in threadsById.values {
            for link in thread.revealTargets where labels[link.targetId] == nil {
                if let label = revealLabel(link) {
                    labels[link.targetId] = label
                }
            }
        }
        setIfChanged(&revealLabels, labels)
    }

    // MARK: - Actions

    func close(_ thread: CoordinatorThreadSummary) {
        sendMutation(closeThread(thread.id))
    }

    func reopen(_ thread: CoordinatorThreadSummary) {
        sendMutation(reopenThread(thread.id))
    }

    /// Acknowledges a thread's unread report. Applied locally right away so
    /// the unread mark clears before the engine's confirming push.
    func markSeen(_ thread: CoordinatorThreadSummary) {
        guard thread.hasUnreadReport else { return }
        let seenAt = nowMs()
        var seen = thread
        seen.lastSeenAtMs = max(seenAt, thread.reportedAtMs ?? 0)
        store([seen])
        rebuild()
        sendMutation(markThreadSeen(thread.id, seenAt))
    }

    func dismissActionError() {
        actionError = nil
    }

    private func sendMutation(_ requestId: String?) {
        if let requestId { pendingBackgroundRequests.insert(requestId) }
    }

    // MARK: - Applying Engine Events

    /// A `ListThreads`, close, reopen, or mark-seen answer.
    func applyList(threads: [CoordinatorThreadSummary], threadsEnabled: Bool, requestId: String?) {
        if let requestId { pendingBackgroundRequests.remove(requestId) }
        guard setEnabled(threadsEnabled) else { return }
        setIfChanged(&actionError, nil)
        let pendingList = requestId.flatMap { pendingLists.removeValue(forKey: $0) }
        store(threads, requestEpoch: pendingList?.epoch, keepNewer: true)
        if let pendingList, pendingList.evictMissing {
            // A full product list is authoritative: forget open and archived
            // threads it no longer holds, unless a push touched them after
            // the request left.
            let returned = Set(threads.map(\.id))
            for thread in threadsById.values
            where (thread.status.isOpen || thread.status.isArchived)
                && thread.belongs(toProduct: pendingList.productId)
                && !returned.contains(thread.id)
                && touchedEpoch[thread.id, default: 0] <= pendingList.epoch {
                threadsById.removeValue(forKey: thread.id)
                touchedEpoch.removeValue(forKey: thread.id)
            }
        }
        rebuild()
    }

    /// A live `coordinator.chat` thread push.
    func applyUpdate(
        upserted: [CoordinatorThreadSummary],
        removedIds: [String],
        itemThreads: [CoordinatorChatItemThreadTags],
        threadsEnabled: Bool
    ) {
        guard setEnabled(threadsEnabled) else { return }
        store(upserted)
        for id in removedIds {
            threadsById.removeValue(forKey: id)
            touchedEpoch.removeValue(forKey: id)
        }
        applyItemThreads(itemThreads)
        rebuild()
    }

    /// The thread overlay carried by a `Fetch` snapshot.
    func applyFetch(threads: [CoordinatorThreadSummary], itemThreads: [CoordinatorChatItemThreadTags]) {
        guard threadsEnabled else { return }
        if !threads.isEmpty {
            store(threads)
            rebuild()
        }
        applyItemThreads(itemThreads)
    }

    func applyItemThreads(_ tags: [CoordinatorChatItemThreadTags]) {
        guard threadsEnabled else { return }
        for tag in tags {
            if tag.threadIds.isEmpty {
                threadIdsByItemUid.removeValue(forKey: tag.itemUid)
            } else {
                threadIdsByItemUid[tag.itemUid] = tag.threadIds
            }
        }
    }

    /// Claims an engine error that belongs to a thread request.
    @discardableResult
    func handleRequestError(_ message: String, requestId: String?) -> Bool {
        guard let requestId else { return false }
        let wasList = pendingLists.removeValue(forKey: requestId) != nil
        let wasBackground = pendingBackgroundRequests.remove(requestId) != nil
        guard wasList || wasBackground else { return false }
        actionError = Self.cleanError(message)
        return true
    }

    /// Applies the kill switch. Returns whether threads are enabled.
    private func setEnabled(_ enabled: Bool) -> Bool {
        let wasEnabled = threadsEnabled
        setIfChanged(&threadsEnabled, enabled)
        if !enabled {
            threadsById.removeAll()
            touchedEpoch.removeAll()
            threadIdsByItemUid.removeAll()
            setIfChanged(&actionError, nil)
            rebuild()
        } else if !wasEnabled {
            refresh()
        }
        return enabled
    }

    private func store(
        _ threads: [CoordinatorThreadSummary],
        requestEpoch: Int? = nil,
        keepNewer: Bool = false
    ) {
        guard !threads.isEmpty else { return }
        cacheEpoch += 1
        for thread in threads {
            if keepNewer, let existing = threadsById[thread.id] {
                if let requestEpoch, touchedEpoch[thread.id, default: 0] > requestEpoch {
                    continue
                }
                if existing.updatedAtMs > thread.updatedAtMs {
                    continue
                }
            }
            threadsById[thread.id] = thread
            touchedEpoch[thread.id] = cacheEpoch
        }
    }

    private static func cleanError(_ message: String) -> String {
        let prefix = "coordinator_chat:"
        let trimmed = message.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.hasPrefix(prefix)
            ? String(trimmed.dropFirst(prefix.count)).trimmingCharacters(in: .whitespaces)
            : trimmed
    }

    // MARK: - Capture Fixtures

    /// Capture-only fixture injection: loads `threads` as the engine's answer
    /// for `productId`.
    func loadFixture(
        threads: [CoordinatorThreadSummary],
        selectedProductId productId: String?,
        productSlugs slugs: [String: String]
    ) {
        selectedProductId = productId
        productSlugs = slugs
        store(threads)
        rebuild()
    }
}
