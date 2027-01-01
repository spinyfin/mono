import Foundation

/// Outcome of resolving a reveal target (`bossctl reveal` / attention-item
/// jumps) to the actual card that should be scrolled to and highlighted.
enum RevealCardResult: Equatable {
    /// A host card resolves to this id — either the requested
    /// item's own card, or (for a revision rolled up into its parent
    /// by the engine projection) the parent's card. This is
    /// resolution only, not evidence that a view scrolled successfully.
    case revealed(cardID: String)
    /// The id isn't loaded locally yet — the common cross-product case,
    /// before the target product's work tree has been fetched into this
    /// session. `revealWorkCard` proceeds optimistically against the raw
    /// id; the `pendingRevealScrollID` handshake finishes the job once the
    /// tree arrives. Reachability genuinely can't be verified before then.
    case deferred
    /// The id resolves locally but has no reachable card anywhere on the
    /// board: it's deleted, or it's a rolled-up revision whose parent
    /// couldn't be resolved either.
    case unreachable(reason: String)
}

extension ChatViewModel {
    // MARK: Revisions

    /// Resolves the card hosting an item. Engine-folded revisions, including
    /// review-phase blocked revisions, reveal their parent's inline rollup.
    func revealCardTarget(for taskID: String) -> RevealCardResult {
        guard let item = task(withID: taskID) else {
            return .deferred
        }
        guard item.deletedAt == nil else {
            return .unreachable(reason: "\(revealLabel(for: item)) is deleted")
        }
        guard item.isFoldedRevision else {
            return .revealed(cardID: item.id)
        }
        guard let parentID = item.parentTaskId, let parent = task(withID: parentID) else {
            return .unreachable(
                reason: "no visible card for \(revealLabel(for: item)): its parent (\(item.parentTaskId ?? "unknown")) could not be resolved"
            )
        }
        guard parent.deletedAt == nil else {
            return .unreachable(
                reason: "no visible card for \(revealLabel(for: item)): parent \(revealLabel(for: parent)) is deleted"
            )
        }
        return .revealed(cardID: parent.id)
    }

    func revealLabel(for task: WorkTask) -> String {
        task.shortID.map { "T\($0)" } ?? task.id
    }


    /// Engine-folded review and review-blocked revisions for parentID.
    /// O(1) per card — reads the cache built by `rebuildRevisionCache()`,
    /// which groups every project- and product-level revision by parent id
    /// and status in a single pass. Called once per visible card on every
    /// kanban render, so this used to be an O(total tasks) scan per card;
    /// see `cachedInReviewRevisionsByParentID`.
    func inReviewRevisions(forParentTaskID parentID: String) -> [WorkTask] {
        if cachedInReviewRevisionsByParentID == nil { rebuildRevisionCache() }
        return cachedInReviewRevisionsByParentID?[parentID] ?? []
    }

    /// Live states for workers on this parent's revision chain: engine-folded
    /// in-review revisions plus active (todo/active/blocked) chain members that
    /// are still changing the PR. Run-id and terminated filtering happen in
    /// `WorkCardAttachedWorkers.merge`.
    func attachedRevisionLiveStates(forParentTaskID parentID: String) -> [WorkerLiveState] {
        guard !liveWorkerStates.byRunID.isEmpty else { return [] }
        let folded = inReviewRevisions(forParentTaskID: parentID)
        let active = activeRevisions(forParentID: parentID)
        var seen = Set<String>()
        var result: [WorkerLiveState] = []
        for task in folded + active {
            guard seen.insert(task.id).inserted else { continue }
            if let live = workerLiveState(forTaskID: task.id) {
                result.append(live)
            }
        }
        return result
    }

    /// `kind == "revision"` tasks for parentID with status `"done"`. O(1)
    /// per card; see `inReviewRevisions(forParentTaskID:)`.
    func doneRevisions(forParentTaskID parentID: String) -> [WorkTask] {
        if cachedDoneRevisionsByParentID == nil { rebuildRevisionCache() }
        return cachedDoneRevisionsByParentID?[parentID] ?? []
    }

