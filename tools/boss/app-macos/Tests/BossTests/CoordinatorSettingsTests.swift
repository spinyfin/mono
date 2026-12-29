import XCTest
@testable import Boss

@MainActor
final class CoordinatorSettingsTests: XCTestCase {
    private func sampleStringSettings(
        interactiveModel: String = "opus",
        interactiveEffort: String = "default",
        bgModel: String = "opus",
        bgEffort: String = "medium"
    ) -> [EngineStringSetting] {
        [
            EngineStringSetting(
                key: CoordinatorSettingKey.interactiveModel,
                description: "Interactive model",
                defaultValue: "opus",
                value: interactiveModel,
                allowedValues: ["opus", "sonnet", "fable"],
                allowsCustom: true
            ),
            EngineStringSetting(
                key: CoordinatorSettingKey.interactiveEffort,
                description: "Interactive effort",
                defaultValue: "default",
                value: interactiveEffort,
                allowedValues: ["default", "low", "medium", "high", "xhigh", "max"],
                allowsCustom: false
            ),
            EngineStringSetting(
                key: CoordinatorSettingKey.backgroundModel,
                description: "Background model",
                defaultValue: "opus",
                value: bgModel,
                allowedValues: ["opus", "sonnet", "fable"],
                allowsCustom: true
            ),
            EngineStringSetting(
                key: CoordinatorSettingKey.backgroundEffort,
                description: "Background effort",
                defaultValue: "medium",
                value: bgEffort,
                allowedValues: ["low", "medium", "high", "xhigh", "max"],
                allowsCustom: false
            ),
        ]
    }

    func testEngineClientDecodesSettingsListSettingSetPoolConfigAndAttachEffort() async {
        let client = EngineClient(socketPath: "/tmp/unused-coordinator-settings-test.sock")
        var events: [EngineEvent] = []
        let expectation = XCTestExpectation(description: "decoded four coordinator settings wire events")
        client.onEvent = { event in
            events.append(event)
            if events.count == 4 {
                expectation.fulfill()
            }
        }

        let settingsListLine = """
        {"request_id":"req-list","payload":{"type":"settings_list","settings":[{"key":"default_pr_draft_mode","description":"Draft","default_enabled":false,"enabled":false}],"string_settings":[{"key":"coordinator.model","description":"Interactive model","default_value":"opus","value":"sonnet","allowed_values":["opus","sonnet","fable"],"allows_custom":true},{"key":"bg_coordinator.effort","description":"BG effort","default_value":"medium","value":"high","allowed_values":["low","medium","high","xhigh","max"],"allows_custom":false}],"coordinators":{"interactive":{"model":"fable","effort":"high","configured_model":"sonnet","env_override_var":"BOSS_COORDINATOR_MODEL","env_override_value":"fable","running":true,"running_model":"opus","running_effort":"default","restart_pending":true,"busy":false,"enabled":true},"background":{"model":"sonnet","effort":"high","configured_model":"sonnet","running":true,"running_model":"opus","running_effort":"medium","restart_pending":true,"busy":true,"enabled":true}}}}
        """
        let settingSetLine = """
        {"request_id":"req-set","payload":{"type":"setting_set","key":"bg_coordinator.model","enabled":false,"value":"sonnet","coordinators":{"interactive":{"model":"opus","effort":"default","configured_model":"opus","running":false,"restart_pending":false,"busy":false,"enabled":true},"background":{"model":"sonnet","effort":"medium","configured_model":"sonnet","running":true,"running_model":"opus","running_effort":"medium","restart_pending":true,"busy":false,"enabled":true}}}}
        """
        let poolConfigLine = """
        {"request_id":null,"payload":{"type":"engine_pool_config","worker_slots":8,"automation_slots":2,"review_slots":4,"coordinator_model":"sonnet","coordinator_effort":"high","coordinators":{"interactive":{"model":"sonnet","effort":"high","configured_model":"sonnet","running":true,"running_model":"sonnet","running_effort":"high","restart_pending":false,"busy":false,"enabled":true},"background":{"model":"opus","effort":"medium","configured_model":"opus","running":false,"restart_pending":false,"busy":false,"enabled":false}}}}
        """
        let attachLine = """
        {"request_id":null,"payload":{"type":"engine_request","request_id":"req-attach","request":{"kind":"attach_coordinator_pane","session_name":"boss-coordinator","spawn_token":"tok-9","model":"sonnet","effort":"high","tmux_program":"/opt/homebrew/bin/tmux","tmux_socket_path":"/tmp/t.sock","backend":"chat"}}}
        """

        client.consumeLineForTesting(settingsListLine)
        client.consumeLineForTesting(settingSetLine)
        client.consumeLineForTesting(poolConfigLine)
        client.consumeLineForTesting(attachLine)

        await fulfillment(of: [expectation], timeout: 2.0)

        if case let .settingsList(settings, stringSettings, intSettings, coordinators) = events[0] {
            XCTAssertEqual(settings.count, 1)
            XCTAssertEqual(stringSettings.count, 2)
            XCTAssertTrue(intSettings.isEmpty)
            XCTAssertEqual(stringSettings[0].key, CoordinatorSettingKey.interactiveModel)
            XCTAssertEqual(stringSettings[0].value, "sonnet")
            XCTAssertEqual(stringSettings[0].allowedValues, ["opus", "sonnet", "fable"])
            XCTAssertTrue(stringSettings[0].allowsCustom)
            XCTAssertEqual(stringSettings[1].key, CoordinatorSettingKey.backgroundEffort)
            XCTAssertFalse(stringSettings[1].allowsCustom)
            XCTAssertEqual(coordinators?.interactive.envOverrideVar, "BOSS_COORDINATOR_MODEL")
            XCTAssertEqual(coordinators?.interactive.envOverrideValue, "fable")
            XCTAssertEqual(coordinators?.interactive.configuredModel, "sonnet")
            XCTAssertEqual(coordinators?.interactive.model, "fable")
            XCTAssertEqual(coordinators?.background.busy, true)
            XCTAssertEqual(coordinators?.background.restartPending, true)
        } else {
            XCTFail("expected settingsList, got \(events[0])")
        }

        if case let .settingSet(key, _, value, intValue, coordinators, requestId) = events[1] {
            XCTAssertEqual(key, CoordinatorSettingKey.backgroundModel)
            XCTAssertEqual(value, "sonnet")
            XCTAssertNil(intValue)
            XCTAssertEqual(requestId, "req-set")
            XCTAssertEqual(coordinators?.background.model, "sonnet")
            XCTAssertEqual(coordinators?.background.runningModel, "opus")
        } else {
            XCTFail("expected settingSet, got \(events[1])")
        }

        if case let .enginePoolConfig(_, _, _, model, effort, coordinators) = events[2] {
            XCTAssertEqual(model, "sonnet")
            XCTAssertEqual(effort, "high")
            XCTAssertEqual(coordinators?.background.enabled, false)
        } else {
            XCTFail("expected enginePoolConfig, got \(events[2])")
        }

        if case let .engineRequest(_, .attachCoordinatorPane(attach)) = events[3] {
            XCTAssertEqual(attach.model, "sonnet")
            XCTAssertEqual(attach.effort, "high")
            XCTAssertEqual(attach.spawnToken, "tok-9")
        } else {
            XCTFail("expected attachCoordinatorPane, got \(events[3])")
        }
    }

