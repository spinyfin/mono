import Foundation

extension ChatViewModel {
    /// Only explicitly presentation-only fields can reuse membership and sort
    /// caches. New fields conservatively rebuild until their dependencies are
    /// known. Revision payloads also refresh their parent's cached rollup.
    func canPatchWorkPayload(previous: WorkTask, updated: WorkTask) -> Bool {
        var placement = updated
        placement.ciRequiredState = previous.ciRequiredState
        placement.ciRequiredDetail = previous.ciRequiredDetail
        placement.reviewRequiredState = previous.reviewRequiredState
        placement.reviewRequiredDetail = previous.reviewRequiredDetail
        placement.prStatePolledAt = previous.prStatePolledAt
        placement.prMergeableState = previous.prMergeableState
        placement.docLinkState = previous.docLinkState
        placement.dispatchFailedReason = previous.dispatchFailedReason
        placement.dispatchFailedError = previous.dispatchFailedError
        placement.dispatchFailedAt = previous.dispatchFailedAt
        if workSearchText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            placement.description = previous.description
        }
        // Review recency and Done date groups depend on updatedAt.
        if previous.boardColumn == .backlog || previous.boardColumn == .doing {
            placement.updatedAt = previous.updatedAt
        }
        return placement == previous
    }

    /// Keep cached payloads current without re-filtering, grouping or sorting.
    /// Layout carries only membership/header data; mounted cards read by id.
    func patchWorkPayloads(_ tasks: [WorkTask]) {
        guard !tasks.isEmpty else { return }
        // Cached navigator rows compare rendered data, excluding prose.
        // Search-sensitive edits take the full invalidation path; retain the
        // list for other brief-only edits instead of deriving every row again.
        let changesNavigator = tasks.contains { task in
            var previous = taskIndexByID?[task.id]
            previous?.description = task.description
            previous?.updatedAt = task.updatedAt
            return previous != task
        }
        let byID = Dictionary(tasks.map { ($0.id, $0) }, uniquingKeysWith: { _, next in next })
        func replace(_ items: [WorkTask]) -> [WorkTask] {
            let changed = items.indices.filter { byID[items[$0].id] != nil }
            guard !changed.isEmpty else { return items }
            var next = items
            for index in changed { next[index] = byID[items[index].id]! }
            return next
        }
        for task in tasks { patchTaskIndex(with: task) }
        cachedVisibleItems = cachedVisibleItems.map(replace)
        cachedItemsByColumn = cachedItemsByColumn.mapValues(replace)
        cachedSectionsByColumn = cachedSectionsByColumn.mapValues { sections in
            sections.map { section in
                WorkBoardSection(id: section.id, title: section.title, items: replace(section.items),
                    isCollapsible: section.isCollapsible, defaultExpanded: section.defaultExpanded,
                    projectID: section.projectID, groupKey: section.groupKey,
                    queueBannerText: section.queueBannerText, countLabel: section.countLabel,
                    expandedOverride: section.expandedOverride, totalCount: section.totalCount)
            }
        }
        if changesNavigator {
            cachedNavigatorSnapshot = nil
            cachedNavigatorCompatibility = nil
        }
        cachedInReviewRevisionsByParentID = cachedInReviewRevisionsByParentID?.mapValues(replace)
        cachedDoneRevisionsByParentID = cachedDoneRevisionsByParentID?.mapValues(replace)
        let parents = tasks.filter { $0.kind == "revision" }.compactMap(\.parentTaskId)
        presentationUpdates.workDataChanged(taskIDs: Set(byID.keys).union(parents))
    }

    /// Construct the product slice locally. A snapshot must publish at most
    /// once per changed store, never once per inserted card. Other products'
    /// buckets stay intact, including projects first seen in a mutation reply.
    func applyWorkTreeBuckets(productID: String, tasks: [WorkTask], chores: [WorkTask]) -> (UInt64, UInt64) {
        for task in tasks + chores { reconcileMergeRequest(from: task) }
        var projects: [String: [WorkTask]] = [:]
        var revisions: [WorkTask] = []
        var productTasks: [WorkTask] = []
        for task in tasks {
            if let projectID = task.projectID { projects[projectID, default: []].append(task) }
            else if task.kind == "revision" { revisions.append(task) }
            else { productTasks.append(task) }
        }
        let bucketEnd = PopulationTiming.now()
        projects = projects.mapValues { $0.sorted(by: taskSort) }
        revisions.sort(by: taskSort)
        productTasks.sort(by: taskSort)
        let sortedChores = chores.sorted(by: taskSort)
        let sortEnd = PopulationTiming.now()
        let priorProjectIDs = trackedProjectIDsByProductID[productID] ?? []
        let nextProjectIDs = Set(projects.keys)
        let projectBucketsChanged = priorProjectIDs != nextProjectIDs
            || nextProjectIDs.contains { tasksByProjectID[$0] != projects[$0] }
        let changed = projectBucketsChanged
            || choresByProductID[productID] != sortedChores
            || productLevelRevisionsByProductID[productID] != revisions
            || productLevelTasksByProductID[productID] != productTasks
        guard changed else { return (bucketEnd, sortEnd) }
        let priorItems = priorProjectIDs.flatMap { tasksByProjectID[$0] ?? [] }
            + (choresByProductID[productID] ?? [])
            + (productLevelRevisionsByProductID[productID] ?? [])
            + (productLevelTasksByProductID[productID] ?? [])
        let nextItems = tasks + chores
        let payloadChanges = nextItems.filter { boardTask(withID: $0.id) != $0 }
        let priorIDs = Set(priorItems.map(\.id))
        let nextIDs = Set(nextItems.map(\.id))
        if let keyed = keyedCardRefresh {
            for task in payloadChanges { keyed.noteTransition(task.id, previous: boardTask(withID: task.id)) }
            for task in priorItems where !nextIDs.contains(task.id) { keyed.noteTransition(task.id, previous: task) }
        }
        let preservesLayout = priorIDs == nextIDs
            && priorProjectIDs == nextProjectIDs
            && nextProjectIDs.allSatisfy { tasksByProjectID[$0]?.map(\.id) == projects[$0]?.map(\.id) }
            && (choresByProductID[productID] ?? []).map(\.id) == sortedChores.map(\.id)
            && (productLevelRevisionsByProductID[productID] ?? []).map(\.id) == revisions.map(\.id)
            && (productLevelTasksByProductID[productID] ?? []).map(\.id) == productTasks.map(\.id)
            && payloadChanges.allSatisfy { updated in
                guard let previous = boardTask(withID: updated.id) else { return false }
                return canPatchWorkPayload(previous: previous, updated: updated)
            }
        withSuppressedWorkCacheInvalidation {
            if projectBucketsChanged {
                var next = tasksByProjectID
                for id in priorProjectIDs { next.removeValue(forKey: id) }
                for (id, bucket) in projects { next[id] = bucket }
                tasksByProjectID = next
            }
            if choresByProductID[productID] != sortedChores { choresByProductID[productID] = sortedChores }
            if productLevelRevisionsByProductID[productID] != revisions { productLevelRevisionsByProductID[productID] = revisions }
            if productLevelTasksByProductID[productID] != productTasks { productLevelTasksByProductID[productID] = productTasks }
        }
        trackedProjectIDsByProductID[productID] = nextProjectIDs
        if preservesLayout { patchWorkPayloads(payloadChanges) } else { invalidateWorkCache() }
        return (bucketEnd, sortEnd)
    }
}