    /// `kind == "revision"` tasks for parentID regardless of status. Used
    /// only by the transcript viewer's one-shot chain lookup (not a
    /// per-render hot path), so it keeps the direct scan rather than
    /// growing the cache to cover the chore/product-task buckets too.
    func allRevisions(forParentTaskID parentID: String) -> [WorkTask] {
        revisions(forParentTaskID: parentID, status: nil, includeChoresAndProductTasks: true)
    }

    /// Every task/chore id belonging to the same revision chain as `task`:
    /// its chain root (walking up `parentTaskId` through any number of
    /// revision-of-a-revision hops) plus every revision descended from that
    /// root, transitively. Used by the board search's short-id lookup
    /// (issue: filtering by a short id hid the very revision that put the
    /// parent "in revision") so a chain member's short id surfaces the
    /// whole chain rather than just the one literal row it names.
    ///
    /// Membership is derived strictly from the engine's `parent_task_id` /
    /// `kind == "revision"` graph via `task(withID:)` and
    /// `allRevisions(forParentTaskID:)` — never from title, PR URL, or
    /// description text.
    func chainMemberIDs(containing task: WorkTask) -> Set<String> {
        var root = task
        while root.kind == "revision",
              let parentID = root.parentTaskId,
              let parent = self.task(withID: parentID) {
            root = parent
        }

        var ids: Set<String> = [root.id]
        var frontier: [WorkTask] = [root]
        while !frontier.isEmpty {
            var next: [WorkTask] = []
            for node in frontier {
                for child in allRevisions(forParentTaskID: node.id) where ids.insert(child.id).inserted {
                    next.append(child)
                }
            }
            frontier = next
        }
        return ids
    }

    // Shared impl: project-task-parented revisions live under their project; chore-
    // parented ones live in the product-level bucket (issue #789). Pass
    // includeChoresAndProductTasks=true to also search choresByProductID and
    // productLevelTasksByProductID (needed for allRevisions).
    private func revisions(
        forParentTaskID parentID: String,
        status: String?,
        includeChoresAndProductTasks: Bool
    ) -> [WorkTask] {
        let matches: (WorkTask) -> Bool = { task in
            task.kind == "revision"
                && task.parentTaskId == parentID
                && (status == nil || task.status == status)
        }
        var result: [WorkTask] = []
        for tasks in tasksByProjectID.values {
            result.append(contentsOf: tasks.filter(matches))
        }
        if includeChoresAndProductTasks {
            for chores in choresByProductID.values {
                result.append(contentsOf: chores.filter(matches))
            }
        }
        for revisions in productLevelRevisionsByProductID.values {
            result.append(contentsOf: revisions.filter(matches))
        }
        if includeChoresAndProductTasks {
            for tasks in productLevelTasksByProductID.values {
                result.append(contentsOf: tasks.filter(matches))
            }
        }
        return result.sorted { ($0.revisionSeq ?? 0) < ($1.revisionSeq ?? 0) }
    }

    /// True when an incremental task update must drop the revision rollup
    /// caches (`cachedInReviewRevisionsByParentID` /
    /// `cachedDoneRevisionsByParentID`). Rollups store full `WorkTask`
    /// snapshots, so any field change on a revision row (name, PR URL,
    /// status, parent, seq, …) — or a kind flip into/out of revision —
    /// must invalidate them. Non-revision same-bucket edits leave the
    /// caches intact. Used by keyed invalidation in
    /// `applyIncrementalTaskUpdate` (design entry 8).
    func taskUpdateAffectsRevisionCache(previous: WorkTask?, updated: WorkTask) -> Bool {
        let wasRevision = previous?.kind == "revision"
        let isRevision = updated.kind == "revision"
        return wasRevision || isRevision
    }