    func testRejectedStringSettingLeavesStateUnchangedAndReportsInlineError() {
        let model = ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        var sent: [[String: Any]] = []
        model.outboundRecorder = { sent.append($0) }
        model.engine.simulateConnectedForTesting = true

        let initialSnapshot = CoordinatorsConfigSnapshot(
            interactive: CoordinatorConfigStatus(
                model: "opus", effort: "default", configuredModel: "opus",
                envOverrideVar: nil, envOverrideValue: nil,
                running: true, runningModel: "opus", runningEffort: "default",
                restartPending: false, busy: false, enabled: true
            ),
            background: CoordinatorConfigStatus(
                model: "opus", effort: "medium", configuredModel: "opus",
                envOverrideVar: nil, envOverrideValue: nil,
                running: true, runningModel: "opus", runningEffort: "medium",
                restartPending: false, busy: false, enabled: true
            )
        )
        model.applyEventForTest(.settingsList(
            settings: [],
            stringSettings: sampleStringSettings(),
            coordinators: initialSnapshot
        ))

        model.setEngineStringSetting(key: CoordinatorSettingKey.backgroundModel, value: "gpt-5")

        // Outbound wire payload sends `value` without `enabled`.
        XCTAssertEqual(sent.last?["type"] as? String, "set_setting")
        XCTAssertEqual(sent.last?["key"] as? String, CoordinatorSettingKey.backgroundModel)
        XCTAssertEqual(sent.last?["value"] as? String, "gpt-5")
        XCTAssertNil(sent.last?["enabled"])

        // State must NOT mutate optimistically before engine validation.
        XCTAssertEqual(model.stringSetting(for: CoordinatorSettingKey.backgroundModel)?.value, "opus")
        XCTAssertTrue(model.pendingStringSettingKeys.contains(CoordinatorSettingKey.backgroundModel))
        guard let reqID = model.pendingStringSettingRequests.keys.first else {
            XCTFail("expected pending string setting request ID")
            return
        }

        // Correlated work_error records inline error, clears pending, leaves state unchanged,
        // and does not leak into the generic workErrorMessage banner.
        let rejection = "invalid value for setting \"bg_coordinator.model\": unsupported Claude coordinator model \"gpt-5\""
        model.applyEventForTest(.workError(message: rejection, requestId: reqID))

        XCTAssertEqual(model.stringSetting(for: CoordinatorSettingKey.backgroundModel)?.value, "opus")
        XCTAssertEqual(model.coordinatorsConfig, initialSnapshot)
        XCTAssertEqual(model.stringSettingErrors[CoordinatorSettingKey.backgroundModel], rejection)
        XCTAssertFalse(model.pendingStringSettingKeys.contains(CoordinatorSettingKey.backgroundModel))
        XCTAssertNil(model.workErrorMessage)
    }

