import XCTest
@testable import Boss

final class CoordinatorBackendAttachTests: XCTestCase {
    @MainActor
    func testAttachChatBackendSkipsTerminalViewerAndTearsDownExistingTerminalSession() {
        let model = BossPaneModel()
        XCTAssertEqual(model.activeBackend, .terminal)
        XCTAssertNil(model.session)
        XCTAssertNil(model.retainedTerminalReattachRequestForTesting)

        // First attach as terminal: installs a Ghostty terminal viewer and
        // retains the validated terminal request for reattachment.
        let terminalRequest = EngineCoordinatorAttachRequest(
            sessionName: "boss-coordinator",
            spawnToken: "tok-term",
            model: "opus",
            tmuxProgram: "/opt/homebrew/bin/tmux",
            tmuxSocketPath: "/tmp/boss-test.tmux.sock",
            newerInstalledClaudeVersion: nil,
            backend: .terminal
        )
        let terminalResult = model.attach(terminalRequest)
        guard case .success = terminalResult else {
            return XCTFail("expected terminal attach to succeed, got \(terminalResult)")
        }
        XCTAssertEqual(model.activeBackend, .terminal)
        XCTAssertNotNil(model.session)
        XCTAssertEqual(model.retainedTerminalReattachRequestForTesting, terminalRequest)

        // Next attach as chat: must tear down the terminal viewer, clear the
        // retained terminal reattach request, and succeed without starting a
        // Ghostty client against the agent-host pane.
        let chatResult = model.attach(EngineCoordinatorAttachRequest(
            sessionName: "boss-coordinator",
            spawnToken: "tok-chat",
            model: "opus",
            tmuxProgram: "/opt/homebrew/bin/tmux",
            tmuxSocketPath: "/tmp/boss-test.tmux.sock",
            newerInstalledClaudeVersion: nil,
            backend: .chat
        ))
        guard case .success = chatResult else {
            return XCTFail("expected chat attach to succeed, got \(chatResult)")
        }
        XCTAssertEqual(model.activeBackend, .chat)
        XCTAssertNil(model.session)
        XCTAssertNil(model.retainedTerminalReattachRequestForTesting)

        // Switching back to terminal installs a fresh viewer and retains the
        // new validated terminal request.
        let backToTerminalRequest = EngineCoordinatorAttachRequest(
            sessionName: "boss-coordinator",
            spawnToken: "tok-term-2",
            model: "opus",
            tmuxProgram: "/opt/homebrew/bin/tmux",
            tmuxSocketPath: "/tmp/boss-test.tmux.sock",
            newerInstalledClaudeVersion: nil,
            backend: .terminal
        )
        let backToTerminal = model.attach(backToTerminalRequest)
        guard case .success = backToTerminal else {
            return XCTFail("expected return to terminal attach to succeed, got \(backToTerminal)")
        }
        XCTAssertEqual(model.activeBackend, .terminal)
        XCTAssertNotNil(model.session)
        XCTAssertEqual(model.retainedTerminalReattachRequestForTesting, backToTerminalRequest)
    }

