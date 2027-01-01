import Foundation

extension ChatViewModel {
    /// Build the Done column's "Merging" section — tasks whose PR is either
    /// in GitHub's merge queue or has Merge When Ready armed
    /// (`WorkTask.isInMergingSection`), rendered collapsible above "Today".
    /// Returns `nil` when `items` is empty so the caller can omit the
    /// section entirely rather than render an empty collapsible header.
    ///
    /// Ordering is the engine-computed `section_order` from each task's
    /// `mergeQueueDetail` (queue position first, in queue order; then
    /// Merge-When-Ready tasks below) — the client never reconstructs that
    /// rule itself, only renders the key it's given. A task with a
    /// missing/unparseable `section_order` (only possible with a malformed
    /// or pre-migration payload) sorts last; ties break on task id for a
    /// stable order.
    static func mergingSection(items: [WorkTask]) -> WorkBoardSection? {
        guard !items.isEmpty else { return nil }
        let keyed = items.map { task in
            (task: task, detail: MergeQueueDetail.parse(task.mergeQueueDetail))
        }
        let sortedKeyed = keyed.sorted { lhs, rhs in
            let lhsOrder = lhs.detail?.sectionOrder ?? .max
            let rhsOrder = rhs.detail?.sectionOrder ?? .max
            if lhsOrder != rhsOrder { return lhsOrder < rhsOrder }
            return lhs.task.id < rhs.task.id
        }
        let sorted = sortedKeyed.map(\.task)
        // Queue administration lives in the Trunk web app, not Boss — this
        // just surfaces that a tracked queue is stalled, so it's clear why
        // the lane stopped moving. First match wins, read in the same
        // top-to-bottom lane order the user sees (`sortedKeyed`, not the
        // caller's `items` order): multiple distinct paused queues in one
        // Merging section is rare enough not to warrant enumerating them
        // all here. The banner text carries no product/repo name (single-
        // product v1); revisit if a second Trunk-queue product makes
        // "Trunk queue paused" alone ambiguous.
        let queueBanner = sortedKeyed.compactMap { $0.detail?.queueStateBanner }.first
        return WorkBoardSection(
            id: "done-merging",
            title: "Merging",
            items: sorted,
            isCollapsible: true,
            defaultExpanded: true,
            groupKey: .merging,
            queueBannerText: queueBanner
        )
    }

    /// Build Review's Needs Attention section: cards awaiting an operator
    /// decision and actionable human-driven tasks (unfinished, unparked, no
    /// unfinished dependency). The dispatcher never picks these up, so they
    /// are not part of the queue. Open questions come first in their existing
    /// order, then actionable human tasks. Returns nil for empty input so the
    /// section is hidden.
    static func needsAttentionSection(items: [WorkTask]) -> WorkBoardSection? {
        guard !items.isEmpty else { return nil }
        let sorted = items.sorted(by: needsAttentionSort)
        let humanTaskCount = sorted.filter { $0.humanDriven && $0.operatorQuestion == nil }.count
        let decisionCount = sorted.count - humanTaskCount
        let countLabel: String
        switch (decisionCount, humanTaskCount) {
        case (_, 0):
            countLabel = "\(decisionCount) \(decisionCount == 1 ? "decision" : "decisions") waiting"
        case (0, _):
            countLabel = "\(humanTaskCount) \(humanTaskCount == 1 ? "task" : "tasks")"
        default:
            countLabel = "\(decisionCount) \(decisionCount == 1 ? "decision" : "decisions"), \(humanTaskCount) \(humanTaskCount == 1 ? "task" : "tasks")"
        }
        return WorkBoardSection(
            id: "review-needs_attention",
            title: "Needs Attention",
            items: sorted,
            isCollapsible: true,
            defaultExpanded: true,
            countLabel: countLabel
        )
    }