    func testAcceptedStringSettingCommitsValueAndClearsInlineError() {
        let model = ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        model.engine.simulateConnectedForTesting = true
        model.applyEventForTest(.settingsList(
            settings: [],
            stringSettings: sampleStringSettings(),
            coordinators: nil
        ))
        model.stringSettingErrors[CoordinatorSettingKey.backgroundModel] = "prior error"

        model.setEngineStringSetting(key: CoordinatorSettingKey.backgroundModel, value: "claude-sonnet-4-6")
        let reqID = model.pendingStringSettingRequests.keys.first
        let updatedSnapshot = CoordinatorsConfigSnapshot(
            interactive: CoordinatorConfigStatus(
                model: "opus", effort: "default", configuredModel: "opus",
                envOverrideVar: nil, envOverrideValue: nil,
                running: false, runningModel: nil, runningEffort: nil,
                restartPending: false, busy: false, enabled: true
            ),
            background: CoordinatorConfigStatus(
                model: "claude-sonnet-4-6", effort: "medium", configuredModel: "claude-sonnet-4-6",
                envOverrideVar: nil, envOverrideValue: nil,
                running: true, runningModel: "opus", runningEffort: "medium",
                restartPending: true, busy: true, enabled: true
            )
        )
        model.applyEventForTest(.settingSet(
            key: CoordinatorSettingKey.backgroundModel,
            enabled: false,
            value: "claude-sonnet-4-6",
            coordinators: updatedSnapshot,
            requestId: reqID
        ))

        XCTAssertEqual(model.stringSetting(for: CoordinatorSettingKey.backgroundModel)?.value, "claude-sonnet-4-6")
        XCTAssertEqual(model.coordinatorsConfig, updatedSnapshot)
        XCTAssertNil(model.stringSettingErrors[CoordinatorSettingKey.backgroundModel])
        XCTAssertTrue(model.pendingStringSettingKeys.isEmpty)
        // Background changes never trigger interactive recreate confirmation.
        XCTAssertNil(model.coordinatorModelRecreateConfirmation)
    }

    func testEnvOverridePrecedenceDoesNotTriggerRecreateWhenEffectiveModelMatchesRunning() {
        let model = ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        model.engine.simulateConnectedForTesting = true
        model.coordinatorPaneAttached(EngineCoordinatorAttachRequest(
            sessionName: "boss-coordinator", spawnToken: "tok-1", model: "sonnet",
            tmuxProgram: "/usr/bin/tmux", tmuxSocketPath: "/tmp/boss-test.sock",
            newerInstalledClaudeVersion: nil, effort: "default"
        ))

        // BOSS_COORDINATOR_MODEL=sonnet overrides saved setting "fable", so effective desired model
        // stays "sonnet" (matching the running session).
        let envOverrideSnapshot = CoordinatorsConfigSnapshot(
            interactive: CoordinatorConfigStatus(
                model: "sonnet",
                effort: "default",
                configuredModel: "fable",
                envOverrideVar: "BOSS_COORDINATOR_MODEL",
                envOverrideValue: "sonnet",
                running: true,
                runningModel: "sonnet",
                runningEffort: "default",
                restartPending: false,
                busy: false,
                enabled: true
            ),
            background: CoordinatorConfigStatus(
                model: "opus", effort: "medium", configuredModel: "opus",
                envOverrideVar: nil, envOverrideValue: nil,
                running: false, runningModel: nil, runningEffort: nil,
                restartPending: false, busy: false, enabled: false
            )
        )
        model.applyEventForTest(.settingsList(
            settings: [],
            stringSettings: sampleStringSettings(interactiveModel: "fable"),
            coordinators: envOverrideSnapshot
        ))

        XCTAssertNil(model.coordinatorModelRecreateConfirmation)
        XCTAssertEqual(
            CoordinatorSettingsPresentation.envOverrideNotice(envOverrideSnapshot.interactive),
            "Overridden by BOSS_COORDINATOR_MODEL=sonnet. Saved setting (fable) applies when BOSS_COORDINATOR_MODEL is unset."
        )
        XCTAssertEqual(
            CoordinatorSettingsPresentation.desiredSummary(envOverrideSnapshot.interactive),
            "Claude · sonnet · effort: default (env override)"
        )
    }

