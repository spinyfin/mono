import Foundation

/// Reception of engine-pushed work-item mutations: the `workItemCreated` /
/// `workItemsCreated` / `workItemUpdated` arms of
/// `ChatViewModel+EventHandling.swift`, plus the store surgery and selection
/// reconciliation they drive. Split out of the event switch itself because
/// this is where the in-memory work tree is actually rewritten — the switch
/// only routes.
extension ChatViewModel {
    /// Reception of a full `WorkTree` snapshot for one product: replaces that
    /// product's slice of every bucket, re-sorts it, and re-runs the
    /// reconciliations a fresh snapshot invalidates (optimistic overrides,
    /// selection, subscriptions).
    func applyWorkTree(
        product: WorkProduct,
        projects: [WorkProject],
        tasks: [WorkTask],
        chores: [WorkTask],
        taskRuntimes: [WorkTaskRuntime],
        dependencies: [WorkItemDependency],
        ideas: [WorkIdea],
        attentionItems: [WorkAttentionItem],
        attentionGroups: [AttentionGroup],
        attentionMembers: [Attention],
        plannerRuns: [PlannerRunSummary] = [],
        requestID: String? = nil,
        changedItemIDs: Set<String>? = nil
    ) {
        captureNavigatorReadyMergeOrder()
        boardDiagnostics.record("tree-apply", ["product": boardDiagnostics.token(product.id),
            "tasks": String(tasks.count), "chores": String(chores.count)])
        // Fan-out regression counter (design entry 2): full work-tree applies.
        UIUpdateCounters.shared.recordApplyWorkTree()
        // Population timing: measure this @MainActor apply burst
        // and its two hot sub-steps. `popCtx` carries the flow/seq tag
        // decoded off-main so every segment of one fetch reads together.
        let popCtx = engine.populationTiming.takeContextForApply(productId: product.id, requestId: requestID)
        let popApplyStartNanos = PopulationTiming.now()
        upsertProduct(product)
        if currentSelectedProductID == nil {
            selectedWorkProductID = product.id
        }
        applyPlannerRunSummaries(plannerRuns, forProductID: product.id, projects: projects)
        selectionHistory.pruneProjects(productID: product.id, validIDs: Set(projects.filter { $0.status != "archived" }.map(\.id)))
        let sortedProjects = projects.sorted(by: projectSort)
        if projectsByProductID[product.id] != sortedProjects { projectsByProductID[product.id] = sortedProjects }
        let popBucketStartNanos = PopulationTiming.now()
        let keyedRefresh = beginKeyedCardRefresh(productID: product.id, changedIDs: changedItemIDs)
        let (popBucketEndNanos, popSortEndNanos) = applyWorkTreeBuckets(
            productID: product.id, tasks: tasks, chores: chores)
        mergeTaskRuntimes(taskRuntimes, for: product.id, tasks: tasks, chores: chores)
        if dependenciesByProductID[product.id] != dependencies {
            keyedRefresh?.noteDependencyChange(prior: dependenciesByProductID[product.id] ?? [], next: dependencies)
            dependenciesByProductID[product.id] = dependencies
        }
        finishKeyedCardRefresh(keyedRefresh)
        if ideasByProductID[product.id] != ideas { ideasByProductID[product.id] = ideas }
        if attentionItemsByWorkItemID[product.id] != attentionItems { attentionItemsByWorkItemID[product.id] = attentionItems }
        applyAttentionGroupsList(productID: product.id, groups: attentionGroups, members: attentionMembers)
        seedReviewTaskIDs(tasks: tasks, chores: chores, productID: product.id)
        for task in tasks + chores { clearQueuedStartAIReviewIfUpdated(task) }
        // After tasksByProjectID reflects real engine state, clear optimistic
        // overrides for cards whose true column now matches the target.
        // Done before the @Published assignments take effect in the view so
        // the next render uses real boardColumn values — no visible flicker.
        reconcileOptimisticOverrides(from: tasks + chores)
        reconcileCIFailureBadges(from: tasks + chores)
        reconcileReviewGuideRequestErrors(from: tasks + chores)
        reconcileOperatorAnswers(from: tasks + chores)
        finishDoneRevealLoad(productID: product.id)
        reconcileWorkSelection()
        reconcileNavigatorSelection()
        refreshWorkSubscriptions()
        clearWorkErrorAfterUpdate()
        finishPendingDoneReveal(productID: product.id)
        recordPopulationApplyBurst(
            context: popCtx,
            applyStartNanos: popApplyStartNanos,
            bucketStartNanos: popBucketStartNanos,
            bucketEndNanos: popBucketEndNanos,
            sortEndNanos: popSortEndNanos
        )
    }

