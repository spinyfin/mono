import AppKit
import SwiftUI
import XCTest
@testable import Boss

/// Covers the Settings driver-traffic control's editing model. The engine
/// rejects any split whose shares do not sum to exactly 100 — it never
/// repairs one — so the UI's contract is that `adjusting(_:to:)` can only
/// ever produce a valid split, and that every valid split is reachable
/// through it without passing through a rejected intermediate.
final class DriverTrafficSplitTests: XCTestCase {
    func testBedrockDefaultsAndEditsPreserveLegacyShares() {
        let raw: [String: Any] = ["grok": 10, "claude": 20, "codex": 30, "agy": 15, "agy-3p": 15, "kiro": 10]
        let legacy = DriverTrafficSplit.decode(raw)!
        XCTAssertEqual(legacy.bedrock, 0)
        XCTAssertEqual(DriverTrafficSplit.engineDefault.bedrock, 0)
        let edited = legacy.adjusting(.bedrock, to: 10)
        XCTAssertEqual(edited.claude, 10)
        XCTAssertEqual(edited.bedrock, 10)
        XCTAssertEqual(edited.adjusting(.bedrock, to: 0), legacy)
        for driver in DriverSlug.allCases where driver != .bedrock {
            for target in 0...100 {
                XCTAssertEqual(legacy.adjusting(driver, to: target).bedrock, 0)
            }
        }
        var payload = raw
        payload["bedrock"] = 10
        payload["claude"] = 10
        XCTAssertEqual(DriverTrafficSplit.decode(payload), edited)
        let invalidValues: [Any] = ["invalid", -1, 101]
        for invalid in invalidValues {
            payload["bedrock"] = invalid
            XCTAssertNil(DriverTrafficSplit.decode(payload))
        }
        XCTAssertEqual(DriverSlug.bedrock.displayName, "Bedrock")
    }

    func testKiroDefaultsAndEditsPreserveExistingShares() {
        let old: [String: Any] = ["grok": 10, "claude": 20, "codex": 30, "agy": 25, "agy-3p": 15]
        let legacy = DriverTrafficSplit(grok: 10, claude: 20, codex: 30, agy: 25, agy3p: 15)
        XCTAssertEqual(DriverTrafficSplit.decode(old), legacy)
        XCTAssertEqual(DriverTrafficSplit.engineDefault.kiro, 0)
        let edited = legacy.adjusting(.kiro, to: 10)
        XCTAssertEqual(edited, DriverTrafficSplit(grok: 10, claude: 10, codex: 30, agy: 25, agy3p: 15, kiro: 10))
        XCTAssertEqual(edited.adjusting(.kiro, to: 0), legacy)
        var raw = old
        raw["kiro"] = 10
        raw["claude"] = 10
        XCTAssertEqual(DriverTrafficSplit.decode(raw), edited)
        raw["kiro"] = "invalid"
        XCTAssertNil(DriverTrafficSplit.decode(raw))
        for driver in DriverSlug.allCases where driver != .kiro {
            for target in 0...100 {
                XCTAssertEqual(legacy.adjusting(driver, to: target).kiro, 0)
            }
        }
        XCTAssertEqual(DriverSlug.kiro.displayName, "Kiro")
        XCTAssertEqual(DriverSlug.kiro.tint, .brown)
        XCTAssertNotEqual(DriverSlug.kiro.tint, DriverSlug.codex.tint)
    }

