import Foundation

/// Live state, request correlation, and invalidation coalescing for the
/// Gatekeeper Digest titlebar popover and singleton window.
///
/// Mirrors the generation-gated pattern used by `ChatViewModel+BackgroundWork`
/// and `ChatViewModel+TokenUsage`: out-of-order replies are dropped, rapid
/// invalidations coalesce over `refetchCoalescingPolicy.window`, and errors
/// settle onto `gatekeeperDigestError` / `gatekeeperEventErrorsByID` instead of
/// surfacing a generic modal or work-error banner.
extension ChatViewModel {
    static let gatekeeperDigestDefaultLimit = 100
    static let bgCoordinatorUnhealthyHealthKind = "bg_coordinator_unhealthy"

    /// True when the engine's current health report flags the background
    /// coordinator as unhealthy.
    var hasBgCoordinatorHealthIssue: Bool {
        engineHealthIssues.contains { $0.kind == Self.bgCoordinatorUnhealthyHealthKind }
    }

    /// Rolling 24-hour summary across all products, backing the coordinator-pane
    /// titlebar button and its popover header.
    func gatekeeperDigest24hSummary(now: Date = Date()) -> GatekeeperDigestSummary {
        GatekeeperDigestSummary.compute(
            from: gatekeeperDigest.events,
            window: .hours24,
            productID: nil,
            now: now
        )
    }

    /// Whether a `resync_required` recovery should re-read the digest.
    /// True once the session has loaded the digest (normal connected app),
    /// while a load is already in flight, or while the digest window is open.
    var shouldRefreshGatekeeperDigestOnResync: Bool {
        gatekeeperDigestHasLoaded
            || isGatekeeperDigestWindowVisible
            || isGatekeeperDigestLoading
            || !gatekeeperDigest.events.isEmpty
    }

    /// Keep product-filtered window reads separate from the titlebar snapshot.
    func refreshGatekeeperWindow(productID: String?) {
        if gatekeeperWindowProductID != productID {
            gatekeeperWindowDigest = .empty
        }
        gatekeeperWindowProductID = productID
        gatekeeperWindowRequestID = nil
        gatekeeperWindowError = nil
        guard let productID, isConnected else { return }
        guard let id = engine.sendGetGatekeeperDigest(productId: productID, limit: Self.gatekeeperDigestDefaultLimit) else { return }
        gatekeeperWindowRequests.insert(id)
        gatekeeperWindowRequestID = id
    }

    func startGatekeeperDigestPolling() {
        gatekeeperDigestPollTask?.cancel()
        let clock = refetchClock
        gatekeeperDigestPollTask = Task { @MainActor [weak self] in
            while !Task.isCancelled {
                do { try await clock.sleep(.seconds(45)) } catch { return }
                guard let self, !Task.isCancelled, self.isConnected else { return }
                if self.gatekeeperDigestPendingRequestID == nil {
                    self.refreshGatekeeperDigest()
                }
            }
        }
    }

    /// Fetch the latest gatekeeper digest from the engine.
    /// Always reads across all products for the titlebar snapshot.
    func refreshGatekeeperDigest(
        limit: Int = ChatViewModel.gatekeeperDigestDefaultLimit
    ) {
        guard isConnected else { return }
        pendingGatekeeperDigestRefetchTask?.cancel()
        pendingGatekeeperDigestRefetchTask = nil
        gatekeeperDigestBurstStart = nil
        if isGatekeeperDigestWindowVisible, let productID = gatekeeperWindowProductID {
            refreshGatekeeperWindow(productID: productID)
        }
        guard let requestId = engine.sendGetGatekeeperDigest(productId: nil, limit: limit) else {
            return
        }
        gatekeeperDigestRequestGeneration &+= 1
        let generation = gatekeeperDigestRequestGeneration
        gatekeeperDigestPendingRequestID = requestId
        gatekeeperDigestPendingGenerationByRequestID[requestId] = generation
        isGatekeeperDigestLoading = true
        gatekeeperDigestError = nil
    }

