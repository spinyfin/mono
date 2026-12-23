import Foundation

struct DeclinedCoordinatorRecreate: Equatable {
    let token: String
    let driver: String
    let model: String
    let effort: String

    init(token: String, driver: String = "claude", model: String, effort: String) {
        self.token = token
        self.driver = driver
        self.model = model
        self.effort = effort
    }
}

/// Session-registration handshake with the engine, plus the
/// spawn-capability-restored report ContentView pushes down after a
/// sleep/wake cycle. The engine reads the detached coordinator pane pid
/// itself; the visible tmux client is only a viewer and cannot be its
/// trust root.
extension ChatViewModel {
    func logCoordinatorReset(_ stage: String, source: String) {
        IpcLog.shared.log(requestId: attachedCoordinatorSpawnToken ?? "unattached",
                          direction: "app", kind: "coordinator_reset_\(stage)",
                          body: ["source": source])
    }
    func coordinatorModelConfigured(
        _ model: String,
        effort: String? = nil,
        coordinators: CoordinatorsConfigSnapshot? = nil
    ) {
        if let coordinators {
            applyCoordinatorsConfigSnapshot(coordinators)
            return
        }
        let model = model.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !model.isEmpty else { return }
        requestedCoordinatorModel = model
        if let effort {
            let trimmedEffort = effort.trimmingCharacters(in: .whitespacesAndNewlines)
            if !trimmedEffort.isEmpty {
                requestedCoordinatorEffort = trimmedEffort
            }
        }
        refreshCoordinatorModelRecreateConfirmation()
    }

    func applyCoordinatorsConfigSnapshot(_ snapshot: CoordinatorsConfigSnapshot) {
        coordinatorsConfig = snapshot
        requestedCoordinatorModel = snapshot.interactive.model
        requestedCoordinatorEffort = snapshot.interactive.effort
        coordinatorChat.isCodexTarget = snapshot.interactive.isCodexEffective
        refreshCoordinatorModelRecreateConfirmation()
    }