    func upsertProduct(_ product: WorkProduct) {
        if product.status == "archived" { selectionHistory.forgetProduct(product.id) }
        if let index = products.firstIndex(where: { $0.id == product.id }) {
            if products[index] != product { products[index] = product }
        } else {
            products.append(product)
            products.sort(by: { $0.name.localizedCaseInsensitiveCompare($1.name) == .orderedAscending })
        }
    }

    /// Replace (or insert) one project in its product's bucket without a
    /// work-tree refetch. The bucket's `didSet` performs the full derived-
    /// cache drop, which is correct here: project status drives navigator
    /// visibility and board grouping, and a project row is tiny next to a
    /// `GetWorkTree` round trip.
    func upsertProject(_ project: WorkProject) {
        if project.status == "archived" { selectionHistory.forgetProject(project.id, productID: project.productID) }
        var projects = projectsByProductID[project.productID] ?? []
        if let index = projects.firstIndex(where: { $0.id == project.id }) {
            projects[index] = project
        } else {
            projects.append(project)
        }
        projectsByProductID[project.productID] = projects.sorted(by: projectSort)
    }

    func handleCreatedWorkItem(_ item: WorkItemPayload) {
        clearWorkErrorAfterUpdate()
        switch item {
        case .product(let product):
            upsertProduct(product)
            selectedWorkProductID = product.id
            selectedProjectFilterIDs = []
            selectedWorkCardID = nil
            persistSelectedProductID(product.id)
            persistProjectFilterIDs()
            engine.sendGetWorkTree(productId: product.id, flow: .itemRefetch)
        case .project(let project):
            selectedWorkProductID = project.productID
            selectedProjectFilterIDs = [project.id]
            selectedWorkCardID = nil
            persistSelectedProductID(project.productID)
            persistProjectFilterIDs()
            engine.sendGetWorkTree(productId: project.productID, flow: .itemRefetch)
        case .task(let task):
            selectedWorkProductID = task.productID
            if let projectID = task.projectID {
                selectedProjectFilterIDs = [projectID]
            } else {
                selectedProjectFilterIDs = []
            }
            selectedWorkCardID = task.id
            persistSelectedProductID(task.productID)
            persistProjectFilterIDs()
            engine.sendGetWorkTree(productId: task.productID, flow: .itemRefetch)
        case .chore(let task):
            selectedWorkProductID = task.productID
            selectedWorkCardID = task.id
            setIncludeChores(true)
            persistSelectedProductID(task.productID)
            engine.sendGetWorkTree(productId: task.productID, flow: .itemRefetch)
        }
        refreshWorkSubscriptions()
    }