    func testAttachReconcilesInteractiveRunningConfigAndFeatureFlagUpdatesBackgroundEnabled() {
        let model = ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        let before = CoordinatorsConfigSnapshot(
            interactive: CoordinatorConfigStatus(
                model: "sonnet", effort: "high", configuredModel: "sonnet",
                envOverrideVar: nil, envOverrideValue: nil,
                running: true, runningModel: "opus", runningEffort: "default",
                restartPending: true, busy: false, enabled: true
            ),
            background: CoordinatorConfigStatus(
                model: "opus", effort: "medium", configuredModel: "opus",
                envOverrideVar: nil, envOverrideValue: nil,
                running: false, runningModel: nil, runningEffort: nil,
                restartPending: false, busy: false, enabled: false
            )
        )
        model.applyCoordinatorsConfigSnapshot(before)

        model.coordinatorPaneAttached(EngineCoordinatorAttachRequest(
            sessionName: "boss-coordinator", spawnToken: "tok-new", model: "sonnet",
            tmuxProgram: "/usr/bin/tmux", tmuxSocketPath: "/tmp/boss-test.sock",
            newerInstalledClaudeVersion: nil, effort: "high"
        ))
        XCTAssertEqual(model.coordinatorsConfig?.interactive.running, true)
        XCTAssertEqual(model.coordinatorsConfig?.interactive.runningModel, "sonnet")
        XCTAssertEqual(model.coordinatorsConfig?.interactive.runningEffort, "high")
        XCTAssertEqual(model.coordinatorsConfig?.interactive.restartPending, false)
        XCTAssertNil(model.coordinatorModelRecreateConfirmation)

        model.applyEventForTest(.featureFlagSet(name: "background_coordinator", enabled: true))
        XCTAssertEqual(model.coordinatorsConfig?.background.enabled, true)
    }

    func testPresentationHelpersFormatDefaultsAndBackgroundStatusesHonestly() {
        XCTAssertEqual(CoordinatorSettingsPresentation.modelOptionLabel("opus", defaultValue: "opus"), "Opus (default)")
        XCTAssertEqual(CoordinatorSettingsPresentation.modelOptionLabel("sonnet", defaultValue: "opus"), "Sonnet")
        XCTAssertEqual(CoordinatorSettingsPresentation.effortOptionLabel("default", defaultValue: "default"), "Default (Claude default)")
        XCTAssertEqual(CoordinatorSettingsPresentation.effortOptionLabel("medium", defaultValue: "medium"), "Medium (default)")
        XCTAssertEqual(CoordinatorSettingsPresentation.effortOptionLabel("xhigh", defaultValue: "medium"), "Extra High (xhigh)")

        let legacyBusyBg = CoordinatorConfigStatus(
            model: "sonnet", effort: "medium", configuredModel: "sonnet",
            envOverrideVar: nil, envOverrideValue: nil,
            running: true, runningModel: "opus", runningEffort: nil,
            restartPending: true, busy: true, enabled: true
        )
        XCTAssertEqual(
            CoordinatorSettingsPresentation.runningSummary(legacyBusyBg, lane: .background),
            "opus · effort: unspecified"
        )
        XCTAssertTrue(
            CoordinatorSettingsPresentation.backgroundStatusNote(legacyBusyBg)
                .contains("once idle without interrupting active work")
        )

        let disabledBg = CoordinatorConfigStatus(
            model: "opus", effort: "medium", configuredModel: "opus",
            envOverrideVar: nil, envOverrideValue: nil,
            running: false, runningModel: nil, runningEffort: nil,
            restartPending: false, busy: false, enabled: false
        )
        XCTAssertEqual(
            CoordinatorSettingsPresentation.runningSummary(disabledBg, lane: .background),
            "Disabled (not running)"
        )
        XCTAssertTrue(
            CoordinatorSettingsPresentation.backgroundStatusNote(disabledBg)
                .contains("background_coordinator")
        )
    }

