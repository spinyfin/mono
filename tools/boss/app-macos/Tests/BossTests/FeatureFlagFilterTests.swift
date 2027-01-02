import AppKit
import SwiftUI
import UpdateCore
import XCTest
@testable import Boss

final class FeatureFlagFilterTests: XCTestCase {
    @MainActor
    func testExperimentPairIsOneItemEvenWhenOnlySplitMatches() {
        let pair = BossFeatureFlagsCapture.fixtureFlags.filter { $0.name.hasPrefix("ci_fix_standard_tier") }
        let experiments = [ExperimentListEntry(key: "ci_fix_standard_tier", state: "split")]
        XCTAssertEqual(FeatureFlagFilter.items(pair, experiments: experiments,
                                             query: .init(text: "ab_split")).map(\.name), ["ci_fix_standard_tier"])
        XCTAssertEqual(FeatureFlagFilter.items(flags, experiments: [], query: .init()), flags)
        let flag = FeatureFlag(name: "ci_fix_standard_tier", description: "", category: "experiments",
                               defaultEnabled: false, enabled: true, capabilityPresent: nil)
        XCTAssertEqual(FeatureFlagExperimentState.selection(flag: flag, flags: pair), "split")
        let off = FeatureFlag(name: flag.name, description: flag.description, category: flag.category,
                              defaultEnabled: false, enabled: false, capabilityPresent: nil)
        XCTAssertEqual(FeatureFlagExperimentState.selection(flag: off, flags: pair), "off")
        XCTAssertEqual(FeatureFlagExperimentState.selection(flag: flag, flags: [flag]), "all")
    }

    func testEffectiveExperimentStatusExplainsHeldAndWaiting() {
        XCTAssertEqual(FeatureFlagExperimentState.status(.init(key: "example", state: "held", heldBy: "other")),
                       "held by other")
        XCTAssertEqual(FeatureFlagExperimentState.status(.init(key: "example", state: "waiting", waitingOn: ["token_experiments"])),
                       "waiting on token_experiments")
    }

    func testExperimentOptionsMapToRequestsAndRespectSplitSupport() {
        XCTAssertEqual(FeatureFlagExperimentState.options(splits: true).map(\.requestState), ["off", "split", "all"])
        XCTAssertEqual(FeatureFlagExperimentState.options(splits: false).map(\.requestState), ["off", "all"])
        XCTAssertEqual(FeatureFlagExperimentState.Mode.off.label, "Off")
        XCTAssertEqual(FeatureFlagExperimentState.Mode.split.label, "A/B")
        XCTAssertEqual(FeatureFlagExperimentState.Mode.all.label, "On")
    }

    private func setting(_ flag: FeatureFlag, enabled: Bool) -> FeatureFlag {
        FeatureFlag(name: flag.name, description: flag.description, category: flag.category,
                    defaultEnabled: flag.defaultEnabled, enabled: enabled, capabilityPresent: flag.capabilityPresent)
    }

    func testMasterSwitchExplainsEnabledExperimentReportedOff() {
        var loaded = flags
        loaded[1] = setting(loaded[1], enabled: true)
        loaded[3] = setting(loaded[3], enabled: false)
        let entry = ExperimentListEntry(key: "ci_fix_standard_tier", state: "off")
        XCTAssertEqual(FeatureFlagExperimentState.status(entry, flags: loaded), "waiting on token_experiments")
        loaded[1] = setting(loaded[1], enabled: false)
        XCTAssertEqual(FeatureFlagExperimentState.status(entry, flags: loaded), "Off · no work receives treatment")
        loaded[1] = setting(loaded[1], enabled: true)
        loaded[3] = setting(loaded[3], enabled: true)
        XCTAssertEqual(FeatureFlagExperimentState.status(entry, flags: loaded), "Off · no work receives treatment")
    }

    func testGroupedOverrideAndTextCanMatchDifferentMembers() {
        var loaded = flags
        loaded[1] = setting(loaded[1], enabled: true)
        let experiments = [ExperimentListEntry(key: "ci_fix_standard_tier", state: "split", splits: true)]
        XCTAssertEqual(FeatureFlagFilter.items(loaded, experiments: experiments,
                                             query: .init(text: "ab_split", overriddenOnly: true)).map(\.name),
                       ["ci_fix_standard_tier"])
        loaded[1] = setting(loaded[1], enabled: false)
        XCTAssertTrue(FeatureFlagFilter.items(loaded, experiments: experiments,
                                             query: .init(text: "ab_split", overriddenOnly: true)).isEmpty)
        loaded[2] = setting(loaded[2], enabled: false)
        XCTAssertEqual(FeatureFlagFilter.items(loaded, experiments: experiments,
                                             query: .init(text: "ci fix", overriddenOnly: true)).map(\.name),
                       ["ci_fix_standard_tier"])
    }

    @MainActor
    func testCleanupRepliesAndErrorsBelongToTheirRequest() {
        let model = ChatViewModel(socketPath: "/tmp/boss-cleanup-replies-\(UUID().uuidString).sock")
        model.flagCleanupRequests["cleanup-request"] = "editorial_controls"
        model.applyEventForTest(.workError(message: "Unrelated failure", requestId: "other-request"))
        XCTAssertTrue(model.flagCleanupErrors.isEmpty)
        model.applyEventForTest(.workError(message: "Flag changed", requestId: "cleanup-request"))
        XCTAssertEqual(model.flagCleanupErrors["editorial_controls"], "Flag changed")
        XCTAssertNil(model.flagCleanupRequests["cleanup-request"])
        model.flagCleanupRequests["retry"] = "editorial_controls"
        let filed = FlagCleanupPreview(
            name: "editorial_controls", currentState: "OFF", suggestedEnabled: false,
            taskID: "cleanup-chore", productID: "boss"
        )
        model.applyEventForTest(.featureFlagCleanup(filed, requestId: "retry"))
        XCTAssertEqual(model.flagCleanupResponses["editorial_controls"]?.taskID, "cleanup-chore")
        XCTAssertNil(model.flagCleanupRequests["retry"])
        XCTAssertNil(model.flagCleanupErrors["editorial_controls"])
    }