    @MainActor
    func testPendingTerminalReattachDoesNotResurrectViewerAfterChatAttach() async {
        let model = BossPaneModel(reattachBaseBackoffSeconds: 0.05)

        let terminalRequest = EngineCoordinatorAttachRequest(
            sessionName: "boss-coordinator",
            spawnToken: "tok-term-reattach",
            model: "opus",
            tmuxProgram: "/opt/homebrew/bin/tmux",
            tmuxSocketPath: "/tmp/boss-test.tmux.sock",
            newerInstalledClaudeVersion: nil,
            backend: .terminal
        )
        guard case .success = model.attach(terminalRequest) else {
            return XCTFail("expected initial terminal attach to succeed")
        }
        guard let initialSession = model.session else {
            return XCTFail("expected initial terminal session")
        }

        // First verify that onChildExited actually schedules and completes a
        // terminal viewer reattach within the backoff window when staying on
        // the terminal backend.
        initialSession.onChildExited?()
        try? await Task.sleep(nanoseconds: 150_000_000)
        guard let rebuiltSession = model.session else {
            return XCTFail("expected terminal viewer to reattach after child exit")
        }
        XCTAssertNotEqual(rebuiltSession.id, initialSession.id)

        // Now trigger another viewer exit, yield so the delayed reattach Task
        // is scheduled, and switch to .chat before the backoff elapses.
        rebuiltSession.onChildExited?()
        try? await Task.sleep(nanoseconds: 10_000_000)

        let chatRequest = EngineCoordinatorAttachRequest(
            sessionName: "boss-coordinator",
            spawnToken: "tok-chat-after-exit",
            model: "opus",
            tmuxProgram: "/opt/homebrew/bin/tmux",
            tmuxSocketPath: "/tmp/boss-test.tmux.sock",
            newerInstalledClaudeVersion: nil,
            backend: .chat
        )
        guard case .success = model.attach(chatRequest) else {
            return XCTFail("expected chat attach to succeed")
        }
        XCTAssertEqual(model.activeBackend, .chat)
        XCTAssertNil(model.session)

        // Wait past the backoff window (second exit uses 2x = 0.10s) and also
        // fire a stale exit callback from the old terminal session. Neither
        // the cancelled delayed Task nor a late exit callback may install a
        // terminal viewer over the chat backend.
        rebuiltSession.onChildExited?()
        try? await Task.sleep(nanoseconds: 250_000_000)
        XCTAssertEqual(model.activeBackend, .chat)
        XCTAssertNil(model.session)
        XCTAssertNil(model.retainedTerminalReattachRequestForTesting)
    }

    @MainActor
    func testInvalidTerminalAttachDoesNotRetainRequestOrCorruptExistingSession() {
        let model = BossPaneModel()

        // Invalid terminal requests on a fresh model must not be retained.
        let relativeTmux = EngineCoordinatorAttachRequest(
            sessionName: "boss-coordinator",
            spawnToken: "tok-bad-tmux",
            model: "opus",
            tmuxProgram: "tmux",
            tmuxSocketPath: "/tmp/boss-test.tmux.sock",
            newerInstalledClaudeVersion: nil,
            backend: .terminal
        )
        guard case .failure = model.attach(relativeTmux) else {
            return XCTFail("expected relative tmuxProgram to fail")
        }
        XCTAssertNil(model.session)
        XCTAssertNil(model.retainedTerminalReattachRequestForTesting)

        // Establish a valid terminal session.
        let validTerminal = EngineCoordinatorAttachRequest(
            sessionName: "boss-coordinator",
            spawnToken: "tok-valid",
            model: "opus",
            tmuxProgram: "/opt/homebrew/bin/tmux",
            tmuxSocketPath: "/tmp/boss-test.tmux.sock",
            newerInstalledClaudeVersion: nil,
            backend: .terminal
        )
        guard case .success = model.attach(validTerminal) else {
            return XCTFail("expected valid terminal attach to succeed")
        }
        let originalSessionId = model.session?.id
        XCTAssertNotNil(originalSessionId)
        XCTAssertEqual(model.retainedTerminalReattachRequestForTesting, validTerminal)

        // Subsequent invalid terminal requests must fail without overwriting
        // the previously validated reattach request or tearing down the viewer.
        let emptySocket = EngineCoordinatorAttachRequest(
            sessionName: "boss-coordinator",
            spawnToken: "tok-bad-socket",
            model: "opus",
            tmuxProgram: "/opt/homebrew/bin/tmux",
            tmuxSocketPath: "",
            newerInstalledClaudeVersion: nil,
            backend: .terminal
        )
        guard case .failure = model.attach(emptySocket) else {
            return XCTFail("expected empty tmuxSocketPath to fail")
        }
        XCTAssertEqual(model.activeBackend, .terminal)
        XCTAssertEqual(model.session?.id, originalSessionId)
        XCTAssertEqual(model.retainedTerminalReattachRequestForTesting, validTerminal)

        guard case .failure = model.attach(relativeTmux) else {
            return XCTFail("expected relative tmuxProgram to fail")
        }
        XCTAssertEqual(model.activeBackend, .terminal)
        XCTAssertEqual(model.session?.id, originalSessionId)
        XCTAssertEqual(model.retainedTerminalReattachRequestForTesting, validTerminal)
    }