    /// Passive counterpart of `handleCreatedWorkItem` for a background batch
    /// push (e.g. the auto-populate Populator staging a project's task
    /// breakdown while the operator is looking at something else). Unlike
    /// the single-item path, this must never hijack the operator's current
    /// selection/filters — it only refreshes the affected product's board.
    /// The refreshed tree also carries each project's latest planner run, so
    /// a [[PlannerRunAffordance]] icon surfaces without a separate
    /// `list_planner_runs` round trip or a view remount.
    func handleCreatedWorkItemsBatch(_ items: [WorkItemPayload]) {
        var productIDs: Set<String> = []
        for item in items {
            switch item {
            case .product(let product):
                productIDs.insert(product.id)
            case .project(let project):
                productIDs.insert(project.productID)
            case .task(let task), .chore(let task):
                productIDs.insert(task.productID)
            }
        }
        for productID in productIDs where productID == currentSelectedProductID {
            engine.sendGetWorkTree(productId: productID, flow: .itemRefetch)
        }
    }

    /// Whether the engine applied an optimistic move. Open-question cards
    /// always render in Review ▸ Needs Attention, even after the engine
    /// applies a move that leaves the question open. The only cross-lane move
    /// the engine accepts for such a card is Done, so a `done` status
    /// confirms the gesture; comparing board columns alone would report a
    /// false "engine did not apply that move".
    private func engineAppliedOptimisticMove(
        _ task: WorkTask,
        targetColumn: WorkBoardColumnKey
    ) -> Bool {
        if task.boardColumn == targetColumn { return true }
        return targetColumn == .done
            && task.status == "done"
            && task.operatorQuestion != nil
    }

    func handleUpdatedWorkItem(_ item: WorkItemPayload) {
        switch item {
        case .product(let product):
            let wasSelected = selectedWorkProductID == product.id
            upsertProduct(product)
            if wasSelected && product.status == "archived" {
                workErrorMessage = "Product \"\(product.name)\" was archived; switching to the next active product."
                reconcileWorkSelection()
                if let nextID = selectedWorkProductID {
                    engine.sendGetWorkTree(productId: nextID, flow: .productSwitch)
                }
                refreshWorkSubscriptions()
                return
            }
        case .project(let project):
            // Apply the reply in place, as task updates do. Do not send
            // `GetWorkTree` here: the engine's `work_invalidated` push for
            // this patch already schedules the debounced refetch, and a
            // second, un-debounced full fetch would double the cost of every
            // project edit.
            upsertProject(project)
            if project.status == "archived" {
                settleArchiveRequest(projectID: project.id)
            }
        case .task(let updatedTask), .chore(let updatedTask):
            // When the engine confirms an optimistic move, drop the origin record
            // so a subsequent work_error from an unrelated operation won't bounce
            // a card that is already confirmed.
            if let targetColumn = optimisticColumnByTaskID[updatedTask.id],
               engineAppliedOptimisticMove(updatedTask, targetColumn: targetColumn) {
                pendingMoveOriginByTaskID.removeValue(forKey: updatedTask.id)
                if updatedTask.boardColumn != targetColumn {
                    // The engine applied the move but an open question keeps
                    // the card in Review ▸ Needs Attention. Drop the
                    // optimistic placement so the real lane wins instead of
                    // reporting a false "engine did not apply that move".
                    optimisticColumnByTaskID.removeValue(forKey: updatedTask.id)
                }
            } else if optimisticColumnByTaskID[updatedTask.id] != nil {
                // Engine returned a different status without a refusal reply.
                // Say so rather than snapping the card back with no word.
                bounceBackOptimisticMoves(
                    message: "The engine did not apply that move, so the card went back.",
                    taskID: updatedTask.id
                )
            }
            maybeFireReviewNotification(for: updatedTask)
            clearQueuedStartAIReviewIfUpdated(updatedTask)
            let openBriefEditor = updatedTask.blockedReason == "awaiting_brief_edit"
                && operatorAnswerInFlightByTaskID[updatedTask.id] != nil
                && task(withID: updatedTask.id)?.operatorQuestion?.isDeclaredIncomplete == true
            // Unrelated updates do not settle an answer to the same open question.
            if updatedTask.operatorQuestion == nil ||
                updatedTask.operatorQuestion?.id != task(withID: updatedTask.id)?.operatorQuestion?.id {
                if operatorAnswerInFlightByTaskID[updatedTask.id] != nil { operatorAnswerInFlightByTaskID.removeValue(forKey: updatedTask.id) }
                if operatorAnswerErrorByTaskID[updatedTask.id] != nil { operatorAnswerErrorByTaskID.removeValue(forKey: updatedTask.id) }
                if operatorAnswerErrorQuestionIDByTaskID[updatedTask.id] != nil { operatorAnswerErrorQuestionIDByTaskID.removeValue(forKey: updatedTask.id) }
            }
            // Apply the update directly to the in-memory store instead of
            // fetching the full work tree. The payload already carries the
            // updated task, so a second round-trip is unnecessary.
            let isChore: Bool
            if case .chore = item { isChore = true } else { isChore = false }
            reconcileMergeRequest(from: updatedTask)
            if shouldOmitDoneTask(updatedTask) {
                scheduleWorkTreeRefetch(productID: updatedTask.productID, flow: .itemRefetch)
            } else {
                applyIncrementalTaskUpdate(updatedTask, isChore: isChore)
            }
            recordOperatorAnswerReplyApplied(taskID: updatedTask.id)
            reconcileNavigatorSelection()
            if openBriefEditor { openNavigatorBriefEditor(updatedTask) }
            // Reconcile optimistic overrides now that the local store reflects
            // the confirmed state — the update above already wrote the new
            // status, so the real column matches the optimistic target.
            reconcileOptimisticOverrides(from: [updatedTask])
            reconcileReviewGuideRequestErrors(from: [updatedTask])
        }
        clearWorkErrorAfterUpdate()
    }