    @MainActor
    func testOnlyASuccessfulFilingPostsTheFiledNotice() throws {
        let model = ChatViewModel(socketPath: "/tmp/boss-cleanup-notice-\(UUID().uuidString).sock")
        model.engine.simulateConnectedForTesting = true
        model.engineSettings = [EngineSetting(
            key: "coordinator.direct_developer_mode", description: "",
            defaultEnabled: false, enabled: true
        )]
        let existing = FlagCleanupPreview(
            name: "editorial_controls", currentState: "OFF", suggestedEnabled: false,
            taskID: "cleanup-chore", productID: "boss"
        )

        let lookup = try XCTUnwrap(model.requestFlagCleanup(name: existing.name))
        model.applyEventForTest(.featureFlagCleanup(existing, requestId: lookup))
        XCTAssertNil(model.flagCleanupFiledNotice)

        let refused = try XCTUnwrap(model.requestFlagCleanup(name: existing.name, keepEnabled: false))
        model.applyEventForTest(.workError(message: "Flag changed", requestId: refused))
        XCTAssertNil(model.flagCleanupFiledNotice)
        XCTAssertTrue(model.flagCleanupFilingRequestIDs.isEmpty)

        let filing = try XCTUnwrap(model.requestFlagCleanup(name: existing.name, keepEnabled: false))
        model.applyEventForTest(.featureFlagCleanup(existing, requestId: filing))
        XCTAssertEqual(model.flagCleanupFiledNotice, existing)
        XCTAssertTrue(model.flagCleanupFilingRequestIDs.isEmpty)
    }

    func testCleanupVisibilityUsesDeveloperModeAndExperimentRegistration() {
        let experiments = [ExperimentListEntry(key: "ci_as_build", state: "split")]
        for name in ["editorial_controls", "ci_as_build", "boss.uiStalls.monitoring"] {
            XCTAssertFalse(FlagCleanupPreview.showsButton(name: name, developmentMode: false, experiments: experiments))
            XCTAssertTrue(FlagCleanupPreview.showsButton(name: name, developmentMode: true, experiments: experiments))
        }
        XCTAssertFalse(FlagCleanupPreview.showsButton(
            name: "ci_as_build_ab_split", developmentMode: true, experiments: experiments
        ))
    }

    @MainActor
    func testCleanupViewModelDefaultsOffAndFollowsExistingSetting() {
        let model = ChatViewModel(socketPath: "/tmp/boss-flag-cleanup-test-\(UUID().uuidString).sock")
        XCTAssertFalse(model.isFlagCleanupEnabled)
        model.engineSettings = [EngineSetting(
            key: "coordinator.direct_developer_mode", description: "",
            defaultEnabled: false, enabled: true
        )]
        XCTAssertTrue(model.isFlagCleanupEnabled)
    }

    func testCleanupDialogStatesDecodeAndDescribePermanentBehavior() {
        for enabled in [true, false] {
            let preview = FlagCleanupPreview.parse([
                "name": "editorial_controls", "current_state": enabled ? "ON" : "OFF",
                "suggested_enabled": enabled, "product_id": "boss",
            ])
            XCTAssertEqual(preview?.suggestedEnabled, enabled)
            XCTAssertTrue(preview?.explanation.contains(enabled ? "permanently ON" : "permanently OFF") == true)
            XCTAssertNil(preview?.taskID)
        }
        let split = FlagCleanupPreview.parse([
            "name": "ci_as_build", "current_state": "Split between ON and OFF groups",
            "suggested_enabled": NSNull(), "product_id": "boss",
        ])
        XCTAssertNil(split?.suggestedEnabled)
        XCTAssertTrue(split?.explanation.contains("Choose whether to keep it on or off") == true)
        let existing = FlagCleanupPreview.parse([
            "name": "ci_as_build", "current_state": "OFF",
            "task_id": "cleanup-chore", "product_id": "boss",
        ])
        XCTAssertEqual(existing?.taskID, "cleanup-chore")
        XCTAssertTrue(existing?.explanation.contains("already open") == true)
        XCTAssertNil(FlagCleanupPreview.parse(["name": "incomplete"]))
    }

    private let flags: [FeatureFlag] = [
        FeatureFlag(
            name: "example_completion_guard",
            description: "Example completion guard.",
            category: "completion",
            defaultEnabled: true,
            enabled: false,
            capabilityPresent: nil
        ),
        FeatureFlag(
            name: "ci_fix_standard_tier",
            description: "CI-fix workers launch on the standard model tier.",
            category: "experiments",
            defaultEnabled: false,
            enabled: false,
            capabilityPresent: nil
        ),
        FeatureFlag(
            name: "ci_fix_standard_tier_ab_split",
            description: "Split companion for the CI-fix standard-tier experiment.",
            category: "experiments",
            defaultEnabled: true,
            enabled: true,
            capabilityPresent: nil
        ),
        FeatureFlag(
            name: "token_experiments",
            description: "Master switch for token-consumption experiments.",
            category: "experiments",
            defaultEnabled: false,
            enabled: true,
            capabilityPresent: nil
        ),
        FeatureFlag(
            name: "editorial_controls",
            description: "Operator editorial controls on the work board.",
            category: "ui",
            defaultEnabled: false,
            enabled: false,
            capabilityPresent: nil
        ),
    ]

