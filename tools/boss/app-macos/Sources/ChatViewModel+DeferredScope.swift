import Foundation

extension ChatViewModel {
    /// Shared board lookups, built once per task-index generation, never per card.
    var deferredWorkIndex: DeferredWorkIndex {
        if taskIndexByID == nil { rebuildTaskIndex() }
        if cachedDeferredWorkIndex == nil {
            NavigatorWorkCounters.shared.record(.deferredIndexBuild)
            cachedDeferredWorkIndex = DeferredWorkIndex(
                tasks: taskIndexByID ?? [:], dependencies: dependenciesByProductID
            )
        }
        return cachedDeferredWorkIndex!
    }

    // MARK: Deferred scope (kanban review-lane affordance + first-class presentation)

    /// Deferred-scope follow-up work items (and any legacy `deferred_scope`
    /// attention items) linked to `workItemID` or any revision in its chain.
    func deferredScopeAttentions(forWorkItemID workItemID: String) -> [DeferredScopeAttention] {
        guard let productID = task(withID: workItemID)?.productID ?? currentSelectedProductID else {
            return []
        }
        let familyIDs = chainFamilyTaskIDs(for: workItemID, in: productID)

        var results: [DeferredScopeAttention] = []
        var seenTaskIDs = Set<String>()

        let allProductTasks = allProductWorkTasks(in: productID)
        for followup in allProductTasks {
            guard followup.deletedAt == nil,
                  followup.status != "archived",
                  followup.kind != "revision",
                  !familyIDs.contains(followup.id),
                  let originID = deferredScopeOriginTaskID(for: followup, in: productID),
                  familyIDs.contains(originID),
                  seenTaskIDs.insert(followup.id).inserted
            else { continue }
            let displayTitle = followup.shortID.map { "T\($0): \(followup.name)" } ?? followup.name
            let synthesized = WorkAttentionItem(
                id: followup.id,
                executionID: nil,
                workItemID: originID,
                kind: "deferred_scope",
                status: "converted",
                title: displayTitle,
                bodyMarkdown: followup.description,
                createdAt: followup.createdAt,
                resolvedAt: followup.updatedAt,
                convertedTaskID: followup.id
            )
            results.append(DeferredScopeAttention(item: synthesized, sourceWorkItemID: originID))
        }

        for entry in (deferredScopeAttentionsByProductID[productID] ?? []) where familyIDs.contains(entry.sourceWorkItemID) {
            if let convertedID = entry.item.convertedTaskID, !seenTaskIDs.insert(convertedID).inserted {
                continue
            }
            var enriched = entry
            if let convertedID = entry.item.convertedTaskID, let followup = task(withID: convertedID) {
                enriched.item.title = followup.shortID.map { "T\($0): \(followup.name)" } ?? followup.name
            }
            results.append(enriched)
        }
        return results
    }

    /// Originating work items that `taskID` was deferred from (`deferred-scope:` provenance).
    func deferredScopeOrigins(for taskID: String) -> [WorkDependencyRow] {
        guard let followup = task(withID: taskID),
              let originID = deferredScopeOriginTaskID(for: followup, in: followup.productID)
        else {
            return []
        }
        return [deferredScopeDependencyRow(forID: originID)]
    }

    /// Engine-created deferred-scope follow-up work items linked from `taskID` (or its revision chain).
    func deferredScopeFollowups(for taskID: String) -> [WorkDependencyRow] {
        guard let target = task(withID: taskID) else {
            return []
        }
        let familyIDs = chainFamilyTaskIDs(for: taskID, in: target.productID)
        let allProductTasks = allProductWorkTasks(in: target.productID)
        var seen = Set<String>()
        var rows: [WorkDependencyRow] = []
        for followup in allProductTasks {
            guard followup.deletedAt == nil,
                  followup.status != "archived",
                  followup.kind != "revision",
                  !familyIDs.contains(followup.id),
                  let originID = deferredScopeOriginTaskID(for: followup, in: target.productID),
                  familyIDs.contains(originID),
                  seen.insert(followup.id).inserted
            else { continue }
            rows.append(deferredScopeDependencyRow(forID: followup.id))
        }
        return rows
    }