    func coordinatorPaneAttached(_ request: EngineCoordinatorAttachRequest) {
        let pendingResetToken = pendingCoordinatorReset?.token
        let wasPendingReset = pendingCoordinatorReset != nil
        let tokenChanged = request.spawnToken != attachedCoordinatorSpawnToken
        let trimmedEffort = (request.effort ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        let resolvedEffort = trimmedEffort.isEmpty ? "default" : trimmedEffort
        attachedCoordinatorModel = request.model
        attachedCoordinatorEffort = resolvedEffort
        attachedCoordinatorSpawnToken = request.spawnToken
        attachedCoordinatorBackend = request.backend
        coordinatorUpdateAvailable = request.newerInstalledClaudeVersion
        coordinatorAdapterUpdateAvailable = request.newerInstalledAdapterVersion
        if let snapshot = coordinatorsConfig {
            let prior = snapshot.interactive
            let resolvedRunningDriver: String
            if wasPendingReset && tokenChanged && request.model == prior.model && resolvedEffort == prior.effort {
                // The attach describes the generation this app requested. Use
                // the desired driver as running identity; the engine also
                // pushes an authoritative snapshot after replacement.
                resolvedRunningDriver = prior.driver
            } else {
                resolvedRunningDriver = prior.runningDriver ?? prior.driver
            }
            let restartPending = resolvedRunningDriver != prior.driver
                || request.model != prior.model
                || resolvedEffort != prior.effort
            let updatedInteractive = CoordinatorConfigStatus(
                driver: prior.driver,
                configuredDriver: prior.configuredDriver,
                model: prior.model,
                effort: prior.effort,
                configuredModel: prior.configuredModel,
                envOverrideVar: prior.envOverrideVar,
                envOverrideValue: prior.envOverrideValue,
                running: true,
                runningDriver: resolvedRunningDriver,
                runningModel: request.model,
                runningEffort: resolvedEffort,
                restartPending: restartPending,
                busy: prior.busy,
                enabled: prior.enabled,
                codexFlagEnabled: prior.codexFlagEnabled,
                nativeChatEnabled: prior.nativeChatEnabled
            )
            coordinatorsConfig = CoordinatorsConfigSnapshot(
                interactive: updatedInteractive,
                background: snapshot.background
            )
            coordinatorChat.isCodexTarget = updatedInteractive.isCodexEffective
        }
        if request.spawnToken != pendingResetToken {
            clearCoordinatorResetAfterReplacement(backend: request.backend)
        }
        refreshCoordinatorModelRecreateConfirmation()
        coordinatorChat.coordinatorAttached(backend: request.backend)
    }

    /// Pending interactive coordinator recreate details whenever the attached
    /// session's driver, model, or effort differs from the engine's desired config,
    /// regardless of whether the automatic prompt was declined earlier.
    var pendingInteractiveConfigConfirmation: CoordinatorModelRecreateConfirmation? {
        guard let requestedModel = requestedCoordinatorModel,
              let attachedModel = attachedCoordinatorModel,
              let spawnToken = attachedCoordinatorSpawnToken,
              !attachedModel.isEmpty
        else {
            return nil
        }
        let requestedDriver = coordinatorsConfig?.interactive.driver ?? "claude"
        let attachedDriver = coordinatorsConfig?.interactive.runningDriver ?? "claude"
        let requestedEffort = requestedCoordinatorEffort ?? "default"
        let attachedEffort = attachedCoordinatorEffort ?? "default"
        guard attachedDriver != requestedDriver || attachedModel != requestedModel || attachedEffort != requestedEffort else {
            return nil
        }
        return CoordinatorModelRecreateConfirmation(
            currentDriver: attachedDriver,
            requestedDriver: requestedDriver,
            currentModel: attachedModel,
            requestedModel: requestedModel,
            currentEffort: attachedEffort,
            requestedEffort: requestedEffort,
            expectedSpawnToken: spawnToken
        )
    }

    func confirmCoordinatorModelRecreate(forceWithoutHandoff: Bool = false) {
        guard let confirmation = coordinatorModelRecreateConfirmation else { return }
        logCoordinatorReset("confirmed", source: "model_change")
        coordinatorModelRecreateConfirmation = nil
        declinedCoordinatorRecreate = nil
        beginCoordinatorReset(
            token: confirmation.expectedSpawnToken,
            reason: .modelMismatch,
            forceWithoutHandoff: forceWithoutHandoff
        )
    }

    func cancelCoordinatorModelRecreate() {
        if let confirmation = coordinatorModelRecreateConfirmation {
            declinedCoordinatorRecreate = DeclinedCoordinatorRecreate(
                token: confirmation.expectedSpawnToken,
                driver: confirmation.requestedDriver,
                model: confirmation.requestedModel,
                effort: confirmation.requestedEffort
            )
        }
        coordinatorModelRecreateConfirmation = nil
    }

    /// Hide the main-window prompt when Settings opens its own explicit
    /// confirmation sheet for the same config change, avoiding duplicate dialogs.
    func dismissAutoCoordinatorRecreatePrompt() {
        coordinatorModelRecreateConfirmation = nil
    }

    func declineInteractiveConfigChange(_ confirmation: CoordinatorModelRecreateConfirmation?) {
        if let confirmation {
            declinedCoordinatorRecreate = DeclinedCoordinatorRecreate(
                token: confirmation.expectedSpawnToken,
                driver: confirmation.requestedDriver,
                model: confirmation.requestedModel,
                effort: confirmation.requestedEffort
            )
        }
        coordinatorModelRecreateConfirmation = nil
    }

    /// Trigger the confirmed handoff/recreate flow from Settings ▸ Workers
    /// after the user explicitly confirmed the dialog there.
    func applyConfirmedInteractiveConfigChange(forceWithoutHandoff: Bool = false) {
        guard let confirmation = pendingInteractiveConfigConfirmation else { return }
        logCoordinatorReset("confirmed", source: forceWithoutHandoff ? "driver_switch_forced" : "model_change")
        coordinatorModelRecreateConfirmation = nil
        declinedCoordinatorRecreate = nil
        beginCoordinatorReset(
            token: confirmation.expectedSpawnToken,
            reason: .modelMismatch,
            forceWithoutHandoff: forceWithoutHandoff
        )
    }

    /// Retry a failed coordinator driver startup (for example after completing
    /// `codex login`), keeping retained handoff and recovery context intact.
    func retryFailedCoordinatorStart() {
        if let token = attachedCoordinatorSpawnToken {
            logCoordinatorReset("confirmed", source: "driver_retry")
            beginCoordinatorReset(token: token, reason: .operatorReset, forceWithoutHandoff: true)
        } else {
            let target = coordinatorsConfig?.interactive.driver ?? "codex"
            setEngineStringSetting(key: CoordinatorSettingKey.interactiveDriver, value: target)
        }
    }

    /// Switch the interactive coordinator driver back to Claude from a Codex
    /// failure card. If a live Codex session is still attached, replace it
    /// immediately; if Codex startup failed before creating a session, saving
    /// `coordinator.driver = "claude"` triggers engine attach recovery directly.
    func returnCoordinatorToClaude() {
        setEngineStringSetting(key: CoordinatorSettingKey.interactiveDriver, value: "claude")
        if coordinatorsConfig?.interactive.running == true,
           coordinatorsConfig?.interactive.runningDriver == "codex",
           let token = attachedCoordinatorSpawnToken {
            logCoordinatorReset("confirmed", source: "return_to_claude")
            beginCoordinatorReset(token: token, reason: .operatorReset, forceWithoutHandoff: true)
        }
    }

    /// Perform an operator-confirmed coordinator reset: destroys the current
    /// tmux session and starts a fresh one through the normal creation path
    /// (current binary, current instructions, freshly requested handoff). The
    /// UI-side confirmation dialog (Settings ▸ Workers, or the update-available
    /// banner) must call this only after the operator has explicitly confirmed
    /// — this method itself does not prompt. A no-op when no coordinator is
    /// currently attached (nothing to reset).
    func resetCoordinator() {
        guard let token = attachedCoordinatorSpawnToken else { return }
        logCoordinatorReset("confirmed", source: "operator_reset")
        beginCoordinatorReset(token: token, reason: .operatorReset)
    }

    /// Replace a failed or undesired chat-backed coordinator with the terminal
    /// backend without waiting on a handoff request to the broken session.
    func resetCoordinatorForBackendSwitch(token: String) {
        logCoordinatorReset("confirmed", source: "chat_backend_fallback")
        beginCoordinatorReset(token: token, reason: .operatorReset, forceWithoutHandoff: true)
    }

    private func beginCoordinatorReset(
        token: String,
        reason: CoordinatorRecreateReason,
        forceWithoutHandoff: Bool = false
    ) {
        guard !coordinatorResetWaiting else { return }
        guard !engine.hasUnsentAction(kind: "recreate_coordinator"), canSubmitUserActions() else { return }
        pendingCoordinatorReset = (token, reason)
        coordinatorResetForced = forceWithoutHandoff
        coordinatorResetDeliveryFailed = false
        coordinatorResetDeliveryFailureReason = nil
        coordinatorResetWaiting = true
        coordinatorChat.beginConfirmedReplacement()
        coordinatorSessionPreparationHandler?()
        engine.sendRecreateCoordinator(
            expectedSpawnToken: token,
            reason: reason,
            forceWithoutHandoff: forceWithoutHandoff
        )
    }

    func forceCoordinatorReset() {
        guard coordinatorResetDeliveryFailed, let pending = pendingCoordinatorReset else { return }
        guard canSubmitUserActions() else { return }
        coordinatorResetForced = true
        coordinatorResetDeliveryFailed = false
        coordinatorResetDeliveryFailureReason = nil
        coordinatorResetWaiting = true
        coordinatorChat.beginConfirmedReplacement()
        coordinatorSessionPreparationHandler?()
        engine.sendRecreateCoordinator(
            expectedSpawnToken: pending.token, reason: pending.reason, forceWithoutHandoff: true
        )
    }

    private func clearCoordinatorResetState() {
        coordinatorResetForced = false
        coordinatorResetWaiting = false
        coordinatorResetDeliveryFailed = false
        coordinatorResetDeliveryFailureReason = nil
        pendingCoordinatorReset = nil
    }

    func clearCoordinatorReset() {
        clearCoordinatorResetState()
        coordinatorChat.cancelConfirmedReplacement()
    }

    /// A replacement has reached the app. Clear the reset banner/wait state,
    /// but keep the chat model's confirmed-replacement marker armed until its
    /// new generation reconciles queued drafts. Terminal-backed coordinators
    /// have no chat generation, so they still cancel immediately.
    func clearCoordinatorResetAfterReplacement(backend: CoordinatorBackend) {
        clearCoordinatorResetState()
        if backend == .terminal {
            coordinatorChat.cancelConfirmedReplacement()
        }
    }

    /// Leads the engine's delivery-failure error; what follows it names the
    /// failing step and its reason (see `DELIVERY_FAILED_PREFIX` in the
    /// engine's `reset_handoff.rs`).
    static let coordinatorHandoffDeliveryFailedPrefix = "coordinator did not receive the handoff request"

    /// The engine's rejection when the coordinator session moved on between the
    /// request and its confirmation (see `reset_handoff.rs` and
    /// `coordinator_tmux.rs` in the engine).
    static let coordinatorChangedBeforeConfirmationMessage = "coordinator changed before confirmation"

    /// Returns true only when the reset UI owns the delivery failure.
    func handleCoordinatorResetError(_ message: String) -> Bool {
        guard message.hasPrefix("recreate_coordinator:"), pendingCoordinatorReset != nil else { return false }
        coordinatorResetWaiting = false
        if message.contains(Self.coordinatorHandoffDeliveryFailedPrefix) {
            coordinatorResetDeliveryFailed = true
            coordinatorResetDeliveryFailureReason = Self.coordinatorHandoffDeliveryFailureReason(from: message)
            return true
        }
        clearCoordinatorReset()
        if coordinatorChat.isSwitchingToTerminal {
            if message.contains(Self.coordinatorChangedBeforeConfirmationMessage) {
                // Disabling `coordinator_native_chat` already triggered
                // engine-side terminal recovery when the DB token moved on.
                return true
            }
            coordinatorChat.noteSwitchToTerminalFailed(message)
            return true
        }
        return false
    }

    /// The engine's reason for a delivery failure, stripped of the RPC label,
    /// the shared prefix and the trailing "session is still running" note the
    /// banner already states. `nil` when the message carries no reason.
    static func coordinatorHandoffDeliveryFailureReason(from message: String) -> String? {
        guard let range = message.range(of: coordinatorHandoffDeliveryFailedPrefix) else { return nil }
        var reason = String(message[range.upperBound...])
        if reason.hasPrefix(":") { reason.removeFirst() }
        let trailer = "The coordinator session is still running."
        if let trailerRange = reason.range(of: trailer, options: .backwards) {
            reason = String(reason[..<trailerRange.lowerBound])
        }
        reason = reason.trimmingCharacters(in: .whitespacesAndNewlines)
        while reason.hasSuffix(".") { reason.removeLast() }
        reason = reason.trimmingCharacters(in: .whitespacesAndNewlines)
        return reason.isEmpty ? nil : reason
    }

    private func refreshCoordinatorModelRecreateConfirmation() {
        guard let confirmation = pendingInteractiveConfigConfirmation else {
            coordinatorModelRecreateConfirmation = nil
            return
        }
        let signature = DeclinedCoordinatorRecreate(
            token: confirmation.expectedSpawnToken,
            driver: confirmation.requestedDriver,
            model: confirmation.requestedModel,
            effort: confirmation.requestedEffort
        )
        guard declinedCoordinatorRecreate != signature else {
            coordinatorModelRecreateConfirmation = nil
            return
        }
        coordinatorModelRecreateConfirmation = confirmation
    }

    /// Called by ContentView when `GhosttyRuntime` observes the system's
    /// displays waking from sleep. Reports it to the engine so a
    /// worker-pane spawn stranded by the sleep is redispatched
    /// immediately rather than waiting for the next periodic sweep.
    func spawnCapabilityRestored() {
        guard isAppSessionRegistered else { return }
        engine.sendSpawnCapabilityRestored()
    }

    /// Called by the Agents view for runs the engine has released: asks the
    /// engine for each run's work-item label (title, PR, purpose). The run id
    /// is the execution id. Queued while disconnected, answered by
    /// `executionLabelsHandler`.
    func requestExecutionLabels(runIds: [String]) {
        guard !runIds.isEmpty else { return }
        engine.sendResolveExecutionLabels(executionIds: runIds)
    }

    /// Called by the Agents view when a live local worker on a visible
    /// page has no viewer. Asks the engine to send `AttachWorkerPane` for
    /// that run again. Dropped while no app session is registered: the
    /// engine re-attaches every live worker as part of registration.
    func requestWorkerPaneAttach(runId: String) {
        guard isAppSessionRegistered else { return }
        engine.sendRequestWorkerPaneAttach(runId: runId)
    }
}