    func testDriverSettingsDecodePresentationAndQuotaEscapeConfirmation() async {
        let client = EngineClient(socketPath: "/tmp/unused-codex-settings-test.sock")
        var events: [EngineEvent] = []
        let exp = XCTestExpectation(description: "decoded driver status")
        client.onEvent = { event in
            events.append(event)
            exp.fulfill()
        }
        client.consumeLineForTesting("""
        {"request_id":"req-driver","payload":{"type":"settings_list","settings":[],"string_settings":[{"key":"coordinator.driver","description":"Driver","default_value":"claude","value":"codex","allowed_values":["claude","codex"],"allows_custom":false},{"key":"coordinator.codex_model","description":"Codex model","default_value":"gpt-6.3-astra","value":"gpt-6.3-astra","allowed_values":["gpt-6.3-astra","gpt-6.2-sol"],"allows_custom":true},{"key":"coordinator.codex_effort","description":"Codex effort","default_value":"medium","value":"high","allowed_values":["default","low","medium","high","xhigh","max"],"allows_custom":false}],"coordinators":{"interactive":{"driver":"codex","configured_driver":"codex","model":"gpt-6.3-astra","effort":"high","configured_model":"gpt-6.3-astra","running":true,"running_driver":"claude","running_model":"opus","running_effort":"default","restart_pending":true,"busy":false,"enabled":true,"native_chat_enabled":true},"background":{"model":"opus","effort":"medium","configured_model":"opus","running":false,"restart_pending":false,"busy":false,"enabled":false}}}}
        """)
        await fulfillment(of: [exp], timeout: 2.0)

        guard case let .settingsList(_, stringSettings, _, coordinators) = events.first,
              let interactive = coordinators?.interactive
        else {
            XCTFail("expected settingsList with interactive coordinators status")
            return
        }
        XCTAssertEqual(stringSettings.map(\.key), [
            CoordinatorSettingKey.interactiveDriver,
            CoordinatorSettingKey.interactiveCodexModel,
            CoordinatorSettingKey.interactiveCodexEffort,
        ])
        XCTAssertEqual(interactive.driver, "codex")
        XCTAssertEqual(interactive.configuredDriver, "codex")
        XCTAssertEqual(interactive.runningDriver, "claude")
        XCTAssertTrue(interactive.nativeChatEnabled)
        XCTAssertTrue(interactive.restartPending)
        XCTAssertEqual(
            CoordinatorSettingsPresentation.desiredSummary(interactive),
            "Codex · gpt-6.3-astra · effort: high"
        )
        XCTAssertEqual(
            CoordinatorSettingsPresentation.runningSummary(interactive, lane: .interactive),
            "Claude · opus · effort: default"
        )
        XCTAssertNil(CoordinatorSettingsPresentation.codexGatingNotice(interactive))

        let gated = CoordinatorConfigStatus(
            driver: "claude",
            configuredDriver: "codex",
            model: "opus",
            effort: "default",
            configuredModel: "opus",
            envOverrideVar: nil,
            envOverrideValue: nil,
            running: true,
            runningDriver: "claude",
            runningModel: "opus",
            runningEffort: "default",
            restartPending: false,
            busy: false,
            enabled: true,
            nativeChatEnabled: false
        )
        XCTAssertTrue(gated.codexGatedByNativeChat)
        XCTAssertNotNil(CoordinatorSettingsPresentation.codexGatingNotice(gated))

        // ChatViewModel stages confirmation for Claude -> Codex and supports forced quota-escape switch.
        let vm = ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        vm.engine.simulateConnectedForTesting = true
        var sent: [[String: Any]] = []
        vm.outboundRecorder = { sent.append($0) }
        vm.coordinatorPaneAttached(EngineCoordinatorAttachRequest(
            sessionName: "boss-coordinator", spawnToken: "tok-claude", model: "opus",
            tmuxProgram: "/usr/bin/tmux", tmuxSocketPath: "/tmp/boss-test.sock",
            newerInstalledClaudeVersion: nil, backend: .chat, effort: "default"
        ))
        vm.applyCoordinatorsConfigSnapshot(coordinators!)
        XCTAssertTrue(vm.coordinatorChat.isCodexTarget)
        let confirmation = try? XCTUnwrap(vm.pendingInteractiveConfigConfirmation)
        XCTAssertEqual(confirmation?.driverChanged, true)
        XCTAssertEqual(confirmation?.dialogTitle, "Switch Picard to Codex?")
        XCTAssertTrue(confirmation?.dialogMessage.contains("zero model calls") == true)

        vm.applyConfirmedInteractiveConfigChange(forceWithoutHandoff: true)
        let recreatePayload = sent.last(where: { ($0["type"] as? String) == "recreate_coordinator" })
        XCTAssertEqual(recreatePayload?["expected_spawn_token"] as? String, "tok-claude")
        XCTAssertEqual(recreatePayload?["force_without_handoff"] as? Bool, true)

        // Return to Claude from a failed Codex startup sends coordinator.driver = claude.
        sent.removeAll()
        vm.applyCoordinatorsConfigSnapshot(CoordinatorsConfigSnapshot(
            interactive: CoordinatorConfigStatus(
                driver: "codex", configuredDriver: "codex", model: "gpt-6.3-astra", effort: "medium",
                configuredModel: "gpt-6.3-astra", envOverrideVar: nil, envOverrideValue: nil,
                running: false, runningDriver: nil, runningModel: nil, runningEffort: nil,
                restartPending: false, busy: false, enabled: true,
                nativeChatEnabled: true
            ),
            background: coordinators!.background
        ))
        vm.returnCoordinatorToClaude()
        let setDriverPayload = sent.last(where: { ($0["type"] as? String) == "set_setting" })
        XCTAssertEqual(setDriverPayload?["key"] as? String, CoordinatorSettingKey.interactiveDriver)
        XCTAssertEqual(setDriverPayload?["value"] as? String, "claude")
    }