    /// Build Doing's Queued section in the engine's dispatch order. Cards the
    /// dispatcher would take now come first, ordered by the engine-supplied
    /// position (ties by id). Cards it will not currently take (held by a
    /// pause, waiting on a dependency or a retry deadline, or carrying no
    /// pending execution) follow in the incoming board order; each shows its
    /// wait reason on the card. The app computes no order of its own. Returns
    /// nil for empty input so the section is omitted.
    static func queuedSection(items: [WorkTask], dispatch: [String: QueuedDispatch] = [:]) -> WorkBoardSection? {
        guard !items.isEmpty else { return nil }
        let ranked = items
            .compactMap { task in dispatch[task.id]?.position.map { (task: task, position: $0) } }
            .sorted { lhs, rhs in
                lhs.position != rhs.position ? lhs.position < rhs.position : lhs.task.id < rhs.task.id
            }
            .map(\.task)
        let rankedIDs = Set(ranked.map(\.id))
        return WorkBoardSection(
            id: "doing-queued",
            title: "Queued",
            items: ranked + items.filter { !rankedIDs.contains($0.id) },
            isCollapsible: true,
            defaultExpanded: true
        )
    }

    /// Build the Review column's labelled sections from each card's
    /// engine-computed `reviewSection`, in `ReviewSection.allCases` order.
    /// Empty sections are omitted rather than rendered as empty headers, and
    /// `items` keeps its incoming order within each section, except Pending,
    /// which is ordered by most recent activity (see `pendingRecencySort`).
    ///
    /// The client does not classify. A card the engine sent no section for
    /// lands in `.pending`, the neutral "not ready, nothing wrong" section,
    /// so it is never hidden and never claims a state the engine did not
    /// report — but that is only legitimate when `missingSectionIsExpected`
    /// says so (the two documented cases are in
    /// `ChatViewModel.missingReviewSectionIsExpected(for:)`). Any other
    /// sectionless Review card is a defect: a section-aware engine sends a
    /// section for every Review-lane row, so a nil here means some update
    /// path dropped it, and the card is reported through
    /// `ReviewSectionDiagnostics.reportMissingSection` (a fault-level log in
    /// the app, a test failure under XCTest) rather than filed silently.
    static func reviewSections(
        items: [WorkTask],
        missingSectionIsExpected: (WorkTask) -> Bool = { !$0.reviewSectionReported }
    ) -> [WorkBoardSection] {
        for task in items where task.reviewSection == nil && !missingSectionIsExpected(task) {
            ReviewSectionDiagnostics.reportMissingSection(task)
        }
        let grouped = Dictionary(grouping: items) { $0.reviewSection ?? .pending }
        return ReviewSection.allCases.compactMap { section in
            guard let sectionItems = grouped[section], !sectionItems.isEmpty else { return nil }
            if section == .needsAttention { return needsAttentionSection(items: sectionItems) }
            return WorkBoardSection(
                id: "review-\(section.rawValue)",
                title: section.title,
                items: section == .pending ? sectionItems.sorted(by: pendingRecencySort) : sectionItems,
                isCollapsible: true,
                defaultExpanded: true
            )
        }
    }

    /// The two documented reasons a card in the Review column may carry no
    /// engine section. Anything else is a defect — see
    /// `reviewSections(items:missingSectionIsExpected:)`.
    ///
    /// 1. **Pre-field engine.** The payload had no `review_section` key at
    ///    all (`reviewSectionReported == false`). A section-aware engine
    ///    always writes the key, `null` included, so absence identifies the
    ///    engine, not the row.
    /// 2. **Card just dragged into Review.** It is in the column only through
    ///    the optimistic override: its engine-reported state still places it
    ///    elsewhere (`realEffectiveBoardColumn` is not `.review`), so the
    ///    engine has not classified it yet. The engine's `work_item_updated`
    ///    reply to the drop carries the section and clears the override.
    func missingReviewSectionIsExpected(for task: WorkTask) -> Bool {
        !task.reviewSectionReported || realEffectiveBoardColumn(for: task) != .review
    }

    /// Pending-section order: newest activity first, where activity is the
    /// later of the work item's `updatedAt` and its PR's `prUpdatedAt`. Ties
    /// (and unparseable timestamps, which sort last) break on id so cards do
    /// not jitter between refreshes.
    static func pendingRecencySort(_ lhs: WorkTask, _ rhs: WorkTask) -> Bool {
        let l = lastActivity(of: lhs), r = lastActivity(of: rhs)
        if l != r { return l > r }
        return lhs.id < rhs.id
    }