    @MainActor
    func testSettingsRowHasDriverSteppersNoTogglesAndUpdatesSnapshot() throws {
        let firstSplit = DriverTrafficSplit(grok: 35, claude: 10, codex: 20, agy: 35)
        let firstPng = try renderAndAssertStructure(
            split: firstSplit,
            outputFilename: "driver-split.png"
        )

        let bedrockPng = try renderAndAssertStructure(
            split: firstSplit.adjusting(.bedrock, to: 20),
            outputFilename: "driver-split-bedrock-funded.png"
        )
        XCTAssertNotEqual(firstPng, bedrockPng, "Funding Bedrock must update the bar and its percentage")

        let zeroAgySplit = DriverTrafficSplit(grok: 54, claude: 16, codex: 30, agy: 0)
        let zeroPng = try renderAndAssertStructure(
            split: zeroAgySplit,
            outputFilename: "driver-split-agy-zero.png"
        )
        XCTAssertNotEqual(firstPng, zeroPng, "Second snapshot must reflect the updated 0% Antigravity split")

        let exhausted = DriverTrafficSplit(grok: 0, claude: 50, codex: 0, agy: 50)
        let configuredOnlyPng = try renderAndAssertStructure(
            split: exhausted,
            outputFilename: "driver-split-configured-only.png"
        )
        let effectivePng = try renderAndAssertStructure(
            split: exhausted,
            routing: DriverEffectiveRouting(
                effective: DriverTrafficSplit(grok: 0, claude: 100, codex: 0, agy: 0),
                exclusions: ["agy excluded: quota exhausted until 2026-01-01T00:00:00Z"],
                allUnavailable: false
            ),
            outputFilename: "driver-split-effective-routing.png"
        )
        XCTAssertNotEqual(
            configuredOnlyPng, effectivePng,
            "Effective shares must be visible beside the same configured steppers"
        )

        let unavailablePng = try renderAndAssertStructure(
            split: exhausted,
            routing: DriverEffectiveRouting(effective: nil, exclusions: [], allUnavailable: true),
            outputFilename: "driver-split-all-unavailable.png"
        )
        XCTAssertNotEqual(configuredOnlyPng, unavailablePng, "All-unavailable state must render its notice")
        XCTAssertNotEqual(effectivePng, unavailablePng, "All-unavailable differs from partial exhaustion")

        let withAgy3p = DriverTrafficSplit(grok: 10, claude: 40, codex: 20, agy: 10, agy3p: 20)
        let agy3pPng = try renderAndAssertStructure(
            split: withAgy3p,
            outputFilename: "driver-split-agy-3p.png"
        )
        XCTAssertNotEqual(firstPng, agy3pPng, "Fifth share must change the rendered bar and stepper row")
    }

    @MainActor
    func testQuotaStatesRenderForEveryDriver() throws {
        for (name, snapshot) in [
            ("empty", DriverQuotaSnapshot.empty),
            ("readings", BossDriverQuotaCapture.snapshot(now: 1000)),
            ("missing", DriverQuotaSnapshot.decode(["generated_at_epoch_s": 1000, "entries": []])),
        ] {
            _ = try renderAndAssertStructure(
                split: .engineDefault, quota: snapshot,
                outputFilename: "driver-quota-\(name).png"
            )
        }
    }

    func testAgy3pShareHasItsOwnTintAndDisplayName() {
        XCTAssertEqual(DriverSlug.agy3p.displayName, "Antigravity (Claude)")
        XCTAssertEqual(DriverSlug.agy3p.rawValue, "agy-3p")
        let quota = DriverQuotaEntry(driver: "agy-3p", observedAtEpochS: 0, outcome: .pending)
        XCTAssertEqual(quota.displayName, DriverSlug.agy3p.displayName)
        XCTAssertEqual(DriverSlug.agy.tint, .green)
        XCTAssertEqual(DriverSlug.agy3p.tint, .teal)
        XCTAssertNotEqual(DriverSlug.agy.tint, DriverSlug.agy3p.tint)
    }

    @MainActor
    func testEventAppliesEffectiveRoutingWithoutChangingConfiguredShares() {
        let model = ChatViewModel(socketPath: "/tmp/boss-driver-split-event-\(UUID().uuidString).sock")
        let configured = DriverTrafficSplit(grok: 0, claude: 50, codex: 0, agy: 50)
        model.applyEventForTest(.driverTrafficSplitResult(
            split: configured,
            routing: DriverEffectiveRouting(
                effective: DriverTrafficSplit(grok: 0, claude: 100, codex: 0, agy: 0),
                exclusions: ["agy excluded: quota exhausted until 2026-01-01T00:00:00Z"],
                allUnavailable: false
            )
        ))
        XCTAssertEqual(model.driverTrafficSplit, configured)
        XCTAssertEqual(model.driverEffectiveRouting.effective, DriverTrafficSplit(grok: 0, claude: 100, codex: 0, agy: 0))
        XCTAssertFalse(model.driverEffectiveRouting.allUnavailable)

        model.applyEventForTest(.driverTrafficSplitResult(
            split: configured,
            routing: DriverEffectiveRouting(effective: nil, exclusions: [], allUnavailable: true)
        ))
        XCTAssertEqual(model.driverTrafficSplit, configured)
        XCTAssertNil(model.driverEffectiveRouting.effective)
        XCTAssertTrue(model.driverEffectiveRouting.allUnavailable)
    }

