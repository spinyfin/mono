import Foundation

extension EngineClient {
    func sendGetActivityFeed(key: ActivityFeedRequestKey, cursor: ActivityFeedCursor?, limit: Int) -> String? {
        sendLine(key.wire(limit: limit, cursor: cursor), queueIfDisconnected: false, reportIfDisconnected: false)
    }
}

/// The Activity window's client side: send the filters, hold the page, and
/// insert new events as update signals arrive. When the person has scrolled,
/// rows they are reading stay put. No selection, grouping or wording happens
/// here.
extension ChatViewModel {
    var activityFeedRequestKey: ActivityFeedRequestKey {
        activityFeed.filters.requestKey(selectedProductID: currentSelectedProductID)
    }

    /// The window appeared: load for the current filters, or catch up.
    func activityFeedAppeared() {
        activityFeedVisible = true
        refreshWorkSubscriptions()
        if activityFeed.key != activityFeedRequestKey || !activityFeed.hasLoaded {
            reloadActivityFeed()
        } else {
            refreshActivityFeedNow()
        }
    }

    func activityFeedDisappeared() {
        activityFeedVisible = false
        activityFeedRefreshTask?.cancel()
        activityFeedRefreshTask = nil
        activityFeedCatchUpPending = false
        activityFeed.resetVisibleFollow()
        refreshWorkSubscriptions(refreshRemediation: false)
    }

    func setActivityFeedFilters(_ filters: ActivityFeedFilters) {
        guard filters != activityFeed.filters else { return }
        let scopeChanged = filters.scope != activityFeed.filters.scope
        activityFeed.filters = filters
        if scopeChanged {
            refreshWorkSubscriptions()
        }
        reloadActivityFeed()
    }

    /// The selected product changed while the window follows it.
    func activityFeedSelectionChanged() {
        guard activityFeedVisible, activityFeed.filters.scope == .selectedProduct,
              activityFeed.key != activityFeedRequestKey else { return }
        reloadActivityFeed()
    }

    /// First page for the current filters; replaces what is shown.
    func reloadActivityFeed() {
        requestActivityFeed(purpose: .reload, key: activityFeedRequestKey, cursor: nil)
    }

    func loadOlderActivity() {
        guard isConnected, activityFeed.canLoadOlder, let key = activityFeed.key,
              let cursor = activityFeed.nextCursor else { return }
        requestActivityFeed(purpose: .older, key: key, cursor: cursor)
    }

    func retryOlderActivity() {
        activityFeed.olderError = nil
        loadOlderActivity()
    }

    /// Re-read the newest page and insert anything new.
    func refreshActivityFeedNow() {
        guard isConnected, activityFeed.hasLoaded, let key = activityFeed.key else { return }
        if activityFeed.loading {
            activityFeedCatchUpPending = true
            return
        }
        requestActivityFeed(purpose: .refresh, key: key, cursor: nil)
    }

    func retryActivityFeed() {
        activityFeed.error = nil
        if activityFeed.hasLoaded { refreshActivityFeedNow() } else { reloadActivityFeed() }
    }

    func jumpToNewActivity() {
        activityFeed.jumpToNewHead()
    }

    func jumpToLatestActivity() {
        reloadActivityFeed()
    }

    /// Catch up after the Mac wakes. No work while the window is closed.
    func catchUpActivityFeedFromWake() {
        guard activityFeedVisible, isConnected else { return }
        if activityFeed.hasLoaded {
            refreshActivityFeedNow()
        } else {
            reloadActivityFeed()
        }
    }

    private func requestActivityFeed(purpose: ActivityFeedPurpose, key: ActivityFeedRequestKey, cursor: ActivityFeedCursor?) {
        let requestID = isConnected
            ? engine.sendGetActivityFeed(key: key, cursor: cursor, limit: ActivityFeedState.pageSize)
            : nil
        guard let generation = activityFeed.begin(requestID: requestID, purpose: purpose, key: key) else { return }
        Task { @MainActor [weak self] in
            try? await Task.sleep(for: .seconds(45))
            self?.activityFeedTimedOut(generation: generation)
        }
    }

    func receiveActivityFeed(_ page: ActivityFeedPage, requestId: String?) {
        guard activityFeed.receive(page, requestID: requestId) else { return }
        continueActivityFeedAfterReply()
    }

    func receiveActivityFeedError(message: String, requestId: String?) -> Bool {
        let accepted = activityFeed.fail(message: message, requestID: requestId)
        if accepted { continueActivityFeedAfterReply() }
        return accepted
    }

    func activityFeedTimedOut(generation: UInt64) {
        guard activityFeed.failOnTimeout(generation: generation) else { return }
        continueActivityFeedAfterReply()
    }

    func disconnectActivityFeed() {
        if activityFeed.failOnDisconnect() {
            continueActivityFeedAfterReply()
        }
    }

    private func loadBridgeActivity() {
        guard isConnected, activityFeed.needsBridgePage, let key = activityFeed.key,
              let cursor = activityFeed.bridgingPageCursor else { return }
        requestActivityFeed(purpose: .bridge, key: key, cursor: cursor)
    }

    private func continueActivityFeedAfterReply() {
        if activityFeedVisible, activityFeed.needsOlderPageToFill
            || (activityFeedFooterVisible && activityFeed.canLoadOlder)
        {
            loadOlderActivity()
            return
        }
        if activityFeedVisible, activityFeed.needsBridgePage {
            loadBridgeActivity()
            return
        }
        finishPendingActivityCatchUp()
    }

    private func finishPendingActivityCatchUp() {
        guard activityFeedCatchUpPending else { return }
        activityFeedCatchUpPending = false
        guard activityFeedVisible, isConnected, !activityFeed.loading else { return }
        refreshActivityFeedNow()
    }

    /// Bound the per-product update signal to one automatic refresh per ten
    /// seconds, as the item history does, keeping a trailing refresh so the last
    /// update in a burst is not lost.
    func refreshActivityFeed(productID: String, delay: Duration? = nil) {
        let delay = delay ?? activityFeedRefreshDelay
        guard activityFeedVisible, activityFeed.hasLoaded, let key = activityFeed.key,
              productID == Self.unscopedRefetchKey || key.productID == nil || key.productID == productID,
              activityFeedRefreshTask == nil else { return }
        activityFeedRefreshTask = Task { @MainActor [weak self] in
            try? await Task.sleep(for: delay)
            guard !Task.isCancelled, let self else { return }
            self.activityFeedRefreshTask = nil
            guard self.activityFeedVisible else { return }
            if self.activityFeed.loading {
                self.refreshActivityFeed(productID: productID, delay: delay)
            } else {
                self.refreshActivityFeedNow()
            }
        }
    }
}