    /// Apply a single task or chore update to the in-memory store without
    /// fetching the full work tree. Routes the task into the correct bucket
    /// based on its current `projectID` and `kind`, removing any stale entry
    /// from other buckets first (handles the rare case where these change).
    ///
    /// Cache invalidation is keyed (design entry 8): when bucket membership
    /// and kind are unchanged, `taskIndexByID` is patched in place and the
    /// dependency / revision caches are only dropped when their baked-in
    /// snapshots would go stale (status / name for prereq rows; any field
    /// on a revision row). Project-membership, kind, or unknown-previous
    /// updates still full-invalidate.
    func applyIncrementalTaskUpdate(_ updatedTask: WorkTask, isChore: Bool) {
        reconcileMergeRequest(from: updatedTask)
        captureNavigatorReadyMergeOrder()
        boardDiagnostics.recordAppliedRow(updatedTask)
        // Fan-out regression counter (design entry 2): single-task board update.
        UIUpdateCounters.shared.recordIncrementalTaskUpdate()
        let previous = boardTask(withID: updatedTask.id)
        var updatedTask = updatedTask
        // Mutation acknowledgements need not contain family projections. Keep
        // the last authoritative placement until the coherent tree arrives.
        if updatedTask.navigator == nil { updatedTask.navigator = task(withID: updatedTask.id)?.navigator }
        guard previous != updatedTask else { return }
        if let previous, canPatchWorkPayload(previous: previous, updated: updatedTask),
           !Self.incrementalUpdateRequiresFullInvalidation(previous: previous, updated: updatedTask, isChore: isChore) {
            withSuppressedWorkCacheInvalidation {
                if let projectID = updatedTask.projectID,
                   let index = tasksByProjectID[projectID]?.firstIndex(where: { $0.id == updatedTask.id }) {
                    tasksByProjectID[projectID]?[index] = updatedTask
                } else if isChore,
                          let index = choresByProductID[updatedTask.productID]?.firstIndex(where: { $0.id == updatedTask.id }) {
                    choresByProductID[updatedTask.productID]?[index] = updatedTask
                } else if updatedTask.kind == "revision",
                          let index = productLevelRevisionsByProductID[updatedTask.productID]?.firstIndex(where: { $0.id == updatedTask.id }) {
                    productLevelRevisionsByProductID[updatedTask.productID]?[index] = updatedTask
                } else if let index = productLevelTasksByProductID[updatedTask.productID]?.firstIndex(where: { $0.id == updatedTask.id }) {
                    productLevelTasksByProductID[updatedTask.productID]?[index] = updatedTask
                }
            }
            patchWorkPayloads([updatedTask])
            return
        }
        let requiresFullInvalidation = Self.incrementalUpdateRequiresFullInvalidation(
            previous: previous,
            updated: updatedTask,
            isChore: isChore
        )
        // Only this item changed; its dependents are found when the update ends.
        let keyedRefresh = beginKeyedCardRefresh(productID: updatedTask.productID, changedIDs: [updatedTask.id])
        keyedRefresh?.noteTransition(updatedTask.id, previous: previous)
        defer { finishKeyedCardRefresh(keyedRefresh) }

        // Suppress the bucket didSet → full invalidate so we can apply a
        // keyed drop after the mutation instead of discarding all ten caches
        // once per assignment.
        withSuppressedWorkCacheInvalidation {
            let productID = updatedTask.productID
            let taskID = updatedTask.id

            // Evict the id from every bucket it might previously have lived
            // in (chore arm included) so a kind/project/product flip cannot
            // leave a stale twin behind. Dictionary values are Arrays —
            // copy out, mutate, write back; `dict[key]?.removeAll` discards
            // the copy. Product-scoped maps are scanned across all keys so a
            // productID change does not leave the row under the old product.
            for key in Array(tasksByProjectID.keys) {
                guard var bucket = tasksByProjectID[key] else { continue }
                let before = bucket.count
                bucket.removeAll { $0.id == taskID }
                if bucket.count != before {
                    tasksByProjectID[key] = bucket
                }
            }
            for key in Array(choresByProductID.keys) {
                guard var bucket = choresByProductID[key] else { continue }
                let before = bucket.count
                bucket.removeAll { $0.id == taskID }
                if bucket.count != before {
                    choresByProductID[key] = bucket
                }
            }
            for key in Array(productLevelRevisionsByProductID.keys) {
                guard var bucket = productLevelRevisionsByProductID[key] else { continue }
                let before = bucket.count
                bucket.removeAll { $0.id == taskID }
                if bucket.count != before {
                    productLevelRevisionsByProductID[key] = bucket
                }
            }
            for key in Array(productLevelTasksByProductID.keys) {
                guard var bucket = productLevelTasksByProductID[key] else { continue }
                let before = bucket.count
                bucket.removeAll { $0.id == taskID }
                if bucket.count != before {
                    productLevelTasksByProductID[key] = bucket
                }
            }

            // Insert into the destination bucket for the updated shape.
            if let projectID = updatedTask.projectID {
                var tasks = tasksByProjectID[projectID] ?? []
                tasks.append(updatedTask)
                tasksByProjectID[projectID] = tasks.sorted(by: taskSort)
                // Keep the tracked set authoritative: applyWorkTree only
                // evicts buckets it knows about, so a project that gains its
                // first task here (previously untracked/empty) must be
                // recorded or the next full apply will leave this bucket
                // un-evicted and duplicate the task onto itself.
                trackedProjectIDsByProductID[productID, default: []].insert(projectID)
            } else if isChore {
                var chores = choresByProductID[productID] ?? []
                chores.append(updatedTask)
                choresByProductID[productID] = chores.sorted(by: taskSort)
            } else if updatedTask.kind == "revision" {
                var revisions = productLevelRevisionsByProductID[productID] ?? []
                revisions.append(updatedTask)
                productLevelRevisionsByProductID[productID] = revisions.sorted(by: taskSort)
            } else {
                var productLevelItems = productLevelTasksByProductID[productID] ?? []
                productLevelItems.append(updatedTask)
                productLevelTasksByProductID[productID] = productLevelItems.sorted(by: taskSort)
            }
        }

        if requiresFullInvalidation {
            invalidateWorkCache()
            return
        }

        // Same bucket + same kind: patch the id index and drop only the
        // caches this row can affect.
        patchTaskIndex(with: updatedTask)
        if previous?.shortID != updatedTask.shortID {
            refreshCoordinatorThreadRevealLabels()
        }
        var keys: WorkCacheInvalidation = [.boardLayout]
        // Status feeds edge satisfaction (`isWorkItemRowSatisfied`); name is
        // baked into `WorkDependencyRow.title` at rebuild time. Either change
        // must drop the prereq graphs so the next read rebuilds with current
        // titles / satisfaction.
        if previous?.status != updatedTask.status
            || previous?.name != updatedTask.name
        {
            keys.insert(.dependencies)
        }
        if taskUpdateAffectsRevisionCache(previous: previous, updated: updatedTask) {
            keys.insert(.revisions)
        }
        invalidateWorkCache(keys)
    }