    func testEffectiveRoutingDecodeAcceptsLegacyAndNewPayloads() {
        XCTAssertEqual(
            DriverEffectiveRouting.decode(from: [
                "type": "driver_traffic_split_result",
                "split": ["grok": 10, "claude": 20, "codex": 30, "agy": 40],
            ]),
            .empty
        )
        let routing = DriverEffectiveRouting.decode(from: [
            "type": "driver_traffic_split_result",
            "split": ["grok": 0, "claude": 50, "codex": 0, "agy": 50],
            "effective": ["grok": 0, "claude": 100, "codex": 0, "agy": 0],
            "exclusions": ["agy excluded: quota exhausted until 2026-01-01T00:00:00Z"],
            "all_unavailable": NSNumber(value: false),
        ])
        XCTAssertEqual(routing.effective, DriverTrafficSplit(grok: 0, claude: 100, codex: 0, agy: 0))
        XCTAssertEqual(routing.exclusions, ["agy excluded: quota exhausted until 2026-01-01T00:00:00Z"])
        XCTAssertFalse(routing.allUnavailable)
        let blocked = DriverEffectiveRouting.decode(from: [
            "all_unavailable": NSNumber(value: true),
        ])
        XCTAssertTrue(blocked.allUnavailable)
        XCTAssertNil(blocked.effective)
    }

    func testDecodesBedrockConcurrencyAndOmitsItWhenAbsent() throws {
        let routing = DriverEffectiveRouting.decode(from: [
            "bedrock_concurrency": [
                "limit": 1, "max_limit": 3, "occupancy": 2, "adaptive_enabled": true,
                "last_signal_epoch_s": 1_000, "last_signal": "HTTP 429",
            ],
        ])
        let bedrock = try XCTUnwrap(routing.bedrockConcurrency)
        XCTAssertTrue(bedrock.isAtLimit)
        XCTAssertEqual(bedrock.summary, "2 / 1 active — overflow routed to eligible drivers")
        XCTAssertEqual(bedrock.limitNote, "Configured maximum: 3")
        let line = try XCTUnwrap(bedrock.lastSignalLine(now: Date(timeIntervalSince1970: 2_000)))
        XCTAssertTrue(line.hasPrefix("Last throttle signal ("), line)
        XCTAssertTrue(line.hasSuffix("): HTTP 429"), line)

        // Absent with the kill switch off, and from older engines.
        XCTAssertNil(DriverEffectiveRouting.decode(from: [:]).bedrockConcurrency)
    }

    func testDecodesBedrockMaximumAndToleratesAnOlderEngine() throws {
        let routing = DriverEffectiveRouting.decode(from: [
            "bedrock_max_workers": ["max_workers": 2, "upper_bound": 8, "cap_enabled": true],
        ])
        let setting = try XCTUnwrap(routing.bedrockMaxWorkers)
        XCTAssertEqual(setting, BedrockMaxWorkersSetting(maxWorkers: 2, upperBound: 8, capEnabled: true))
        XCTAssertEqual(setting.range, 1...8)

        let older = DriverEffectiveRouting.decode(from: [
            "bedrock_concurrency": ["limit": 1, "max_limit": 1, "occupancy": 0, "adaptive_enabled": true],
        ])
        XCTAssertNil(older.bedrockMaxWorkers)
        XCTAssertNotNil(older.bedrockConcurrency)
    }