    func testReplacementAttachUsesPendingResetTargetDriverAndClearsPrompt() {
        let vm = ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        vm.engine.simulateConnectedForTesting = true
        let staged = CoordinatorConfigStatus(
            driver: "codex",
            configuredDriver: "codex",
            model: "gpt-6.3-astra",
            effort: "high",
            configuredModel: "gpt-6.3-astra",
            envOverrideVar: nil,
            envOverrideValue: nil,
            running: true,
            runningDriver: "claude",
            runningModel: "opus",
            runningEffort: "default",
            restartPending: true,
            busy: false,
            enabled: true,
            nativeChatEnabled: true
        )
        vm.applyCoordinatorsConfigSnapshot(CoordinatorsConfigSnapshot(
            interactive: staged,
            background: CoordinatorConfigStatus(
                model: "opus", effort: "medium", configuredModel: "opus",
                envOverrideVar: nil, envOverrideValue: nil,
                running: false, runningModel: nil, runningEffort: nil,
                restartPending: false, busy: false, enabled: false
            )
        ))
        vm.attachedCoordinatorSpawnToken = "tok-claude"
        vm.attachedCoordinatorModel = "opus"
        vm.attachedCoordinatorEffort = "default"
        vm.pendingCoordinatorReset = ("tok-claude", .modelMismatch)
        vm.coordinatorResetWaiting = true
        vm.coordinatorModelRecreateConfirmation = vm.pendingInteractiveConfigConfirmation
        vm.coordinatorPaneAttachHandler = { _ in .success }

        vm.applyEventForTest(.engineRequest(
            requestId: "attach-replacement",
            request: .attachCoordinatorPane(EngineCoordinatorAttachRequest(
                sessionName: "boss-coordinator", spawnToken: "tok-codex", model: "gpt-6.3-astra",
                tmuxProgram: "/usr/bin/tmux", tmuxSocketPath: "/tmp/boss-test.sock",
                newerInstalledClaudeVersion: nil, backend: .chat, effort: "high"
            ))
        ))

        let interactive = vm.coordinatorsConfig?.interactive
        XCTAssertEqual(interactive?.runningDriver, "codex")
        XCTAssertEqual(interactive?.runningModel, "gpt-6.3-astra")
        XCTAssertEqual(interactive?.runningEffort, "high")
        XCTAssertEqual(interactive?.restartPending, false)
        XCTAssertNil(vm.pendingCoordinatorReset)
        XCTAssertFalse(vm.coordinatorResetWaiting)
        XCTAssertNil(vm.coordinatorModelRecreateConfirmation)
    }

    private func sampleIntSettings(
        inactivityHours: Int64 = 72,
        retentionDays: Int64 = 0
    ) -> [EngineIntSetting] {
        [
            EngineIntSetting(
                key: CoordinatorSettingKey.threadInactivityHours,
                description: "Hours before a coordinator thread expires.",
                defaultValue: 72,
                value: inactivityHours,
                min: 1,
                max: 720
            ),
            EngineIntSetting(
                key: CoordinatorSettingKey.historyRetentionDays,
                description: "Days of coordinator chat history kept. 0 keeps it forever.",
                defaultValue: 0,
                value: retentionDays,
                min: 0,
                max: 3650
            ),
        ]
    }

