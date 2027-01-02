import Darwin
import XCTest
import os
@testable import Boss

/// The app side of OpenRouter's traffic share, maximum workers and weekly
/// dollar limit: what it writes to the engine and how it reads the replies.
final class OpenRouterControlsTests: XCTestCase {
    func testEditingAnotherShareKeepsOpenRouterInTheWrittenSplit() throws {
        let stored: [String: Any] = ["grok": 0, "claude": 80, "codex": 0, "agy": 0, "openrouter": 20]
        let split = try XCTUnwrap(DriverTrafficSplit.decode(stored))
        XCTAssertEqual(split.openrouter, 20)

        let edited = split.adjusting(.codex, to: 30)
        XCTAssertEqual(edited.openrouter, 20)
        XCTAssertEqual(edited.claude, 50)
        XCTAssertTrue(edited.isValid)
    }

    func testShareDefaultsToZeroAndOffForOlderEngines() throws {
        let split = try XCTUnwrap(
            DriverTrafficSplit.decode(["grok": 0, "claude": 100, "codex": 0, "agy": 0]))
        XCTAssertEqual(split.openrouter, 0)
        XCTAssertEqual(DriverTrafficSplit.engineDefault.openrouter, 0)
        XCTAssertNil(DriverTrafficSplit.decode(["grok": 0, "claude": 100, "codex": 0, "agy": 0, "openrouter": "x"]))

        var levels: [String: Any] = [
            "claude": "normal", "codex": "off", "grok": "off", "agy": "off",
            "agy-3p": "off", "kiro": "off", "bedrock": "off",
        ]
        func decodedLevels() -> DriverTrafficLevels? {
            DriverTrafficLevelsStatus.decode(from: ["levels": levels]).levels
        }
        XCTAssertEqual(decodedLevels()?.openrouter, .off)
        levels["openrouter"] = "a_little"
        XCTAssertEqual(decodedLevels()?.openrouter, .aLittle)
        levels["openrouter"] = "plenty"
        XCTAssertNil(decodedLevels())
    }

    func testEngineClientWritesOpenRouterSettingsAndReadsThemBack() throws {
        let directory = ProcessInfo.processInfo.environment["TEST_TMPDIR"] ?? NSTemporaryDirectory()
        let path = "\(directory)/openrouter-\(UUID().uuidString.prefix(8)).sock"
        defer { unlink(path) }
        let server = try TestSocketServer(path: path)
        let client = EngineClient(socketPath: path)
        let connected = expectation(description: "connected")
        let received = expectation(description: "reply")
        let value = OSAllocatedUnfairLock<(DriverEffectiveRouting, DriverTrafficLevelsStatus)?>(initialState: nil)
        client.onEvent = { event in
            switch event {
            case .connected: connected.fulfill()
            case .driverTrafficSplitResult(_, let routing, let levels, _):
                value.withLock { $0 = (routing, levels) }
                received.fulfill()
            default: break
            }
        }
        client.start()
        defer { client.stop() }
        let peer = try XCTUnwrap(server.accept(timeout: 5))
        defer { peer.close() }
        wait(for: [connected], timeout: 5)

        func written() throws -> [String: Any] {
            let line = try XCTUnwrap(peer.readLine(timeout: 5))
            let envelope = try XCTUnwrap(JSONSerialization.jsonObject(with: line) as? [String: Any])
            return try XCTUnwrap(envelope["payload"] as? [String: Any])
        }

        client.sendSetDriverTrafficLevel(driver: .openrouter, level: .aLittle)
        var payload = try written()
        XCTAssertEqual(payload["type"] as? String, "set_driver_traffic_level")
        XCTAssertEqual(payload["driver"] as? String, "openrouter")
        XCTAssertEqual(payload["level"] as? String, "a_little")

        client.sendSetOpenRouterMaxWorkers(3)
        payload = try written()
        XCTAssertEqual(payload["type"] as? String, "set_open_router_max_workers")
        XCTAssertEqual(payload["max_workers"] as? Int, 3)

        client.sendSetOpenRouterWeeklyBudget(limitUsd: 25)
        payload = try written()
        XCTAssertEqual(payload["type"] as? String, "set_open_router_weekly_budget")
        XCTAssertEqual(payload["limit_usd"] as? Int, 25)

        var reply = try JSONSerialization.data(withJSONObject: [
            "payload": [
                "type": "driver_traffic_split_result",
                "split": ["grok": 0, "claude": 90, "codex": 0, "agy": 0, "openrouter": 10],
                "levels": [
                    "claude": "normal", "codex": "off", "grok": "off", "agy": "off",
                    "agy-3p": "off", "kiro": "off", "bedrock": "off", "openrouter": "a_little",
                ],
                "openrouter_max_workers": ["max_workers": 3, "upper_bound": 8],
                "openrouter_budget": [
                    "week_key": "2026-12-28",
                    "limit_usd": 25,
                    "spent_microusd": 4_000_000,
                    "token_usage": [
                        "total_tokens": 12_500_000,
                        "cached_tokens": 11_000_000,
                        "runs_without_tokens": 1,
                    ],
                    "state": "ok",
                    "held": false,
                    "resets_at_epoch_s": 1_799_049_600,
                ],
            ],
        ])
        reply.append(0x0A)
        peer.sendBytes(reply)
        wait(for: [received], timeout: 5)

        let decoded = try XCTUnwrap(value.withLock { $0 })
        XCTAssertEqual(decoded.1.levels?.openrouter, .aLittle)
        XCTAssertEqual(decoded.0.openrouterMaxWorkers, OpenRouterMaxWorkersSetting(maxWorkers: 3, upperBound: 8))
        XCTAssertEqual(decoded.0.openrouterBudget?.limitUsd, 25)
        XCTAssertEqual(decoded.0.openrouterBudget?.tokenUsage?.totalTokens, 12_500_000)
        XCTAssertEqual(decoded.0.openrouterBudget?.tokenUsage?.runsWithoutTokens, 1)
        let spendLine = decoded.0.openrouterBudget.map { DriverSpendLimit(openrouter: $0).line(now: Date()) } ?? ""
        XCTAssertTrue(spendLine.contains("$4.00 of $25 (16%)"), spendLine)
    }