    /// Groups every project- and product-level revision task by parent id
    /// using engine folding membership, separating completed rows from review rows
    /// in one O(total revisions) pass. Populates
    /// `cachedInReviewRevisionsByParentID` / `cachedDoneRevisionsByParentID`.
    /// Mirrors `rebuildPrereqCache` in ChatViewModel+Dependencies.swift —
    /// same buckets as the `revisions(...)` scan above with
    /// `includeChoresAndProductTasks: false` (chores/product-level tasks
    /// aren't revision parents, so they're excluded here too).
    private func rebuildRevisionCache() {
        var inReview: [String: [WorkTask]] = [:]
        var done: [String: [WorkTask]] = [:]
        func collect(_ tasks: [WorkTask]) {
            for task in tasks {
                guard task.isFoldedRevision, let parentID = task.parentTaskId else { continue }
                if task.status == "done" {
                    done[parentID, default: []].append(task)
                } else {
                    inReview[parentID, default: []].append(task)
                }
            }
        }
        for tasks in tasksByProjectID.values { collect(tasks) }
        for revisions in productLevelRevisionsByProductID.values { collect(revisions) }
        for key in inReview.keys {
            inReview[key]?.sort { ($0.revisionSeq ?? 0) < ($1.revisionSeq ?? 0) }
        }
        for key in done.keys {
            done[key]?.sort { ($0.revisionSeq ?? 0) < ($1.revisionSeq ?? 0) }
        }
        cachedInReviewRevisionsByParentID = inReview
        cachedDoneRevisionsByParentID = done
    }

    // MARK: Project / chore counts

    func projectName(for projectID: String?) -> String? {
        guard let projectID else { return nil }
        return project(withID: projectID)?.name
    }

    /// Project-badge text for a kanban card, or `nil` when the badge
    /// should be suppressed. Chores never have one; when the board is
    /// grouped by project the lane header already names the project,
    /// so the per-card badge would just duplicate the column header.
    func cardProjectBadge(for task: WorkTask) -> String? {
        if task.isChore { return nil }
        if workBoardGrouping == .project { return nil }
        return projectName(for: task.projectID)
    }

    /// Count of `todo` tasks for `projectID`. A `todo` task has no
    /// unsatisfied dependency gating it — if it did, the engine would
    /// have set `status = "blocked"`. These are tasks ready to dispatch.
    func unblockedTaskCount(forProjectID projectID: String) -> Int {
        sidebarCounts.projects[projectID, default: .init()].unblocked
    }

    /// Count of dependency-blocked tasks for `projectID`. The engine
    /// sets `blocked_reason = "dependency"` when a task is gated by at
    /// least one unsatisfied prerequisite edge.
    func blockedTaskCount(forProjectID projectID: String) -> Int {
        sidebarCounts.projects[projectID, default: .init()].blocked
    }

    var unblockedChoreCount: Int {
        sidebarCounts.products[currentSelectedProductID ?? "", default: .init()].unblocked
    }

    var blockedChoreCount: Int {
        sidebarCounts.products[currentSelectedProductID ?? "", default: .init()].blocked
    }

    // MARK: Repo chip / recent repos

    /// Repo-chip mode for the kanban under the currently selected
    /// product. Drives both the product-header chip (single-repo) and
    /// the per-card chip (multi-repo) per design Q7. Computed off the
    /// *visible* work items so a project filter that hides the
    /// overriding card collapses the board back to single-repo
    /// presentation, matching the rule "every visible card resolves
    /// to the same URL".
    var workBoardRepoMode: WorkBoardRepoMode {
        if let cached = cachedWorkBoardRepoMode {
            return cached
        }
        let computed: WorkBoardRepoMode
        if let product = selectedProduct {
            computed = WorkBoardRepoMode.compute(
                productRepoURL: product.repoRemoteURL,
                cards: visibleWorkItems
            )
        } else {
            computed = .none
        }
        cachedWorkBoardRepoMode = computed
        return computed
    }

    /// Distinct repo URLs known under a product, ordered by recency
    /// of the work item they last appeared on. Drives both the Repo:
    /// row's `Change…` picker (per Follow-up chore #12) and the
    /// work-item create form's recent-repos picker (chore #10) so the
    /// two affordances agree on what counts as "recent". The product
    /// default is always first when set; the rest sort by the work
    /// item's `updatedAt` descending so the most-recently-edited
    /// repo bubbles up.
    ///
    /// Pure derivation over the in-memory snapshot — no RPC. Empty
    /// list is a legal answer (a brand-new product with no overrides
    /// and no default).
    func recentRepoURLs(forProduct productID: String) -> [String] {
        var seen = Set<String>()
        var ordered: [String] = []

        func push(_ value: String?) {
            guard let trimmed = nonEmptyTrim(value) else { return }
            if seen.insert(trimmed).inserted {
                ordered.append(trimmed)
            }
        }

        if let product = product(withID: productID) {
            push(product.repoRemoteURL)
        }

        var taskRows: [WorkTask] = []
        for project in projectsByProductID[productID] ?? [] {
            taskRows.append(contentsOf: tasksByProjectID[project.id] ?? [])
        }
        taskRows.append(contentsOf: choresByProductID[productID] ?? [])
        taskRows.append(contentsOf: productLevelTasksByProductID[productID] ?? [])
        let byRecency = taskRows.sorted { lhs, rhs in
            lhs.updatedAt > rhs.updatedAt
        }
        for task in byRecency {
            push(task.repoRemoteURL)
        }
        for url in repositoryHistoryByProductID[productID] ?? [] {
            push(url)
        }

        return ordered
    }