    private static func lastActivity(of task: WorkTask) -> Date {
        let formatters = [ISO8601DateFormatter.fractional, ISO8601DateFormatter.plain]
        let dates = [task.updatedAt, task.prUpdatedAt ?? ""].compactMap {
            parseUpdatedAt($0, isoFormatters: formatters)
        }
        return dates.max() ?? .distantPast
    }

    /// Bucket completed tasks by recency for the Done lane:
    ///   Today | Yesterday | <weekday names back to start of current week>
    ///   | Last Week | Earlier
    /// Bucketing uses `completed_at` (the time the task actually transitioned
    /// into a terminal status). Falls back to `updated_at` for rows that
    /// pre-date the `completed_at` migration (those have `completedAt == nil`).
    static func doneSections(
        items: [WorkTask],
        now: Date = Date(),
        calendar: Calendar = .current
    ) -> [WorkBoardSection] {
        WorkDoneSectionCache().sections(items: items, selection: WorkDoneSelection(now: now, calendar: calendar))
    }

    /// `boss chore list --json` currently emits `updated_at` in two
    /// shapes — Unix epoch seconds as a digit string for older rows
    /// and ISO 8601 for newer ones. The UI must handle both until the
    /// data-shape canonicalization chore lands; treat all-digit
    /// strings as Unix seconds, otherwise fall back to ISO parsing.
    static func parseUpdatedAt(
        _ string: String,
        isoFormatters: [ISO8601DateFormatter]
    ) -> Date? {
        let trimmed = string.trimmingCharacters(in: .whitespaces)
        if !trimmed.isEmpty,
           trimmed.allSatisfy({ $0.isASCII && $0.isNumber }),
           let seconds = TimeInterval(trimmed) {
            return Date(timeIntervalSince1970: seconds)
        }
        for formatter in isoFormatters {
            if let date = formatter.date(from: trimmed) {
                return date
            }
        }
        return nil
    }

    /// The board column's items, memoized in `cachedItemsByColumn` until the
    /// next `invalidateWorkCache()`.
    func workItems(in column: WorkBoardColumnKey) -> [WorkTask] {
        if let cached = cachedItemsByColumn[column] {
            return cached
        }
        // The Review column gets a dedicated ordering: newest by creation
        // time at the top, so the column is predictable and scannable (the
        // generic board sort keys on `ordinal`, which review-phase tasks
        // rarely carry, leaving them in an apparently-random order). See
        // boss issue #1250.
        let sort = column == .review ? reviewBoardSort : boardTaskSort
        var items = visibleWorkItems
            .filter { effectiveBoardColumn(for: $0) == column }
        // Done has its own cached per-bucket order. Sorting it here would
        // repeat that work on every unrelated layout invalidation.
        if column != .done { items.sort(by: sort) }
        // A revision with `isFoldedRevision` has no card in any column: it is
        // rolled up as a line on its parent's card. While its PR is under AI
        // review it is still `active`, so it stays a Doing card.
        items = items.filter { !$0.isFoldedRevision }
        cachedItemsByColumn[column] = items
        return items
    }

    /// The board column's sections, memoized in `cachedSectionsByColumn`
    /// until the next `invalidateWorkCache()`.
    func workSections(in column: WorkBoardColumnKey) -> [WorkBoardSection] {
        if let cached = cachedSectionsByColumn[column] {
            return cached
        }
        UIUpdateCounters.shared.recordWorkSectionBuild()
        boardDiagnostics.recordRebuild("section-build", ["column": column.rawValue])
        let sections = computeWorkSections(in: column)
        cachedSectionsByColumn[column] = sections
        return sections
    }