    func testNameMatchIsCaseInsensitiveAndPartial() {
        XCTAssertTrue(FeatureFlagFilter.matchesName("ci_fix_standard_tier", query: "STANDARD"))
        XCTAssertTrue(FeatureFlagFilter.matchesName("ci_fix_standard_tier", query: "ci_fix"))
        XCTAssertFalse(FeatureFlagFilter.matchesName("editorial_controls", query: "ci_fix"))
    }

    func testNameMatchIsUnderscoreInsensitive() {
        XCTAssertTrue(FeatureFlagFilter.matchesName("ci_fix_standard_tier", query: "ci fix"))
        XCTAssertTrue(FeatureFlagFilter.matchesName("ci_fix_standard_tier", query: "CI FIX"))
        XCTAssertTrue(FeatureFlagFilter.matchesName("ci_fix_standard_tier", query: "cifix"))
        XCTAssertTrue(FeatureFlagFilter.matchesName("ci_fix_standard_tier", query: "fix standard"))
    }

    func testEmptyQueryMatchesEveryName() {
        XCTAssertTrue(FeatureFlagFilter.matchesName("ci_fix_standard_tier", query: ""))
        XCTAssertTrue(FeatureFlagFilter.matchesName("ci_fix_standard_tier", query: "   "))
    }

    func testDescriptionMatchIsCaseInsensitive() {
        XCTAssertTrue(
            FeatureFlagFilter.matchesDescription(
                "CI-fix workers launch on the standard model tier.",
                query: "standard MODEL"
            )
        )
        XCTAssertFalse(
            FeatureFlagFilter.matchesDescription(
                "CI-fix workers launch on the standard model tier.",
                query: "editorial"
            )
        )
    }

    func testTextFilterMatchesNameOrDescription() {
        let query = FeatureFlagFilter.Query(text: "ci fix")
        XCTAssertEqual(
            FeatureFlagFilter.matching(flags, query: query).map(\.name),
            ["ci_fix_standard_tier", "ci_fix_standard_tier_ab_split"]
        )

        let descriptionQuery = FeatureFlagFilter.Query(text: "editorial controls")
        XCTAssertEqual(
            FeatureFlagFilter.matching(flags, query: descriptionQuery).map(\.name),
            ["editorial_controls"]
        )
    }

    func testOverriddenFilterSelectsExplicitOverrides() {
        let query = FeatureFlagFilter.Query(overriddenOnly: true)
        XCTAssertEqual(
            FeatureFlagFilter.matching(flags, query: query).map(\.name),
            ["example_completion_guard", "token_experiments"]
        )
    }

    func testExperimentsFilterIncludesTokenExperimentsAndSplitCompanions() {
        let query = FeatureFlagFilter.Query(experimentsOnly: true)
        XCTAssertEqual(
            FeatureFlagFilter.matching(flags, query: query).map(\.name),
            [
                "ci_fix_standard_tier",
                "ci_fix_standard_tier_ab_split",
                "token_experiments",
            ]
        )

        let companion = FeatureFlag(
            name: "orphan_ab_split",
            description: "Companion without the experiments category.",
            category: "misc",
            defaultEnabled: true,
            enabled: true,
            capabilityPresent: nil
        )
        XCTAssertTrue(
            FeatureFlagFilter.matches(companion, query: FeatureFlagFilter.Query(experimentsOnly: true))
        )
    }

    func testQuickFiltersCombineWithText() {
        let query = FeatureFlagFilter.Query(text: "token", overriddenOnly: true, experimentsOnly: true)
        XCTAssertEqual(
            FeatureFlagFilter.matching(flags, query: query).map(\.name),
            ["token_experiments"]
        )
    }

    func testGroupingPreservesCategoryOrderAndDropsEmptySections() {
        let grouped = FeatureFlagFilter.grouped(
            flags,
            query: FeatureFlagFilter.Query(text: "ci fix")
        )
        XCTAssertEqual(grouped.map(\.0), ["experiments"])
        XCTAssertEqual(
            grouped.first?.1.map(\.name),
            ["ci_fix_standard_tier", "ci_fix_standard_tier_ab_split"]
        )
    }

    func testFilterSurvivesAFlagRefresh() {
        let query = FeatureFlagFilter.Query(text: "ci fix")
        let first = FeatureFlagFilter.matching(flags, query: query).map(\.name)
        var refreshed = flags
        refreshed.append(
            FeatureFlag(
                name: "ci_fix_example",
                description: "Fixture CI-fix flag.",
                category: "experiments",
                defaultEnabled: false,
                enabled: false,
                capabilityPresent: nil
            )
        )
        let second = FeatureFlagFilter.matching(refreshed, query: query).map(\.name)
        XCTAssertEqual(first, ["ci_fix_standard_tier", "ci_fix_standard_tier_ab_split"])
        XCTAssertEqual(
            second,
            ["ci_fix_standard_tier", "ci_fix_standard_tier_ab_split", "ci_fix_example"]
        )
    }

