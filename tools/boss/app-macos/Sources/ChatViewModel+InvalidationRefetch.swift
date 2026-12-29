import Foundation

/// What one coalesced per-product refetch burst re-reads when its timer fires.
struct RefetchScope: OptionSet, Sendable {
    let rawValue: Int

    /// `get_work_tree`. The snapshot already carries the attention items,
    /// groups and members, and each project's latest planner-run summary, so
    /// none of them has a fetch of its own.
    static let tree = RefetchScope(rawValue: 1 << 0)
    /// `list_deferred_scope_attentions`: the one product-scoped list that is
    /// not part of the tree.
    static let deferredScope = RefetchScope(rawValue: 1 << 1)
    /// `list_executions` for each invalidated item that has an open consumer.
    static let executions = RefetchScope(rawValue: 1 << 2)
    /// The event-triggered `list_engine_attempts` background-work poll.
    static let backgroundWork = RefetchScope(rawValue: 1 << 3)
    /// `get_work_runtime_patch` for the invalidated cards, in place of the
    /// tree. Only a burst with no `.tree` in it sends one; see
    /// `ChatViewModel+RuntimePatch.swift`.
    static let runtimePatch = RefetchScope(rawValue: 1 << 4)

    /// A reorder, delete or planner action: only the board moved.
    static let treeOnly: RefetchScope = [.tree]
    /// A `work_invalidated` push for the product on screen: anything it
    /// could have covered.
    static let invalidation: RefetchScope = [.tree, .deferredScope, .executions, .backgroundWork]
    /// A runtime-class `work_invalidated` push for the product on screen: the
    /// named cards' runtime changed and nothing about the board's shape, so
    /// the board is not re-read. The side lists a structural push also fetches
    /// are left out because no runtime-class writer touches them: the
    /// deferred-scope list changes only when a run ends, which is structural.
    static let runtimeInvalidation: RefetchScope = [.runtimePatch, .executions, .backgroundWork]
    /// A `work_invalidated` push for a product that is not on screen: only
    /// the lazily loaded data that is not tied to the board.
    static let offBoard: RefetchScope = [.executions, .backgroundWork]
}

/// Timing of the coalesced refetch. See [[ChatViewModel.scheduleRefetch]].
struct RefetchCoalescingPolicy: Equatable, Sendable {
    /// Quiet time after the latest trigger before the burst fires.
    var window: Duration
    /// Longest a burst may be postponed, counted from its first trigger, so
    /// a stream of triggers closer together than `window` still refreshes.
    var maxWait: Duration

    static let standard = RefetchCoalescingPolicy(window: .milliseconds(150), maxWait: .seconds(1))
}

/// Where the coalesced refetch timers read the time and how they wait: the
/// one timer per product behind [[ChatViewModel.scheduleRefetch]] and the
/// resync timer in `ChatViewModel+ResyncRefetch.swift`. The app runs them on
/// the continuous clock. A test substitutes a clock it advances by hand, so
/// what it asserts does not depend on when the host fires a timer.
struct RefetchClock: Sendable {
    var now: @Sendable () -> ContinuousClock.Instant
    /// Suspends for the duration, or throws if the task is cancelled first.
    var sleep: @MainActor @Sendable (Duration) async throws -> Void

    static let continuous = RefetchClock(
        now: { ContinuousClock.now },
        sleep: { try await Task.sleep(for: $0) }
    )
}

/// Triggers collected for one product while its timer is pending.
struct PendingRefetchBurst {
    let firstTriggerAt: ContinuousClock.Instant
    var flow: PopulationFlow
    var scope: RefetchScope = []
    /// Union of the item ids the triggers named.
    var itemIDs: Set<String> = []
    /// The triggers could not name what changed (a dropped invalidation), so
    /// every open executions consumer is refetched.
    var includesAllOpenConsumers = false
}

/// Per-product coalescing of everything the app re-reads after the engine
/// says work changed.
///
/// A trigger never sends anything itself: it adds to the product's pending
/// burst and restarts that product's single timer. When the timer fires, the
/// burst sends its whole set once — N triggers inside the window cost one
/// set, and the trailing edge always fires, so the last trigger's state is
/// always re-read. Cold start, product switch and manual refresh are not
/// triggers; they want their data immediately and still send directly.
extension ChatViewModel {
    /// Key of the burst for an invalidation that names no product.
    static let unscopedRefetchKey = "<unscoped>"

    /// Tree-only trigger (reorder, delete, planner action). Joins whichever
    /// burst is already pending for the product.
    func scheduleWorkTreeRefetch(productID: String, flow: PopulationFlow) {
        scheduleRefetch(productID: productID, scope: .treeOnly, flow: flow)
    }