    /// True when an incremental update must discard every derived cache
    /// (id index, dep graphs, revision rollups, board layout). Covers the
    /// correctness cases: unknown previous row, project-membership change,
    /// kind change, and chore/task arm flip.
    static func incrementalUpdateRequiresFullInvalidation(
        previous: WorkTask?,
        updated: WorkTask,
        isChore: Bool
    ) -> Bool {
        guard let previous else { return true }
        if previous.kind != updated.kind { return true }
        if previous.projectID != updated.projectID { return true }
        if previous.productID != updated.productID { return true }
        // Project membership determines the bucket regardless of the wire arm.
        if updated.projectID == nil && previous.isChore != isChore { return true }
        return false
    }

    /// Fire a review notification when `updatedTask` enters `in_review`
    /// for the first time (not already in [[knownReviewTaskIDs]]).
    /// Clears the task from the set when it leaves `in_review` so a
    /// subsequent re-entry (e.g. worker re-opens a revised PR) fires again.
    private func maybeFireReviewNotification(for updatedTask: WorkTask) {
        if updatedTask.status == "in_review" {
            guard !knownReviewTaskIDs.contains(updatedTask.id) else { return }
            knownReviewTaskIDs.insert(updatedTask.id)
            reviewNotifier.notifyReadyForReview(task: updatedTask)
        } else {
            knownReviewTaskIDs.remove(updatedTask.id)
        }
    }