    func testSpendWordingCoversEstimatedUnavailableAndHeld() {
        var budget = OpenRouterWeeklyBudgetStatus(
            limitUsd: 10, spentMicrousd: 4_200_000, estimatedMicrousd: 0,
            state: .ok, resetsAtEpochS: 1_799_049_600)
        XCTAssertFalse(DriverSpendLimit(openrouter: budget).isEstimated)

        budget.estimatedMicrousd = 310_000
        budget.reservedMicrousd = 500_000
        budget.unmeasuredRuns = 1
        var spend = DriverSpendLimit(openrouter: budget)
        XCTAssertTrue(spend.isEstimated)
        XCTAssertTrue(spend.line(now: Date()).contains("$4.20 est. of $10 (42%)"), spend.line(now: Date()))

        budget.spendIncomplete = true
        budget.spentMicrousd = nil
        budget.limitUsd = nil
        budget.state = .unavailable
        spend = DriverSpendLimit(openrouter: budget)
        XCTAssertFalse(spend.showsBar)
        XCTAssertTrue(spend.line(now: Date()).contains("Weekly: spend unavailable"), spend.line(now: Date()))
        XCTAssertEqual(spend.state.label, "Spend unavailable")
    }

    @MainActor
    func testSwitchesDefaultOnUntilTheEngineSaysOff() {
        let model = ChatViewModel(socketPath: "/tmp/boss-openrouter-flags-\(UUID().uuidString.prefix(8)).sock")
        XCTAssertTrue(model.isOpenRouterTrafficAllocationEnabled)
        XCTAssertTrue(model.isOpenRouterWeeklyBudgetEnabled)
        model.featureFlags = ["openrouter_traffic_allocation", "openrouter_weekly_budget"].map {
            FeatureFlag(
                name: $0, description: "", category: "dispatch", defaultEnabled: true,
                enabled: false, capabilityPresent: true)
        }
        XCTAssertFalse(model.isOpenRouterTrafficAllocationEnabled)
        XCTAssertFalse(model.isOpenRouterWeeklyBudgetEnabled)
    }

    func testConditionsHaveReadableTitlesAndOnlyTheHoldIsAnError() {
        func condition(_ kind: String) -> EngineCondition {
            EngineCondition(
                kind: kind, scopeKind: "driver", scopeTarget: "openrouter", sinceEpochS: 0,
                lastSeenEpochS: 0, evidence: "", recommendedHandling: "")
        }
        let near = condition("openrouter_budget_near_limit")
        let held = condition("openrouter_budget_held")
        XCTAssertEqual(near.kindTitle, "OpenRouter Weekly Limit Near")
        XCTAssertEqual(held.kindTitle, "OpenRouter Weekly Limit Held")
        XCTAssertFalse(near.isErrorSeverity)
        XCTAssertTrue(held.isErrorSeverity)
    }
}