    /// The entry point for any trigger that means "the engine's work state
    /// changed under you": a `work_invalidated` push, or a `resync_required`
    /// that says pushes were dropped (`includesAllOpenConsumers`). Pass the
    /// product the invalidation belongs to, or `nil` when it names none.
    ///
    /// A push classed `.runtime` that names the cards it changed joins the
    /// burst as a patch request. Anything else on the board — a structural
    /// push, a push that names nothing, a dropped one — is a whole-board
    /// read, and one such trigger makes the whole burst one: the burst sends
    /// its union, so a runtime push can never hide a structural one.
    func scheduleInvalidationRefetch(
        productID: String?,
        itemIDs: [String] = [],
        includesAllOpenConsumers: Bool = false,
        invalidationClass: InvalidationClass = .structural
    ) {
        let onBoard = productID != nil && productID == currentSelectedProductID
        let patchable = onBoard && invalidationClass == .runtime && !itemIDs.isEmpty && !includesAllOpenConsumers
        scheduleRefetch(
            productID: productID ?? Self.unscopedRefetchKey,
            scope: patchable ? .runtimeInvalidation : onBoard ? .invalidation : .offBoard,
            flow: .invalidationRefetch,
            itemIDs: itemIDs,
            includesAllOpenConsumers: includesAllOpenConsumers
        )
    }

    /// Add a trigger to `productID`'s pending burst and restart its timer.
    /// The timer waits `window` after this trigger, but never past `maxWait`
    /// after the burst's first one.
    func scheduleRefetch(
        productID: String,
        scope: RefetchScope,
        flow: PopulationFlow,
        itemIDs: [String] = [],
        includesAllOpenConsumers: Bool = false
    ) {
        let clock = refetchClock
        let now = clock.now()
        var burst = pendingRefetchBursts[productID] ?? PendingRefetchBurst(firstTriggerAt: now, flow: flow)
        burst.flow = flow
        burst.scope.formUnion(scope)
        burst.itemIDs.formUnion(itemIDs)
        burst.includesAllOpenConsumers = burst.includesAllOpenConsumers || includesAllOpenConsumers
        pendingRefetchBursts[productID] = burst

        let policy = refetchCoalescingPolicy
        let untilCap = max(Duration.zero, policy.maxWait - burst.firstTriggerAt.duration(to: now))
        let delay = min(policy.window, untilCap)
        pendingWorkTreeRefetchTasks[productID]?.cancel()
        pendingWorkTreeRefetchTasks[productID] = Task { [weak self] in
            try? await clock.sleep(delay)
            guard !Task.isCancelled else { return }
            self?.fireRefetchBurst(productID: productID)
        }
    }

    private func fireRefetchBurst(productID: String) {
        pendingWorkTreeRefetchTasks.removeValue(forKey: productID)
        guard let burst = pendingRefetchBursts.removeValue(forKey: productID) else { return }
        refreshVisibleWorkItemHistory(productID: productID)
        refreshActivityFeed(productID: productID)
        if burst.scope.contains(.tree) {
            engine.sendGetWorkTree(productId: productID, flow: burst.flow)
        } else if burst.scope.contains(.runtimePatch), productID == currentSelectedProductID {
            // The user may have switched products since the trigger; the
            // switch fetched the new product's tree itself.
            requestRuntimePatch(productID: productID, itemIDs: burst.itemIDs)
        }
        // The user may have switched products since the trigger; the switch
        // fetched the new product's list itself.
        if burst.scope.contains(.deferredScope), productID == currentSelectedProductID {
            engine.sendListDeferredScopeAttentions(productId: productID)
        }
        if burst.scope.contains(.executions) {
            let candidates = burst.includesAllOpenConsumers
                ? Set(executionsConsumerTokensByTaskID.keys)
                : burst.itemIDs
            for taskID in candidates.sorted() where hasOpenExecutionsConsumer(taskID: taskID) {
                if hasLiveExecutionsConsumer(taskID: taskID) {
                    executionsStaleTaskIDs.remove(taskID)
                    engine.sendListExecutions(taskId: taskID)
                } else {
                    // Hidden History keeps its prefetch cache; refetch on
                    // the next activation instead of fanning out now.
                    executionsStaleTaskIDs.insert(taskID)
                }
            }
        }
        if burst.scope.contains(.backgroundWork) {
            requestBackgroundWorkRefresh()
        }
    }

    /// Test-only: suspend until every pending burst, and the resync refetch
    /// that feeds one, has fired, so an assertion about what a trigger sent
    /// runs after it was sent. Returns `false` if one was still pending after
    /// `timeout`.
    func waitForRefetchBurstsForTest(timeout: Duration = .seconds(5)) async -> Bool {
        let deadline = ContinuousClock.now + timeout
        func settled() -> Bool { pendingWorkTreeRefetchTasks.isEmpty && pendingResyncRefetchTask == nil }
        while !settled(), ContinuousClock.now < deadline {
            try? await Task.sleep(for: .milliseconds(5))
        }
        return settled()
    }

    // MARK: - Executions consumers