    func testEngineClientDecodesIntSettingsAndRejectsNonIntegerPayloads() async {
        let client = EngineClient(socketPath: "/tmp/unused-int-settings-test.sock")
        var events: [EngineEvent] = []
        let expectation = XCTestExpectation(description: "decoded int settings wire events")
        client.onEvent = { event in
            events.append(event)
            if events.count == 2 {
                expectation.fulfill()
            }
        }

        let settingsListLine = """
        {"request_id":"req-int-list","payload":{"type":"settings_list","settings":[],"string_settings":[],"int_settings":[{"key":"coordinator.thread_inactivity_hours","description":"Inactivity","default_value":72,"value":48,"min":1,"max":720},{"key":"coordinator.history_retention_days","description":"Retention","default_value":0,"value":90,"min":0,"max":3650},{"key":"bad.bool","description":"Bad bool","default_value":0,"value":true,"min":0,"max":10},{"key":"bad.float","description":"Bad float","default_value":0,"value":1.5,"min":0,"max":10},{"key":"bad.range","description":"Bad range","default_value":5,"value":5,"min":10,"max":1}]}}
        """
        let settingSetLine = """
        {"request_id":"req-int-set","payload":{"type":"setting_set","key":"coordinator.thread_inactivity_hours","enabled":false,"int_value":24}}
        """

        client.consumeLineForTesting(settingsListLine)
        client.consumeLineForTesting(settingSetLine)

        await fulfillment(of: [expectation], timeout: 2.0)

        if case let .settingsList(_, _, intSettings, _) = events[0] {
            XCTAssertEqual(intSettings.count, 2)
            XCTAssertEqual(intSettings[0].key, CoordinatorSettingKey.threadInactivityHours)
            XCTAssertEqual(intSettings[0].defaultValue, 72)
            XCTAssertEqual(intSettings[0].value, 48)
            XCTAssertEqual(intSettings[0].min, 1)
            XCTAssertEqual(intSettings[0].max, 720)
            XCTAssertEqual(intSettings[1].key, CoordinatorSettingKey.historyRetentionDays)
            XCTAssertEqual(intSettings[1].defaultValue, 0)
            XCTAssertEqual(intSettings[1].value, 90)
            XCTAssertEqual(intSettings[1].min, 0)
            XCTAssertEqual(intSettings[1].max, 3650)
        } else {
            XCTFail("expected settingsList, got \(events[0])")
        }

        if case let .settingSet(key, _, value, intValue, _, requestId) = events[1] {
            XCTAssertEqual(key, CoordinatorSettingKey.threadInactivityHours)
            XCTAssertNil(value)
            XCTAssertEqual(intValue, 24)
            XCTAssertEqual(requestId, "req-int-set")
        } else {
            XCTFail("expected settingSet, got \(events[1])")
        }
    }