    /// Coalesce a burst of work invalidations into a single digest refresh
    /// after `refetchCoalescingPolicy.window` on `refetchClock`.
    func scheduleGatekeeperDigestRefresh() {
        guard isConnected else { return }
        let clock = refetchClock
        let now = clock.now()
        let first = gatekeeperDigestBurstStart ?? now
        gatekeeperDigestBurstStart = first
        let remaining = max(Duration.zero, refetchCoalescingPolicy.maxWait - first.duration(to: now))
        let delay = min(refetchCoalescingPolicy.window, remaining)
        pendingGatekeeperDigestRefetchTask?.cancel()
        pendingGatekeeperDigestRefetchTask = Task { @MainActor [weak self] in
            try? await clock.sleep(delay)
            guard !Task.isCancelled else { return }
            self?.pendingGatekeeperDigestRefetchTask = nil
            self?.refreshGatekeeperDigest()
        }
    }

    /// Fetch full event detail (`GetGatekeeperEvent`) for an expanded row so
    /// the before/after inspector always reflects the engine's latest actions.
    func loadGatekeeperEventDetail(eventId: String) {
        guard isConnected, !eventId.isEmpty else { return }
        if gatekeeperEventLoadingIDs.contains(eventId) { return }
        guard let requestId = engine.sendGetGatekeeperEvent(eventId: eventId) else { return }
        gatekeeperEventPendingByRequestID[requestId] = eventId
        gatekeeperEventLoadingIDs.insert(eventId)
        gatekeeperEventErrorsByID.removeValue(forKey: eventId)
    }

    /// Resolve the best available detail for an event id — preferring any
    /// freshly fetched `GetGatekeeperEvent` detail over the digest snapshot.
    func gatekeeperEventDetail(for detail: GatekeeperEventDetail) -> GatekeeperEventDetail {
        gatekeeperEventDetailsByID[detail.event.id] ?? detail
    }

    /// Apply a `gatekeeper_digest` reply. Drops stale replies that lost a race
    /// to a newer request generation (or were already superseded and pruned).
    func applyGatekeeperDigest(_ digest: GatekeeperDigest, requestId: String?) {
        if let requestId, gatekeeperWindowRequests.remove(requestId) != nil {
            guard requestId == gatekeeperWindowRequestID else { return }
            gatekeeperWindowRequestID = nil
            gatekeeperWindowError = nil
            gatekeeperWindowDigest = digest
            for detail in digest.events {
                gatekeeperEventDetailsByID[detail.event.id] = detail
            }
            return
        }
        if let requestId {
            guard let generation = gatekeeperDigestPendingGenerationByRequestID.removeValue(forKey: requestId) else {
                if gatekeeperDigestPendingRequestID == requestId {
                    gatekeeperDigestPendingRequestID = nil
                    isGatekeeperDigestLoading = false
                }
                return
            }
            if generation < gatekeeperDigestAppliedGeneration {
                if gatekeeperDigestPendingRequestID == requestId {
                    gatekeeperDigestPendingRequestID = nil
                    isGatekeeperDigestLoading = false
                }
                return
            }
            gatekeeperDigestAppliedGeneration = generation
            gatekeeperDigestPendingGenerationByRequestID = gatekeeperDigestPendingGenerationByRequestID.filter {
                $0.value >= generation
            }
            if gatekeeperDigestPendingRequestID == requestId {
                gatekeeperDigestPendingRequestID = nil
                isGatekeeperDigestLoading = false
            }
        } else {
            isGatekeeperDigestLoading = false
        }

        gatekeeperDigestHasLoaded = true
        gatekeeperDigestError = nil
        gatekeeperDigest = digest
        for detail in digest.events {
            gatekeeperEventDetailsByID[detail.event.id] = detail
        }
    }