    func testBedrockWorkersStateExplainsALimitBelowTheMaximum() {
        var state = BedrockWorkersState(
            setting: BedrockMaxWorkersSetting(maxWorkers: 2, upperBound: 8, capEnabled: true),
            concurrency: BedrockConcurrencyLimit(
                limit: 1, maxLimit: 2, occupancy: 1, adaptiveEnabled: true,
                stepUpMinActiveSecs: 1800, stepUpMinAdmittedRequests: 100, stepUpMaxThrottledBps: 500
            )
        )
        XCTAssertTrue(state.isEditable)
        XCTAssertEqual(state.notes.first, "The current limit is 1, below the maximum of 2.")
        XCTAssertTrue(state.notes.contains { $0.contains("30 active minutes") }, "\(state.notes)")
        XCTAssertFalse(state.notes.contains { $0.hasPrefix("Running workers") })

        // Lowered below the running workers: none of them is stopped.
        state.setting.maxWorkers = 1
        state.concurrency?.occupancy = 2
        XCTAssertFalse(state.notes.contains { $0.hasPrefix("The current limit") })
        XCTAssertTrue(state.notes.contains { $0.hasPrefix("Running workers are not stopped") })
    }

    func testBedrockWorkersStateIsReadOnlyWithEitherKillSwitchOff() {
        let setting = BedrockMaxWorkersSetting(maxWorkers: 3, upperBound: 8, capEnabled: true)
        let pinned = BedrockWorkersState(
            setting: setting,
            concurrency: BedrockConcurrencyLimit(limit: 1, maxLimit: 3, occupancy: 0, adaptiveEnabled: false)
        )
        XCTAssertFalse(pinned.isEditable)
        XCTAssertEqual(
            pinned.notes,
            ["Adaptive concurrency is off, so the limit is fixed at 1 whatever the maximum is."]
        )

        var uncapped = BedrockWorkersState(setting: setting, concurrency: nil)
        uncapped.setting.capEnabled = false
        XCTAssertFalse(uncapped.isEditable)
        XCTAssertEqual(
            uncapped.notes,
            ["The Bedrock concurrency cap is off, so no limit on Bedrock workers is enforced."]
        )
    }

    @MainActor
    func testSettingBedrockMaximumSendsTheRequestAndLeavesTheValueToTheEngine() {
        let model = ChatViewModel(socketPath: "/tmp/boss-bedrock-max-\(UUID().uuidString).sock")
        var sent: [[String: Any]] = []
        model.engine.outboundRecorder = { sent.append($0) }
        let shown = BedrockMaxWorkersSetting(maxWorkers: 2, upperBound: 8, capEnabled: true)
        model.driverEffectiveRouting.bedrockMaxWorkers = shown

        model.setBedrockMaxWorkers(3)

        XCTAssertEqual(sent.count, 1)
        XCTAssertEqual(sent.first?["type"] as? String, "set_bedrock_max_workers")
        XCTAssertEqual(sent.first?["max_workers"] as? Int, 3)
        XCTAssertEqual(model.driverEffectiveRouting.bedrockMaxWorkers, shown)
    }

    @MainActor
    func testBedrockMaximumStepperRendersOnlyWhenTheEngineReportsASetting() throws {
        var routing = DriverEffectiveRouting.empty
        routing.bedrockConcurrency = BedrockConcurrencyLimit(
            limit: 1, maxLimit: 2, occupancy: 0, adaptiveEnabled: true
        )
        _ = try renderAndAssertStructure(
            split: .engineDefault, routing: routing, outputFilename: "bedrock-older-engine.png"
        )
        routing.bedrockMaxWorkers = BedrockMaxWorkersSetting(maxWorkers: 2, upperBound: 8, capEnabled: true)
        _ = try renderAndAssertStructure(
            split: .engineDefault, routing: routing, outputFilename: "bedrock-maximum.png"
        )
    }

