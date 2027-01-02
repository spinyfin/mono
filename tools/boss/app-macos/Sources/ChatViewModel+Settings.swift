import Foundation

/// Engine settings, health, driver-quota, and dispatch-pause actions.
extension ChatViewModel {
    /// Whether the engine currently reports automations paused.
    /// Derived from `engineHealthIssues` — the engine is the source of
    /// truth; the toolbar does not keep a parallel local flag.
    var isAutomationPaused: Bool {
        engineHealthIssues.contains { $0.kind == EngineHealthIssue.automationPausedKind }
    }

    /// Health issues that still render as the chrome banner.
    /// `automation_paused` stays in `engineHealthIssues` (and Settings)
    /// but is not a banner kind.
    var bannerHealthIssues: [EngineHealthIssue] {
        engineHealthIssues.filter { $0.kind != EngineHealthIssue.automationPausedKind }
    }

    /// Ask the engine for the current per-installation settings
    /// snapshot. Called by the Settings window on appear, and on every
    /// (re)connect (see the `.connected` arm of `handle`) so the pane
    /// reflects the engine's file without waiting for Settings to be
    /// opened first.
    func refreshSettings() {
        engine.sendGetSettings()
    }

    /// Ask the engine for the stored off-machine backup configuration.
    func refreshOffsiteBackup() {
        offsiteEdit.refreshID = engine.sendGetOffsiteBackup()
    }

    /// Ask the engine for a fresh engine-health snapshot. Also called
    /// on every reconnect from the `.connected` arm of `handle`; this
    /// wrapper exists so the Settings pane can re-poll on appear
    /// without exposing the private `engine` field.
    func refreshEngineHealth() {
        engine.sendGetEngineHealth()
    }

    /// Ask the engine for the current driver traffic split. Called by the
    /// Settings window on appear so the control reflects the persisted
    /// value rather than whatever it last happened to show.
    func refreshDriverTrafficSplit() {
        engine.sendGetDriverTrafficSplit()
        engine.sendGetCodexSolPercentage()
    }

    /// Ask the engine to change Bedrock's maximum workers. The engine owns the
    /// value; its reply updates `driverEffectiveRouting`.
    func setBedrockMaxWorkers(_ maxWorkers: Int) {
        engine.sendSetBedrockMaxWorkers(maxWorkers)
    }

    /// Ask the engine to change OpenRouter's maximum workers. The engine owns the
    /// value; its reply updates `driverEffectiveRouting`.
    func setOpenRouterMaxWorkers(_ maxWorkers: Int) {
        engine.sendSetOpenRouterMaxWorkers(maxWorkers)
    }

    func setCodexSolPercentage(_ percentage: Int) {
        engine.sendSetCodexSolPercentage(percentage)
    }

    func setBedrockMonthlyBudget(limitUsd: Int) {
        engine.sendSetBedrockMonthlyBudget(limitUsd: max(0, limitUsd))
    }

    /// Ask the engine to change the weekly OpenRouter dollar limit (whole US
    /// dollars; `0` blocks all new OpenRouter launches). Its reply updates
    /// `driverEffectiveRouting`.
    func setOpenRouterWeeklyBudget(limitUsd: Int) {
        engine.sendSetOpenRouterWeeklyBudget(limitUsd: max(0, limitUsd))
    }

    /// Ask the engine for the configured pre-merge reviewer pair and eligible
    /// review drivers.
    func refreshReviewDrivers() {
        engine.sendGetReviewDrivers()
    }

    /// Update one slot of the pre-merge code-review pair, rejecting duplicates
    /// and any driver outside `eligibleReviewDrivers`.
    ///
    /// Settings patches the displayed pair immediately. A matching
    /// `review_drivers_result` confirms it; a `work_error` or a send the
    /// client could not retain restores `confirmedReviewDrivers` so the
    /// same value can be chosen again.
    func setReviewDriver(_ slot: ReviewDrivers.Slot, to driver: String) {
        guard let next = reviewDrivers.setting(slot, to: driver, eligible: eligibleReviewDrivers),
              next != reviewDrivers else {
            return
        }
        reviewDrivers = next
        if let requestId = engine.sendSetReviewDrivers(next) {
            pendingReviewDriversRequestId = requestId
        } else {
            restoreConfirmedReviewDrivers()
            engine.sendGetReviewDrivers()
        }
    }