    /// Set or clear the per-work-item repo override. `url == nil` (or
    /// an empty/whitespace-only string) routes to the engine as
    /// `repo_remote_url = ""`, which is the patch shape that clears
    /// the column and falls back to product inheritance. No-ops when
    /// the new value equals the current one.
    func setRepoOverride(for taskID: String, to url: String?) {
        guard let task = task(withID: taskID) else { return }
        let trimmed = nonEmptyTrim(url) ?? ""
        let current = nonEmptyTrim(task.repoRemoteURL) ?? ""
        guard trimmed != current else { return }
        engine.sendUpdateWorkItem(id: task.id, patch: ["repo_remote_url": trimmed])
    }

    /// Repo-row presentation for the work-item detail popover. Wraps
    /// `RepoOverridePresentation.resolve` against the cached product
    /// row so the view stays a thin reflection of a value type.
    /// Returns `nil` only when the work item itself isn't loaded.
    func repoOverridePresentation(for task: WorkTask) -> RepoOverridePresentation {
        RepoOverridePresentation.resolve(
            task: task,
            product: product(withID: task.productID)
        )
    }

    private func nonEmptyTrim(_ value: String?) -> String? {
        guard let value else { return nil }
        let trimmed = value.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? nil : trimmed
    }

    /// Per-card chip presentation, returning `nil` whenever the chip
    /// should not render: the board is in single-repo mode (chip
    /// already lives on the product header), or the card has no
    /// resolvable URL. Read by `WorkBoardCardView` to decide whether
    /// to draw the chip in the card header.
    func repoChip(for task: WorkTask) -> RepoChipPresentation? {
        switch workBoardRepoMode {
        case .singleRepo, .none:
            return nil
        case .multiRepo:
            let product = product(withID: task.productID)
            return RepoChipPresentation.forCard(
                task: task,
                productRepoURL: product?.repoRemoteURL
            )
        }
    }

    // MARK: Effective board column / active attempts

    /// The column that `task` renders into, overriding `task.boardColumn`
    /// only for an in-flight optimistic drag. Doing is reserved for rows
    /// whose OWN primary execution is active — a parent task blocked on a
    /// review-phase reason (`merge_conflict`, `ci_failure`,
    /// `ci_failure_exhausted`, `review_feedback`) stays in Review for the
    /// full revision lifecycle, whether the active worker is an operator-
    /// filed revision, an auto CI-fix, or an auto conflict-resolution
    /// attempt. That activity surfaces via `hasInProgressRevision` (the "in
    /// revision" badge) and the reason badge, not via column movement — see
    /// `activeConflictResolution(for:)` / `activeCiRemediation(for:)` for the
    /// badge-facing lookups.
    func effectiveBoardColumn(for task: WorkTask) -> WorkBoardColumnKey {
        // Optimistic override wins while a drag is in-flight.
        if let override = optimisticColumnByTaskID[task.id] {
            return override
        }
        return task.boardColumn
    }

    /// Effective board column based solely on real engine state, ignoring any
    /// in-flight optimistic override. Used during work-tree reconciliation to
    /// compare actual task state against the optimistic position.
    func realEffectiveBoardColumn(for task: WorkTask) -> WorkBoardColumnKey {
        task.boardColumn
    }

    /// The active conflict resolution for `taskID`, if any. A resolution
    /// is "active" when its status is `pending` or `running`. Returns
    /// `nil` when no such attempt exists.
    func activeConflictResolution(for taskID: String) -> EngineAttemptListEntry? {
        conflictResolutions.first {
            $0.workItemID == taskID && ($0.status == "pending" || $0.status == "running")
        }
    }