    @MainActor
    func testBedrockRoutingDecodesAndSendsTheChoiceWithoutApplyingItLocally() {
        XCTAssertNil(DriverEffectiveRouting.decode(from: [:]).bedrockRouting)
        let routing = DriverEffectiveRouting.decode(from: [
            "bedrock_routing": ["mode": "overflow_only", "overflow_enabled": true],
        ])
        let shown = BedrockRoutingSetting(mode: .overflowOnly, overflowEnabled: true)
        XCTAssertEqual(routing.bedrockRouting, shown)

        let model = ChatViewModel(socketPath: "/tmp/boss-bedrock-routing-\(UUID().uuidString).sock")
        var sent: [[String: Any]] = []
        model.engine.outboundRecorder = { sent.append($0) }
        model.driverEffectiveRouting.bedrockRouting = shown

        model.setBedrockRoutingMode(.shareOfSplit)

        XCTAssertEqual(sent.count, 1)
        XCTAssertEqual(sent.first?["type"] as? String, "set_bedrock_routing_mode")
        XCTAssertEqual(sent.first?["mode"] as? String, "share_of_split")
        XCTAssertEqual(model.driverEffectiveRouting.bedrockRouting, shown)
    }

    func testBedrockRoutingNoteSaysWhenTheKillSwitchOverridesTheMode() {
        let on = BedrockRoutingSetting(mode: .overflowOnly, overflowEnabled: true)
        XCTAssertTrue(on.note.contains("every subscription"), on.note)
        let off = BedrockRoutingSetting(mode: .overflowOnly, overflowEnabled: false)
        XCTAssertTrue(off.note.contains("bedrock_subscription_overflow"), off.note)
    }

    func testBedrockConcurrencyBelowLimitReportsNoOverflow() {
        var bedrock = BedrockConcurrencyLimit(
            limit: 1, maxLimit: 1, occupancy: 0, adaptiveEnabled: true
        )
        XCTAssertEqual(bedrock.summary, "0 / 1 active")
        XCTAssertNil(bedrock.limitNote)
        XCTAssertNil(bedrock.lastSignalLine(now: Date()))
        bedrock.adaptiveEnabled = false
        XCTAssertEqual(bedrock.limitNote, "Adaptive concurrency is off; the limit is fixed.")
    }

    func testDecodesBedrockMonthlyBudgetAndFormatsEstimate() throws {
        let routing = DriverEffectiveRouting.decode(from: [
            "bedrock_budget": [
                "month_key": "2026-12",
                "limit_usd": 200,
                "spent_microusd": 185_500_000,
                "spend_incomplete": false,
                "state": "near_limit",
                "held": false,
                "reason": "Bedrock spend is at 92% of the monthly dollar limit.",
                "resets_at_epoch_s": 1_798_761_600,
            ],
        ])
        let budget = try XCTUnwrap(routing.bedrockBudget)
        XCTAssertEqual(budget.limitUsd, 200)
        XCTAssertEqual(budget.state, .nearLimit)
        XCTAssertFalse(budget.held)
        XCTAssertEqual(
            budget.summary,
            "$185.50 / $200.00 this month (estimate at list price, not the AWS bill) — near limit"
        )

        let unavailable = try XCTUnwrap(BedrockMonthlyBudgetStatus.decode([
            "month_key": "2026-12",
            "limit_usd": 200,
            "spend_incomplete": true,
            "state": "unavailable",
            "held": true,
            "reason": "Bedrock usage capture is off.",
            "resets_at_epoch_s": 1_798_761_600,
        ]))
        XCTAssertTrue(unavailable.held)
        XCTAssertEqual(
            unavailable.summary,
            "unavailable / $200.00 this month (estimate at list price, not the AWS bill) — held (spend unavailable)"
        )
        XCTAssertNil(DriverEffectiveRouting.decode(from: [:]).bedrockBudget)
    }