    func testCountLabelSwitchesToMatchCountWhenFilterIsActive() {
        XCTAssertEqual(
            FeatureFlagFilter.countLabel(matched: 57, total: 57, filterActive: false),
            "57 flags"
        )
        XCTAssertEqual(
            FeatureFlagFilter.countLabel(matched: 3, total: 57, filterActive: true),
            "3 of 57 flags"
        )
        XCTAssertEqual(
            FeatureFlagFilter.countLabel(matched: 1, total: 1, filterActive: false),
            "1 flag"
        )
        XCTAssertEqual(
            FeatureFlagFilter.countLabel(matched: 0, total: 1, filterActive: true),
            "0 of 1 flag"
        )
    }

    func testEmptyFilterResult() {
        let query = FeatureFlagFilter.Query(text: "no-such-flag")
        XCTAssertTrue(FeatureFlagFilter.matching(flags, query: query).isEmpty)
        XCTAssertTrue(FeatureFlagFilter.grouped(flags, query: query).isEmpty)
    }

    func testHeldByBadgeNamesTheExperimentHoldingTheLane() {
        let experiments = [
            ExperimentListEntry(key: "delta_rereview", state: "all", lane: "pre_merge_review", splits: true),
            ExperimentListEntry(
                key: "revision_gate_bar",
                state: "held",
                lane: "pre_merge_review",
                splits: true,
                heldBy: "blocking_waits"
            ),
        ]
        XCTAssertEqual(
            FeatureFlagExperimentState.heldByBadge(
                flagName: "revision_gate_bar",
                experiments: experiments
            ),
            "held by blocking_waits"
        )
        XCTAssertNil(
            FeatureFlagExperimentState.heldByBadge(
                flagName: "delta_rereview",
                experiments: experiments
            )
        )
        XCTAssertNil(
            FeatureFlagExperimentState.heldByBadge(
                flagName: "revision_gate_bar_ab_split",
                experiments: experiments
            )
        )
        XCTAssertEqual(
            FeatureFlagExperimentState.heldByBadge(
                flagName: "held_exp",
                experiments: [ExperimentListEntry(key: "held_exp", state: "held", splits: true)]
            ),
            "held by another experiment"
        )
    }

    @MainActor
    func testFeatureFlagsListEventStoresLaneHolds() {
        let model = ChatViewModel(socketPath: "/tmp/boss-flag-held-\(UUID().uuidString).sock")
        model.applyEventForTest(.featureFlagsList(
            flags: [
                FeatureFlag(
                    name: "revision_gate_bar",
                    description: "Raise the revision gate.",
                    category: "experiments",
                    defaultEnabled: false,
                    enabled: true,
                    capabilityPresent: nil
                )
            ],
            experiments: [
                ExperimentListEntry(
                    key: "revision_gate_bar",
                    state: "held",
                    lane: "pre_merge_review",
                    splits: true,
                    heldBy: "delta_rereview"
                )
            ]
        ))
        XCTAssertEqual(
            FeatureFlagExperimentState.heldByBadge(
                flagName: "revision_gate_bar",
                experiments: model.featureFlagExperiments
            ),
            "held by delta_rereview"
        )
        model.applyEventForTest(.disconnected)
    }

    @MainActor
    func testCaptureFixtureQueryFindsTheCIFixPair() {
        let query = FeatureFlagFilter.Query(text: "ci fix")
        XCTAssertEqual(
            FeatureFlagFilter.matching(BossFeatureFlagsCapture.fixtureFlags, query: query).map(\.name),
            ["ci_fix_standard_tier", "ci_fix_standard_tier_ab_split"]
        )
        XCTAssertEqual(
            FeatureFlagFilter.countLabel(
                matched: 2,
                total: BossFeatureFlagsCapture.fixtureFlags.count,
                filterActive: true
            ),
            "2 of \(BossFeatureFlagsCapture.fixtureFlags.count) flags"
        )
    }

    func testDurationLabelFormatsExactDurationsAndLowerBoundsInLocalTimeZone() throws {
        let chicago = try XCTUnwrap(TimeZone(identifier: "America/Chicago"))
        // 2026-12-14 18:00:00 UTC == 2026-12-14 12:00:00 CST
        let nowEpoch: Int64 = 1_797_271_200
        let now = Date(timeIntervalSince1970: TimeInterval(nowEpoch))

        XCTAssertEqual(
            FeatureFlagDuration.label(enabled: true, sinceEpochS: nowEpoch - 12 * 86_400, exact: true, now: now, timeZone: chicago),
            "On for 12 days"
        )
        XCTAssertEqual(
            FeatureFlagDuration.label(enabled: true, sinceEpochS: nowEpoch - 86_400, exact: true, now: now, timeZone: chicago),
            "On for 1 day"
        )
        XCTAssertEqual(
            FeatureFlagDuration.label(enabled: false, sinceEpochS: nowEpoch - 3 * 3_600, exact: true, now: now, timeZone: chicago),
            "Off for 3 hours"
        )
        XCTAssertEqual(
            FeatureFlagDuration.label(enabled: false, sinceEpochS: nowEpoch - 3_600, exact: true, now: now, timeZone: chicago),
            "Off for 1 hour"
        )
        XCTAssertEqual(
            FeatureFlagDuration.label(enabled: true, sinceEpochS: nowEpoch - 15 * 60, exact: true, now: now, timeZone: chicago),
            "On for 15 minutes"
        )
        XCTAssertEqual(
            FeatureFlagDuration.label(enabled: true, sinceEpochS: nowEpoch - 60, exact: true, now: now, timeZone: chicago),
            "On for 1 minute"
        )
        XCTAssertEqual(
            FeatureFlagDuration.label(enabled: false, sinceEpochS: nowEpoch - 20, exact: true, now: now, timeZone: chicago),
            "Off for <1 minute"
        )
        // Lower bound in the same year omits the year ("Dec 2").
        XCTAssertEqual(
            FeatureFlagDuration.label(enabled: false, sinceEpochS: nowEpoch - 12 * 86_400, exact: false, now: now, timeZone: chicago),
            "Off since at least Dec 2"
        )
        // Lower bound crossing a UTC day boundary uses the user's local calendar date.
        // 2026-12-03 03:00:00 UTC is still Dec 2 at 21:00 CST in America/Chicago.
        let utcDec3Early: Int64 = 1_796_266_800
        XCTAssertEqual(
            FeatureFlagDuration.label(enabled: false, sinceEpochS: utcDec3Early, exact: false, now: now, timeZone: chicago),
            "Off since at least Dec 2"
        )
        // Lower bound from a prior year includes the year.
        let priorYearEpoch: Int64 = 1_764_698_400 // 2025-12-02 18:00:00 UTC
        XCTAssertEqual(
            FeatureFlagDuration.label(enabled: true, sinceEpochS: priorYearEpoch, exact: false, now: now, timeZone: chicago),
            "On since at least Dec 2, 2025"
        )
        // Older engine omitting state_since_epoch_s renders nothing.
        XCTAssertNil(FeatureFlagDuration.label(enabled: true, sinceEpochS: nil, exact: false, now: now, timeZone: chicago))
    }