    /// The active CI remediation for `taskID`, if any. A remediation is
    /// "active" when its status is `pending` or `running`. Returns `nil`
    /// when no such attempt exists. Parallel to [[activeConflictResolution(for:)]].
    func activeCiRemediation(for taskID: String) -> EngineAttemptListEntry? {
        ciRemediations.first {
            $0.workItemID == taskID && ($0.status == "pending" || $0.status == "running")
        }
    }

    /// Shared attached-worker resolution for both Kanban cards and Navigator
    /// status surfaces so worker/reviewer/revision icons always agree.
    func attachedWorkersForStatus(
        for task: WorkTask,
        column: WorkBoardColumnKey
    ) -> (live: WorkerLiveState?, attached: [WorkerLiveState], check: LiveWorkerStateStore.CheckState?) {
        guard !liveWorkerStates.byRunID.isEmpty else { return (nil, [], nil) }
        let live = (column == .doing || column == .review) ? workerLiveState(forTaskID: task.id) : nil
        let reviewers = (column == .doing || column == .review)
            ? WorkBoardSectionItemsView.reviewWorkers(for: task, index: presentationUpdates.reviewersByPR)
            : []
        let revisionWorkers = (column == .doing || column == .review)
            ? attachedRevisionLiveStates(forParentTaskID: task.id)
            : []
        let attached = WorkCardAttachedWorkers.merge(
            liveState: live, reviewers: reviewers, revisionWorkers: revisionWorkers
        )
        return (live, attached, workCardWorkerCheck(liveState: live, attachedWorkers: attached))
    }

    /// Status-relevant card inputs shared by `workCardSnapshot` and
    /// `workCardStatuses`, so the kanban card and Navigator surfaces cannot
    /// drift apart.
    struct WorkCardStatusInputs {
        let runtime: WorkTaskRuntime?
        let inReviewRevisions: [WorkCardRevisionRollup]
        let showsCIAutoFixedBadge: Bool
        let ciFailureBadge: CiFailureBadge?
        let ciRepairStatus: String?
    }

    func workCardStatusInputs(for task: WorkTask, column: WorkBoardColumnKey) -> WorkCardStatusInputs {
        let runtime = (column == .doing || column == .review || task.status == "blocked")
            ? taskRuntime(for: task.id) : nil
        // Engine-folded revisions render inline wherever their parent's card lands,
        // including review-phase blocks that have no standalone card.
        let revisions = (inReviewRevisions(forParentTaskID: task.id) + doneRevisions(forParentTaskID: task.id))
            .sorted { ($0.revisionSeq ?? 0) < ($1.revisionSeq ?? 0) }
            .map { revision in
                WorkCardRevisionRollup(
                    revision: revision,
                    runtime: taskRuntime(for: revision.id),
                    liveState: workerLiveState(forTaskID: revision.id)
                )
            }
        return WorkCardStatusInputs(
            runtime: runtime,
            inReviewRevisions: revisions,
            showsCIAutoFixedBadge: showsCIAutoFixedBadge(forPR: task.prURL),
            ciFailureBadge: ciFailureBadge(forPR: task.prURL),
            ciRepairStatus: Self.effectiveCiRepairStatus(for: task, in: ciRemediations)
        )
    }

    /// Worker check state for the card's attention target.
    func workCardWorkerCheck(
        liveState: WorkerLiveState?, attachedWorkers: [WorkerLiveState]
    ) -> LiveWorkerStateStore.CheckState? {
        (attachedWorkers.first(where: \.needsAttention) ?? attachedWorkers.first ?? liveState)
            .flatMap { liveWorkerStates.checksByRunID[$0.runId] }
    }