    @MainActor
    private func renderAndAssertStructure(
        split: DriverTrafficSplit,
        routing: DriverEffectiveRouting = .empty,
        quota: DriverQuotaSnapshot? = nil,
        outputFilename: String
    ) throws -> Data {
        let model = ChatViewModel(socketPath: "/tmp/boss-driver-split-\(UUID().uuidString).sock")
        model.driverTrafficSplit = split
        model.driverEffectiveRouting = routing
        if let quota { model.driverQuota = quota }
        let content = quota == nil ? AnyView(DriverTrafficSplitRow()) : AnyView(DriverQuotaSection())
        let view = AnyView(
            content.id(UUID()).environmentObject(model)
                .padding(16).frame(width: 620)
                .background(Color(nsColor: .windowBackgroundColor))
        )
        let host = NSHostingView(rootView: view)
        host.appearance = NSAppearance(named: .aqua)
        host.frame = NSRect(x: 0, y: 0, width: 620, height: 400)
        host.layoutSubtreeIfNeeded()
        let height = host.fittingSize.height
        XCTAssertGreaterThan(height, 120)
        // The Bedrock block under the shares adds its own stepper and lines.
        let maximumSteppers = routing.bedrockMaxWorkers == nil ? 0 : 1
        XCTAssertLessThan(height, quota == nil ? 440 + CGFloat(maximumSteppers) * 200 : 1400)
        host.frame.size.height = height
        host.layoutSubtreeIfNeeded()

        var stepperCount = 0
        var toggleCount = 0
        func walkViews(_ view: NSView) {
            if view is NSStepper {
                stepperCount += 1
            } else if view is NSButton {
                toggleCount += 1
            }
            for child in view.subviews {
                walkViews(child)
            }
        }
        walkViews(host)
        if quota == nil { XCTAssertEqual(toggleCount, 0, "DriverTrafficSplitRow must have no launch-flag toggles") }
        XCTAssertEqual(
            stepperCount,
            quota == nil ? DriverSlug.allCases.count + maximumSteppers : 0,
            "DriverTrafficSplitRow must render one stepper per driver, plus the Bedrock maximum when reported"
        )

        // Each capture must paint the whole host, including unchanged labels
        // when two successive fixtures differ only in their percentages.
        func invalidateDisplay(_ view: NSView) {
            view.needsDisplay = true
            for child in view.subviews { invalidateDisplay(child) }
        }
        invalidateDisplay(host)
        host.display()
        let bitmap = try XCTUnwrap(host.bitmapImageRepForCachingDisplay(in: host.bounds))
        host.cacheDisplay(in: host.bounds, to: bitmap)
        let png = try XCTUnwrap(bitmap.representation(using: .png, properties: [:]))
        let output = try XCTUnwrap(ProcessInfo.processInfo.environment["TEST_UNDECLARED_OUTPUTS_DIR"])
        try png.write(to: URL(fileURLWithPath: output).appendingPathComponent(outputFilename))
        return png
    }
    @MainActor
    func testQuotaCardExplanationLocalizesTheBudgetResetInstant() {
        let raw = "Bedrock monthly dollar limit reached; resets 2027-01-01T08:00:00Z."
        let row = DriverQuotaRow(
            entry: DriverQuotaEntry(driver: "bedrock", observedAtEpochS: 0, outcome: .notTracked),
            now: Date(timeIntervalSince1970: 1_798_100_000),
            checking: false,
            dispatch: DriverDispatchStatus(driver: "bedrock", state: .billingLimit, explanation: raw, untilEpochS: nil))
        XCTAssertFalse(row.explanationProse.text.contains("2027-01-01T08:00:00Z"), row.explanationProse.text)
        XCTAssertFalse(row.explanationProse.help.isEmpty)
    }

    /// The shipped starting point: everything on the engine's default
    /// driver, nothing on Grok or Antigravity.
    func testEngineDefaultIsAllClaude() {
        let split = DriverTrafficSplit.engineDefault
        XCTAssertEqual(split.grok, 0)
        XCTAssertEqual(split.claude, 100)
        XCTAssertEqual(split.codex, 0)
        XCTAssertEqual(split.agy, 0, "Antigravity must receive no traffic by default")
        XCTAssertEqual(split.agy3p, 0, "Antigravity Claude must receive no traffic by default")
        XCTAssertTrue(split.isValid)
    }

    /// Raising a share drains Claude first — the engine's default driver
    /// holds the traffic nobody has deliberately claimed.
    func testRaisingAShareTakesFromClaudeFirst() {
        let split = DriverTrafficSplit.engineDefault.adjusting(.grok, to: 20)
        XCTAssertEqual(split, DriverTrafficSplit(grok: 20, claude: 80, codex: 0, agy: 0))
    }