    func testAttachRequestDefaultsBackendToTerminal() {
        let request = EngineCoordinatorAttachRequest(
            sessionName: "boss-coordinator",
            spawnToken: "tok-default",
            model: "opus",
            tmuxProgram: "/opt/homebrew/bin/tmux",
            tmuxSocketPath: "/tmp/boss-test.tmux.sock",
            newerInstalledClaudeVersion: nil
        )
        XCTAssertEqual(request.backend, .terminal)
    }

    @MainActor
    func testEngineClientDecodesBackendFieldAndDefaultsOmittedToTerminal() async {
        let client = EngineClient(socketPath: "/tmp/unused-coordinator-backend-test.sock")
        var received: [EngineCoordinatorAttachRequest] = []
        let expectation = XCTestExpectation(description: "decoded three attach_coordinator_pane requests")
        client.onEvent = { event in
            if case let .engineRequest(_, .attachCoordinatorPane(req)) = event {
                received.append(req)
                if received.count == 3 {
                    expectation.fulfill()
                }
            }
        }

        let chatLine = """
        {"request_id":null,"payload":{"type":"engine_request","request_id":"r1","request":{"kind":"attach_coordinator_pane","session_name":"boss-coordinator","spawn_token":"tok-1","model":"opus","tmux_program":"/opt/homebrew/bin/tmux","tmux_socket_path":"/tmp/t.sock","backend":"chat"}}}
        """
        let terminalLine = """
        {"request_id":null,"payload":{"type":"engine_request","request_id":"r2","request":{"kind":"attach_coordinator_pane","session_name":"boss-coordinator","spawn_token":"tok-2","model":"opus","tmux_program":"/opt/homebrew/bin/tmux","tmux_socket_path":"/tmp/t.sock","backend":"terminal"}}}
        """
        let legacyLine = """
        {"request_id":null,"payload":{"type":"engine_request","request_id":"r3","request":{"kind":"attach_coordinator_pane","session_name":"boss-coordinator","spawn_token":"tok-3","model":"opus","tmux_program":"/opt/homebrew/bin/tmux","tmux_socket_path":"/tmp/t.sock"}}}
        """
        client.consumeLineForTesting(chatLine)
        client.consumeLineForTesting(terminalLine)
        client.consumeLineForTesting(legacyLine)

        await fulfillment(of: [expectation], timeout: 2.0)
        XCTAssertEqual(received.count, 3)
        XCTAssertEqual(received[0].backend, .chat)
        XCTAssertEqual(received[0].spawnToken, "tok-1")
        XCTAssertEqual(received[1].backend, .terminal)
        XCTAssertEqual(received[1].spawnToken, "tok-2")
        XCTAssertEqual(received[2].backend, .terminal)
        XCTAssertEqual(received[2].spawnToken, "tok-3")
    }

    @MainActor
    func testEngineClientRejectsExplicitlyUnknownBackendValues() async {
        let client = EngineClient(socketPath: "/tmp/unused-coordinator-backend-unknown-test.sock")
        client.simulateConnectedForTesting = true

        var attached: [EngineCoordinatorAttachRequest] = []
        var errors: [String] = []
        var outboundRequestIds: [String] = []
        let expectation = XCTestExpectation(description: "rejected four invalid backend values")

        client.outboundRecorder = { payload in
            if payload["type"] as? String == "engine_response",
               let requestId = payload["request_id"] as? String,
               let response = payload["response"] as? [String: Any],
               response["kind"] as? String == "attach_coordinator_pane",
               let result = response["result"] as? [String: Any],
               result["Err"] != nil {
                outboundRequestIds.append(requestId)
            }
        }
        client.onEvent = { event in
            switch event {
            case let .engineRequest(_, .attachCoordinatorPane(req)):
                attached.append(req)
            case let .error(message, _):
                errors.append(message)
                if errors.count == 4 {
                    expectation.fulfill()
                }
            default:
                break
            }
        }

        let cases: [(String, String)] = [
            ("r-unknown", "\"acp\""),
            ("r-empty", "\"\""),
            ("r-null", "null"),
            ("r-number", "42"),
        ]
        for (reqId, backendLiteral) in cases {
            let line = """
            {"request_id":null,"payload":{"type":"engine_request","request_id":"\(reqId)","request":{"kind":"attach_coordinator_pane","session_name":"boss-coordinator","spawn_token":"tok-\(reqId)","model":"opus","tmux_program":"/opt/homebrew/bin/tmux","tmux_socket_path":"/tmp/t.sock","backend":\(backendLiteral)}}}
            """
            client.consumeLineForTesting(line)
        }

        await fulfillment(of: [expectation], timeout: 2.0)
        XCTAssertTrue(attached.isEmpty, "unknown backend values must not fall back to terminal")
        XCTAssertEqual(errors.count, 4)
        for error in errors {
            XCTAssertTrue(error.contains("unknown coordinator backend"), "unexpected error: \(error)")
        }
        XCTAssertEqual(outboundRequestIds, ["r-unknown", "r-empty", "r-null", "r-number"])
    }