    private func computeWorkSections(in column: WorkBoardColumnKey) -> [WorkBoardSection] {
        let items = workItems(in: column)
        if column == .done {
            return lazyDoneSections(items: items)
        }
        // Review is always grouped into the engine's labelled sections
        // (Ready, In Revision, ...), whatever the board's project grouping
        // is set to.
        if column == .review {
            return Self.reviewSections(items: items, missingSectionIsExpected: missingReviewSectionIsExpected(for:))
        }
        if column == .doing {
            return Self.doingSections(items: items, membership: doingSectionsByID, dispatch: queuedDispatchByID)
        }
        return projectSections(items: items, column: column)
    }

    func projectSections(items: [WorkTask], column: WorkBoardColumnKey) -> [WorkBoardSection] {
        guard workBoardGrouping == .project else {
            return [WorkBoardSection(id: column.rawValue, title: column.title, items: items)]
        }

        let grouped = Dictionary(grouping: items) { task in
            projectName(for: task.projectID) ?? "No Project"
        }

        return grouped.keys.sorted().compactMap { key in
            guard let sectionItems = grouped[key], !sectionItems.isEmpty else { return nil }
            let projectID = sectionItems.first?.projectID
            return WorkBoardSection(
                id: "\(column.rawValue)-\(key)",
                title: key,
                items: sectionItems,
                isCollapsible: true,
                defaultExpanded: true,
                projectID: projectID
            )
        }
    }

    func isTaskVisible(_ task: WorkTask) -> Bool {
        workItems(in: effectiveBoardColumn(for: task)).contains(where: { $0.id == task.id })
    }

    /// Replace this product's slice of [[taskRuntimesByID]] with `runtimes`.
    /// Removes only the keys actually being replaced instead of filtering
    /// the whole dictionary — `taskRuntimesByID` accumulates every product
    /// ever viewed this session, so a full-dictionary filter here cost
    /// O(every product's items) on every single work-tree refresh, not
    /// O(this product's items). This was the dominant unattributed cost in
    /// the `apply` population-timing segment (see the ui-stall diagnostics
    /// this fix responds to).
    ///
    /// Mutations are staged on a local `var merged` and published with a
    /// single assignment at the end, not one `taskRuntimesByID[id] = ...`
    /// per element. `@Published`'s setter has observable side effects
    /// (`objectWillChange.send()`), so the compiler cannot synthesize an
    /// in-place `_modify` accessor for it the way it would for a plain
    /// stored property — every subscript write on the property directly
    /// desugars to a get (temp = taskRuntimesByID), mutate, set
    /// (taskRuntimesByID = temp) sequence. That get leaves the dictionary
    /// with two owners (the property's storage and `temp`) for the
    /// duration of the mutate step, so each write forces a full
    /// copy-on-write of the *entire accumulated dictionary* — the
    /// `WorkTaskRuntimeVwcp`/`VWOc` value-witness-copy frames dominating the
    /// captured 250-300ms stalls — not just the handful of keys actually
    /// changing. Staging on a local var keeps the dictionary uniquely
    /// referenced across every mutation (in-place, O(1) amortized each) and
    /// triggers exactly one CoW copy and one `objectWillChange` for the
    /// whole merge, regardless of how many runtimes changed.
    func mergeTaskRuntimes(
        _ runtimes: [WorkTaskRuntime],
        for productID: String,
        tasks: [WorkTask],
        chores: [WorkTask]
    ) {
        let productItemIDs = runtimeIDsByProductID[productID] ?? Set(tasks.map(\.id) + chores.map(\.id))
        let freshRuntimeIDs = Set(runtimes.map(\.workItemID))
        var merged = taskRuntimesByID
        for id in productItemIDs where !freshRuntimeIDs.contains(id) {
            merged.removeValue(forKey: id)
        }
        for runtime in runtimes {
            merged[runtime.workItemID] = runtime
        }
        runtimeIDsByProductID[productID] = freshRuntimeIDs
        if taskRuntimesByID != merged { taskRuntimesByID = merged }
    }

    func taskRuntime(for taskID: String) -> WorkTaskRuntime? {
        taskRuntimesByID[taskID] ?? doneHistoryRuntimes[taskID]
    }
}

private extension ISO8601DateFormatter {
    nonisolated(unsafe) static let fractional: ISO8601DateFormatter = {
        let f = ISO8601DateFormatter()
        f.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        return f
    }()
    nonisolated(unsafe) static let plain: ISO8601DateFormatter = {
        let f = ISO8601DateFormatter()
        f.formatOptions = [.withInternetDateTime]
        return f
    }()
}