    /// Once Claude is exhausted the next donor gives way, and the result is
    /// still exactly 100.
    func testRaisingPastClaudeDrainsTheNextDonor() {
        let start = DriverTrafficSplit(grok: 20, claude: 30, codex: 50, agy: 0)
        let split = start.adjusting(.grok, to: 90)
        XCTAssertEqual(split, DriverTrafficSplit(grok: 90, claude: 0, codex: 10, agy: 0))
    }

    /// Lowering a share hands the whole surplus to the first donor.
    func testLoweringAShareGivesBackToTheFirstDonor() {
        let start = DriverTrafficSplit(grok: 40, claude: 30, codex: 30, agy: 0)
        XCTAssertEqual(start.adjusting(.grok, to: 10), DriverTrafficSplit(grok: 10, claude: 60, codex: 30, agy: 0))
        // Lowering Claude itself has to go somewhere: Codex before Grok, so
        // Grok and Antigravity receive traffic only when their shares are
        // explicitly increased.
        XCTAssertEqual(start.adjusting(.claude, to: 0), DriverTrafficSplit(grok: 40, claude: 0, codex: 60, agy: 0))
    }

    /// A driver can be taken to 100, zeroing the other six in one edit.
    func testRaisingToOneHundredZeroesTheOthers() {
        for driver in DriverSlug.allCases {
            let split = DriverTrafficSplit(grok: 33, claude: 33, codex: 34, agy: 0).adjusting(driver, to: 100)
            XCTAssertEqual(split.share(for: driver), 100, "\(driver)")
            XCTAssertTrue(split.isValid, "\(driver)")
            for other in DriverSlug.allCases where other != driver {
                XCTAssertEqual(split.share(for: other), 0, "\(other) under \(driver) at 100")
            }
        }
    }

    /// Every valid split with Kiro and Bedrock at zero is reachable without an invalid step.
    /// Four single-share edits are enough for those targets: Claude takes the
    /// remainder after setting Grok, both Antigravity shares, and Codex.
    func testEveryValidSplitIsReachableWithoutAnInvalidIntermediate() {
        for grok in stride(from: 0, through: 100, by: 10) {
            for agy in stride(from: 0, through: 100 - grok, by: 10) {
                for agy3p in stride(from: 0, through: 100 - grok - agy, by: 10) {
                    for claude in stride(from: 0, through: 100 - grok - agy - agy3p, by: 10) {
                        let codex = 100 - grok - agy - agy3p - claude
                        let first = DriverTrafficSplit.engineDefault.adjusting(.grok, to: grok)
                        XCTAssertTrue(first.isValid, "intermediate \(first) is invalid")
                        let second = first.adjusting(.agy, to: agy)
                        XCTAssertTrue(second.isValid, "intermediate \(second) is invalid")
                        let third = second.adjusting(.agy3p, to: agy3p)
                        XCTAssertTrue(third.isValid, "intermediate \(third) is invalid")
                        let fourth = third.adjusting(.codex, to: codex)
                        XCTAssertTrue(fourth.isValid, "intermediate \(fourth) is invalid")
                        XCTAssertEqual(
                            fourth,
                            DriverTrafficSplit(grok: grok, claude: claude, codex: codex, agy: agy, agy3p: agy3p)
                        )
                    }
                }
            }
        }
    }

    /// Out-of-range input from a stepper is clamped into range and still
    /// yields a valid split — the sum invariant never depends on the caller.
    func testOutOfRangeValuesAreClampedAndStillSumToOneHundred() {
        let low = DriverTrafficSplit(grok: 40, claude: 30, codex: 30, agy: 0).adjusting(.grok, to: -25)
        XCTAssertEqual(low, DriverTrafficSplit(grok: 0, claude: 70, codex: 30, agy: 0))
        let high = DriverTrafficSplit(grok: 40, claude: 30, codex: 30, agy: 0).adjusting(.grok, to: 250)
        XCTAssertEqual(high, DriverTrafficSplit(grok: 100, claude: 0, codex: 0, agy: 0))
    }