    private func chainFamilyTaskIDs(for workItemID: String, in productID: String) -> Set<String> {
        var rootID = workItemID
        var visited = Set<String>()
        while visited.insert(rootID).inserted, let current = task(withID: rootID) {
            if let navRoot = current.navigator?.rootTaskId, !navRoot.isEmpty, navRoot != rootID {
                rootID = navRoot
                break
            }
            if let parentID = current.parentTaskId, !parentID.isEmpty {
                rootID = parentID
            } else {
                break
            }
        }
        var family: Set<String> = [workItemID, rootID]
        let allTasks = allProductWorkTasks(in: productID)
        var changed = true
        while changed {
            changed = false
            for candidate in allTasks where !family.contains(candidate.id) {
                if candidate.navigator?.rootTaskId == rootID
                    || (candidate.parentTaskId.map { family.contains($0) } == true)
                {
                    family.insert(candidate.id)
                    changed = true
                }
            }
        }
        return family
    }

    private func allProductWorkTasks(in productID: String) -> [WorkTask] {
        tasksByProjectID.values.flatMap { $0 }.filter { $0.productID == productID }
            + (choresByProductID[productID] ?? [])
            + (productLevelTasksByProductID[productID] ?? [])
            + (productLevelRevisionsByProductID[productID] ?? [])
    }

    private func deferredScopeDependencyRow(forID id: String) -> WorkDependencyRow {
        if let task = task(withID: id) {
            return WorkDependencyRow(
                id: task.id,
                title: task.name,
                status: task.status,
                kind: task.isChore ? .chore : .task
            )
        }
        return WorkDependencyRow(id: id, title: id, status: "unknown", kind: .unknown)
    }

    private func deferredScopeOriginTaskID(for followup: WorkTask, in productID: String) -> String? {
        let prefix = "deferred-scope:"
        if followup.createdVia.hasPrefix(prefix) {
            let rest = followup.createdVia.dropFirst(prefix.count)
            if let colon = rest.firstIndex(of: ":") {
                let candidate = String(rest[..<colon])
                if !candidate.isEmpty, task(withID: candidate) != nil {
                    return candidate
                }
            }
        }
        let isDeferredFollowup = followup.createdVia.hasPrefix(prefix)
            || (followup.kind == "followup" && followup.name.hasPrefix("Deferred:"))
        guard isDeferredFollowup else { return nil }
        if let edge = (dependenciesByProductID[productID] ?? []).first(where: { $0.dependentID == followup.id }) {
            return edge.prerequisiteID
        }
        if let originShortID = followup.originTaskShortId {
            let allTasks = allProductWorkTasks(in: productID)
            if let origin = allTasks.first(where: { $0.shortID == originShortID }) {
                return origin.id
            }
        }
        return nil
    }

    /// Accept an open `deferred_scope` attention item without filing a
    /// followup task — the popup's "Accept" button. Guards against a
    /// duplicate tap while the request is in flight; surfaces a failure
    /// immediately (instead of silently doing nothing) when disconnected.
    func acceptDeferredScopeAttention(id: String) {
        guard !deferredScopeActionInFlightIDs.contains(id) else { return }
        guard canSubmitUserActions() else { return }
        deferredScopeActionInFlightIDs.insert(id)
        if engine.sendAcceptDeferredScopeAttention(id: id) == nil {
            deferredScopeActionInFlightIDs.remove(id)
            refreshUnsentActions()
            showDisconnectedActionNotice()
        }
    }

    /// File a followup task from an open `deferred_scope` attention item —
    /// the popup's "Create task" button. The new task appears via the
    /// engine's `work_invalidated` push that the conversion RPC also fires.
    func createTaskFromDeferredScopeAttention(attentionID: String) {
        guard !deferredScopeActionInFlightIDs.contains(attentionID) else { return }
        guard canSubmitUserActions() else { return }
        deferredScopeActionInFlightIDs.insert(attentionID)
        if engine.sendCreateTaskFromDeferredScopeAttention(attentionID: attentionID) == nil {
            deferredScopeActionInFlightIDs.remove(attentionID)
            refreshUnsentActions()
            showDisconnectedActionNotice()
        }
    }

