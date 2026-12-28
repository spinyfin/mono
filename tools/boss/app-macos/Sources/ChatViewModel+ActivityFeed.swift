import Foundation

extension EngineClient {
    func sendGetActivityFeed(key: ActivityFeedRequestKey, cursor: ActivityFeedCursor?, limit: Int) -> String? {
        sendLine(key.wire(limit: limit, cursor: cursor), queueIfDisconnected: false, reportIfDisconnected: false)
    }
}

/// The Activity window's client side: send the filters, hold the page, and keep
/// new events from moving rows the person is reading. No selection, grouping or
/// wording happens here.
extension ChatViewModel {
    var activityFeedRequestKey: ActivityFeedRequestKey {
        activityFeed.filters.requestKey(selectedProductID: currentSelectedProductID)
    }

    /// The window appeared: load for the current filters, or catch up.
    func activityFeedAppeared() {
        activityFeedVisible = true
        refreshWorkSubscriptions(refreshRemediation: false)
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
        refreshWorkSubscriptions(refreshRemediation: false)
    }

    func setActivityFeedFilters(_ filters: ActivityFeedFilters) {
        guard filters != activityFeed.filters else { return }
        let scopeChanged = filters.scope != activityFeed.filters.scope
        activityFeed.filters = filters
        if scopeChanged {
            refreshWorkSubscriptions(refreshRemediation: false)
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

    /// Re-read the newest page. Anything new waits behind "Show new events".
    func refreshActivityFeedNow() {
        guard isConnected, !activityFeed.loading, activityFeed.hasLoaded, let key = activityFeed.key else { return }
        requestActivityFeed(purpose: .refresh, key: key, cursor: nil)
    }

    func retryActivityFeed() {
        activityFeed.error = nil
        if activityFeed.hasLoaded { refreshActivityFeedNow() } else { reloadActivityFeed() }
    }

    func showWaitingActivity() {
        activityFeed.showWaiting()
    }

    func jumpToLatestActivity() {
        reloadActivityFeed()
    }

    private func requestActivityFeed(purpose: ActivityFeedPurpose, key: ActivityFeedRequestKey, cursor: ActivityFeedCursor?) {
        let requestID = isConnected
            ? engine.sendGetActivityFeed(key: key, cursor: cursor, limit: ActivityFeedState.pageSize)
            : nil
        guard let generation = activityFeed.begin(requestID: requestID, purpose: purpose, key: key) else { return }
        Task { @MainActor [weak self] in
            try? await Task.sleep(for: .seconds(45))
            _ = self?.activityFeed.failOnTimeout(generation: generation)
        }
    }

    func receiveActivityFeed(_ page: ActivityFeedPage, requestId: String?) {
        guard activityFeed.receive(page, requestID: requestId) else { return }
        if activityFeedVisible, activityFeed.needsOlderPageToFill {
            loadOlderActivity()
        }
    }

    func receiveActivityFeedError(message: String, requestId: String?) -> Bool {
        activityFeed.fail(message: message, requestID: requestId)
    }

    func disconnectActivityFeed() {
        _ = activityFeed.failOnDisconnect()
    }

    /// Bound the per-product update signal to one automatic refresh per ten
    /// seconds, as the item history does, keeping a trailing refresh so the last
    /// update in a burst is not lost.
    func refreshActivityFeed(productID: String, delay: Duration = .seconds(10)) {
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