    /// Build the five kanban card status entries for `task` using the same
    /// inputs `workCardSnapshot` feeds into `WorkCardStatus.build`.
    func workCardStatuses(
        for task: WorkTask,
        column: WorkBoardColumnKey? = nil,
        liveState: WorkerLiveState? = nil,
        attachedWorkers: [WorkerLiveState]? = nil,
        workerCheck: LiveWorkerStateStore.CheckState? = nil
    ) -> [WorkCardStatus] {
        let effectiveColumn = column ?? task.boardColumn
        let resolvedWorkers: (live: WorkerLiveState?, attached: [WorkerLiveState], check: LiveWorkerStateStore.CheckState?)
        if let attachedWorkers {
            let check = workerCheck ?? workCardWorkerCheck(liveState: liveState, attachedWorkers: attachedWorkers)
            resolvedWorkers = (liveState, attachedWorkers, check)
        } else {
            resolvedWorkers = attachedWorkersForStatus(for: task, column: effectiveColumn)
        }
        let inputs = workCardStatusInputs(for: task, column: effectiveColumn)
        let context = WorkCardSnapshotContext(
            column: effectiveColumn,
            runtime: inputs.runtime,
            liveState: resolvedWorkers.live,
            attachedWorkers: resolvedWorkers.attached,
            workerCheck: resolvedWorkers.check,
            showsCIAutoFixedBadge: inputs.showsCIAutoFixedBadge,
            ciFailureBadge: inputs.ciFailureBadge,
            ciRepairStatus: inputs.ciRepairStatus,
            inReviewRevisions: inputs.inReviewRevisions
        )
        return WorkCardStatus.build(task: task, context: context)
    }

    // MARK: - Work card snapshot (observation-detach / design entry 6)