    /// Apply a `gatekeeper_event` reply, updating both the per-event detail
    /// cache and any matching row inside `gatekeeperDigest`.
    func applyGatekeeperEventDetail(_ detail: GatekeeperEventDetail, requestId: String?) {
        if let requestId {
            gatekeeperEventPendingByRequestID.removeValue(forKey: requestId)
        }
        gatekeeperEventLoadingIDs.remove(detail.event.id)
        gatekeeperEventErrorsByID.removeValue(forKey: detail.event.id)
        gatekeeperEventDetailsByID[detail.event.id] = detail

        if let index = gatekeeperDigest.events.firstIndex(where: { $0.event.id == detail.event.id }) {
            var updated = gatekeeperDigest.events
            updated[index] = detail
            gatekeeperDigest = GatekeeperDigest(
                events: updated,
                notes: gatekeeperDigest.notes,
                ownerPendingCount: gatekeeperDigest.ownerPendingCount
            )
        }
    }

    /// Settle a `work_error`, `error`, or `gatekeeper_rejected` reply matching
    /// an in-flight gatekeeper read. Returns `true` when consumed so callers
    /// do not surface it on the generic `workErrorMessage` banner.
    @discardableResult
    func settleGatekeeperRequestError(message: String, requestId: String?, eventId: String? = nil) -> Bool {
        if let requestId, gatekeeperWindowRequests.remove(requestId) != nil {
            if requestId == gatekeeperWindowRequestID {
                gatekeeperWindowRequestID = nil
                gatekeeperWindowError = message
            }
            return true
        }
        if let requestId, gatekeeperDigestPendingGenerationByRequestID.removeValue(forKey: requestId) != nil {
            if gatekeeperDigestPendingRequestID == requestId {
                gatekeeperDigestPendingRequestID = nil
                isGatekeeperDigestLoading = false
                gatekeeperDigestError = message
            }
            return true
        }
        if let requestId, let pendingEventID = gatekeeperEventPendingByRequestID.removeValue(forKey: requestId) {
            gatekeeperEventLoadingIDs.remove(pendingEventID)
            gatekeeperEventErrorsByID[pendingEventID] = message
            return true
        }
        if let eventId, gatekeeperEventLoadingIDs.remove(eventId) != nil {
            gatekeeperEventErrorsByID[eventId] = message
            return true
        }
        return false
    }

    /// Clear in-flight state on socket disconnect while keeping the last known
    /// digest snapshot until reconnect replaces it.
    func handleGatekeeperDigestDisconnected() {
        gatekeeperDigestPollTask?.cancel()
        gatekeeperDigestPollTask = nil
        gatekeeperDigestBurstStart = nil
        gatekeeperWindowRequests.removeAll()
        gatekeeperWindowRequestID = nil
        pendingGatekeeperDigestRefetchTask?.cancel()
        pendingGatekeeperDigestRefetchTask = nil
        gatekeeperDigestPendingRequestID = nil
        gatekeeperDigestPendingGenerationByRequestID.removeAll()
        isGatekeeperDigestLoading = false
        gatekeeperEventPendingByRequestID.removeAll()
        gatekeeperEventLoadingIDs.removeAll()
    }

    var hasInFlightGatekeeperRequest: Bool {
        gatekeeperWindowRequestID != nil || gatekeeperDigestPendingRequestID != nil || !gatekeeperEventPendingByRequestID.isEmpty
    }

    /// Prefer the engine identity so history and other products do not depend on loaded rows.
    func gatekeeperSubjectLabel(for event: GatekeeperEvent) -> String {
        event.subject?.label ?? gatekeeperWorkItemLabel(workItemID: event.workItemID)
    }

    /// Display label for a work item referenced in a digest row or action
    /// target, joining against loaded tasks/chores when available.
    func gatekeeperWorkItemLabel(workItemID: String) -> String {
        if let item = task(withID: workItemID) {
            if let shortID = item.shortID {
                return "T\(shortID) · \(item.name)"
            }
            return item.name
        }
        if let proj = project(withID: workItemID) {
            if let shortID = proj.shortID {
                return "P\(shortID) · \(proj.name)"
            }
            return proj.name
        }
        return workItemID
    }

    /// Display label for a product referenced in a digest row or filter menu.
    func gatekeeperProductName(productID: String) -> String {
        product(withID: productID)?.name ?? productID
    }
}
