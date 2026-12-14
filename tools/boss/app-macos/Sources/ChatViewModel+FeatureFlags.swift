import Foundation

extension ChatViewModel {
    func setExperimentState(name: String, state: String) {
        _ = engine.sendLine(["type": "set_experiment_state", "name": name, "state": state])
    }

    var isFlagCleanupEnabled: Bool {
        engineSettings.first { $0.key == "coordinator.direct_developer_mode" }?.enabled == true
    }

    @discardableResult
    func requestFlagCleanup(name: String, keepEnabled: Bool? = nil, appLocalEnabled: Bool? = nil) -> String? {
        guard isFlagCleanupEnabled else { return nil }
        flagCleanupErrors.removeValue(forKey: name)
        var request: [String: Any] = ["type": "feature_flag_cleanup", "name": name]
        if let keepEnabled { request["keep_enabled"] = keepEnabled }
        if let appLocalEnabled { request["app_local_enabled"] = appLocalEnabled }
        let requestID = engine.sendLine(request)
        if let requestID {
            flagCleanupRequests[requestID] = name
            if keepEnabled != nil { flagCleanupFilingRequestIDs.insert(requestID) }
        }
        return requestID
    }

    func settleFlagCleanupReply(_ preview: FlagCleanupPreview, requestId: String?) {
        var filing = false
        if let requestId {
            flagCleanupRequests.removeValue(forKey: requestId)
            filing = flagCleanupFilingRequestIDs.remove(requestId) != nil
        }
        flagCleanupErrors.removeValue(forKey: preview.name)
        flagCleanupResponses[preview.name] = preview
        guard filing else { return }
        if preview.taskID == nil {
            flagCleanupErrors[preview.name] = "The engine did not return a cleanup task. Try again."
        } else {
            flagCleanupFiledNotice = preview
        }
    }

    func openFiledFlagCleanupTask() {
        guard let notice = flagCleanupFiledNotice, let taskID = notice.taskID else { return }
        flagCleanupFiledNotice = nil
        revealWorkCard(taskID, productID: notice.productID)
    }

    // MARK: - Feature flags and metrics

    /// Ask the engine for a fresh snapshot of every registered metric.
    /// Called by the Metrics debug pane on appear and by its 5-second
    /// polling timer so values refresh without a manual reload.
    func refreshMetrics() {
        engine.sendMetricsListLive()
    }

    /// Ask the engine for the current feature-flag snapshot. Called by
    /// the Feature Flags debug pane on appear so the rendered state
    /// reflects whatever the engine has persisted (which may differ
    /// from what an earlier session in this app saw).
    func refreshFeatureFlags() {
        engine.sendListFeatureFlags()
    }

    /// Returns true when the `editorial_controls` engine flag is ON.
    /// Drives all editorial-controls UI gating: toolbar button, sheet, and
    /// any other entry points. Defaults to false until the flag snapshot
    /// arrives from the engine.
    var isEditorialControlsEnabled: Bool {
        featureFlags.first(where: { $0.name == "editorial_controls" })?.enabled ?? false
    }

    /// Whether this engine reports Driver Traffic Off / A little / Normal / A lot.
    /// An older engine that omits `levels` keeps the percentage steppers.
    var isDriverTrafficLevelsEnabled: Bool {
        if !driverTrafficLevelsKnown { return true }
        return driverTrafficLevels.levels != nil
    }

    /// Default-on emergency switch for OpenRouter's share of automatic routing.
    var isOpenRouterTrafficAllocationEnabled: Bool {
        featureFlags.first { $0.name == "openrouter_traffic_allocation" }?.enabled ?? true
    }

    /// Default-on emergency switch for enforcing OpenRouter's weekly limit.
    var isOpenRouterWeeklyBudgetEnabled: Bool {
        featureFlags.first { $0.name == "openrouter_weekly_budget" }?.enabled ?? true
    }

    /// Default-on colour for `.proto` files in the native viewer. Off draws
    /// them as plain text in open diffs.
    var isNativeDiffProtoHighlightingEnabled: Bool {
        featureFlags.first(where: { $0.name == "native_diff_proto_highlighting" })?.enabled ?? true
    }

    /// Toggle a feature flag. Optimistically patches the cached
    /// snapshot so the UI feels instantaneous; the engine's
    /// `feature_flag_set` echo reconciles state once the on-disk
    /// write returns. If the engine rejects the call (unknown flag,
    /// IO error), the echo never arrives and the `work_error` path
    /// surfaces the failure — the next `refreshFeatureFlags()` corrects
    /// the optimistic UI state.
    @discardableResult
    func setFeatureFlag(name: String, enabled: Bool) -> String? {
        if let idx = featureFlags.firstIndex(where: { $0.name == name }) {
            let prior = featureFlags[idx]
            let valueChanged = enabled != prior.enabled
            featureFlags[idx] = FeatureFlag(
                name: prior.name,
                description: prior.description,
                category: prior.category,
                defaultEnabled: prior.defaultEnabled,
                enabled: enabled,
                capabilityPresent: prior.capabilityPresent,
                stateSinceEpochS: valueChanged ? Int64(Date().timeIntervalSince1970) : prior.stateSinceEpochS,
                stateSinceExact: valueChanged ? true : prior.stateSinceExact
            )
        }
        return engine.sendSetFeatureFlag(name: name, enabled: enabled)
    }

    /// Clear a flag's stored override so it reads the registry default.
    /// Optimistically patches the cached snapshot to `defaultEnabled`;
    /// the engine's `feature_flag_set` echo reconciles the effective value.
    @discardableResult
    func unsetFeatureFlag(name: String) -> String? {
        if let idx = featureFlags.firstIndex(where: { $0.name == name }) {
            let prior = featureFlags[idx]
            let enabled = prior.defaultEnabled
            let valueChanged = enabled != prior.enabled
            featureFlags[idx] = FeatureFlag(
                name: prior.name,
                description: prior.description,
                category: prior.category,
                defaultEnabled: prior.defaultEnabled,
                enabled: enabled,
                capabilityPresent: prior.capabilityPresent,
                stateSinceEpochS: valueChanged ? Int64(Date().timeIntervalSince1970) : prior.stateSinceEpochS,
                stateSinceExact: valueChanged ? true : prior.stateSinceExact
            )
        }
        return engine.sendUnsetFeatureFlag(name: name)
    }
}
