import XCTest
@testable import Boss

final class FeatureFlagFilterTests: XCTestCase {
    private let flags: [FeatureFlag] = [
        FeatureFlag(
            name: "detect_pr_cold_fallback",
            description: "Cold-path PR detection fallback.",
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
            ["detect_pr_cold_fallback", "token_experiments"]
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
                name: "ci_fix_detailed_brief",
                description: "Richer CI-fix briefs.",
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
            ["ci_fix_standard_tier", "ci_fix_standard_tier_ab_split", "ci_fix_detailed_brief"]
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
            "2 of 8 flags"
        )
    }
}