    /// Whether a card popover, transcript viewer, or History tab currently
    /// holds `taskID`'s execution history (including a hidden prefetch).
    func hasOpenExecutionsConsumer(taskID: String) -> Bool {
        executionsConsumerTokensByTaskID[taskID] != nil
    }

    /// Whether any registered consumer for `taskID` is on screen.
    func hasLiveExecutionsConsumer(taskID: String) -> Bool {
        !(executionsLiveConsumerTokensByTaskID[taskID] ?? []).isEmpty
    }

    /// A view that shows `taskID`'s execution history appeared: register it
    /// and load the history. `token` identifies this view instance, so two
    /// views on one task don't evict each other. Pass `live: false` for a
    /// mounted-but-hidden History tab: it still prefetches and shares the
    /// cache, but invalidations wait until the tab is shown.
    func beginExecutionsConsumer(taskID: String, token: UUID, live: Bool = true) {
        executionsConsumerTokensByTaskID[taskID, default: []].insert(token)
        setExecutionsConsumerLive(taskID: taskID, token: token, live: live)
        refreshExecutionsIfNeeded(taskID: taskID, live: live)
    }

    /// Toggle whether `token` is on screen. Becoming live reloads a cache
    /// that went stale (or failed) while History was hidden. Tab switches
    /// with a fresh cache do not refetch.
    func setExecutionsConsumerLive(taskID: String, token: UUID, live: Bool) {
        guard executionsConsumerTokensByTaskID[taskID]?.contains(token) == true else { return }
        let wasLive = hasLiveExecutionsConsumer(taskID: taskID)
        var liveTokens = executionsLiveConsumerTokensByTaskID[taskID] ?? []
        if live {
            liveTokens.insert(token)
            executionsLiveConsumerTokensByTaskID[taskID] = liveTokens
            if !wasLive {
                refreshExecutionsIfNeeded(taskID: taskID, live: true)
            }
        } else {
            liveTokens.remove(token)
            if liveTokens.isEmpty {
                executionsLiveConsumerTokensByTaskID.removeValue(forKey: taskID)
            } else {
                executionsLiveConsumerTokensByTaskID[taskID] = liveTokens
            }
        }
    }

    /// The view registered under `token` went away. The last consumer of a
    /// task takes its cached history with it, which also stops the refetch
    /// that the invalidation burst would otherwise keep sending for it.
    func endExecutionsConsumer(taskID: String, token: UUID) {
        guard var tokens = executionsConsumerTokensByTaskID[taskID], tokens.remove(token) != nil else { return }
        if tokens.isEmpty {
            executionsConsumerTokensByTaskID.removeValue(forKey: taskID)
            executionsLiveConsumerTokensByTaskID.removeValue(forKey: taskID)
            executionsByTaskID[taskID] = nil
            executionsInFlightTaskIDs.remove(taskID)
            executionsLoadFailureByTaskID.removeValue(forKey: taskID)
            executionsStaleTaskIDs.remove(taskID)
        } else {
            executionsConsumerTokensByTaskID[taskID] = tokens
            var liveTokens = executionsLiveConsumerTokensByTaskID[taskID] ?? []
            liveTokens.remove(token)
            if liveTokens.isEmpty {
                executionsLiveConsumerTokensByTaskID.removeValue(forKey: taskID)
            } else {
                executionsLiveConsumerTokensByTaskID[taskID] = liveTokens
            }
        }
    }

    /// Drop in-flight loads and cached rows for registered consumers so a
    /// reconnect cannot leave History spinning or showing pre-disconnect
    /// rows as current.
    func noteExecutionsDisconnected() {
        executionsInFlightTaskIDs.removeAll()
        for taskID in executionsConsumerTokensByTaskID.keys {
            executionsByTaskID[taskID] = nil
            executionsLoadFailureByTaskID.removeValue(forKey: taskID)
            executionsStaleTaskIDs.insert(taskID)
        }
    }

    /// Re-read every still-registered consumer after the socket comes back,
    /// including a hidden History prefetch. Skips a load already in flight
    /// (a Retry that queued while disconnected).
    func reloadRegisteredExecutionsConsumers() {
        for taskID in executionsConsumerTokensByTaskID.keys.sorted()
        where !executionsInFlightTaskIDs.contains(taskID) {
            loadExecutions(taskId: taskID)
        }
    }

    /// Load when there is no cache yet (prefetch / first viewer). Reload a
    /// failed or stale cache only for a live consumer, so tab switches keep
    /// their shared result and hidden invalidations wait for activation.
    func refreshExecutionsIfNeeded(taskID: String, live: Bool) {
        if executionsInFlightTaskIDs.contains(taskID) { return }
        if executionsByTaskID[taskID] == nil {
            loadExecutions(taskId: taskID)
            return
        }
        if live, executionsLoadFailureByTaskID[taskID] != nil || executionsStaleTaskIDs.contains(taskID) {
            loadExecutions(taskId: taskID)
        }
    }
}