    @MainActor
    func testEngineClientDecodesAdapterUpdateVersionAndViewModelTracksSetting() async throws {
        let client = EngineClient(socketPath: "/tmp/unused-coordinator-adapter-update-test.sock")
        var received: [EngineCoordinatorAttachRequest] = []
        let expectation = XCTestExpectation(description: "decoded attach_coordinator_pane with adapter version")
        client.onEvent = { event in
            if case let .engineRequest(_, .attachCoordinatorPane(req)) = event {
                received.append(req)
                expectation.fulfill()
            }
        }

        let line = """
        {"request_id":null,"payload":{"type":"engine_request","request_id":"r-upg","request":{"kind":"attach_coordinator_pane","session_name":"boss-coordinator","spawn_token":"tok-upg","model":"opus","tmux_program":"/opt/homebrew/bin/tmux","tmux_socket_path":"/tmp/t.sock","coordinator_update_available_version":"2.1.337","coordinator_adapter_update_available_version":"0.110.0-boss.3","backend":"chat"}}}
        """
        client.consumeLineForTesting(line)
        await fulfillment(of: [expectation], timeout: 2.0)

        let req = try XCTUnwrap(received.first)
        XCTAssertEqual(req.newerInstalledClaudeVersion, "2.1.337")
        XCTAssertEqual(req.newerInstalledAdapterVersion, "0.110.0-boss.3")
        XCTAssertEqual(req.backend, .chat)

        let vm = ChatViewModel(socketPath: "/tmp/unused-coordinator-adapter-vm-test.sock")
        XCTAssertFalse(vm.hasCoordinatorUpdateAvailable)
        XCTAssertTrue(vm.isCoordinatorAutoUpgradeEnabled, "matches engine default before settings arrive")

        vm.coordinatorPaneAttached(req)
        XCTAssertEqual(vm.coordinatorUpdateAvailable, "2.1.337")
        XCTAssertEqual(vm.coordinatorAdapterUpdateAvailable, "0.110.0-boss.3")
        XCTAssertTrue(vm.hasCoordinatorUpdateAvailable)

        vm.engineSettings = [
            EngineSetting(
                key: "coordinator.auto_upgrade_when_idle",
                description: "Automatically upgrade the coordinator chat session while idle.",
                defaultEnabled: true,
                enabled: false
            ),
        ]
        XCTAssertFalse(vm.isCoordinatorAutoUpgradeEnabled)

        vm.coordinatorPaneAttached(EngineCoordinatorAttachRequest(
            sessionName: "boss-coordinator",
            spawnToken: "tok-upg-2",
            model: "opus",
            tmuxProgram: "/opt/homebrew/bin/tmux",
            tmuxSocketPath: "/tmp/t.sock",
            newerInstalledClaudeVersion: nil,
            newerInstalledAdapterVersion: "0.110.0-boss.4",
            backend: .chat
        ))
        XCTAssertNil(vm.coordinatorUpdateAvailable)
        XCTAssertEqual(vm.coordinatorAdapterUpdateAvailable, "0.110.0-boss.4")
        XCTAssertTrue(vm.hasCoordinatorUpdateAvailable)
    }
}