    /// Setting a share to what it already is is a no-op, so the view model's
    /// change guard suppresses a pointless round trip.
    func testAdjustingToTheCurrentValueIsANoOp() {
        let split = DriverTrafficSplit(grok: 40, claude: 30, codex: 30, agy: 0)
        XCTAssertEqual(split.adjusting(.claude, to: 30), split)
    }

    /// The bar and stepper list render in the engine's bucket-line order.
    func testDriverOrderMatchesTheEngineBucketLine() {
        XCTAssertEqual(DriverSlug.allCases, [.codex, .claude, .grok, .agy, .agy3p, .kiro, .bedrock])
    }

    func testAntigravityOnlyReceivesTrafficWhenExplicitlyRaised() {
        for driver in DriverSlug.allCases where driver != .agy {
            for target in 0...100 {
                XCTAssertEqual(DriverTrafficSplit.engineDefault.adjusting(driver, to: target).agy, 0)
            }
        }
        let start = DriverTrafficSplit(grok: 20, claude: 30, codex: 40, agy: 10)
        XCTAssertEqual(start.adjusting(.agy, to: 90), DriverTrafficSplit(grok: 10, claude: 0, codex: 0, agy: 90))
        XCTAssertEqual(start.adjusting(.agy, to: 0), DriverTrafficSplit(grok: 20, claude: 40, codex: 40, agy: 0))
        XCTAssertEqual(start.adjusting(.grok, to: 100), DriverTrafficSplit(grok: 100, claude: 0, codex: 0, agy: 0))
    }

    func testAgy3pOnlyReceivesTrafficWhenExplicitlyRaised() {
        for driver in DriverSlug.allCases where driver != .agy3p {
            for target in 0...100 {
                XCTAssertEqual(DriverTrafficSplit.engineDefault.adjusting(driver, to: target).agy3p, 0)
            }
        }
        let start = DriverTrafficSplit(grok: 20, claude: 30, codex: 40, agy: 0, agy3p: 10)
        XCTAssertEqual(
            start.adjusting(.agy3p, to: 90),
            DriverTrafficSplit(grok: 10, claude: 0, codex: 0, agy: 0, agy3p: 90)
        )
        XCTAssertEqual(
            start.adjusting(.agy3p, to: 0),
            DriverTrafficSplit(grok: 20, claude: 40, codex: 40, agy: 0, agy3p: 0)
        )
    }

    func testValidationIncludesFifthShareAndRejectsOutOfRangeShares() {
        XCTAssertTrue(DriverTrafficSplit(grok: 0, claude: 0, codex: 0, agy: 100).isValid)
        XCTAssertTrue(DriverTrafficSplit(grok: 0, claude: 0, codex: 0, agy: 0, agy3p: 100).isValid)
        XCTAssertFalse(DriverTrafficSplit(grok: 0, claude: 100, codex: 0, agy: 1).isValid)
        XCTAssertFalse(DriverTrafficSplit(grok: 0, claude: 101, codex: 0, agy: -1).isValid)
        XCTAssertFalse(DriverTrafficSplit(grok: 0, claude: 100, codex: 0, agy: 0, agy3p: 1).isValid)
    }

    func testDecodeDefaultsMissingAgy3pAndAcceptsFiveSharePayloads() {
        XCTAssertEqual(
            DriverTrafficSplit.decode(["grok": 10, "claude": 20, "codex": 30, "agy": 40]),
            DriverTrafficSplit(grok: 10, claude: 20, codex: 30, agy: 40, agy3p: 0)
        )
        XCTAssertEqual(
            DriverTrafficSplit.decode(["grok": 10, "claude": 20, "codex": 30, "agy": 35, "agy-3p": 5]),
            DriverTrafficSplit(grok: 10, claude: 20, codex: 30, agy: 35, agy3p: 5)
        )
        XCTAssertNil(DriverTrafficSplit.decode(["grok": 10, "claude": 20, "codex": 30]))
        XCTAssertNil(DriverTrafficSplit.decode(["grok": 10, "claude": 20, "codex": 30, "agy": 40, "agy-3p": "nope"]))
    }
}