extension ChatViewModel {
    func loadRepositoryHistoryIfNeeded(productID: String) {
        guard repositoryHistoryByProductID[productID] == nil else { return }
        guard isConnected else { return }
        if !pagedDoneHistoryEnabled,
           doneMetadataByProductID[productID]?.summaries.contains(where: { !$0.expanded && $0.total > 0 }) != true { return }
        guard repositoryHistoryRequestedAt[productID].map({ Date().timeIntervalSince($0) < 30 }) != true else { return }
        repositoryHistoryRequestedAt[productID] = Date()
        if pagedDoneHistoryEnabled {
            engine.sendLine(["type": "get_work_repository_urls", "product_id": productID])
        } else {
            engine.sendGetWorkTree(productId: productID, flow: .itemRefetch, delta: false, repositoryHistory: true)
        }
    }

    func refreshDoneBoundariesIfNeeded(now: Date = Date(), calendar: Calendar = .current) {
        guard isConnected, let productID = currentSelectedProductID,
              let selection = doneMetadataByProductID[productID]?.selection,
              selection.needsBoundaryRefresh(now: now, calendar: calendar) else { return }
        scheduleWorkTreeRefetch(productID: productID, flow: .itemRefetch)
    }

    /// A reveal first resolves the historical row, then retains only its
    /// section. The temporary expansion never overwrites the saved preference.
    func finishDoneRevealLoad(productID: String) {
        guard let target = doneRevealTargets[productID] else { return }
        if revealLookup.productID == productID,
           revealLookup.loading,
           loadedBoardRevealHost(for: target, productID: productID) == nil {
            return
        }
        var needsRefetch = revealHistoryProducts.contains(productID)
        defer {
            doneRevealTargets.removeValue(forKey: productID)
            revealHistoryProducts.remove(productID)
            updateDoneHistoryRequirement()
            if needsRefetch {
                scheduleWorkTreeRefetch(productID: productID, flow: .itemRefetch)
            }
        }
        guard let task = task(withID: target), let selection = doneMetadataByProductID[productID]?.selection else { return }
        var card = task
        if case .revealed(let id) = revealCardTarget(for: target), let host = self.task(withID: id) { card = host }
        if card.boardColumn == .done {
            let bucket = doneSectionCache.bucket(for: card, selection: selection)
            let alreadyExpanded = doneMetadataByProductID[productID]?.summaries
                .first(where: { $0.id == bucket })?.expanded == true
            engine.doneRequests.pin(bucket, productID: productID, expanded: true)
            if !alreadyExpanded {
                needsRefetch = true
            }
        }
    }

    func finishPendingDoneReveal(productID: String) {
        guard let pending = pendingRevealScrollID, revealProductID == productID else { return }
        if pending.hasPrefix("proj_") {
            if project(withID: pending) == nil, boardReadFences[productID]?.trees.isEmpty == false { return }
            pendingRevealScrollID = nil
            pendingRevealReconcilesProjectFilter = false
            prepareReveal(pending)
            return
        }
        if usesPagedDoneHistory && doneHistoryReveal.revealID == pending && doneHistoryReveal.loading { return }
        if usesPagedDoneHistory && doneHistory.revealID == pending && (doneHistory.loading || doneHistory.error != nil) { return }
        if !usesPagedDoneHistory, loadedBoardRevealHost(for: pending, productID: productID) == nil {
            if revealLookup.taskID == pending && revealLookup.productID == productID && revealLookup.loading {
                return
            }
            if revealLookup.taskID == pending && revealLookup.productID == productID && revealLookup.received {
                if !boardLoad.isLoaded(productID), boardReadFences[productID]?.trees.isEmpty == false {
                    return
                }
                guard applyRevealLookupCards(productID: productID) else { return }
            }
        } else if revealLookup.taskID == pending {
            revealLookup = RevealLookupState()
        }
        doneRevealTargets.removeValue(forKey: productID)
        revealHistoryProducts.remove(productID)
        pendingRevealScrollID = nil
        enableHiddenContainersForReveal(of: pending)
        reconcileProjectFilterForReveal(pending, hadProjectFilter: pendingRevealReconcilesProjectFilter)
        if usesPagedDoneHistory && doneHistory.revealID == pending { doneHistory.scope = doneHistoryScope }
        pendingRevealReconcilesProjectFilter = false
        prepareReveal(pending)
    }