    /// Roll back a rejected `set_review_drivers` so Settings shows the last
    /// confirmed pair and the same value can be chosen again.
    func settleReviewDriversWorkError(requestId: String?) {
        guard let requestId, pendingReviewDriversRequestId == requestId else { return }
        restoreConfirmedReviewDrivers()
    }

    private func restoreConfirmedReviewDrivers() {
        reviewDrivers = confirmedReviewDrivers
        pendingReviewDriversRequestId = nil
    }

    /// Ask the engine for the per-driver provider quota snapshot. Called on
    /// Settings appear (cached, so usually free) and by the pane's Refresh
    /// button (`refresh: true`).
    ///
    /// Fire-and-forget: the pane renders whatever it already has while this
    /// is in flight, so opening Settings is never delayed by a fetch.
    func refreshDriverQuota(force: Bool = false, driver: String? = nil) {
        isRefreshingDriverQuota = true
        engine.sendGetDriverQuotaUsage(refresh: force, driver: driver)
    }

    /// Move `driver`'s share to `value`, letting the other five absorb the
    /// difference (see `DriverTrafficSplit.adjusting(_:to:)`), and send the
    /// resulting split.
    ///
    /// Local state is patched optimistically here, unlike the settings
    /// controls that let the engine clamp: the engine never repairs a split,
    /// it either stores this exact one or rejects it, and `adjusting` cannot
    /// produce a rejectable split. Patching first keeps the steppers
    /// responsive across a round trip; the echoed
    /// `driver_traffic_split_result` then confirms it. 0% is off for
    /// allocated work.
    func setDriverTrafficShare(_ driver: DriverSlug, to value: Int) {
        let next = driverTrafficSplit.adjusting(driver, to: value)
        guard next != driverTrafficSplit else { return }
        driverTrafficSplit = next
        engine.sendSetDriverTrafficSplit(next)
    }

    var displayedDriverTrafficSplit: DriverTrafficSplit {
        driverTrafficPreviewSplit ?? driverTrafficSplit
    }

    var displayedDriverTrafficLevels: DriverTrafficLevelsStatus {
        driverTrafficPreviewLevels ?? driverTrafficLevels
    }

    /// Apply a hover/focus preview, or clear it when the pointer leaves.
    /// A nil `level` clears only when it matches the current hover so an
    /// earlier radio's exit cannot wipe a newer preview.
    func previewDriverTrafficLevel(_ driver: DriverSlug, _ level: DriverTrafficLevel?) {
        guard !driverTrafficLevelSetInFlight else { return }
        guard let level else {
            clearDriverTrafficLevelPreview(driver: driver, level: nil)
            return
        }
        driverTrafficPreviewHover = (driver, level)
        pendingDriverTrafficPreviewRequestId = engine.sendPreviewDriverTrafficLevel(driver: driver, level: level)
    }

    /// Ignore a leave that is not the current hover. Pass `level` from the
    /// radio that exited; `nil` clears whatever is showing (Settings disappear).
    func clearDriverTrafficLevelPreview(driver: DriverSlug? = nil, level: DriverTrafficLevel? = nil) {
        if let driver, let level, driverTrafficPreviewHover.map({ $0 != driver || $1 != level }) == true {
            return
        }
        driverTrafficPreviewHover = nil
        driverTrafficPreviewSplit = nil
        driverTrafficPreviewLevels = nil
        pendingDriverTrafficPreviewRequestId = nil
    }

    /// Persist one driver's level. The engine converts the full set.
    func setDriverTrafficLevel(_ driver: DriverSlug, to level: DriverTrafficLevel) {
        driverTrafficLevelSetInFlight = true
        clearDriverTrafficLevelPreview()
        if let requestId = engine.sendSetDriverTrafficLevel(driver: driver, level: level) {
            pendingDriverTrafficLevelRequestId = requestId
        } else {
            pendingDriverTrafficLevelRequestId = nil
            driverTrafficLevelSetInFlight = false
        }
    }

    /// A refused `set_driver_traffic_level` (last driver on set to Off) must
    /// clear the in-flight guard so later hover previews still apply.
    func settleDriverTrafficLevelWorkError(message: String, requestId: String?) -> Bool {
        guard let requestId, pendingDriverTrafficLevelRequestId == requestId else { return false }
        pendingDriverTrafficLevelRequestId = nil
        driverTrafficLevelSetInFlight = false
        workErrorMessage = message
        return true
    }