    func testRejectedAndAcceptedIntSettingsAvoidOptimisticMutationAndHandleDisconnect() {
        let model = ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        var sent: [[String: Any]] = []
        model.outboundRecorder = { sent.append($0) }
        model.engine.simulateConnectedForTesting = true

        model.applyEventForTest(.settingsList(
            settings: [],
            stringSettings: [],
            intSettings: sampleIntSettings(),
            coordinators: nil
        ))

        // Rejected out-of-range write sends int_value only, does not mutate optimistically,
        // and routes the correlated work_error into intSettingErrors without leaking to workErrorMessage.
        model.setEngineIntSetting(key: CoordinatorSettingKey.threadInactivityHours, value: 999)
        XCTAssertEqual(sent.last?["type"] as? String, "set_setting")
        XCTAssertEqual(sent.last?["key"] as? String, CoordinatorSettingKey.threadInactivityHours)
        XCTAssertEqual((sent.last?["int_value"] as? NSNumber)?.int64Value, 999)
        XCTAssertNil(sent.last?["enabled"])
        XCTAssertNil(sent.last?["value"])
        XCTAssertEqual(model.intSetting(for: CoordinatorSettingKey.threadInactivityHours)?.value, 72)
        XCTAssertTrue(model.pendingIntSettingKeys.contains(CoordinatorSettingKey.threadInactivityHours))
        guard let reqID = model.pendingIntSettingRequests.keys.first else {
            XCTFail("expected pending int setting request ID")
            return
        }
        let rejection = "setting \"coordinator.thread_inactivity_hours\" must be between 1 and 720, got 999"
        model.applyEventForTest(.workError(message: rejection, requestId: reqID))
        XCTAssertEqual(model.intSetting(for: CoordinatorSettingKey.threadInactivityHours)?.value, 72)
        XCTAssertEqual(model.intSettingErrors[CoordinatorSettingKey.threadInactivityHours], rejection)
        XCTAssertFalse(model.pendingIntSettingKeys.contains(CoordinatorSettingKey.threadInactivityHours))
        XCTAssertNil(model.workErrorMessage)

        // Accepted write commits new value and clears inline error.
        model.setEngineIntSetting(key: CoordinatorSettingKey.historyRetentionDays, value: 90)
        let retentionReqID = model.pendingIntSettingRequests.keys.first
        model.intSettingErrors[CoordinatorSettingKey.historyRetentionDays] = "stale error"
        model.applyEventForTest(.settingSet(
            key: CoordinatorSettingKey.historyRetentionDays,
            enabled: false,
            value: nil,
            intValue: 90,
            coordinators: nil,
            requestId: retentionReqID
        ))
        XCTAssertEqual(model.intSetting(for: CoordinatorSettingKey.historyRetentionDays)?.value, 90)
        XCTAssertNil(model.intSettingErrors[CoordinatorSettingKey.historyRetentionDays])
        XCTAssertTrue(model.pendingIntSettingKeys.isEmpty)

        // Disconnect settles any in-flight integer setting write with an inline error.
        model.setEngineIntSetting(key: CoordinatorSettingKey.threadInactivityHours, value: 48)
        XCTAssertTrue(model.pendingIntSettingKeys.contains(CoordinatorSettingKey.threadInactivityHours))
        model.disconnectIntSettingEdits()
        XCTAssertTrue(model.pendingIntSettingKeys.isEmpty)
        XCTAssertEqual(model.intSetting(for: CoordinatorSettingKey.threadInactivityHours)?.value, 72)
        XCTAssertEqual(
            model.intSettingErrors[CoordinatorSettingKey.threadInactivityHours],
            "Connection lost before the setting change was confirmed."
        )
    }

    func testIntSettingPresentationHelpersFormatUnitsAndKeepForeverDefault() {
        let inactivity = sampleIntSettings()[0]
        let retention = sampleIntSettings()[1]
        XCTAssertEqual(CoordinatorSettingsPresentation.intSettingUnitLabel(1, singular: "hour", plural: "hours"), "hour")
        XCTAssertEqual(CoordinatorSettingsPresentation.intSettingUnitLabel(72, singular: "hour", plural: "hours"), "hours")
        XCTAssertEqual(
            CoordinatorSettingsPresentation.intSettingRangeHint(
                inactivity,
                singularUnit: "hour",
                pluralUnit: "hours"
            ),
            "Default: 72 hours (1–720)."
        )
        XCTAssertEqual(
            CoordinatorSettingsPresentation.intSettingRangeHint(
                retention,
                singularUnit: "day",
                pluralUnit: "days",
                zeroLabel: "Keep forever"
            ),
            "0 = Keep forever. Default: 0 (Keep forever) (0–3650)."
        )
    }

    func testHistoryRetentionChangeRequiresConfirmationWhenShortening() {
        XCTAssertTrue(
            CoordinatorSettingsPresentation.historyRetentionChangeRequiresConfirmation(saved: 0, proposed: 90),
            "perpetual (0) to a finite window must confirm"
        )
        XCTAssertTrue(
            CoordinatorSettingsPresentation.historyRetentionChangeRequiresConfirmation(saved: 90, proposed: 9),
            "a shorter finite window must confirm"
        )
        XCTAssertFalse(
            CoordinatorSettingsPresentation.historyRetentionChangeRequiresConfirmation(saved: 9, proposed: 90),
            "lengthening a finite window must not confirm"
        )
        XCTAssertFalse(
            CoordinatorSettingsPresentation.historyRetentionChangeRequiresConfirmation(saved: 90, proposed: 0),
            "returning to perpetual (0) must not confirm"
        )
        XCTAssertFalse(
            CoordinatorSettingsPresentation.historyRetentionChangeRequiresConfirmation(saved: 0, proposed: 0)
        )
        XCTAssertEqual(
            CoordinatorSettingsPresentation.historyRetentionConfirmMessage(days: 9),
            "Keep only 9 days of coordinator chat history? Older turns, search rows, thread tags, and unreferenced images will be permanently deleted. Replay cannot restore them."
        )
        XCTAssertEqual(
            CoordinatorSettingsPresentation.historyRetentionConfirmMessage(days: 1),
            "Keep only 1 day of coordinator chat history? Older turns, search rows, thread tags, and unreferenced images will be permanently deleted. Replay cannot restore them."
        )
    }
}
