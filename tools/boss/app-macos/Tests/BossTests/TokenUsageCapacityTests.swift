import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class TokenUsageCapacityTests: XCTestCase {
    func testCodexWindowLabelsUseDurationsInsteadOfSlotOrder() {
        XCTAssertEqual(RouteCapacityFormatter.windowLabel("codex:primary", windowMinutes: 300), "5-hour")
        XCTAssertEqual(RouteCapacityFormatter.windowLabel("codex:secondary", windowMinutes: 10_080), "Weekly")
        XCTAssertEqual(RouteCapacityFormatter.windowLabel("codex:primary", windowMinutes: 10_080), "Weekly")
        XCTAssertEqual(RouteCapacityFormatter.windowLabel("codex:secondary", windowMinutes: 300), "5-hour")
        XCTAssertEqual(RouteCapacityFormatter.windowLabel("codex:primary", windowMinutes: 90), "90-minute")
        XCTAssertEqual(RouteCapacityFormatter.windowLabel("codex:secondary", windowMinutes: 1_440), "Daily")
        XCTAssertEqual(RouteCapacityFormatter.windowLabel("codex:primary", windowMinutes: 2_880), "2-day")
        XCTAssertEqual(RouteCapacityFormatter.windowLabel("codex:primary"), "Primary window")
        XCTAssertEqual(RouteCapacityFormatter.windowLabel("codex:secondary", windowMinutes: 0), "Secondary window")
        XCTAssertEqual(RouteCapacityFormatter.windowLabel("codex:individual"), "Individual spending limit")
        XCTAssertEqual(RouteCapacityFormatter.windowLabel("review-model:primary", windowMinutes: 300), "review-model · 5-hour")
        XCTAssertEqual(RouteCapacityFormatter.windowLabel("review-model:secondary", windowMinutes: 10_080), "review-model · Weekly")
        XCTAssertEqual(RouteCapacityFormatter.windowLabel("review-model:individual"), "review-model · Individual spending limit")
        XCTAssertEqual(RouteCapacityFormatter.windowLabel("Current week"), "Current week")
        XCTAssertEqual(RouteCapacityFormatter.windowLabel("3p-weekly"), "Third-party Weekly")
    }

    func testWindowDurationDecodesAndIsOptionalForOlderEngines() throws {
        let window = RouterStateFixtures.window(id: "codex:secondary", windowMinutes: 10_080)
        let encoder = JSONEncoder()
        encoder.keyEncodingStrategy = .convertToSnakeCase
        var wire = try XCTUnwrap(JSONSerialization.jsonObject(with: encoder.encode(window)) as? [String: Any])
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let decoded = try decoder.decode(RouteWindowState.self, from: JSONSerialization.data(withJSONObject: wire))
        XCTAssertEqual(decoded.windowMinutes, 10_080)
        wire.removeValue(forKey: "window_minutes")
        let older = try decoder.decode(RouteWindowState.self, from: JSONSerialization.data(withJSONObject: wire))
        XCTAssertNil(older.windowMinutes)
    }

    func testRouterStateDecodesCreditCoverageWindowsAndClasses() throws {
        let wire: [String: Any] = [
            "type": "router_state",
            "report": [
                "generated_at_epoch_s": 100,
                "policy_digest": "v1:test",
                "drivers": [[
                    "driver": "claude",
                    "enabled": true,
                    "health": "healthy",
                    "holds": [["reason": "cooldown", "next_eligible_at": 500]],
                    "concurrency": NSNull(),
                    "credit_coverage": ["enabled": true, "available": true],
                    "running_workers": 2,
                    "band": "open",
                    "sustainable_workers_milli": 1_200,
                    "allowances": [[
                        "allowance": "claude",
                        "consumers": ["claude"],
                        "running_workers": 2,
                        "band": "open",
                        "sustainable_workers_milli": 1_200,
                        "windows": [[
                            "id": "plan-credits",
                            "role": "pacing",
                            "status": "fresh",
                            "included_budget": "available",
                            "observed_at_epoch_s": 90,
                            "used_bps": 2_055,
                            "credits_used_milli": 20_280,
                            "credits_total_milli": 9_326_000,
                            "resets_at_epoch_s": NSNull(),
                            "resets_at_date": "2027-01-01",
                            "reset_is_bound": true,
                            "burn_bps_per_worker_hour": 815,
                            "credit_burn_milli_per_worker_hour": NSNull(),
                            "burn_source": "prior",
                        ]],
                    ]],
                ]],
                "single_driver_classes": [["work_class": "review_guide", "driver": "codex"]],
            ],
        ]
        let report = try XCTUnwrap(RouterStateReport.parse(wire["report"]!))
        XCTAssertEqual(report.generatedAtEpochS, 100)
        let driver = try XCTUnwrap(report.drivers.first)
        XCTAssertEqual(driver.driver, "claude")
        XCTAssertEqual(driver.creditCoverage, RouteCreditCoverage(enabled: true, available: true))
        XCTAssertEqual(driver.holds.first?.nextEligibleAt, 500)
        let window = try XCTUnwrap(driver.allowances.first?.windows.first)
        XCTAssertEqual(window.usedBps, 2_055)
        XCTAssertEqual(window.creditsUsedMilli, 20_280)
        XCTAssertTrue(window.resetIsBound)
        XCTAssertEqual(window.resetsAtDate, "2027-01-01")
        XCTAssertEqual(window.burnBpsPerWorkerHour, 815)
        XCTAssertEqual(report.singleDriverClasses.first?.driver, "codex")

        // An older engine omits credit_coverage; decoding must still succeed.
        var older = wire["report"] as! [String: Any]
        var olderDriver = (older["drivers"] as! [[String: Any]])[0]
        olderDriver.removeValue(forKey: "credit_coverage")
        older["drivers"] = [olderDriver]
        let decoded = try XCTUnwrap(RouterStateReport.parse(older))
        XCTAssertNil(decoded.drivers.first?.creditCoverage)
    }

    func testUnknownCapacityNeverFormatsAsZero() {
        var window = RouterStateFixtures.window(
            id: "weekly",
            status: "unavailable",
            includedBudget: "unknown",
            observedAtEpochS: 0,
            usedBps: 10_000,
            resetsAtEpochS: nil
        )
        XCTAssertEqual(RouteCapacityFormatter.usedLabel(window), "No reading")
        XCTAssertEqual(RouteCapacityFormatter.resetLine(window), "Reset unknown")
        XCTAssertFalse(RouteCapacityFormatter.hasReading(window))

        window.status = "reset_sentinel"
        XCTAssertEqual(RouteCapacityFormatter.usedLabel(window), "No reset reported")

        window.status = "fresh"
        window.usedBps = 0
        XCTAssertEqual(RouteCapacityFormatter.usedLabel(window), "0%")
        window.usedBps = 2_055
        XCTAssertEqual(RouteCapacityFormatter.usedLabel(window), "20.55%")
    }

    func testFormattingCoversCreditsWorkersAndBurn() {
        let kiroWindow = RouterStateFixtures.window(
            id: "plan-credits",
            usedBps: 22,
            creditsUsedMilli: 20_280,
            creditsTotalMilli: 9_326_000,
            resetsAtDate: "2027-01-01",
            resetIsBound: true,
            creditBurnMilliPerWorkerHour: 1_800,
            burnSource: "measured"
        )
        XCTAssertEqual(RouteCapacityFormatter.usedLabel(kiroWindow), "0.22% · 20.28 / 9,326 credits")
        XCTAssertEqual(RouteCapacityFormatter.creditAmount(20_280), "20.28")
        XCTAssertEqual(RouteCapacityFormatter.creditAmount(9_326_000), "9,326")
        XCTAssertEqual(RouteCapacityFormatter.workers(milli: 1_500), "1.5")
        XCTAssertEqual(RouteCapacityFormatter.workers(milli: nil), "Unknown")
        XCTAssertEqual(
            RouteCapacityFormatter.burn(kiroWindow),
            "1.8 credits per worker-hour (measured)"
        )

        var percentage = kiroWindow
        percentage.creditBurnMilliPerWorkerHour = nil
        percentage.burnBpsPerWorkerHour = 815
        percentage.burnSource = "prior"
        XCTAssertEqual(RouteCapacityFormatter.burn(percentage), "8.15% per worker-hour (prior estimate)")

        percentage.burnBpsPerWorkerHour = nil
        XCTAssertEqual(RouteCapacityFormatter.burn(percentage), "Unknown")
    }

    func testResetBoundIsShownAsDateAndNotGuessedInstant() throws {
        let now = Date(timeIntervalSince1970: TimeInterval(RouterStateFixtures.now))
        let window = RouterStateFixtures.window(
            id: "plan-credits",
            resetsAtEpochS: nil,
            resetsAtDate: "2027-01-01",
            resetIsBound: true
        )
        let line = RouteCapacityFormatter.resetLine(window, now: now, calendar: .current)
        XCTAssertTrue(line.hasPrefix("Resets by "))
        XCTAssertTrue(line.contains("2027"))

        let help = try XCTUnwrap(RouteCapacityFormatter.resetHelp(window, now: now, calendar: .current))
        XCTAssertTrue(help.contains("Provider reported"))
        XCTAssertTrue(help.contains("exact reset instant is unknown"))

        // With live data the engine also sends a conservative epoch for a
        // date-only reset; it must still read as a date, not a clock time.
        let epoch = RouterStateFixtures.now + 3 * 86_400
        let bounded = RouterStateFixtures.window(
            id: "plan-credits",
            resetsAtEpochS: epoch,
            resetsAtDate: "2027-01-01",
            resetIsBound: true
        )
        let date = try XCTUnwrap(FriendlyDate.parse(epochSeconds: epoch))
        XCTAssertEqual(
            RouteCapacityFormatter.resetLine(bounded, now: now, calendar: .current),
            "Resets by " + FriendlyDate.dateOnly(date, now: now, calendar: .current)
        )
        XCTAssertFalse(RouteCapacityFormatter.resetLine(bounded, now: now, calendar: .current).contains(":"))
    }

    func testCreditCoverageNamesTheFundedMechanism() {
        let claude = RouterStateFixtures.driver(
            "claude",
            creditCoverage: RouteCreditCoverage(enabled: true, available: true)
        )
        XCTAssertEqual(
            RouteCapacityFormatter.creditCoverageLine(claude),
            "Claude usage credits: covering plan windows"
        )
        // An enabled switch with exhausted, stale or missing credits arrives
        // as false/false, the same as a switch that is off.
        let uncovered = RouterStateFixtures.driver(
            "claude",
            creditCoverage: RouteCreditCoverage(enabled: false, available: false)
        )
        XCTAssertEqual(
            RouteCapacityFormatter.creditCoverageLine(uncovered),
            "Claude usage credits: not covering plan windows"
        )
        // Antigravity sends no entry at all when there is nothing to report.
        let agy = RouterStateFixtures.driver("agy")
        XCTAssertEqual(
            RouteCapacityFormatter.creditCoverageLine(agy),
            "Antigravity AI credits: not covering plan windows"
        )
        let bedrock = RouterStateFixtures.driver("bedrock")
        XCTAssertNil(RouteCapacityFormatter.creditCoverageLine(bedrock))
    }

    func testBindingAllowancesComeFromEngineState() {
        let report = RouterStateFixtures.populated()
        let thirdParty = try! XCTUnwrap(report.drivers.first { $0.driver == "agy-3p" })
        XCTAssertEqual(
            RouteCapacityFormatter.bindingAllowances(in: thirdParty),
            ["third_party"]
        )

        var bothOpen = thirdParty
        bothOpen.allowances = [
            RouterStateFixtures.allowance(
                "third_party", consumers: ["agy-3p"],
                sustainableWorkersMilli: 900, windows: []
            ),
            RouterStateFixtures.allowance(
                "gemini", consumers: ["agy", "agy-3p"],
                sustainableWorkersMilli: 1_800, windows: []
            ),
        ]
        XCTAssertEqual(
            RouteCapacityFormatter.bindingAllowances(in: bothOpen),
            ["third_party"]
        )

        var unknown = bothOpen
        unknown.allowances[0].sustainableWorkersMilli = nil
        XCTAssertTrue(RouteCapacityFormatter.bindingAllowances(in: unknown).isEmpty)

        // Severity follows CapacityBand order, not alphabetical order.
        var meteredVsReserved = thirdParty
        meteredVsReserved.allowances = [
            RouterStateFixtures.allowance("third_party", consumers: ["agy-3p"], band: "metered", windows: []),
            RouterStateFixtures.allowance("gemini", consumers: ["agy", "agy-3p"], band: "reserved", windows: []),
        ]
        XCTAssertEqual(RouteCapacityFormatter.bindingAllowances(in: meteredVsReserved), ["third_party"])

        var unknownBand = thirdParty
        unknownBand.allowances = [
            RouterStateFixtures.allowance("third_party", consumers: ["agy-3p"], band: "future_band", windows: []),
            RouterStateFixtures.allowance("gemini", consumers: ["agy", "agy-3p"], band: "open", windows: []),
        ]
        XCTAssertTrue(RouteCapacityFormatter.bindingAllowances(in: unknownBand).isEmpty)
    }

    func testSingleDriverClassesAreRenderedFromTheReport() {
        var report = RouterStateFixtures.empty()
        report.singleDriverClasses = [
            RouteSingleDriverClass(workClass: "review_guide", driver: "bedrock"),
            RouteSingleDriverClass(workClass: "custom_future_class", driver: "kiro"),
        ]
        XCTAssertEqual(RouteCapacityFormatter.singleDriverClassRows(in: report), [
            RouteSingleDriverClassRow(id: "review_guide", workClass: "Review guide", driver: "Bedrock"),
            RouteSingleDriverClassRow(id: "custom_future_class", workClass: "Custom Future Class", driver: "Kiro"),
        ])
    }

    func testRequestSendsRouterStateAndIgnoresStaleReplies() throws {
        let model = ChatViewModel(socketPath: "/tmp/boss-capacity-\(UUID().uuidString).sock")
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        var sent: [[String: Any]] = []
        model.engine.outboundRecorder = { sent.append($0) }
        defer { model.applyEventForTest(.disconnected); model.engine.outboundRecorder = nil }

        model.requestRouterState()
        let old = try XCTUnwrap(model.routerState.pendingRequestId)
        XCTAssertEqual(sent.last?["type"] as? String, "get_router_state")

        model.routerState.invalidatePending(clearingReport: true)
        model.requestRouterState()
        let current = try XCTUnwrap(model.routerState.pendingRequestId)
        model.applyEventForTest(.routerState(report: RouterStateFixtures.populated(), requestId: old))
        XCTAssertNil(model.routerState.report)

        model.applyEventForTest(.routerState(report: RouterStateFixtures.populated(), requestId: current))
        XCTAssertEqual(model.routerState.report?.policyDigest, "v1:3f9c2a71")
        XCTAssertFalse(model.routerState.loading)

        model.requestRouterState()
        let failed = try XCTUnwrap(model.routerState.pendingRequestId)
        XCTAssertTrue(model.receiveTokenUsageError(message: "query failed", requestId: failed))
        XCTAssertEqual(model.routerState.error, "query failed")
        XCTAssertFalse(model.routerState.loading)

        model.requestRouterState()
        XCTAssertNotNil(model.routerState.pendingRequestId)
        model.failTokenUsageOnDisconnect()
        XCTAssertFalse(model.routerState.loading)
        XCTAssertNotNil(model.routerState.error)
    }

    func testCapacitySceneBuildsEveryDocumentedState() throws {
        let scene = try XCTUnwrap(ComponentCaptureRegistry.scene(named: "token-usage-capacity"))
        XCTAssertFalse(scene.states.isEmpty)
        for state in scene.states {
            let context = ComponentCaptureContext(
                state: state,
                fixtureFile: nil,
                arguments: [],
                size: scene.defaultSize,
                appearance: .light
            )
            _ = try scene.makeView(context)
        }
    }

    func testRenderCapacityStates() throws {
        try render(
            TokenUsageCapacityView(
                report: RouterStateFixtures.populated(),
                loading: false,
                error: nil,
                connected: true
            ),
            name: "capacity-populated"
        )
        try render(
            TokenUsageCapacityView(
                report: RouterStateFixtures.empty(),
                loading: false,
                error: nil,
                connected: true
            ),
            name: "capacity-empty-report"
        )
        try render(
            TokenUsageCapacityView(
                report: nil,
                loading: false,
                error: "The engine did not answer in time.",
                connected: true
            ),
            name: "capacity-error"
        )
        try render(
            TokenUsageCapacityView(
                report: nil,
                loading: true,
                error: nil,
                connected: false
            ),
            name: "capacity-loading"
        )
    }

    private func render<V: View>(_ view: V, name: String, width: CGFloat = 1180, height: CGFloat = 1100) throws {
        let host = NSHostingView(rootView: view.padding().frame(width: width, height: height).background(Color(nsColor: .windowBackgroundColor)))
        host.frame = NSRect(x: 0, y: 0, width: width, height: height)
        host.appearance = NSAppearance(named: .aqua)
        host.layoutSubtreeIfNeeded()
        let bitmap = try XCTUnwrap(host.bitmapImageRepForCachingDisplay(in: host.bounds))
        host.cacheDisplay(in: host.bounds, to: bitmap)
        let data = try XCTUnwrap(bitmap.representation(using: .png, properties: [:]))
        let root = ProcessInfo.processInfo.environment["TEST_UNDECLARED_OUTPUTS_DIR"] ?? NSTemporaryDirectory()
        let url = URL(fileURLWithPath: root).appendingPathComponent(name + ".png")
        try data.write(to: url)
        XCTAssertGreaterThan(data.count, 10_000, "render must contain the actual UI")
    }
}