    /// Common handler for the three attention-item pushes that can affect
    /// the currently selected product's deferred-scope set (`created` when
    /// a worker files a new marker, `updated`/`converted` when a human
    /// closes one). Re-fetches rather than patching client-side: the item
    /// alone doesn't carry `source_work_item_id` (see
    /// `WorkAttentionItem.workItemID`), so a full merge needs the same join
    /// `list_deferred_scope_attentions` already does server-side.
    func handleDeferredScopeAttentionLivePush(_ item: WorkAttentionItem) {
        guard item.kind == DeferredScopeAttentionPresentation.kind else { return }
        // The request that produced this push (if any) succeeded, so the
        // row's disabled "acting" state can clear even if the refetch below
        // is skipped (e.g. a different product is selected).
        deferredScopeActionInFlightIDs.remove(item.id)
        guard let productID = currentSelectedProductID, isConnected else { return }
        engine.sendListDeferredScopeAttentions(productId: productID)
    }

    /// Dispatches the deferred-scope-related `EngineEvent` cases delegated
    /// from `ChatViewModel.handle(_:)`'s main switch.
    func handleDeferredScopeEvent(_ event: EngineEvent) {
        switch event {
        case .attentionItemCreated(let item), .attentionItemUpdated(let item):
            handleDeferredScopeAttentionLivePush(item)
        case .attentionItemConverted(let item, _):
            handleDeferredScopeAttentionLivePush(item)
        case .deferredScopeAttentionsList(let productID, let items):
            deferredScopeAttentionsByProductID[productID] = items
        default:
            break
        }
    }
}

/// IDs only: presentation reads the current task index for titles and status.
final class DeferredWorkIndex {
    private(set) var rootByTaskID: [String: String] = [:]
    private(set) var followupIDsByRootID: [String: [String]] = [:]
    private(set) var originByFollowupID: [String: String] = [:]

    init(tasks: [String: WorkTask], dependencies: [String: [WorkItemDependency]]) {
        // Memoize ancestry so shared revision chains are walked only once.
        for task in tasks.values {
            var path: [String] = []
            var visited = Set<String>()
            var current = task.id
            while rootByTaskID[current] == nil, visited.insert(current).inserted {
                path.append(current)
                guard let row = tasks[current], row.productID == task.productID else { break }
                if let root = row.navigator?.rootTaskId, !root.isEmpty, root != current {
                    current = root
                    break
                }
                guard let parent = row.parentTaskId, !parent.isEmpty,
                      tasks[parent]?.productID == task.productID else { break }
                current = parent
            }
            // Malformed cycles still receive a stable, shared root.
            let cycleStart = path.firstIndex(of: current) ?? path.endIndex
            let root = rootByTaskID[current] ?? path[cycleStart...].min() ?? current
            for id in path { rootByTaskID[id] = root }
        }
        let byProduct = Dictionary(grouping: tasks.values, by: \.productID)
        for (productID, rows) in byProduct {
            let byShortID = Dictionary(grouping: rows.compactMap { row in
                row.shortID.map { ($0, row.id) }
            }, by: { $0.0 })
            let edges = Dictionary(grouping: dependencies[productID] ?? [], by: \.dependentID)
            for row in rows.sorted(by: { $0.id < $1.id }) {
                let prefix = "deferred-scope:"
                guard row.createdVia.hasPrefix(prefix)
                    || (row.kind == "followup" && row.name.hasPrefix("Deferred:")) else { continue }
                var origin: String?
                if row.createdVia.hasPrefix(prefix) {
                    let rest = row.createdVia.dropFirst(prefix.count)
                    if let colon = rest.firstIndex(of: ":") {
                        let candidate = String(rest[..<colon])
                        if tasks[candidate]?.productID == productID { origin = candidate }
                    }
                }
                origin = origin ?? edges[row.id]?.first?.prerequisiteID
                if origin == nil, let shortID = row.originTaskShortId {
                    origin = byShortID[shortID]?.map { $0.1 }.sorted().first
                }
                guard let origin else { continue }
                originByFollowupID[row.id] = origin
                let root = rootByTaskID[origin] ?? origin
                guard row.deletedAt == nil, row.status != "archived", row.kind != "revision",
                      rootByTaskID[row.id] != root else { continue }
                followupIDsByRootID[root, default: []].append(row.id)
            }
        }
    }
}