    func acceptDoneSelection(_ metadata: WorkDoneMetadata, productID: String) -> Bool {
        guard let selection = metadata.selection else { return metadata.summaries.isEmpty }
        // A reveal pins before its replacement tree is sent. An older tree
        // must not erase the target during that scheduling gap.
        if !usesPagedDoneHistory,
           !engine.doneRequests.coversPinnedBuckets(selection, productID: productID) { return false }
        guard let current = engine.doneRequests.current(productID: productID) else { return true }
        return selection == current
    }

    /// Applies the Done-section metadata an update carries. For a keyed update
    /// (a delta, with the card refresh keyed) it returns the ids of the done
    /// references whose content changed, for the caller to add to the update's
    /// changed ids, and it refreshes only the board chrome here; otherwise it
    /// returns `nil` and a layout change refreshes every card.
    @discardableResult
    func applyDoneMetadata(_ metadata: WorkDoneMetadata, productID: String) -> Set<String>? {
        for task in metadata.references { reconcileMergeRequest(from: task) }
        let previous = doneMetadataByProductID[productID]
        let referencesChanged = previous?.references != metadata.references
        let layoutChanged = referencesChanged || previous?.selection != metadata.selection
            || previous?.summaries != metadata.summaries
        let keyed = keyedCardRefreshEnabled && metadata.changedItemIDs != nil
        var changedReferenceIDs: Set<String> = []
        if keyed && referencesChanged {
            let priorByID = Dictionary((previous?.references ?? []).map { ($0.id, $0) }, uniquingKeysWith: { _, new in new })
            let nextByID = Dictionary(metadata.references.map { ($0.id, $0) }, uniquingKeysWith: { _, new in new })
            changedReferenceIDs = Set(priorByID.keys).union(nextByID.keys).filter { priorByID[$0] != nextByID[$0] }
        }
        doneMetadataByProductID[productID] = metadata
        if referencesChanged {
            doneReferencesByProductID[productID] = Dictionary(metadata.references.map { ($0.id, $0) }, uniquingKeysWith: { _, new in new })
        }
        if layoutChanged {
            // The references also resolve revision chains through hidden Done rows.
            invalidateWorkCache(
                referencesChanged ? [.boardLayout, .dependencies, .revisions] : .boardLayout,
                signalsPresentation: !keyed)
            if keyed { presentationUpdates.workDataChanged(taskIDs: []) }
        }
        return keyed ? changedReferenceIDs : nil
    }

    func doneExpansionChanged(sectionID: String, expanded: Bool) {
        guard let productID = currentSelectedProductID else { return }
        let bucket = String(sectionID.dropFirst("done-".count))
        let defaultExpanded = bucket == "today" || bucket == "merging"
        BossDefaults.store.set(expanded != defaultExpanded, forKey: WorkBoardSectionCollapse.storageKey(sectionID: sectionID))
        engine.doneRequests.pin(bucket, productID: productID, expanded: false)
        invalidateWorkCache(.boardLayout)
        revealHistoryProducts.remove(productID)
        updateDoneHistoryRequirement()
        engine.sendGetWorkTree(productId: productID, flow: .itemRefetch)
    }

    /// Navigator history has its own pages, leaving the live board selection
    /// unchanged when entering History or searching completed work.
    func updateDoneHistoryRequirement() {
        guard let productID = currentSelectedProductID else { return }
        engine.doneRequests.setPagedHistory(usesPagedDoneHistory, productID: productID)
        engine.doneRequests.setFullHistory(
            !usesPagedDoneHistory && (isWorkSearchActive || navigator.mode == .navigator || revealHistoryProducts.contains(productID)),
            productID: productID
        )
    }