    /// Build the equatable [[WorkCardSnapshot]] for a board card.
    ///
    /// Called by each card's `WorkCardRenderState`, so neither the column nor
    /// the card view observes `ChatViewModel` / `LiveWorkerStateStore` —
    /// the card re-renders only when its own render value changes.
    ///
    /// INVARIANT: every input read while building a snapshot must be
    /// covered by `WorkPresentationUpdates`' `observe(model.$...)` list (or
    /// `invalidateWorkCache`), or cards go stale. Add new card-feeding
    /// `@Published` state there, and to the guard test.
    ///
    /// `liveState` is resolved per card via `workerLiveState(forTaskID:)`.
    /// `attachedWorkers` is the unified worker list for the icon and popover
    /// (row execution, revision workers, review-batch members). `now` is
    /// injectable for tests of time-relative live-status phrasing.
    func workCardSnapshot(
        for task: WorkTask,
        column: WorkBoardColumnKey,
        isSelected: Bool,
        isFrontierHighlighted: Bool,
        boardStyle: KanbanBoardStyle,
        liveState: WorkerLiveState?,
        attachedWorkers: [WorkerLiveState] = [],
        now: Date = Date()
    ) -> WorkCardSnapshot {
        UIUpdateCounters.shared.recordCardSnapshotBuild()
        let statusInputs = workCardStatusInputs(for: task, column: column)
        let runtime = statusInputs.runtime
        let liveStatus = WorkCardLiveStatus.resolveDetail(
            task: task,
            column: column,
            runtime: runtime,
            liveState: liveState,
            isNextUp: queuedDispatchByID[task.id]?.nextUp ?? false,
            ciRepairStatus: statusInputs.ciRepairStatus,
            now: now
        )

        let cachedGating = gatingPrereqsByTaskID[task.id] ?? []
        let blockedBy: String? = {
            if task.status == "blocked" {
                let names = cachedGating.filter { $0.kind != .unknown }.map(\.title)
                return names.isEmpty ? nil : names.joined(separator: ", ")
            }
            if task.blockedReason == "dependency" {
                let rows = dependencyPrereqsByTaskID[task.id] ?? []
                guard !rows.isEmpty else { return nil }
                return rows.map(\.title).joined(separator: ", ")
            }
            if task.humanDriven, !["done", "archived"].contains(task.status) {
                let names = cachedGating.filter { $0.kind != .unknown }.map(\.title)
                return names.isEmpty ? nil : names.joined(separator: ", ")
            }
            return nil
        }()
        let isAutoBlocked = task.status == "blocked"
            && task.lastStatusActor == "engine"
            && !cachedGating.isEmpty

        // Design / design-postmortem cards still prefer a presentable
        // project-level design-doc pointer (a separate concept). Every
        // other kind — and a design whose project has no pointer —
        // falls through to the per-task `docLinkState`.
        let docPresentation = workItemDocPresentation(for: task)

        let parentShortID: Int? = task.kind == "revision"
            ? task.parentTaskId.flatMap { workTask(withID: $0)?.shortID }
            : nil

        let showsTerminalButton: Bool = {
            if (column == .review || column == .done),
               let prURL = task.prURL, !prURL.isEmpty {
                return true
            }
            return liveState != nil
        }()
        // `column` is the effective board column (optimistic drag override
        // included). `isMergeWhenReadyEligible` reads the raw
        // `task.boardColumn`, which still reports `.review` until the engine
        // confirms a move, so a card dragged out of Review would keep a live
        // Merge When Ready button without this extra gate.
        let showsMergeWhenReady = column == .review && task.isMergeWhenReadyEligible
        let terminalTooltip = (column == .review || column == .done)
            ? "Open terminal on PR branch"
            : "Open terminal in workspace"
        let deferredScopeItems = deferredScopeAttentions(forWorkItemID: task.id)

        let origin = (task.originPrNumber != nil && task.originTaskShortId != nil)
            ? originTask(for: task)
            : nil

        return WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(
                column: column,
                reviewGuideRequestInFlight: retryingReviewGuideRootTaskIDs.contains(task.id),
                reviewGuideRequestError: reviewGuideRequestErrors[task.id],
                automationBadge: automationProvenance(for: task),
                projectName: cardProjectBadge(for: task),
                productRepoURL: nonEmptyTrim(product(withID: task.productID)?.repoRemoteURL),
                originRepoRemoteURL: origin?.repoRemoteURL,
                originPRURL: origin?.prURL,
                isSelected: isSelected,
                runtime: runtime,
                liveState: liveState,
                attachedWorkers: attachedWorkers,
                workerCheck: workCardWorkerCheck(liveState: liveState, attachedWorkers: attachedWorkers),
                prCheck: liveWorkerStates.prChecksByTaskID[task.id],
                dispatchWaitBlocker: WorkCardLiveStatus.isQueued(task: task, runtime: runtime)
                    && WorkCardLiveStatus.isPendingExecution(runtime)
                    ? runtime?.dispatchWaitBlocker : nil,
                dispatchFailures: WorkCardLiveStatus.isQueued(task: task, runtime: runtime)
                    && WorkCardLiveStatus.isPendingExecution(runtime)
                    ? (runtime?.dispatchFailures ?? []) : [],
                liveStatus: liveStatus?.text,
                liveStatusTimestamp: liveStatus?.timestamp,
                blockedBy: blockedBy,
                isAutoBlocked: isAutoBlocked,
                gatingPrereqs: cachedGating,
                repoChip: repoChip(for: task),
                showsCIAutoFixedBadge: statusInputs.showsCIAutoFixedBadge,
                ciFailureBadge: statusInputs.ciFailureBadge,
                ciRepairStatus: statusInputs.ciRepairStatus,
                isFrontierHighlighted: isFrontierHighlighted,
                designDocPresentation: docPresentation,
                externalRefLink: ExternalRefLinkPresentation.forTask(task),
                ambiguousRepoNames: ambiguousVisibleRepoNames,
                inReviewRevisions: statusInputs.inReviewRevisions,
                parentShortID: parentShortID,
                deferredScopeItems: deferredScopeItems,
                deferredScopeActionInFlightIDs: deferredScopeActionInFlightIDs,
                parked: parkedChipPresentation(for: task, now: now),
                operatorAnswerInFlight: operatorAnswerInFlightByTaskID[task.id] != nil,
                operatorAnswerError: operatorAnswerError(for: task),
                aiReviewStartInFlight: aiReviewStartInFlightByTaskID[task.id] != nil,
                aiReviewStartError: aiReviewStartErrorByTaskID[task.id],
                aiReviewStartQueued: aiReviewStartQueuedTaskIDs.contains(task.id),
                showsTerminalButton: showsTerminalButton,
                terminalTooltip: terminalTooltip,
                showsMergeWhenReady: showsMergeWhenReady,
                boardStyle: boardStyle
            )
        )
    }

    static func effectiveCiRepairStatus(for task: WorkTask, in remediations: [EngineAttemptListEntry]) -> String? {
        guard let prURL = task.prURL ?? task.revisionParentPrUrl,
              let latest = remediations.first(where: { $0.prURL == prURL }) else {
            return nil
        }
        if latest.extra["repair_stopped"] == "true" {
            return latest.status
        }
        return nil
    }
}