    func testDurationTooltipIncludesExactLocalTimeAndDistinguishesLowerBound() throws {
        let chicago = try XCTUnwrap(TimeZone(identifier: "America/Chicago"))
        // 2026-12-02 18:30:00 UTC == Dec 2, 2026 at 12:30:00 PM CST
        let epoch: Int64 = 1_796_236_200
        let exactTip = try XCTUnwrap(
            FeatureFlagDuration.tooltip(enabled: true, sinceEpochS: epoch, exact: true, timeZone: chicago)
        )
        XCTAssertTrue(exactTip.hasPrefix("Last changed to ON on "), exactTip)
        XCTAssertTrue(exactTip.contains("Dec 2, 2026"), exactTip)
        XCTAssertTrue(exactTip.contains("12:30:00"), exactTip)
        XCTAssertTrue(exactTip.contains("GMT-06:00"), exactTip)

        let lowerTip = try XCTUnwrap(
            FeatureFlagDuration.tooltip(enabled: false, sinceEpochS: epoch, exact: false, timeZone: chicago)
        )
        XCTAssertTrue(lowerTip.hasPrefix("First seen OFF on "), lowerTip)
        XCTAssertTrue(lowerTip.contains("no change recorded since"), lowerTip)
        XCTAssertTrue(lowerTip.contains("GMT-06:00"), lowerTip)

        XCTAssertNil(FeatureFlagDuration.tooltip(enabled: true, sinceEpochS: nil, exact: false, timeZone: chicago))
    }

    func testParseFeatureFlagDecodesStateSinceFieldsAndDefaultsMissingValues() {
        let client = EngineClient(socketPath: "/tmp/boss-parse-flag-\(UUID().uuidString).sock")
        let decoded = client.parseFeatureFlag([
            "name": "editorial_controls",
            "description": "Controls",
            "category": "ui",
            "default_enabled": false,
            "enabled": true,
            "state_since_epoch_s": 1_796_236_200,
            "state_since_exact": true,
        ])
        XCTAssertEqual(decoded?.stateSinceEpochS, 1_796_236_200)
        XCTAssertEqual(decoded?.stateSinceExact, true)

        let legacy = client.parseFeatureFlag([
            "name": "editorial_controls",
            "description": "Controls",
            "category": "ui",
            "default_enabled": false,
            "enabled": false,
        ])
        XCTAssertNil(legacy?.stateSinceEpochS)
        XCTAssertEqual(legacy?.stateSinceExact, false)
    }

    @MainActor
    func testUnrelatedModelUpdatesDoNotEvaluateFeatureFlagRows() throws {
        let model = ChatViewModel(socketPath: "/tmp/boss-flag-rows-\(UUID().uuidString).sock")
        model.featureFlags = Array(BossFeatureFlagsCapture.fixtureFlags.prefix(4))
        _ = NSApplication.shared
        WindowVisibility.testOcclusionVisible = true
        defer { WindowVisibility.resetTestOverrides() }
        let suite = "SettingsUnrelatedUpdates.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        let controller = SettingsWindowController(
            chatModel: model, updateModel: UpdateModel.makeForApp(defaults: defaults), defaults: defaults)
        let window = try XCTUnwrap(controller.window)
        window.alphaValue = 0
        defer { window.close() }
        controller.tabs.selectedTabViewItemIndex = try XCTUnwrap(SettingsTab.allCases.firstIndex(of: .flags))
        FeatureFlagsPageDiagnostics.reset()
        _ = controller.perform(NSSelectorFromString("showWindow:"), with: nil)
        window.layoutIfNeeded()
        pumpRunLoop(0.15)
        WindowVisibility.ping(window)
        pumpRunLoop()
        XCTAssertTrue(controller.flagStore.isVisibleForTesting)
        XCTAssertGreaterThan(FeatureFlagsPageDiagnostics.rowEvaluations, 0)

        FeatureFlagsPageDiagnostics.reset()
        model.workErrorMessage = "unrelated app update"
        model.navigationMode = .work
        model.engineSettings = [
            EngineSetting(key: "workers.background_throttle", description: "",
                          defaultEnabled: false, enabled: true),
            EngineSetting(key: "coordinator.direct_developer_mode", description: "",
                          defaultEnabled: false, enabled: false),
        ]
        pumpRunLoop()
        XCTAssertEqual(FeatureFlagsPageDiagnostics.rowEvaluations, 0,
                       "unrelated model publishes must not re-evaluate flag rows")