    func doneHistoryContextChanged() {
        updateDoneHistoryRequirement()
        if !usesPagedDoneHistory { clearDoneHistoryState() }
        ensureDoneHistoryLoaded()
        guard isConnected, let productID = currentSelectedProductID else { return }
        scheduleWorkTreeRefetch(productID: productID, flow: .itemRefetch)
    }

    func lazyDoneSections(items: [WorkTask]) -> [WorkBoardSection] {
        let productID = currentSelectedProductID ?? ""
        let metadata = currentSelectedProductID.flatMap { doneMetadataByProductID[$0] }
        let selection = metadata?.selection ?? WorkDoneSelection()
        let populated = doneSectionCache.sections(items: items, selection: selection).map { section -> WorkBoardSection in
            var section = section
            let bucket = String(section.id.dropFirst("done-".count))
            if engine.doneRequests.isPinned(bucket, productID: productID) {
                section.expandedOverride = true
            }
            return section
        }
        guard let metadata, !metadata.summaries.isEmpty else { return populated }
        let byID = Dictionary(uniqueKeysWithValues: populated.map { ($0.id, $0) })
        let summaries = Dictionary(uniqueKeysWithValues: metadata.summaries.map { ($0.id, $0) })
        let specs = [WorkDoneSelection.Bucket(id: "merging", title: "Merging", start: nil, end: nil)] + selection.buckets
        return specs.compactMap { spec in
            let id = "done-\(spec.id)"
            if let section = byID[id] {
                return section
            }
            guard let summary = summaries[spec.id], !summary.expanded else { return nil }
            let count = visibleDoneCount(summary)
            guard count > 0 else { return nil }
            return WorkBoardSection(id: id, title: spec.title, items: [], isCollapsible: true,
                                    defaultExpanded: spec.id == "merging" || spec.defaultExpanded,
                                    groupKey: spec.id == "merging" ? .merging : .completed,
                                    queueBannerText: visibleQueueBanner(summary), totalCount: count)
        }
    }

    func visibleQueueBanner(_ summary: WorkDoneSummary) -> String? {
        let filter = visibleSelectedProjectFilterIDs
        return summary.queueNotices.first { notice in
            guard (showParked || !notice.parked) && (!showBlockedOnly || notice.blocked) else { return false }
            if filterToChoresOnly { return notice.projectID == nil }
            if let projectID = notice.projectID {
                return projectsForSelectedProduct.contains { $0.id == projectID }
                    && (filter.isEmpty || filter.contains(projectID))
            }
            return filter.isEmpty && (includeChores || !notice.chore)
        }?.banner
    }

    func visibleDoneCount(_ summary: WorkDoneSummary) -> Int {
        guard !isWorkSearchActive else { return 0 }
        let counts = showBlockedOnly ? summary.blockedCounts : summary.counts
        if filterToChoresOnly {
            return counts.chores + counts.productTasks - (showParked ? 0 : counts.parkedProduct)
        }
        let filter = visibleSelectedProjectFilterIDs
        var count = projectsForSelectedProduct.reduce(0) { count, project in
            guard filter.isEmpty || filter.contains(project.id) else { return count }
            return count + counts.projects[project.id, default: 0]
                - (showParked ? 0 : counts.parkedProjects[project.id, default: 0])
        }
        if filter.isEmpty {
            count += counts.productTasks + (includeChores ? counts.chores : 0)
            if !showParked { count -= counts.parkedProduct - (includeChores ? 0 : counts.parkedChores) }
        }
        return max(0, count)
    }

    func shouldOmitDoneTask(_ task: WorkTask) -> Bool {
        guard task.boardColumn == .done,
              let selection = doneMetadataByProductID[task.productID]?.selection else { return false }
        let bucket = doneSectionCache.bucket(for: task, selection: selection)
        return !selection.expanded.contains(bucket)
            && !engine.doneRequests.isPinned(bucket, productID: task.productID)
    }

    func hiddenDoneReference(withID id: String) -> WorkTask? {
        for references in doneReferencesByProductID.values {
            if let reference = references[id] { return reference }
        }
        return nil
    }
}