    /// Sync [[knownReviewTaskIDs]] from a full product work-tree snapshot
    /// without firing notifications. Called on initial load and reconnect
    /// so tasks already in Review at startup don't trigger spurious banners.
    func seedReviewTaskIDs(tasks: [WorkTask], chores: [WorkTask], productID: String) {
        // Remove all IDs belonging to this product, then re-add the current in-review ones.
        // Avoids stale entries when a task leaves review between two tree snapshots.
        let productItemIDs = Set(tasks.map(\.id) + chores.map(\.id))
        knownReviewTaskIDs.subtract(productItemIDs)
        for item in tasks + chores where item.status == "in_review" {
            knownReviewTaskIDs.insert(item.id)
        }
    }

    func reconcileWorkSelection() {
        guard let selectedWorkProductID else { return }

        let activeIDs = Set(activeProducts.map(\.id))
        if !activeIDs.contains(selectedWorkProductID) {
            self.selectedWorkProductID = activeProducts.first?.id
            persistSelectedProductID(activeProducts.first?.id)
        }

        let validProjectIDs = selectedProjectFilterIDs.filter { projectID in
            project(withID: projectID)?.productID == selectedWorkProductID
        }
        if validProjectIDs != selectedProjectFilterIDs {
            selectedProjectFilterIDs = validProjectIDs
            persistProjectFilterIDs()
        }

        if navigator.mode == .kanban, let selectedTask, !isTaskVisible(selectedTask) {
            selectedWorkCardID = nil
        }

        refreshWorkSubscriptions()
    }
}