        FeatureFlagsPageDiagnostics.reset()
        model.engineSettings = [
            EngineSetting(key: "workers.background_throttle", description: "",
                          defaultEnabled: false, enabled: true),
            EngineSetting(key: "coordinator.direct_developer_mode", description: "",
                          defaultEnabled: false, enabled: true),
        ]
        pumpRunLoop()
        XCTAssertGreaterThan(FeatureFlagsPageDiagnostics.rowEvaluations, 0,
                             "turning developer mode on still updates cleanup controls")

        FeatureFlagsPageDiagnostics.reset()
        var flags = model.featureFlags
        flags[0] = FeatureFlag(
            name: flags[0].name,
            description: flags[0].description,
            category: flags[0].category,
            defaultEnabled: flags[0].defaultEnabled,
            enabled: !flags[0].enabled,
            capabilityPresent: flags[0].capabilityPresent,
            stateSinceEpochS: flags[0].stateSinceEpochS,
            stateSinceExact: flags[0].stateSinceExact
        )
        model.featureFlags = flags
        pumpRunLoop()
        XCTAssertGreaterThan(FeatureFlagsPageDiagnostics.rowEvaluations, 0,
                             "a flag-state change still re-evaluates the rows")
    }

    @MainActor
    func testProductionFlagRowsUseASharedClockAndDoNotFormatTooltips() throws {
        let model = ChatViewModel(socketPath: "/tmp/boss-flag-clock-\(UUID().uuidString).sock")
        model.featureFlags = Array(BossFeatureFlagsCapture.fixtureFlags.prefix(4))
        let store = FeatureFlagsStore(model: model, clockInterval: 0.05)
        FeatureFlagsPageDiagnostics.reset()
        FeatureFlagDuration.resetTooltipCallCount()
        let host = NSHostingView(rootView: FeatureFlagsPage(
            store: store,
            initialQuery: FeatureFlagFilter.Query(),
            refreshOnAppear: false,
            referenceDate: nil
        )
        .frame(width: 640, height: 720))
        let window = NSWindow(
            contentRect: NSRect(x: -10000, y: -10000, width: 640, height: 720),
            styleMask: [.titled, .closable, .resizable],
            backing: .buffered,
            defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentView = host
        window.layoutIfNeeded()
        defer { window.close() }
        pumpRunLoop()
        XCTAssertGreaterThan(FeatureFlagsPageDiagnostics.rowEvaluations, 0)
        XCTAssertGreaterThan(FeatureFlagsPageDiagnostics.durationLabelEvaluations, 0)
        XCTAssertEqual(FeatureFlagDuration.tooltipCallCount, 0,
                       "evaluating rows must not format the hover tooltip")

        // With the shared clock stopped, advancing time past its shortened
        // period is not a store publish, so neither rows nor labels re-evaluate.
        FeatureFlagsPageDiagnostics.reset()
        FeatureFlagDuration.resetTooltipCallCount()
        store.setWindowVisible(false)
        XCTAssertFalse(store.clockIsRunningForTesting)
        pumpRunLoop(0.2)
        XCTAssertEqual(FeatureFlagsPageDiagnostics.rowEvaluations, 0,
                       "time passing without a store publish must not re-evaluate rows")
        XCTAssertEqual(FeatureFlagsPageDiagnostics.durationLabelEvaluations, 0,
                       "time passing without a store publish must not re-evaluate duration labels")
        XCTAssertEqual(FeatureFlagDuration.tooltipCallCount, 0)
        store.tickClockForTesting(store.now.addingTimeInterval(120))
        pumpRunLoop()
        XCTAssertEqual(FeatureFlagsPageDiagnostics.durationLabelEvaluations, 0,
                       "a hidden store's clock tick must not publish")

        store.setWindowVisible(true)
        pumpRunLoop()
        XCTAssertGreaterThan(FeatureFlagsPageDiagnostics.rowEvaluations, 0,
                             "returning to the store refreshes rows")
        XCTAssertGreaterThan(FeatureFlagsPageDiagnostics.durationLabelEvaluations, 0,
                             "returning to the store refreshes duration labels")
        XCTAssertEqual(FeatureFlagDuration.tooltipCallCount, 0)
    }

    @MainActor
    func testFeatureFlagStoreIgnoresUnrelatedEngineSettings() {
        let model = ChatViewModel(socketPath: "/tmp/boss-flag-settings-\(UUID().uuidString).sock")
        let store = FeatureFlagsStore(model: model, clockEnabled: false)
        var publishes = 0
        let token = store.objectWillChange.sink { publishes += 1 }
        defer { token.cancel() }
        model.engineSettings = [
            EngineSetting(key: "workers.background_throttle", description: "",
                          defaultEnabled: false, enabled: true),
        ]
        XCTAssertEqual(publishes, 0, "a non-developer-mode engine setting must not invalidate the store")
        model.engineSettings = [
            EngineSetting(key: "workers.background_throttle", description: "",
                          defaultEnabled: false, enabled: true),
            EngineSetting(key: "coordinator.direct_developer_mode", description: "",
                          defaultEnabled: false, enabled: true),
        ]
        XCTAssertEqual(publishes, 1, "developer-mode changes must still invalidate the store")
    }

    @MainActor
    func testFeatureFlagRowsDoNotEvaluateWhileWindowIsHidden() throws {
        let app = NSApplication.shared
        let oldPolicy = app.activationPolicy()
        _ = app.setActivationPolicy(.regular)
        defer { _ = app.setActivationPolicy(oldPolicy) }
        WindowVisibility.resetTestOverrides()
        defer { WindowVisibility.resetTestOverrides() }

        let suite = "FeatureFlagHiddenWindow.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        let model = ChatViewModel(socketPath: "/tmp/boss-flag-hidden-\(UUID().uuidString).sock")
        model.featureFlags = Array(BossFeatureFlagsCapture.fixtureFlags.prefix(4))
        let updates = UpdateModel.makeForApp(defaults: defaults)
        let controller = SettingsWindowController(chatModel: model, updateModel: updates, defaults: defaults)
        let window = try XCTUnwrap(controller.window)
        window.alphaValue = 0
        WindowVisibility.testOcclusionVisible = true
        defer { window.close() }
        controller.tabs.selectedTabViewItemIndex = try XCTUnwrap(SettingsTab.allCases.firstIndex(of: .flags))
        FeatureFlagsPageDiagnostics.reset()
        FeatureFlagDuration.resetTooltipCallCount()
        _ = controller.perform(NSSelectorFromString("showWindow:"), with: nil)
        window.layoutIfNeeded()
        pumpRunLoop(0.15)
        XCTAssertTrue(window.isVisible, "showWindow must order Settings on screen so the probe can hide later")
        WindowVisibility.ping(window)
        pumpRunLoop()
        XCTAssertGreaterThan(FeatureFlagsPageDiagnostics.rowEvaluations, 0)
        XCTAssertEqual(FeatureFlagDuration.tooltipCallCount, 0)

        func mutateFlagsAndUnrelatedState() {
            var flags = model.featureFlags
            flags[0] = FeatureFlag(
                name: flags[0].name,
                description: flags[0].description,
                category: flags[0].category,
                defaultEnabled: flags[0].defaultEnabled,
                enabled: !flags[0].enabled,
                capabilityPresent: flags[0].capabilityPresent,
                stateSinceEpochS: flags[0].stateSinceEpochS,
                stateSinceExact: flags[0].stateSinceExact
            )
            model.featureFlags = flags
            model.workErrorMessage = "hidden update"
        }

        func showAndAssertDelivered(_ message: String) {
            WindowVisibility.resetTestOverrides()
            window.alphaValue = 0
            WindowVisibility.testOcclusionVisible = true
            _ = controller.perform(NSSelectorFromString("showWindow:"), with: nil)
            window.layoutIfNeeded()
            pumpRunLoop(0.15)
            XCTAssertTrue(window.isVisible)
            WindowVisibility.ping(window)
            pumpRunLoop()
            FeatureFlagsPageDiagnostics.reset()
            FeatureFlagDuration.resetTooltipCallCount()
            mutateFlagsAndUnrelatedState()
            pumpRunLoop()
            XCTAssertGreaterThan(FeatureFlagsPageDiagnostics.rowEvaluations, 0, message)
            XCTAssertGreaterThan(FeatureFlagsPageDiagnostics.durationLabelEvaluations, 0, message)
            XCTAssertEqual(FeatureFlagDuration.tooltipCallCount, 0, message)
        }

        func hideWithOnly(_ condition: () -> Void, _ message: String) {
            condition()
            pumpRunLoop()
            settleHidden(window)
            mutateFlagsAndUnrelatedState()
            controller.flagStore.tickClockForTesting(controller.flagStore.now.addingTimeInterval(120))
            pumpRunLoop()
            XCTAssertEqual(FeatureFlagsPageDiagnostics.rowEvaluations, 0, message)
            XCTAssertEqual(FeatureFlagsPageDiagnostics.durationLabelEvaluations, 0, message)
            XCTAssertEqual(FeatureFlagDuration.tooltipCallCount, 0, message)
        }

        showAndAssertDelivered("the visible Settings window delivers flag updates")

        hideWithOnly({ window.orderOut(nil) }, "orderOut must not evaluate flag rows")
        showAndAssertDelivered("re-showing after orderOut delivers updates")

        hideWithOnly({
            WindowVisibility.testAppHidden = true
            WindowVisibility.ping(window)
        }, "an app-hidden Settings window must not evaluate flag rows")
        showAndAssertDelivered("unhiding the app delivers updates")

        WindowVisibility.resetTestOverrides()
        window.alphaValue = 1
        WindowVisibility.testOcclusionVisible = true
        WindowVisibility.ping(window)
        pumpRunLoop()
        FeatureFlagsPageDiagnostics.reset()
        mutateFlagsAndUnrelatedState()
        pumpRunLoop()
        XCTAssertGreaterThan(FeatureFlagsPageDiagnostics.rowEvaluations, 0,
                             "an uncovered Settings window delivers flag updates")
        hideWithOnly({
            WindowVisibility.testOcclusionVisible = false
            WindowVisibility.ping(window)
        }, "a fully covered Settings window must not evaluate flag rows")
        showAndAssertDelivered("uncovering the Settings window delivers updates")

        hideWithOnly({ window.close() }, "a closed Settings window must not evaluate flag rows")

        FeatureFlagsPageDiagnostics.reset()
        FeatureFlagDuration.resetTooltipCallCount()
        WindowVisibility.resetTestOverrides()
        window.alphaValue = 0
        WindowVisibility.testOcclusionVisible = true
        _ = controller.perform(NSSelectorFromString("showWindow:"), with: nil)
        window.layoutIfNeeded()
        pumpRunLoop(0.15)
        XCTAssertGreaterThan(FeatureFlagsPageDiagnostics.rowEvaluations, 0,
                             "returning to view delivers the pending flag update")
        XCTAssertEqual(FeatureFlagDuration.tooltipCallCount, 0)
    }

    @MainActor
    func testFeatureFlagsClockStopsWhenLeavingFlagsTabAndClosingSettings() throws {
        let app = NSApplication.shared
        let oldPolicy = app.activationPolicy()
        _ = app.setActivationPolicy(.regular)
        defer { _ = app.setActivationPolicy(oldPolicy) }
        WindowVisibility.resetTestOverrides()
        defer { WindowVisibility.resetTestOverrides() }

        let suite = "FeatureFlagTabSwitch.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        let model = ChatViewModel(socketPath: "/tmp/boss-flag-tab-\(UUID().uuidString).sock")
        model.featureFlags = Array(BossFeatureFlagsCapture.fixtureFlags.prefix(4))
        let updates = UpdateModel.makeForApp(defaults: defaults)
        let controller = SettingsWindowController(chatModel: model, updateModel: updates, defaults: defaults)
        let window = try XCTUnwrap(controller.window)
        window.alphaValue = 0
        WindowVisibility.testOcclusionVisible = true
        defer { window.close() }
        let flagsIndex = try XCTUnwrap(SettingsTab.allCases.firstIndex(of: .flags))
        let workersIndex = try XCTUnwrap(SettingsTab.allCases.firstIndex(of: .workers))
        controller.tabs.selectedTabViewItemIndex = flagsIndex
        _ = controller.perform(NSSelectorFromString("showWindow:"), with: nil)
        window.layoutIfNeeded()
        pumpRunLoop(0.15)
        WindowVisibility.ping(window)
        pumpRunLoop()
        XCTAssertTrue(controller.flagStore.isVisibleForTesting)
        XCTAssertTrue(controller.flagStore.clockIsRunningForTesting)
        XCTAssertGreaterThan(FeatureFlagsPageDiagnostics.rowEvaluations, 0)

        controller.tabs.selectedTabViewItemIndex = workersIndex
        pumpRunLoop(0.15)
        XCTAssertFalse(controller.flagStore.isVisibleForTesting,
                       "leaving the Flags tab must report the page not visible")
        XCTAssertFalse(controller.flagStore.clockIsRunningForTesting,
                       "leaving the Flags tab must stop the shared flag clock")
        FeatureFlagsPageDiagnostics.reset()
        model.workErrorMessage = "detached flag update"
        pumpRunLoop()
        XCTAssertEqual(FeatureFlagsPageDiagnostics.rowEvaluations, 0,
                       "a detached Flags tab must not evaluate rows")

        window.close()
        pumpRunLoop(0.15)
        XCTAssertFalse(controller.flagStore.isVisibleForTesting)
        XCTAssertFalse(controller.flagStore.clockIsRunningForTesting)

        controller.tabs.selectedTabViewItemIndex = flagsIndex
        pumpRunLoop(0.15)
        FeatureFlagsPageDiagnostics.reset()
        model.featureFlags = Array(BossFeatureFlagsCapture.fixtureFlags.prefix(3))
        pumpRunLoop()
        XCTAssertFalse(controller.flagStore.isVisibleForTesting,
                       "reattaching a Flags page into a closed window stays hidden")
        XCTAssertFalse(controller.flagStore.clockIsRunningForTesting)
        XCTAssertEqual(FeatureFlagsPageDiagnostics.rowEvaluations, 0,
                       "reattaching into a closed Settings window must not evaluate rows")

        FeatureFlagsPageDiagnostics.reset()
        WindowVisibility.resetTestOverrides()
        WindowVisibility.testOcclusionVisible = true
        _ = controller.perform(NSSelectorFromString("showWindow:"), with: nil)
        window.layoutIfNeeded()
        pumpRunLoop(0.15)
        XCTAssertTrue(controller.flagStore.isVisibleForTesting)
        XCTAssertTrue(controller.flagStore.clockIsRunningForTesting)
        XCTAssertGreaterThan(FeatureFlagsPageDiagnostics.rowEvaluations, 0,
                             "reopening Settings must deliver the flag changes")
    }

    @MainActor
    func testDurationAccessibilityHelpFormatsOnDemand() throws {
        let flag = try XCTUnwrap(BossFeatureFlagsCapture.fixtureFlags.first { $0.stateSinceEpochS != nil })
        let view = OnDemandTooltip.TooltipView()
        view.makeText = { FeatureFlagDuration.tooltip(for: flag) ?? "" }
        FeatureFlagDuration.resetTooltipCallCount()
        XCTAssertEqual(FeatureFlagDuration.tooltipCallCount, 0)
        let help = try XCTUnwrap(view.accessibilityHelp())
        XCTAssertFalse(help.isEmpty)
        XCTAssertEqual(FeatureFlagDuration.tooltipCallCount, 1)
        XCTAssertEqual(help, FeatureFlagDuration.tooltip(for: flag))
    }

    @MainActor
    private func settleHidden(_ window: NSWindow) {
        WindowVisibility.ping(window)
        pumpRunLoop()
        // Drop any last layout pass that ran while the window was leaving
        // the screen. The assertions cover work after it is already hidden.
        FeatureFlagsPageDiagnostics.reset()
        FeatureFlagDuration.resetTooltipCallCount()
    }

    @MainActor
    private func pumpRunLoop(_ seconds: TimeInterval = 0.05) {
        RunLoop.current.run(until: Date().addingTimeInterval(seconds))
    }
}