    func applyDriverTrafficSplitResult(
        split: DriverTrafficSplit,
        routing: DriverEffectiveRouting,
        levels: DriverTrafficLevelsStatus,
        requestId: String? = nil
    ) {
        driverTrafficLevelsKnown = true
        driverEffectiveRouting = routing
        if levels.preview {
            guard !driverTrafficLevelSetInFlight,
                  let hover = driverTrafficPreviewHover,
                  requestId == pendingDriverTrafficPreviewRequestId,
                  levels.levels?.level(for: hover.0) == hover.1 else {
                return
            }
            driverTrafficPreviewSplit = split
            driverTrafficPreviewLevels = levels
            return
        }
        driverTrafficLevelSetInFlight = false
        pendingDriverTrafficLevelRequestId = nil
        driverTrafficSplit = split
        driverTrafficLevels = levels
        if let hover = driverTrafficPreviewHover {
            driverTrafficPreviewSplit = nil
            driverTrafficPreviewLevels = nil
            pendingDriverTrafficPreviewRequestId = engine.sendPreviewDriverTrafficLevel(
                driver: hover.0, level: hover.1
            )
        } else {
            driverTrafficPreviewSplit = nil
            driverTrafficPreviewLevels = nil
            pendingDriverTrafficPreviewRequestId = nil
        }
    }

    /// User-initiated resume from the `dispatch_paused` health-banner
    /// issue. Drives the same `SetDispatchPaused { paused: false }`
    /// RPC `bossctl dispatch resume` uses; the engine owns the actual
    /// state change, this is a thin trigger. The engine has no push
    /// event for a health-state change, so this re-polls
    /// `get_engine_health` right behind the resume request (requests
    /// on one socket are processed in order) so the banner clears
    /// without waiting for the next reconnect.
    func resumeDispatch() {
        engine.sendSetDispatchPaused(paused: false)
        engine.sendGetEngineHealth()
    }

    /// User-initiated resume from the `github_traffic_paused` health-banner
    /// issue. Unsets `github_api_traffic` the same way `bossctl github resume`
    /// does, so the button does not leave a stored override. Re-polls
    /// `get_engine_health` so the banner can clear without waiting for
    /// the next reconnect.
    func resumeGitHubTraffic() {
        _ = unsetFeatureFlag(name: "github_api_traffic")
        engine.sendGetEngineHealth()
    }

    /// Toggle the global automation pause. Drives the same
    /// `SetAutomationPaused` RPC `bossctl automation pause` /
    /// `bossctl automation resume` use; the engine owns the state and
    /// broadcasts a fresh health report. Local `engineHealthIssues`
    /// is not flipped here — the next `engine_health_result` is the
    /// source of truth. Pausing supplies a fixed operator reason
    /// because the engine rejects an anonymous pause; no confirmation
    /// dialog, this is a cheap reversible action.
    func toggleAutomationPaused() {
        if isAutomationPaused {
            engine.sendSetAutomationPaused(paused: false)
        } else {
            engine.sendSetAutomationPaused(
                paused: true,
                reason: AutomationPauseControl.toolbarReason
            )
        }
        engine.sendGetEngineHealth()
    }

    /// Toggle one per-installation setting. Optimistically patches the
    /// cached snapshot so the UI feels instantaneous; the engine's
    /// `setting_set` echo reconciles state once the on-disk write
    /// returns.
    func setEngineSetting(key: String, enabled: Bool) {
        if let idx = engineSettings.firstIndex(where: { $0.key == key }) {
            let prior = engineSettings[idx]
            engineSettings[idx] = EngineSetting(
                key: prior.key,
                description: prior.description,
                defaultEnabled: prior.defaultEnabled,
                enabled: enabled
            )
        }
        engine.sendSetSetting(key: key, enabled: enabled)
    }

    func stringSetting(for key: String) -> EngineStringSetting? {
        engineStringSettings.first { $0.key == key }
    }

    /// Persist one per-installation string/selection setting. Deliberately
    /// avoids optimistic mutation so an engine-rejected value never alters
    /// stored UI state; `setting_set` commits accepted values and correlated
    /// `work_error` responses render inline on the control that failed.
    func setEngineStringSetting(key: String, value: String) {
        stringSettingErrors[key] = nil
        guard let requestId = engine.sendSetStringSetting(key: key, value: value) else {
            stringSettingErrors[key] = "Not connected to the engine. Try again after reconnecting."
            return
        }
        pendingStringSettingRequests[requestId] = key
        pendingStringSettingKeys.insert(key)
    }

    func clearStringSettingError(for key: String) {
        stringSettingErrors[key] = nil
    }

    func receiveStringSettingSet(
        key: String,
        value: String,
        coordinators: CoordinatorsConfigSnapshot?,
        requestId: String?
    ) {
        if let requestId {
            pendingStringSettingRequests.removeValue(forKey: requestId)
        } else {
            pendingStringSettingRequests = pendingStringSettingRequests.filter { $0.value != key }
        }
        pendingStringSettingKeys = Set(pendingStringSettingRequests.values)
        stringSettingErrors[key] = nil
        if let idx = engineStringSettings.firstIndex(where: { $0.key == key }) {
            let prior = engineStringSettings[idx]
            engineStringSettings[idx] = EngineStringSetting(
                key: prior.key,
                description: prior.description,
                defaultValue: prior.defaultValue,
                value: value,
                allowedValues: prior.allowedValues,
                allowsCustom: prior.allowsCustom
            )
        }
        if let coordinators {
            applyCoordinatorsConfigSnapshot(coordinators)
        }
    }

    func settleStringSettingWorkError(message: String, requestId: String?) -> Bool {
        guard let requestId, let key = pendingStringSettingRequests.removeValue(forKey: requestId) else {
            return false
        }
        pendingStringSettingKeys = Set(pendingStringSettingRequests.values)
        stringSettingErrors[key] = message
        return true
    }

    func disconnectStringSettingEdits() {
        guard !pendingStringSettingRequests.isEmpty else { return }
        for key in Set(pendingStringSettingRequests.values) {
            stringSettingErrors[key] = "Connection lost before the setting change was confirmed."
        }
        pendingStringSettingRequests.removeAll()
        pendingStringSettingKeys.removeAll()
    }

    func intSetting(for key: String) -> EngineIntSetting? {
        engineIntSettings.first { $0.key == key }
    }

    /// Persist one per-installation integer setting without optimistic
    /// mutation so an engine-rejected value never alters stored UI state.
    func setEngineIntSetting(key: String, value: Int64) {
        intSettingErrors[key] = nil
        guard let requestId = engine.sendSetIntSetting(key: key, value: value) else {
            intSettingErrors[key] = "Not connected to the engine. Try again after reconnecting."
            return
        }
        pendingIntSettingRequests[requestId] = key
        pendingIntSettingKeys.insert(key)
    }

    func clearIntSettingError(for key: String) {
        intSettingErrors[key] = nil
    }

    func receiveIntSettingSet(
        key: String,
        value: Int64,
        coordinators: CoordinatorsConfigSnapshot?,
        requestId: String?
    ) {
        if let requestId {
            pendingIntSettingRequests.removeValue(forKey: requestId)
        } else {
            pendingIntSettingRequests = pendingIntSettingRequests.filter { $0.value != key }
        }
        pendingIntSettingKeys = Set(pendingIntSettingRequests.values)
        intSettingErrors[key] = nil
        if let idx = engineIntSettings.firstIndex(where: { $0.key == key }) {
            let prior = engineIntSettings[idx]
            engineIntSettings[idx] = EngineIntSetting(
                key: prior.key,
                description: prior.description,
                defaultValue: prior.defaultValue,
                value: value,
                min: prior.min,
                max: prior.max
            )
        }
        if let coordinators {
            applyCoordinatorsConfigSnapshot(coordinators)
        }
    }

    func settleIntSettingWorkError(message: String, requestId: String?) -> Bool {
        guard let requestId, let key = pendingIntSettingRequests.removeValue(forKey: requestId) else {
            return false
        }
        pendingIntSettingKeys = Set(pendingIntSettingRequests.values)
        intSettingErrors[key] = message
        return true
    }

    func disconnectIntSettingEdits() {
        guard !pendingIntSettingRequests.isEmpty else { return }
        for key in Set(pendingIntSettingRequests.values) {
            intSettingErrors[key] = "Connection lost before the setting change was confirmed."
        }
        pendingIntSettingRequests.removeAll()
        pendingIntSettingKeys.removeAll()
    }
}
