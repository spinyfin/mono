import AppKit
import SwiftUI
import XCTest
@testable import Boss

/// Unit tests for the Experiments comparison tab: wire decoding, formatter
/// honesty invariants, comparison builder, Sol/Astra adapter, and navigation
/// transitions to Breakdown and Over time.
final class TokenUsageExperimentTests: XCTestCase {

    func testBalanceWireCompatibilityAndWarningFormatting() throws {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let data = Data(#"{"by_first_driver":[{"key":"codex","label":"codex","sample_ratio":{"treatment_families":26,"control_families":57,"expected_treatment_share":0.5,"two_sided_p_value":0.00087755178,"warning":true}}],"by_product":[{"key":"product-a","label":"Same name","sample_ratio":{"treatment_families":11,"control_families":0,"expected_treatment_share":1,"two_sided_p_value":null,"warning":false}}]}"#.utf8)
        let balance = try decoder.decode(ExperimentBalance.self, from: data)
        let driver = try XCTUnwrap(balance.byFirstDriver.first)
        XCTAssertTrue(driver.sampleRatio.warning)
        XCTAssertEqual(driver.summary, "Treatment 26 / Control 57 · expected 50% treatment · two-sided binomial p=0.000878")
        let product = try XCTUnwrap(balance.byProduct.first)
        XCTAssertEqual(product.displayLabel, "Same name (product-a)")
        XCTAssertTrue(product.summary.hasSuffix("p=unknown"))
        XCTAssertFalse(product.sampleRatio.warning)
        var snapshot = ExperimentComparisonBuilder.previewSnapshotForHealth()
        XCTAssertNil(snapshot.health?.balance, "Older reports omit standing balance checks")
        snapshot.health?.balance = balance
        XCTAssertEqual(snapshot.health?.balance?.byFirstDriver.first?.sampleRatio.controlFamilies, 57)
        let empty = try decoder.decode(ExperimentBalance.self, from: Data(#"{"by_first_driver":[],"by_product":[]}"#.utf8))
        XCTAssertTrue(empty.byProduct.isEmpty)
    }

    func testStandingDriverDeltaSummaryPreservesComparabilityAndUnknowns() throws {
        let snapshot = ExperimentComparisonBuilder.previewSnapshotForDeltaColors()
        let claude = try XCTUnwrap(snapshot.driverBreakdowns.first { $0.driver == "claude" })
        let codex = try XCTUnwrap(snapshot.driverBreakdowns.first { $0.driver == "codex" })
        XCTAssertEqual(ExperimentDriverDeltaSummary.deltaText(rowID: "outcome-merge-rate", driver: claude), "+10.0 pp")
        XCTAssertEqual(ExperimentDriverDeltaSummary.deltaText(rowID: "missing-metric", driver: claude), "unknown")
        XCTAssertEqual(ExperimentDriverDeltaSummary.deltaText(rowID: "outcome-estimated-usd-per-family", driver: claude), "— unknown")
        XCTAssertEqual(ExperimentDriverDeltaSummary.deltaText(rowID: "outcome-merge-rate", driver: codex), "not comparable")
        let stageRow = ExperimentComparisonRow(id: "stage-runs-mean-tokens", metric: "Mean tokens / primary-stage run",
            treatment: .known("80,000"), control: .known("100,000"), delta: .known("-20,000"))
        var stageDriver = claude
        stageDriver.affectedStageRunRows = [stageRow]
        XCTAssertEqual(ExperimentDriverDeltaSummary.deltaText(rowID: stageRow.id, driver: stageDriver), "-20,000")
        stageDriver.affectedStageRunRows[0].delta = nil
        XCTAssertEqual(ExperimentDriverDeltaSummary.deltaText(rowID: stageRow.id, driver: stageDriver), "unknown")
        stageDriver.affectedStageRunRows[0].delta = .unknown("unpriced runs")
        XCTAssertEqual(ExperimentDriverDeltaSummary.deltaText(rowID: stageRow.id, driver: stageDriver), "— unpriced runs")
        stageDriver.showDeltaColumn = false
        XCTAssertEqual(ExperimentDriverDeltaSummary.deltaText(rowID: stageRow.id, driver: stageDriver), "not comparable")

    }

    func testVerdictTitlesCoverEveryWireStateAndUnknownFallback() throws {
        let cases = [
            ("too_early", "Too early"),
            ("no_clear_difference", "No clear difference yet"),
            ("promising", "Promising"),
            ("not_promising", "Not promising"),
            ("cannot_tell", "Cannot tell"),
            ("future_state", "No clear difference yet"),
        ]
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        for (state, expectedTitle) in cases {
            let json = """
            {"state":"\(state)","metric":"filed work · mean tokens / finished family",
             "treatment":80000,"control":100000,"delta":-20000,
             "interval_low":-28000,"interval_high":-12000,
             "treatment_measured_families":40,"control_measured_families":36,"detail":"Token signal only"}
            """
            let verdict = try decoder.decode(ExperimentVerdict.self, from: Data(json.utf8))
            XCTAssertEqual(verdict.state, state)
            XCTAssertEqual(verdict.title, expectedTitle)
        }
    }

    func testCannotTellTitleNamesTheGuardThatDecided() throws {
        let json = """
        {"state":"cannot_tell","cannot_tell_reason":"too much token data is missing","metric":"tokens",
         "caveats":["Left out 12 of 134."],"treatment_measured_families":122,"control_measured_families":108,
         "detail":"Token signal only"}
        """
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let verdict = try decoder.decode(ExperimentVerdict.self, from: Data(json.utf8))
        XCTAssertEqual(verdict.title, "Cannot tell: too much token data is missing")
        XCTAssertEqual(verdict.caveats, ["Left out 12 of 134."])
    }

    @MainActor
    func testVerdictViewRendersNonEmptyExplanationAndHidesNilOrEmpty() throws {
        let base = try XCTUnwrap(ExperimentComparisonBuilder.previewSnapshotForVerdict("clear").health?.overall.verdict)

        func fittedHeight(for explanation: String?) -> CGFloat {
            var verdict = base
            verdict.explanation = explanation
            let host = NSHostingView(rootView: TokenUsageExperimentVerdictView(verdict: verdict).frame(width: 600))
            host.layoutSubtreeIfNeeded()
            return host.fittingSize.height
        }

        let nilHeight = fittedHeight(for: nil)
        let emptyHeight = fittedHeight(for: "")
        let presentHeight = fittedHeight(for: "Treatment used 20k fewer tokens per filed work finished family (95% interval 12k–28k fewer).")

        XCTAssertEqual(emptyHeight, nilHeight, accuracy: 0.5, "Empty explanation must not render extra height")
        XCTAssertGreaterThan(presentHeight, nilHeight + 5, "Non-empty explanation must render below the verdict title")
    }

    func testVerdictWireValuesAndUncertaintySurviveSnapshot() throws {
        let json = """
        {"state":"promising","metric":"filed work · mean tokens / finished family",
         "treatment":80000,"control":100000,"delta":-20000,
         "interval_low":-28000,"interval_high":-12000,
         "treatment_measured_families":40,"control_measured_families":36,"detail":"Token signal only",
         "explanation":"Treatment used 20k fewer tokens per filed work finished family (95% interval 12k–28k fewer); guardrail sample 36/40 not reached."}
        """
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let verdict = try decoder.decode(ExperimentVerdict.self, from: Data(json.utf8))
        var snapshot = ExperimentComparisonBuilder.previewSnapshotForVerdict("clear")
        snapshot.health?.overall.verdict = verdict
        XCTAssertEqual(snapshot.health?.overall.verdict?.delta, -20_000)
        XCTAssertEqual(snapshot.health?.overall.verdict?.intervalLow, -28_000)
        XCTAssertEqual(snapshot.health?.overall.verdict?.intervalHigh, -12_000)
        XCTAssertEqual(snapshot.health?.overall.verdict?.title, "Promising")
        XCTAssertEqual(
            snapshot.health?.overall.verdict?.explanation,
            "Treatment used 20k fewer tokens per filed work finished family (95% interval 12k–28k fewer); guardrail sample 36/40 not reached."
        )
    }

    func testCompactProgressPreservesUnknownAndReachedStates() {
        let unknown = ExperimentGateProjection(requiredPerArm: 40, unit: "qualifying events", observed: 0,
            observedUnknown: true, notProjectedReason: "qualification not recorded")
        XCTAssertEqual(unknown.compactSummary("guardrail"), "?/40 guardrail · ETA unknown")
        XCTAssertTrue(unknown.summary.contains("qualification not recorded"))
        let reached = ExperimentGateProjection(requiredPerArm: 15, unit: "families", observed: 36, daysRemaining: 0)
        XCTAssertEqual(reached.compactSummary("comparison"), "36/15 comparison · reached")
    }

    func testDriverSelectionDoesNotReuseOverallVerdict() throws {
        var snapshot = ExperimentComparisonBuilder.previewSnapshotForVerdict("inapplicable")
        XCTAssertEqual(snapshot.selectedHealthCohort?.verdict?.title, "Promising")
        snapshot.selectedDriverFilter = "agy"
        XCTAssertNil(snapshot.selectedHealthCohort?.verdict)
        XCTAssertEqual(snapshot.selectedHealthCohort?.sampleRatio.treatmentFamilies, 0)
        snapshot.selectedDriverFilter = "missing"
        XCTAssertNil(snapshot.selectedHealthCohort)
        snapshot.selectedDriverFilter = "claude"
        XCTAssertEqual(snapshot.selectedHealthCohort?.verdict?.treatment, 80_000)
    }

    func testHealthSnakeCaseDecodingAndUnknownProjection() throws {
        let health = try XCTUnwrap(ExperimentComparisonBuilder.previewSnapshotForHealth().health)
        let encoder = JSONEncoder()
        encoder.keyEncodingStrategy = .convertToSnakeCase
        let data = try encoder.encode(health)
        XCTAssertTrue(String(decoding: data, as: UTF8.self).contains("two_sided_p_value"))
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let decoded = try decoder.decode(ExperimentHealth.self, from: data)
        XCTAssertEqual(decoded, health)
        XCTAssertTrue(decoded.overall.sampleRatio.warning)
        XCTAssertEqual(decoded.overall.arms[1].qualifyingEvents, 0)
        XCTAssertEqual(decoded.overall.arms[1].comparisonProjection.daysRemaining, 1)
        XCTAssertEqual(decoded.overall.arms[1].guardrailProjection?.observed, 10)
        XCTAssertTrue(decoded.overall.arms[0].guardrailProjection!.summary.contains("~0.7 days"))
        let stalled = ExperimentGateProjection(requiredPerArm: 40, unit: "qualifying events", observed: 0,
            notProjectedReason: "0 qualifying events in window")
        XCTAssertTrue(stalled.summary.contains("not projected: 0 qualifying events"))
        var outcomes = ExperimentOutcomes(experiment: "alpha")
        outcomes.health = decoded
        let snapshot = ExperimentComparisonBuilder.buildExperiment(key: "alpha", usageReport: nil,
            outcomesReport: ExperimentOutcomesReport(masterSwitchOn: true, experiments: [], outcomes: outcomes), estimateUsd: false)
        XCTAssertEqual(snapshot.health, decoded)
    }

    func testExperimentListEntryParsesSnakeCaseFromDictionary() {
        let payload: [String: Any] = [
            "key": "ci_as_checkleft",
            "state": "held",
            "lane": "worker_prompt",
            "splits": true,
            "waiting_on": ["token_experiments"],
            "held_by": "ci_as_build",
            "applicable_drivers": ["claude"],
            "primary_stage": "implementation",
            "run_predicate_label": "standard",
        ]
        let entry = ExperimentListEntry.parse(payload)
        XCTAssertEqual(entry?.key, "ci_as_checkleft")
        XCTAssertEqual(entry?.state, "held")
        XCTAssertEqual(entry?.lane, "worker_prompt")
        XCTAssertEqual(entry?.splits, true)
        XCTAssertEqual(entry?.requires, [])
        XCTAssertEqual(entry?.waitingOn, ["token_experiments"])
        XCTAssertEqual(entry?.heldBy, "ci_as_build")
        XCTAssertEqual(entry?.applicableDrivers, ["claude"])
        XCTAssertEqual(entry?.primaryStage, "implementation")
        XCTAssertEqual(entry?.runPredicateLabel, "standard")
    }

    func testComparisonDoesNotReuseRepliesAcrossSelectionsOrWindows() {
        var usage = UsageRequestState<String>()
        var outcomes = UsageRequestState<String>()
        usage.beginRequest(requestId: "usage-a", clearingReport: true)
        XCTAssertTrue(usage.receive("A", requestId: "usage-a"))
        outcomes.beginRequest(requestId: "outcomes-a", clearingReport: true)
        XCTAssertTrue(outcomes.receive("A", requestId: "outcomes-a"))
        usage.invalidatePending(clearingReport: true)
        outcomes.invalidatePending(clearingReport: true)
        XCTAssertNil(usage.report)
        XCTAssertNil(outcomes.report)
        usage.beginRequest(requestId: "usage-b", clearingReport: true)
        outcomes.beginRequest(requestId: "outcomes-b", clearingReport: true)
        XCTAssertTrue(outcomes.receive("B", requestId: "outcomes-b"))
        XCTAssertTrue(usage.receiveError(message: "failed", requestId: "usage-b"))
        XCTAssertNil(usage.report)
        XCTAssertEqual(outcomes.report, "B")
        outcomes.invalidatePending(clearingReport: true)
        XCTAssertNil(outcomes.report)
        XCTAssertFalse(outcomes.receive("A", requestId: "outcomes-a"))
    }

    func testComparisonFollowsSharedExperimentPickerAcrossTabs() {
        let next = ExperimentNavigation.comparisonTarget(afterSelecting: "B", current: .experiment("A"))
        XCTAssertEqual(next, .experiment("B"))
        XCTAssertEqual(ExperimentNavigation.comparisonTarget(afterSelecting: "B", current: .sol), .sol)
    }

    func testMissingOutcomesLeavesFamilyCountsUnknown() {
        let loading = ExperimentComparisonBuilder.buildExperiment(
            key: "alpha", usageReport: nil, outcomesReport: nil, estimateUsd: false, outcomesLoading: true
        )
        XCTAssertNil(loading.treatmentFamilies)
        XCTAssertNil(loading.controlFamilies)
        XCTAssertTrue(loading.outcomeRows.allSatisfy { $0.treatment.isUnknown && $0.treatment.annotation == "loading" })
        XCTAssertTrue(loading.outcomeRows.allSatisfy { $0.control.isUnknown && $0.control.annotation == "loading" })
        XCTAssertFalse(loading.outcomeRows.contains { $0.treatment.annotation == "no merged families" })
        XCTAssertEqual(loading.executionDurationsState, .loading)

        let unavailable = ExperimentComparisonBuilder.buildExperiment(
            key: "alpha", usageReport: nil, outcomesReport: nil, estimateUsd: false, outcomesLoading: false
        )
        XCTAssertNil(unavailable.treatmentFamilies)
        XCTAssertNil(unavailable.controlFamilies)
        XCTAssertTrue(unavailable.outcomeRows.allSatisfy { $0.treatment.isUnknown && $0.treatment.annotation == "unavailable" })
        XCTAssertTrue(unavailable.outcomeRows.allSatisfy { $0.control.isUnknown && $0.control.annotation == "unavailable" })
        XCTAssertFalse(unavailable.outcomeRows.contains { $0.treatment.annotation == "no merged families" })
        XCTAssertEqual(unavailable.executionDurationsState, .pending)

        let failed = ExperimentComparisonBuilder.buildExperiment(
            key: "alpha", usageReport: nil, outcomesReport: nil, estimateUsd: false,
            outcomesLoading: false, outcomesError: "socket lost"
        )
        XCTAssertEqual(failed.executionDurationsState, .failed("socket lost"))

        let sol = ExperimentComparisonBuilder.buildSolComparison(report: SolComparisonReport(arms: [], notes: []))
        XCTAssertNil(sol.treatmentFamilies)
        XCTAssertNil(sol.controlFamilies)
    }

    func testUnknownQualificationFormatsAsUnknownWithRecordingCutoffNeverZero() throws {
        let json = """
        {
          "overall": {
            "sample_ratio": {
              "treatment_families": 10,
              "control_families": 10,
              "expected_treatment_share": 0.5,
              "two_sided_p_value": 1.0,
              "warning": false
            },
            "arms": [
              {
                "arm": "treatment",
                "qualifying_events": null,
                "unknown_qualification_runs": 30,
                "qualification_recorded_since": "2026-12-03T17:50:39Z",
                "qualifying_events_per_day": null,
                "window_days": null,
                "comparison_projection": {
                  "required_per_arm": 15,
                  "unit": "families",
                  "observed": 10,
                  "days_remaining": 1.0,
                  "projected_epoch_s": 1796406400
                },
                "guardrail_projection": {
                  "required_per_arm": 40,
                  "unit": "qualifying events",
                  "observed": 0,
                  "observed_unknown": true,
                  "not_projected_reason": "qualification not recorded before 2026-12-03T17:50:39Z; select a window after measurement began with --since"
                }
              }
            ],
            "excluded": []
          },
          "by_driver": []
        }
        """
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let health = try decoder.decode(ExperimentHealth.self, from: Data(json.utf8))
        let arm = try XCTUnwrap(health.overall.arms.first)
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = try XCTUnwrap(TimeZone(identifier: "America/Chicago"))
        let now = Date(timeIntervalSince1970: 1_797_260_400) // Dec 14, 2026 09:00 CST
        XCTAssertNil(arm.qualifyingEvents)
        XCTAssertEqual(arm.qualificationRecordedSince, "2026-12-03T17:50:39Z")
        XCTAssertEqual(
            arm.eventSummary(now: now, calendar: calendar),
            "Treatment: unknown qualifying events · rate unknown; 30 runs with unknown qualification (qualification not recorded before Dec 3, 11:50 AM)"
        )
        XCTAssertFalse(arm.eventSummary(now: now, calendar: calendar).contains("2026-12-03"))
        XCTAssertFalse(arm.eventSummary(now: now, calendar: calendar).contains("UTC"))
        XCTAssertFalse(arm.eventSummary.contains("0 known qualifying events"))
        var snapshot = ExperimentComparisonBuilder.previewSnapshotForDeltaColors()
        snapshot.health = health
        let note = "Qualification not recorded before 2026-12-03T17:50:39Z."
        XCTAssertEqual(snapshot.displayNote(note, now: now, calendar: calendar), "Qualification not recorded before Dec 3, 11:50 AM.")
        snapshot.health = nil
        XCTAssertEqual(snapshot.displayNote(note, now: now, calendar: calendar), "Qualification not recorded before Dec 3, 11:50 AM.")

        XCTAssertEqual(
            arm.comparisonProjection.summary(now: now, calendar: calendar),
            "10/15 families · ~1.0 days at current rate (Dec 4)"
        )
        XCTAssertEqual(
            arm.guardrailProjection?.summary(now: now, calendar: calendar, recordedSince: arm.qualificationRecordedSince),
            "unknown/40 qualifying events · not projected: qualification not recorded before Dec 3, 11:50 AM; select a window after measurement began with --since"
        )
    }

    func testGuardrailReasonsFormatEveryEmbeddedCutoff() throws {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = try XCTUnwrap(TimeZone(identifier: "America/Chicago"))
        let now = try XCTUnwrap(FriendlyDate.parse("2026-12-15T18:00:00Z"))
        let cutoff = "2026-12-03T17:50:39Z"
        for (reason, expected) in [
            ("2 runs after \(cutoff) launched without a qualification record",
             "2 runs after Dec 3, 11:50 AM launched without a qualification record"),
            ("1 run before \(cutoff) (qualification not recorded) and 1 run after \(cutoff) launched without a qualification record",
             "1 run before Dec 3, 11:50 AM (qualification not recorded) and 1 run after Dec 3, 11:50 AM launched without a qualification record")
        ] {
            let gate = ExperimentGateProjection(requiredPerArm: 40, unit: "events", observed: 0,
                daysRemaining: nil, projectedEpochS: nil, notProjectedReason: reason)
            XCTAssertEqual(gate.summary(now: now, calendar: calendar), "0/40 events · not projected: \(expected)")
            XCTAssertEqual(gate.exactDateHelp(calendar: calendar), "Dec 3, 2026 at 11:50:39 AM GMT-06:00")
        }
    }

    func testStageTokensDecodeAndPrimaryStageLeadsFamilyTotals() throws {
        let stage = StageTokens(stage: "pre_merge_review", totalTokens: 80,
                                meanTokensPerMergedFamily: 40, medianTokensPerMergedFamily: 35)
        var treatment = sampleMetrics(families: 2, merged: 2)
        treatment.stageTokens = [StageTokens(stage: "filed_work", meanTokensPerMergedFamily: 100), stage,
                                 StageTokens(stage: "review_finding_revision", meanTokensPerMergedFamily: 20)]
        var control = treatment
        control.stageTokens[1].meanTokensPerMergedFamily = 60
        control.stageTokens.append(StageTokens(stage: "ci_fix_revision", meanTokensPerMergedFamily: 10))
        let report = ExperimentOutcomesReport(
            masterSwitchOn: true, experiments: [],
            outcomes: ExperimentOutcomes(
                primaryStage: "pre_merge_review", experiment: "alpha",
                arms: [
                    ArmOutcomes(
                        arm: "treatment",
                        outcomes: treatment,
                        byDriver: [DriverOutcomes(driver: "claude", outcomes: treatment)]
                    ),
                    ArmOutcomes(
                        arm: "control",
                        outcomes: control,
                        byDriver: [DriverOutcomes(driver: "claude", outcomes: control)]
                    ),
                ],
                comparable: true,
                deltas: ExperimentOutcomeDeltas(stageTokens: [
                    StageTokens(stage: "pre_merge_review", meanTokensPerMergedFamily: -20),
                    StageTokens(stage: "automation_triage", meanTokensPerMergedFamily: 5)
                ])
            )
        )
        let encoder = JSONEncoder()
        encoder.keyEncodingStrategy = .convertToSnakeCase
        let wire = try JSONSerialization.jsonObject(with: encoder.encode(report))
        let decoded = try XCTUnwrap(ExperimentOutcomesReport.parse(wire))
        XCTAssertEqual(decoded, report)
        let snapshot = ExperimentComparisonBuilder.buildExperiment(
            key: "alpha", usageReport: nil, outcomesReport: decoded, estimateUsd: false
        )
        // Estimated-cost rows lead even when per-stage token rows are populated,
        // in both the overall table and per-driver tables.
        XCTAssertEqual(Array(snapshot.outcomeRows.prefix(3).map(\.id)), [
            "outcome-estimated-usd-per-family",
            "outcome-estimated-usd-per-family-median",
            "outcome-estimated-usd-per-family-trimmed",
        ])
        XCTAssertEqual(Array(snapshot.outcomeRows[3..<13].map(\.id)), [
            "outcome-stage-pre_merge_review-usd", "outcome-stage-pre_merge_review",
            "outcome-stage-filed_work-usd", "outcome-stage-filed_work",
            "outcome-stage-review_finding_revision-usd", "outcome-stage-review_finding_revision",
            "outcome-stage-ci_fix_revision-usd", "outcome-stage-ci_fix_revision",
            "outcome-stage-automation_triage-usd", "outcome-stage-automation_triage",
        ])
        XCTAssertEqual(
            snapshot.driverBreakdowns.first?.rows.first?.id,
            "outcome-estimated-usd-per-family"
        )
        XCTAssertEqual(
            snapshot.driverBreakdowns.first?.rows[3].id,
            "outcome-stage-pre_merge_review-usd"
        )
        XCTAssertEqual(
            snapshot.driverBreakdowns.first?.rows[4].id,
            "outcome-stage-pre_merge_review"
        )
        XCTAssertEqual(
            snapshot.outcomeRows.first { $0.id == "outcome-tokens-per-family" }?.id,
            "outcome-tokens-per-family"
        )
        let primaryTokens = snapshot.outcomeRows.first { $0.id == "outcome-stage-pre_merge_review" }
        XCTAssertEqual(primaryTokens?.treatment.text, "40")
        XCTAssertEqual(primaryTokens?.control.text, "60")
        XCTAssertEqual(primaryTokens?.delta?.text, "-20")
        XCTAssertEqual(primaryTokens?.displayedDeltaTone, .better)

        var legacy = try XCTUnwrap(wire as? [String: Any])
        legacy["outcomes"] = ["deltas": [:]]
        let old = try XCTUnwrap(ExperimentOutcomesReport.parse(legacy))
        XCTAssertNil(old.outcomes.primaryStage)
        XCTAssertEqual(old.outcomes.deltas?.stageTokens, [])

        var skipped = decoded
        skipped.outcomes.arms[1].outcomes.stageTokens = []
        let skippedStage = ExperimentComparisonBuilder.buildExperiment(
            key: "alpha", usageReport: nil, outcomesReport: skipped, estimateUsd: false
        )
        XCTAssertEqual(
            skippedStage.outcomeRows.first { $0.id == "outcome-stage-pre_merge_review" }?.control.text,
            "0"
        )
    }

    func testPrimaryStageCostRowLeadsStageTokensWhenSignsDifferFromFamilyCost() throws {
        var treatment = sampleMetrics(families: 16, merged: 16)
        treatment.estimatedUsdPerMergedFamily = 10.00
        treatment.tokensPerMergedFamily = 300_000
        treatment.stageTokens = [
            StageTokens(
                stage: "filed_work",
                meanTokensPerMergedFamily: 100_000,
                meanEstimatedUsdPerMergedFamily: 2.00,
                medianEstimatedUsdPerMergedFamily: 2.00
            ),
            StageTokens(
                stage: "pre_merge_review",
                meanTokensPerMergedFamily: 200_000,
                meanEstimatedUsdPerMergedFamily: 8.00
            ),
        ]
        var control = sampleMetrics(families: 16, merged: 16)
        control.estimatedUsdPerMergedFamily = 6.00
        control.tokensPerMergedFamily = 300_000
        control.stageTokens = [
            StageTokens(
                stage: "filed_work",
                meanTokensPerMergedFamily: 200_000,
                meanEstimatedUsdPerMergedFamily: 4.00,
                medianEstimatedUsdPerMergedFamily: 4.00
            ),
            StageTokens(
                stage: "pre_merge_review",
                meanTokensPerMergedFamily: 100_000,
                meanEstimatedUsdPerMergedFamily: 2.00
            ),
        ]
        let snapshot = ExperimentComparisonBuilder.buildExperiment(
            key: "alpha",
            usageReport: nil,
            outcomesReport: ExperimentOutcomesReport(
                masterSwitchOn: true,
                experiments: [ExperimentListEntry(key: "alpha", state: "split")],
                outcomes: ExperimentOutcomes(
                    primaryStage: "filed_work",
                    experiment: "alpha",
                    arms: [
                        ArmOutcomes(
                            arm: "treatment",
                            outcomes: treatment,
                            byDriver: [DriverOutcomes(driver: "claude", outcomes: treatment)]
                        ),
                        ArmOutcomes(
                            arm: "control",
                            outcomes: control,
                            byDriver: [DriverOutcomes(driver: "claude", outcomes: control)]
                        ),
                    ],
                    comparable: true,
                    minComparableFamilies: 15,
                    deltas: ExperimentOutcomeDeltas(
                        tokensPerMergedFamily: 0,
                        stageTokens: [
                            StageTokens(
                                stage: "filed_work",
                                meanTokensPerMergedFamily: -100_000,
                                meanEstimatedUsdPerMergedFamily: -2.00
                            ),
                            StageTokens(
                                stage: "pre_merge_review",
                                meanTokensPerMergedFamily: 100_000,
                                meanEstimatedUsdPerMergedFamily: 6.00
                            ),
                        ],
                        estimatedUsdPerMergedFamily: 4.00
                    ),
                    pricingTableAsOf: "2026-11-27",
                    byDriver: [
                        DriverComparison(
                            driver: "claude",
                            comparable: true,
                            deltas: ExperimentOutcomeDeltas(
                                tokensPerMergedFamily: 0,
                                stageTokens: [
                                    StageTokens(
                                        stage: "filed_work",
                                        meanTokensPerMergedFamily: -100_000,
                                        meanEstimatedUsdPerMergedFamily: -2.00
                                    ),
                                ],
                                estimatedUsdPerMergedFamily: 4.00
                            )
                        )
                    ]
                )
            ),
            estimateUsd: false
        )
        XCTAssertEqual(snapshot.outcomeRows[0].delta?.text, "+est. $4.00")
        let stageIds = snapshot.outcomeRows.map(\.id)
        let primaryCost = try XCTUnwrap(stageIds.firstIndex(of: "outcome-stage-filed_work-usd"))
        let primaryTokens = try XCTUnwrap(stageIds.firstIndex(of: "outcome-stage-filed_work"))
        XCTAssertLessThan(primaryCost, primaryTokens)
        XCTAssertEqual(snapshot.outcomeRows[primaryCost].delta?.text, "-est. $2.00")
        XCTAssertEqual(snapshot.outcomeRows[primaryCost].displayedDeltaTone, .better)
        XCTAssertEqual(snapshot.outcomeRows[0].displayedDeltaTone, .worse)
        let driverIds = snapshot.driverBreakdowns.first?.rows.map(\.id) ?? []
        let driverCost = try XCTUnwrap(driverIds.firstIndex(of: "outcome-stage-filed_work-usd"))
        let driverTokens = try XCTUnwrap(driverIds.firstIndex(of: "outcome-stage-filed_work"))
        XCTAssertLessThan(driverCost, driverTokens)
        XCTAssertEqual(
            snapshot.driverBreakdowns.first?.rows[driverCost].delta?.text,
            "-est. $2.00"
        )
    }

    // MARK: - Wire decoding

    func testExperimentOutcomesReportDecodesEngineWirePayload() throws {
        let json: [String: Any] = [
            "master_switch_on": true,
            "experiments": [
                [
                    "key": "batched_search",
                    "state": "split",
                    "lane": "worker_prompt",
                    "splits": true,
                    "requires": [],
                    "waiting_on": [],
                    "held_by": NSNull(),
                ],
                [
                    "key": "claude_lean_environment",
                    "state": "off",
                    "lane": NSNull(),
                    "splits": true,
                    "requires": [],
                    "waiting_on": [],
                    "held_by": NSNull(),
                ],
            ],
            "outcomes": [
                "experiment": "batched_search",
                "since_epoch_s": 1_700_000_000,
                "until_epoch_s": 1_700_600_000,
                "arms": [
                    armJson(
                        arm: "treatment",
                        families: 18,
                        mergedFamilies: 15,
                        mergeRate: 15.0 / 18.0,
                        ciObserved: 16,
                        ciPasses: 14,
                        ciPassRate: 14.0 / 16.0,
                        ciFixLoops: 4,
                        ciFixLoopsPerFamily: 4.0 / 18.0,
                        medianCiFixLoops: 0.0,
                        revisions: 7,
                        revisionsPerFamily: 7.0 / 18.0,
                        revisionsBeforeMerge: 6,
                        revisionsPerMergedPr: 0.4,
                        reviewBatches: 20,
                        reviewBatchesPerPr: 20.0 / 18.0,
                        reviewFindings: 12,
                        reviewFindingsPerPr: 12.0 / 18.0,
                        postMergeFollowups: 3,
                        postMergeFollowupsPerMergedPr: 0.2,
                        medianTimeToMergeSecs: 5_400.0,
                        tokensPerMergedFamily: 850_000.0,
                        mergedUnmeasured: 1,
                        byDriver: [
                            driverJson(driver: "claude", families: 16, merged: 14),
                            driverJson(driver: "codex", families: 2, merged: 1),
                        ]
                    ),
                    armJson(
                        arm: "control",
                        families: 16,
                        mergedFamilies: 12,
                        mergeRate: 0.75,
                        ciObserved: 15,
                        ciPasses: 11,
                        ciPassRate: 11.0 / 15.0,
                        ciFixLoops: 8,
                        ciFixLoopsPerFamily: 0.5,
                        medianCiFixLoops: 1.0,
                        revisions: 10,
                        revisionsPerFamily: 0.625,
                        revisionsBeforeMerge: 9,
                        revisionsPerMergedPr: 0.75,
                        reviewBatches: 18,
                        reviewBatchesPerPr: 1.125,
                        reviewFindings: 16,
                        reviewFindingsPerPr: 1.0,
                        postMergeFollowups: 4,
                        postMergeFollowupsPerMergedPr: 4.0 / 12.0,
                        medianTimeToMergeSecs: 7_200.0,
                        tokensPerMergedFamily: 1_050_000.0,
                        mergedUnmeasured: 0,
                        byDriver: [
                            driverJson(driver: "claude", families: 16, merged: 12),
                        ]
                    ),
                ],
                "mixed_families": 2,
                "stopped_families": 1,
                "not_enrolled_families": 5,
                "not_recorded_families": 3,
                "comparable": true,
                "min_comparable_families": 15,
                "deltas": [
                    "merge_rate": 0.0833,
                    "first_attempt_ci_pass_rate": 0.1417,
                    "ci_fix_loops_per_family": -0.2778,
                    "median_ci_fix_loops_per_family": -1.0,
                    "median_time_to_merge_secs": -1_800.0,
                    "revisions_per_family": -0.2361,
                    "revisions_per_merged_pr": -0.35,
                    "review_batches_per_pr": -0.0139,
                    "review_findings_per_pr": -0.3333,
                    "post_merge_followups_per_merged_pr": -0.1333,
                    "tokens_per_merged_family": -200_000.0,
                    "output_tokens_per_merged_family": -12_000.0,
                    "cache_read_tokens_per_merged_family": -175_000.0,
                ],
                "notes": ["Engine note one."],
            ],
        ]

        let report = try XCTUnwrap(ExperimentOutcomesReport.parse(json))
        XCTAssertTrue(report.masterSwitchOn)
        XCTAssertEqual(report.experiments.map(\.key), ["batched_search", "claude_lean_environment"])
        XCTAssertEqual(report.experiments[0].state, "split")
        XCTAssertEqual(report.experiments[0].lane, "worker_prompt")
        XCTAssertEqual(report.outcomes.experiment, "batched_search")
        XCTAssertTrue(report.outcomes.comparable)
        XCTAssertEqual(report.outcomes.stoppedFamilies, 1)
        XCTAssertEqual(report.outcomes.mixedFamilies, 2)
        XCTAssertEqual(report.outcomes.notEnrolledFamilies, 5)
        XCTAssertEqual(report.outcomes.notRecordedFamilies, 3)
        XCTAssertEqual(report.outcomes.arms.count, 2)
        XCTAssertEqual(report.outcomes.arms[0].byDriver.map(\.driver), ["claude", "codex"])
        XCTAssertEqual(report.outcomes.arms[0].outcomes.outputTokensPerMergedFamily, 42_500.0)
        XCTAssertEqual(report.outcomes.arms[0].outcomes.cacheReadTokensPerMergedFamily, 680_000.0)
        XCTAssertEqual(report.outcomes.deltas?.tokensPerMergedFamily, -200_000.0)
        XCTAssertEqual(report.outcomes.deltas?.outputTokensPerMergedFamily, -12_000.0)
        XCTAssertEqual(report.outcomes.deltas?.cacheReadTokensPerMergedFamily, -175_000.0)
        XCTAssertEqual(report.outcomes.deltas?.medianTimeToMergeSecs, -1_800.0)
    }

    func testSolComparisonReportDecodesEngineWirePayloadIncludingMergeRate() throws {
        let json: [String: Any] = [
            "arms": [
                [
                    "arm": "sol",
                    "ci_observed_prs": 10,
                    "first_attempt_ci_passes": 8,
                    "merged_prs": 9,
                    "merge_rate": 0.9,
                    "prs": 10,
                    "review_findings": 12,
                    "revisions_before_merge": 4,
                    "merged_pr_cost": measurementJson(totalTokens: 900_000, runsMeasured: 9, runsTotal: 9),
                    "first_attempt_ci_pass_rate": 0.8,
                    "findings_per_pr": 1.2,
                    "revisions_per_merged_pr": 0.4444,
                    "tokens_per_merged_pr": 100_000.0,
                    "merged_prs_tokens_unmeasured": 0,
                    "by_driver": [
                        driverJson(driver: "codex", families: 10, merged: 9),
                    ],
                ],
                [
                    "arm": "astra",
                    "ci_observed_prs": 8,
                    "first_attempt_ci_passes": 6,
                    "merged_prs": 6,
                    "merge_rate": 0.75,
                    "prs": 8,
                    "review_findings": 10,
                    "revisions_before_merge": 6,
                    "merged_pr_cost": measurementJson(totalTokens: 720_000, runsMeasured: 6, runsTotal: 7),
                    "first_attempt_ci_pass_rate": 0.75,
                    "findings_per_pr": 1.25,
                    "revisions_per_merged_pr": 1.0,
                    "tokens_per_merged_pr": 120_000.0,
                    "merged_prs_tokens_unmeasured": 1,
                ],
            ],
            "notes": ["Sol ledger note."],
            "excluded_not_applicable_reason": "Sol/Astra enrols every eligible Codex family in its first assigned arm.",
        ]

        let report = try XCTUnwrap(SolComparisonReport.parse(json))
        XCTAssertEqual(report.arms.map(\.arm), ["sol", "astra"])
        XCTAssertEqual(report.arms[0].mergeRate, 0.9)
        XCTAssertEqual(report.arms[0].byDriver.map(\.driver), ["codex"])
        XCTAssertEqual(report.arms[1].mergeRate, 0.75)
        XCTAssertEqual(report.arms[1].mergedPrsTokensUnmeasured, 1)
        XCTAssertEqual(
            report.excludedNotApplicableReason,
            "Sol/Astra enrols every eligible Codex family in its first assigned arm."
        )
    }

    // MARK: - Formatter invariants (unknown is never zero)

    func testOutcomeAndDeltaFormattersNeverRenderNilAsZero() {
        let missingRate = TokenUsageFormatter.ratePercent(nil, numerator: 0, denominator: 0, unknownReason: "no families")
        XCTAssertTrue(missingRate.isUnknown)
        XCTAssertEqual(missingRate.text, "—")
        XCTAssertEqual(missingRate.annotation, "no families")
        XCTAssertFalse(missingRate.display.contains("0"))

        let knownRate = TokenUsageFormatter.ratePercent(0.75, numerator: 3, denominator: 4)
        XCTAssertEqual(knownRate.text, "75.0%")
        XCTAssertEqual(knownRate.annotation, "(3/4)")

        let missingAvg = TokenUsageFormatter.averageRatio(nil, unknownReason: "no PRs")
        XCTAssertTrue(missingAvg.isUnknown)
        XCTAssertEqual(missingAvg.text, "—")

        let missingTokens = TokenUsageFormatter.tokensPerFamily(nil, unmeasuredMerged: 2)
        XCTAssertTrue(missingTokens.isUnknown)
        XCTAssertEqual(missingTokens.text, "—")
        XCTAssertEqual(missingTokens.annotation, "2 merged unmeasured")

        let knownTokens = TokenUsageFormatter.tokensPerFamily(850_123.6, unmeasuredMerged: 1)
        XCTAssertEqual(knownTokens.text, "850,124")
        XCTAssertEqual(knownTokens.annotation, "(1 unmeasured)")

        let missingDuration = TokenUsageFormatter.durationSeconds(nil)
        XCTAssertTrue(missingDuration.isUnknown)
        XCTAssertEqual(missingDuration.text, "—")
        XCTAssertEqual(TokenUsageFormatter.durationSeconds(45).text, "45s")
        XCTAssertEqual(TokenUsageFormatter.durationSeconds(5_400).text, "1h 30m")
        XCTAssertEqual(TokenUsageFormatter.durationSeconds(90_000).text, "1d 1h")

        let missingPeak = TokenUsageFormatter.peakContextMedianMax(.empty)
        XCTAssertTrue(missingPeak.isUnknown)
        XCTAssertEqual(missingPeak.text, "—")
        let knownPeak = TokenUsageFormatter.peakContextMedianMax(
            CallStats(runsWithPeakContext: 4, medianPeakContext: 64_500.4, maxPeakContext: 190_400)
        )
        XCTAssertEqual(knownPeak.text, "64,500 / 190,400")
        XCTAssertEqual(knownPeak.annotation, "4 runs")

        XCTAssertTrue(TokenUsageFormatter.signedPercentagePointDelta(nil).isUnknown)
        XCTAssertEqual(TokenUsageFormatter.signedPercentagePointDelta(0.125).text, "+12.5 pp")
        XCTAssertEqual(TokenUsageFormatter.signedPercentagePointDelta(-0.05).text, "-5.0 pp")
        XCTAssertEqual(TokenUsageFormatter.signedPercentagePointDelta(0.0).text, "0.0 pp")

        XCTAssertTrue(TokenUsageFormatter.signedAverageDelta(nil).isUnknown)
        XCTAssertEqual(TokenUsageFormatter.signedAverageDelta(-0.35).text, "-0.35")
        XCTAssertEqual(TokenUsageFormatter.signedAverageDelta(0.4).text, "+0.40")
        XCTAssertEqual(TokenUsageFormatter.signedAverageDelta(0.0).text, "0.00")

        XCTAssertTrue(TokenUsageFormatter.signedTokenDelta(nil).isUnknown)
        XCTAssertEqual(TokenUsageFormatter.signedTokenDelta(-200_000).text, "-200,000")
        XCTAssertEqual(TokenUsageFormatter.signedTokenDelta(1_500).text, "+1,500")
        XCTAssertEqual(TokenUsageFormatter.signedTokenDelta(0).text, "0")

        XCTAssertTrue(TokenUsageFormatter.signedDurationSecondsDelta(nil).isUnknown)
        XCTAssertEqual(TokenUsageFormatter.signedDurationSecondsDelta(-1_800).text, "-30m")
        XCTAssertEqual(TokenUsageFormatter.signedDurationSecondsDelta(3_900).text, "+1h 5m")
        XCTAssertEqual(TokenUsageFormatter.signedDurationSecondsDelta(0).text, "0s")
    }

    // MARK: - Comparison builder

    func testNotComparableExperimentHidesDeltasAndShowsEngineReason() {
        let usage = sampleArmUsageReport(experiment: "batched_search")
        let outcomes = ExperimentOutcomesReport(
            masterSwitchOn: true,
            experiments: [
                ExperimentListEntry(key: "batched_search", state: "split", lane: "worker_prompt", splits: true),
            ],
            outcomes: ExperimentOutcomes(
                experiment: "batched_search",
                arms: [
                    ArmOutcomes(arm: "treatment", outcomes: sampleMetrics(families: 2, merged: 1), byDriver: []),
                    ArmOutcomes(arm: "control", outcomes: sampleMetrics(families: 1, merged: 1), byDriver: []),
                ],
                mixedFamilies: 1,
                stoppedFamilies: 2,
                notEnrolledFamilies: 3,
                notRecordedFamilies: 4,
                comparable: false,
                minComparableFamilies: 15,
                notComparableReason: "treatment has 2 families and control has 1 family; need 15 per arm",
                deltas: nil,
                notes: ["Note A"]
            )
        )

        let snapshot = ExperimentComparisonBuilder.buildExperiment(
            key: "batched_search",
            usageReport: usage,
            outcomesReport: outcomes,
            estimateUsd: false
        )

        XCTAssertEqual(snapshot.title, "batched_search")
        XCTAssertEqual(snapshot.stateLabel, "split (50/50) · lane worker_prompt")
        XCTAssertEqual(snapshot.stateTone, .active)
        XCTAssertFalse(snapshot.comparable)
        XCTAssertFalse(snapshot.showDeltaColumn)
        XCTAssertEqual(
            snapshot.notComparableReason,
            "treatment has 2 families and control has 1 family; need 15 per arm"
        )
        XCTAssertEqual(
            snapshot.excluded,
            ExperimentExcludedCounts(stopped: 2, notEnrolled: 3, notRecorded: 4, mixed: 1)
        )
        XCTAssertTrue(snapshot.outcomeRows.allSatisfy { $0.delta == nil })

        // Verify all 7 required usage rows and drill-down arms.
        XCTAssertEqual(
            snapshot.usageRows.map(\.metric),
            [
                "Families",
                "Runs",
                "Tokens",
                "Turns per run",
                "Tokens per turn",
                "Runs that actually compacted",
                "Peak context (median / max)",
            ]
        )
        XCTAssertEqual(snapshot.usageRows[0].treatment.text, "2")
        XCTAssertEqual(snapshot.usageRows[0].control.text, "1")
        XCTAssertEqual(snapshot.usageRows[1].treatment.text, "4")
        XCTAssertEqual(snapshot.usageRows[1].control.text, "2")
        XCTAssertEqual(snapshot.usageRows[3].treatment.text, "25.0/run")
        XCTAssertEqual(snapshot.usageRows[5].treatment.text, "1/4")
        XCTAssertEqual(snapshot.usageRows[6].treatment.text, "88,000 / 205,000")
        XCTAssertEqual(snapshot.usageRows[0].treatmentDrillDownArm, "treatment")
        XCTAssertEqual(snapshot.usageRows[0].controlDrillDownArm, "control")
    }

    func testComparableExperimentShowsEngineDeltasAndPerDriverSplit() {
        let usage = sampleArmUsageReport(experiment: "batched_search")
        let outcomes = ExperimentOutcomesReport(
            masterSwitchOn: true,
            experiments: [
                ExperimentListEntry(key: "batched_search", state: "split", lane: "worker_prompt", splits: true),
            ],
            outcomes: ExperimentOutcomes(
                experiment: "batched_search",
                arms: [
                    ArmOutcomes(
                        arm: "treatment",
                        outcomes: sampleMetrics(families: 16, merged: 14),
                        byDriver: [
                            DriverOutcomes(driver: "claude", outcomes: sampleMetrics(families: 15, merged: 13)),
                            DriverOutcomes(driver: "codex", outcomes: sampleMetrics(families: 1, merged: 1)),
                        ]
                    ),
                    ArmOutcomes(
                        arm: "control",
                        outcomes: sampleMetrics(families: 15, merged: 12),
                        byDriver: [
                            DriverOutcomes(driver: "claude", outcomes: sampleMetrics(families: 15, merged: 12)),
                        ]
                    ),
                ],
                comparable: true,
                minComparableFamilies: 15,
                notComparableReason: nil,
                deltas: ExperimentOutcomeDeltas(
                    mergeRate: 0.075,
                    firstAttemptCiPassRate: 0.1,
                    ciFixLoopsPerFamily: -0.2,
                    medianCiFixLoopsPerFamily: 0.0,
                    medianTimeToMergeSecs: -600.0,
                    revisionsPerFamily: -0.3,
                    revisionsPerMergedPr: -0.25,
                    reviewBatchesPerPr: 0.0,
                    reviewFindingsPerPr: -0.5,
                    postMergeFollowupsPerMergedPr: -0.1,
                    tokensPerMergedFamily: -120_000.0,
                    medianTokensPerMergedFamily: -90_000.0,
                    trimmedMeanTokensPerMergedFamily: -100_000.0,
                    outputTokensPerMergedFamily: -8_500.0,
                    cacheReadTokensPerMergedFamily: -95_000.0
                ),
                byDriver: [
                    DriverComparison(
                        driver: "claude",
                        comparable: true,
                        deltas: ExperimentOutcomeDeltas(mergeRate: 0.0667, tokensPerMergedFamily: 0.0)
                    ),
                    DriverComparison(
                        driver: "codex",
                        comparable: false,
                        notComparableReason: "treatment has 1 family and control has 0 families; need 15 per arm"
                    ),
                ]
            )
        )

        let snapshot = ExperimentComparisonBuilder.buildExperiment(
            key: "batched_search",
            usageReport: usage,
            outcomesReport: outcomes,
            estimateUsd: false
        )

        XCTAssertTrue(snapshot.comparable)
        XCTAssertTrue(snapshot.showDeltaColumn)
        XCTAssertNil(snapshot.notComparableReason)
        let tokensDelta = snapshot.outcomeRows.first { $0.id == "outcome-tokens-per-family" }?.delta
        XCTAssertEqual(tokensDelta?.text, "-120,000")
        XCTAssertEqual(
            snapshot.outcomeRows.first { $0.id == "outcome-tokens-per-family-median" }?.delta?.text, "-90,000")
        XCTAssertEqual(
            snapshot.outcomeRows.first { $0.id == "outcome-tokens-per-family-trimmed" }?.delta?.text, "-100,000")
        let outputRow = snapshot.outcomeRows.first { $0.id == "outcome-output-tokens-per-family" }
        XCTAssertEqual(outputRow?.treatment.text, "25,000")
        XCTAssertEqual(outputRow?.delta?.text, "-8,500")
        let cacheReadRow = snapshot.outcomeRows.first { $0.id == "outcome-cache-read-tokens-per-family" }
        XCTAssertEqual(cacheReadRow?.treatment.text, "400,000")
        XCTAssertEqual(cacheReadRow?.delta?.text, "-95,000")
        let mergeDelta = snapshot.outcomeRows.first { $0.id == "outcome-merge-rate" }?.delta
        XCTAssertEqual(mergeDelta?.text, "+7.5 pp")

        XCTAssertEqual(snapshot.outcomeRows.first { $0.id == "outcome-tokens-per-family" }?.displayedDeltaTone, .better)
        XCTAssertEqual(snapshot.outcomeRows.first { $0.id == "outcome-merge-rate" }?.displayedDeltaTone, .better)
        XCTAssertEqual(snapshot.outcomeRows.first { $0.id == "outcome-first-ci" }?.displayedDeltaTone, .better)
        XCTAssertEqual(snapshot.outcomeRows.first { $0.id == "outcome-review-batches" }?.displayedDeltaTone, .neutral)
        XCTAssertEqual(snapshot.outcomeRows.first { $0.id == "outcome-time-to-merge" }?.displayedDeltaTone, .better)

        // Per-driver split includes union of drivers sorted alphabetically, with
        // the engine-computed deltas and better/worse colouring where the engine found the cohort comparable.
        XCTAssertEqual(snapshot.driverBreakdowns.map(\.driver), ["claude", "codex"])
        XCTAssertEqual(snapshot.driverBreakdowns[0].label, "Claude")
        XCTAssertEqual(snapshot.driverBreakdowns[0].treatmentFamilies, 15)
        XCTAssertEqual(snapshot.driverBreakdowns[0].controlFamilies, 15)
        let claudeMerge = snapshot.driverBreakdowns[0].rows.first { $0.id == "outcome-merge-rate" }
        XCTAssertEqual(claudeMerge?.delta?.text, "+6.7 pp")
        XCTAssertEqual(claudeMerge?.displayedDeltaTone, .better)
        let claudeTokens = snapshot.driverBreakdowns[0].rows.first { $0.id == "outcome-tokens-per-family" }
        XCTAssertEqual(claudeTokens?.delta?.text, "0")
        XCTAssertEqual(claudeTokens?.displayedDeltaTone, .neutral)
        XCTAssertEqual(snapshot.driverBreakdowns[1].label, "Codex")
        XCTAssertEqual(snapshot.driverBreakdowns[1].controlFamilies, 0)
        // The engine withheld deltas for the thin codex cohort, so no delta or
        // colour is shown even though the arms have figures.
        XCTAssertTrue(snapshot.driverBreakdowns[1].rows.allSatisfy { $0.control.isUnknown })
        XCTAssertTrue(snapshot.driverBreakdowns[1].rows.allSatisfy { $0.delta == nil })
        XCTAssertTrue(snapshot.driverBreakdowns[1].rows.allSatisfy { $0.displayedDeltaTone == .neutral })
    }

    func testOutcomeMetricCatalogDeclaresADirectionForEveryRow() {
        XCTAssertEqual(FamilyOutcomeMetric.allCases.count, 19)
        XCTAssertEqual(FamilyOutcomeMetric.allCases[0], .estimatedUsdPerFinishedFamily)
        for metric in FamilyOutcomeMetric.allCases {
            _ = metric.betterWhen
            _ = metric.title
        }
        XCTAssertEqual(FamilyOutcomeMetric.mergeRate.betterWhen, .higher)
        XCTAssertEqual(FamilyOutcomeMetric.firstAttemptCiPassRate.betterWhen, .higher)
        for metric in [
            FamilyOutcomeMetric.estimatedUsdPerFinishedFamily,
            .medianEstimatedUsdPerFinishedFamily,
            .trimmedMeanEstimatedUsdPerFinishedFamily,
            .tokensPerFinishedFamily,
            .medianTokensPerFinishedFamily,
            .trimmedMeanTokensPerFinishedFamily,
            .inputTokensPerFinishedFamily,
            .outputTokensPerFinishedFamily,
            .cacheCreationTokensPerFinishedFamily,
            .cacheReadTokensPerFinishedFamily,
            .revisionsPerFamily,
            .revisionsPerMergedPr,
            .reviewFindingsPerPr,
            .reviewBatchesPerPr,
            .ciFixLoopsPerFamily,
            .medianTimeToMerge,
            .postMergeFollowupsPerMergedPr,
        ] {
            XCTAssertEqual(metric.betterWhen, .lower, metric.rowId)
        }
    }

    func testEstimatedCostLeadsOutcomeRowsAndIsLabelledAnEstimate() {
        var treatment = sampleMetrics(families: 16, merged: 14)
        treatment.estimatedUsdPerMergedFamily = 5.03
        treatment.medianEstimatedUsdPerMergedFamily = 4.90
        treatment.trimmedMeanEstimatedUsdPerMergedFamily = 4.95
        treatment.unpricedRuns = 0
        var control = sampleMetrics(families: 15, merged: 12)
        control.estimatedUsdPerMergedFamily = 4.66
        control.medianEstimatedUsdPerMergedFamily = 4.50
        control.trimmedMeanEstimatedUsdPerMergedFamily = 4.55
        let snapshot = ExperimentComparisonBuilder.buildExperiment(
            key: "terse_worker_output_instructions",
            usageReport: nil,
            outcomesReport: ExperimentOutcomesReport(
                masterSwitchOn: true,
                experiments: [
                    ExperimentListEntry(key: "terse_worker_output_instructions", state: "split"),
                ],
                outcomes: ExperimentOutcomes(
                    experiment: "terse_worker_output_instructions",
                    arms: [
                        ArmOutcomes(arm: "treatment", outcomes: treatment, byDriver: []),
                        ArmOutcomes(arm: "control", outcomes: control, byDriver: []),
                    ],
                    comparable: true,
                    minComparableFamilies: 15,
                    deltas: ExperimentOutcomeDeltas(
                        tokensPerMergedFamily: 1_300_000.0,
                        estimatedUsdPerMergedFamily: 0.37
                    ),
                    pricingTableAsOf: "2026-11-27"
                )
            ),
            estimateUsd: false
        )
        XCTAssertEqual(snapshot.outcomeRows[0].id, "outcome-estimated-usd-per-family")
        XCTAssertEqual(snapshot.outcomeRows[0].treatment.text, "est. $5.03")
        XCTAssertEqual(snapshot.outcomeRows[0].control.text, "est. $4.66")
        XCTAssertEqual(snapshot.outcomeRows[0].delta?.text, "+est. $0.37")
        XCTAssertEqual(snapshot.outcomeRows[0].displayedDeltaTone, .worse)
        XCTAssertEqual(snapshot.pricingTableAsOf, "2026-11-27")
        XCTAssertEqual(
            snapshot.outcomeRows.first { $0.id == "outcome-tokens-per-family" }?.delta?.text,
            "+1,300,000"
        )
    }

    func testCostDeltaIsUnknownWhenTheEngineWithholdsIt() {
        var treatment = sampleMetrics(families: 16, merged: 14)
        treatment.estimatedUsdPerMergedFamily = 5.03
        treatment.unpricedRuns = 2
        treatment.pricedRuns = 18
        var control = sampleMetrics(families: 15, merged: 12)
        control.estimatedUsdPerMergedFamily = 4.66
        let snapshot = ExperimentComparisonBuilder.buildExperiment(
            key: "alpha",
            usageReport: nil,
            outcomesReport: ExperimentOutcomesReport(
                masterSwitchOn: true,
                experiments: [ExperimentListEntry(key: "alpha", state: "split")],
                outcomes: ExperimentOutcomes(
                    experiment: "alpha",
                    arms: [
                        ArmOutcomes(arm: "treatment", outcomes: treatment, byDriver: []),
                        ArmOutcomes(arm: "control", outcomes: control, byDriver: []),
                    ],
                    comparable: true,
                    minComparableFamilies: 15,
                    deltas: ExperimentOutcomeDeltas(tokensPerMergedFamily: 1_300_000.0),
                    pricingTableAsOf: "2026-11-27",
                    estimatedUsdNotComparableReason: "treatment has 2/20 unpriced runs (10%); need at most 5% unpriced per arm"
                )
            ),
            estimateUsd: false
        )
        XCTAssertEqual(
            snapshot.estimatedUsdNotComparableReason,
            "treatment has 2/20 unpriced runs (10%); need at most 5% unpriced per arm"
        )
        XCTAssertEqual(snapshot.outcomeRows[0].id, "outcome-estimated-usd-per-family")
        XCTAssertEqual(snapshot.outcomeRows[0].delta?.isUnknown, true)
        XCTAssertEqual(snapshot.outcomeRows[0].displayedDeltaTone, .neutral)
    }

    func testAllUnpricedArmBelowGateAndAllUnpricedAffectedStageRetainCounts() {
        var treatment = sampleMetrics(families: 5, merged: 4)
        treatment.estimatedUsdPerMergedFamily = nil
        treatment.unpricedRuns = 12
        treatment.mergedFamiliesCostUnpriced = 4
        treatment.affectedStageRuns = AffectedStageRunStats(
            stage: "post_merge_review",
            runs: 5,
            runsMeasured: 5,
            runsUnmeasured: 0,
            meanTokensPerRun: 250_000,
            medianTokensPerRun: 240_000,
            runsPerQualifyingFamily: 1.0,
            runsUnpriced: 5,
            runsPriced: 0,
            meanEstimatedUsdPerRun: nil,
            medianEstimatedUsdPerRun: nil
        )
        var control = sampleMetrics(families: 4, merged: 3)
        control.estimatedUsdPerMergedFamily = 3.20
        control.affectedStageRuns = AffectedStageRunStats(
            stage: "post_merge_review",
            runs: 4,
            runsMeasured: 4,
            runsUnmeasured: 0,
            meanTokensPerRun: 300_000,
            medianTokensPerRun: 290_000,
            runsPerQualifyingFamily: 1.0,
            runsUnpriced: 0,
            runsPriced: 4,
            meanEstimatedUsdPerRun: 1.25,
            medianEstimatedUsdPerRun: 1.20
        )
        let snapshot = ExperimentComparisonBuilder.buildExperiment(
            key: "post_merge_review_slim",
            usageReport: nil,
            outcomesReport: ExperimentOutcomesReport(
                masterSwitchOn: true,
                experiments: [ExperimentListEntry(key: "post_merge_review_slim", state: "split")],
                outcomes: ExperimentOutcomes(
                    primaryStage: "post_merge_review",
                    experiment: "post_merge_review_slim",
                    arms: [
                        ArmOutcomes(arm: "treatment", outcomes: treatment, byDriver: []),
                        ArmOutcomes(arm: "control", outcomes: control, byDriver: []),
                    ],
                    comparable: false,
                    minComparableFamilies: 15,
                    notComparableReason: "treatment has 5 families and control has 4 families; need 15 per arm",
                    pricingTableAsOf: "2026-11-27"
                )
            ),
            estimateUsd: false
        )
        XCTAssertEqual(snapshot.outcomeRows[0].id, "outcome-estimated-usd-per-family")
        XCTAssertTrue(snapshot.outcomeRows[0].treatment.isUnknown)
        XCTAssertEqual(
            snapshot.outcomeRows[0].treatment.annotation,
            "unpriced (12 unpriced runs, 4 merged unpriced)"
        )
        let stageMeanUsd = snapshot.affectedStageRunRows.first { $0.id == "stage-runs-mean-usd" }
        XCTAssertEqual(stageMeanUsd?.treatment.isUnknown, true)
        XCTAssertEqual(stageMeanUsd?.treatment.annotation, "unpriced (5 unpriced runs)")
    }

    func testAffectedStageCostNotComparableReasonIsSurfacedOnSnapshot() {
        var treatment = sampleMetrics(families: 16, merged: 14)
        treatment.estimatedUsdPerMergedFamily = 4.00
        treatment.affectedStageRuns = AffectedStageRunStats(
            stage: "post_merge_review",
            runs: 10,
            runsMeasured: 10,
            runsUnmeasured: 0,
            runsUnpriced: 9,
            runsPriced: 1,
            meanEstimatedUsdPerRun: 0.80
        )
        var control = sampleMetrics(families: 16, merged: 14)
        control.estimatedUsdPerMergedFamily = 5.00
        control.affectedStageRuns = AffectedStageRunStats(
            stage: "post_merge_review",
            runs: 10,
            runsMeasured: 10,
            runsUnmeasured: 0,
            runsUnpriced: 0,
            runsPriced: 10,
            meanEstimatedUsdPerRun: 1.00
        )
        let snapshot = ExperimentComparisonBuilder.buildExperiment(
            key: "post_merge_review_slim",
            usageReport: nil,
            outcomesReport: ExperimentOutcomesReport(
                masterSwitchOn: true,
                experiments: [ExperimentListEntry(key: "post_merge_review_slim", state: "split")],
                outcomes: ExperimentOutcomes(
                    primaryStage: "post_merge_review",
                    experiment: "post_merge_review_slim",
                    arms: [
                        ArmOutcomes(arm: "treatment", outcomes: treatment, byDriver: []),
                        ArmOutcomes(arm: "control", outcomes: control, byDriver: []),
                    ],
                    comparable: true,
                    minComparableFamilies: 15,
                    deltas: ExperimentOutcomeDeltas(
                        affectedStageRuns: AffectedStageRunDeltas(
                            meanTokensPerRun: -50_000,
                            estimatedUsdNotComparableReason: "treatment has 9/10 unpriced affected-stage runs (90%); need at most 5% unpriced per arm"
                        ),
                        estimatedUsdPerMergedFamily: -1.00
                    ),
                    pricingTableAsOf: "2026-11-27"
                )
            ),
            estimateUsd: false
        )
        XCTAssertNil(snapshot.estimatedUsdNotComparableReason)
        XCTAssertEqual(
            snapshot.affectedStageRunCostNotComparableReason,
            "treatment has 9/10 unpriced affected-stage runs (90%); need at most 5% unpriced per arm"
        )
        XCTAssertEqual(snapshot.outcomeRows[0].delta?.text, "-est. $1.00")
        XCTAssertEqual(
            snapshot.affectedStageRunRows.first { $0.id == "stage-runs-mean-usd" }?.delta?.isUnknown,
            true
        )
    }

    func testDisplayedDeltaToneUsesSignedNumberNotMagnitude() {
        XCTAssertEqual(
            OutcomeMetricBetterWhen.lower.tone(displayedDelta: TokenUsageFormatter.signedTokenDelta(-120_000)),
            .better
        )
        XCTAssertEqual(
            OutcomeMetricBetterWhen.lower.tone(displayedDelta: TokenUsageFormatter.signedTokenDelta(1_500)),
            .worse
        )
        XCTAssertEqual(
            OutcomeMetricBetterWhen.higher.tone(displayedDelta: TokenUsageFormatter.signedPercentagePointDelta(0.075)),
            .better
        )
        XCTAssertEqual(
            OutcomeMetricBetterWhen.higher.tone(displayedDelta: TokenUsageFormatter.signedPercentagePointDelta(-0.05)),
            .worse
        )
        XCTAssertEqual(
            OutcomeMetricBetterWhen.lower.tone(displayedDelta: TokenUsageFormatter.signedAverageDelta(0.0)),
            .neutral
        )
        XCTAssertEqual(
            OutcomeMetricBetterWhen.higher.tone(displayedDelta: TokenUsageFormatter.Figure.unknown("unknown")),
            .neutral
        )
        XCTAssertEqual(OutcomeMetricBetterWhen.lower.tone(displayedDelta: nil), .neutral)
    }

    func testSolAdapterMapsArmsAndLeavesUntrackedFieldsUnknown() {
        let sol = SolComparisonReport(
            arms: [
                SolArmReport(
                    arm: "sol",
                    ciObservedPrs: 4,
                    firstAttemptCiPasses: 3,
                    mergedPrs: 3,
                    mergeRate: 0.75,
                    prs: 4,
                    reviewFindings: 2,
                    revisionsBeforeMerge: 1,
                    mergedPrCost: CostMeasurement(
                        usageUnavailable: [],
                        tokensPartial: false,
                        agentActiveMs: 120_000,
                        cacheCreationTokens: 0,
                        cacheReadTokens: 40_000,
                        estimatedUsdPartial: false,
                        inputTokens: 100_000,
                        outputTokens: 5_000,
                        runsMeasured: 3,
                        runsTotal: 3,
                        runsUnmeasured: 0,
                        runsZero: 0,
                        totalTokens: 105_000,
                        estimatedUsd: nil
                    ),
                    firstAttemptCiPassRate: 0.75,
                    findingsPerPr: 0.5,
                    revisionsPerMergedPr: 1.0 / 3.0,
                    tokensPerMergedPr: 35_000.0,
                    mergedPrsTokensUnmeasured: 0
                ),
                SolArmReport(
                    arm: "astra",
                    ciObservedPrs: 2,
                    firstAttemptCiPasses: 1,
                    mergedPrs: 1,
                    mergeRate: 0.5,
                    prs: 2,
                    reviewFindings: 3,
                    revisionsBeforeMerge: 2,
                    mergedPrCost: CostMeasurement(
                        usageUnavailable: [],
                        tokensPartial: false,
                        agentActiveMs: 90_000,
                        cacheCreationTokens: 0,
                        cacheReadTokens: 20_000,
                        estimatedUsdPartial: false,
                        inputTokens: 60_000,
                        outputTokens: 3_000,
                        runsMeasured: 1,
                        runsTotal: 1,
                        runsUnmeasured: 0,
                        runsZero: 0,
                        totalTokens: 63_000,
                        estimatedUsd: nil
                    ),
                    firstAttemptCiPassRate: 0.5,
                    findingsPerPr: 1.5,
                    revisionsPerMergedPr: 2.0,
                    tokensPerMergedPr: 63_000.0,
                    mergedPrsTokensUnmeasured: 0
                ),
            ],
            notes: ["Sol note"]
        )

        let snapshot = ExperimentComparisonBuilder.buildSolComparison(report: sol)
        XCTAssertEqual(snapshot.target, .sol)
        XCTAssertEqual(snapshot.treatmentColumnTitle, "Sol (Treatment)")
        XCTAssertEqual(snapshot.controlColumnTitle, "Astra (Control)")
        XCTAssertFalse(snapshot.supportsOverTimeTrend)
        XCTAssertTrue(snapshot.supportsDriverSplit)
        XCTAssertFalse(snapshot.showDeltaColumn)
        XCTAssertNil(snapshot.excluded)
        XCTAssertNil(snapshot.excludedNotApplicableReason, "the app must not invent an exclusion claim the engine did not make")
        XCTAssertTrue(snapshot.usageRows.allSatisfy { $0.treatmentDrillDownArm == nil && $0.controlDrillDownArm == nil })

        // Tracked outcome metrics use engine-computed figures.
        let mergeRow = snapshot.outcomeRows.first { $0.id == "outcome-merge-rate" }
        XCTAssertEqual(mergeRow?.treatment.text, "75.0%")
        XCTAssertEqual(mergeRow?.control.text, "50.0%")

        // Untracked call stats and outcome metrics stay unknown (never zero).
        let turnsRow = snapshot.usageRows.first { $0.id == "usage-turns-per-run" }
        XCTAssertTrue(turnsRow?.treatment.isUnknown == true)
        XCTAssertEqual(turnsRow?.treatment.text, "—")
        let timeToMergeRow = snapshot.outcomeRows.first { $0.id == "outcome-time-to-merge" }
        XCTAssertTrue(timeToMergeRow?.treatment.isUnknown == true)
        XCTAssertEqual(timeToMergeRow?.treatment.text, "—")
    }


    func testSolAdapterDisplaysRecordedCallsAndFamilyOutcomes() {
        var arm = SolArmReport(arm: "sol", prs: 1)
        arm.calls = CallStats(
            runsWithRounds: 1, rounds: 2, roundsPerRun: 2, tokensPerRound: 50,
            runsWithPeakContext: 1, medianPeakContext: 80, maxPeakContext: 80,
            runsWithCompactionsRecorded: 1, runsCompacted: 1
        )
        var metrics = FamilyOutcomeMetrics.empty
        metrics.revisionsPerFamily = 3
        metrics.ciFixLoopsPerFamily = 2
        metrics.medianTimeToMergeSecs = 60
        arm.outcomes = metrics
        let snapshot = ExperimentComparisonBuilder.buildSolComparison(report: SolComparisonReport(arms: [arm], notes: []))
        for id in ["usage-turns-per-run", "usage-tokens-per-turn", "usage-compacted", "usage-peak-context"] {
            XCTAssertFalse(snapshot.usageRows.first { $0.id == id }!.treatment.isUnknown)
        }
        for id in ["outcome-revisions-per-family", "outcome-ci-fix-loops", "outcome-time-to-merge"] {
            XCTAssertFalse(snapshot.outcomeRows.first { $0.id == id }!.treatment.isUnknown)
        }
    }

    func testSolAdapterSubtitlesDriverSplitAndExcludedReason() {
        let solArm = SolArmReport(
            arm: "sol",
            byDriver: [DriverOutcomes(driver: "codex", outcomes: sampleMetrics(families: 4, merged: 3))],
            prs: 4
        )
        let astraArm = SolArmReport(
            arm: "astra",
            byDriver: [DriverOutcomes(driver: "codex", outcomes: sampleMetrics(families: 2, merged: 1))],
            prs: 2
        )
        let report = SolComparisonReport(
            arms: [solArm, astraArm],
            notes: [],
            excludedNotApplicableReason: "Engine reason: every eligible family enrols in its first arm."
        )

        let bounded = ExperimentComparisonBuilder.buildSolComparison(report: report, isAllTime: false)
        XCTAssertFalse(bounded.usageSubtitle.localizedCaseInsensitiveContains("all-time"))
        XCTAssertFalse(bounded.outcomeSubtitle.localizedCaseInsensitiveContains("all-time"))
        XCTAssertTrue(bounded.usageSubtitle.contains("first launch"))
        XCTAssertTrue(bounded.outcomeSubtitle.contains("first launch"))
        XCTAssertEqual(
            bounded.usageRows.first { $0.id == "usage-families" }?.detail,
            "PR families whose first launch is in the selected range"
        )
        XCTAssertEqual(
            bounded.excludedNotApplicableReason,
            "Engine reason: every eligible family enrols in its first arm."
        )
        XCTAssertTrue(bounded.supportsDriverSplit)
        XCTAssertEqual(bounded.driverBreakdowns.map(\.driver), ["codex"])
        XCTAssertEqual(bounded.driverBreakdowns[0].treatmentFamilies, 4)
        XCTAssertEqual(bounded.driverBreakdowns[0].controlFamilies, 2)

        let allTime = ExperimentComparisonBuilder.buildSolComparison(report: report, isAllTime: true)
        XCTAssertTrue(allTime.usageSubtitle.localizedCaseInsensitiveContains("all time"))
        XCTAssertTrue(allTime.outcomeSubtitle.localizedCaseInsensitiveContains("all-time"))
        XCTAssertEqual(
            allTime.usageRows.first { $0.id == "usage-families" }?.detail,
            "All enrolled PR families across all time"
        )
    }

    func testPickerOptionsCombineRegisteredObservedAndSol() {
        let options = ExperimentComparisonBuilder.pickerOptions(
            registered: [
                ExperimentListEntry(key: "batched_search", state: "split"),
                ExperimentListEntry(key: "claude_lean_environment", state: "off"),
            ],
            observed: [
                UsageObservedExperiment(experiment: "batched_search", arms: []),
                UsageObservedExperiment(experiment: "worker_autocompact", arms: []),
                UsageObservedExperiment(experiment: "retired_exp", arms: []),
            ]
        )
        XCTAssertEqual(
            options.map(\.target),
            [.experiment("batched_search"), .experiment("claude_lean_environment"), .experiment("retired_exp"), .experiment("worker_autocompact"), .sol]
        )
        XCTAssertEqual(options[2].label, "retired_exp (historical)")
        XCTAssertEqual(options[3].label, "worker_autocompact (historical)")
        XCTAssertEqual(options[4].label, "Sol vs Astra (Codex)")
    }

    func testNavigationTransitionsForDrillDownAndOverTimeTrend() {
        let drill = ExperimentNavigation.drillDownToBreakdown(
            experiment: "batched_search",
            arm: "treatment",
            period: .windowRange,
            currentRange: .d7
        )
        XCTAssertEqual(drill.tab, .breakdown)
        XCTAssertEqual(drill.selectedExperiment, "batched_search")
        XCTAssertNil(drill.groupPrimary)
        XCTAssertNil(drill.groupSecondary)
        XCTAssertEqual(drill.selectedFilterValues, [.experimentArm: ["treatment"]])
        XCTAssertEqual(drill.range, .d7)

        let trend = ExperimentNavigation.jumpToOverTime(
            experiment: "batched_search",
            existingFilters: [.driver: ["claude"], .experimentArm: ["treatment"]],
            period: .windowRange,
            currentRange: .d7
        )
        XCTAssertEqual(trend.tab, .overTime)
        XCTAssertEqual(trend.selectedExperiment, "batched_search")
        XCTAssertEqual(trend.groupPrimary, .experimentArm)
        XCTAssertNil(trend.groupSecondary)
        XCTAssertEqual(trend.selectedFilterValues, [.driver: ["claude"]])
        XCTAssertEqual(trend.range, .d7)
    }

    func testWholeLifeDrillDownIncludesFinishedRunsOutsideASevenDayWindow() {
        let now = Date(timeIntervalSince1970: 1_800_000_000)
        let finishedRun = now.addingTimeInterval(-30 * 86_400)
        let window = TokenUsageRangePreset.d7.queryInterval(now: now, customSince: now, customUntil: now)
        XCTAssertGreaterThan(window.since, finishedRun)

        let drill = ExperimentNavigation.drillDownToBreakdown(
            experiment: "post_merge_review_sonnet",
            arm: "treatment",
            period: .wholeLife,
            currentRange: .d7
        )
        XCTAssertEqual(drill.tab, .breakdown)
        XCTAssertEqual(drill.range, .all)
        let destination = drill.range.queryInterval(now: now, customSince: now, customUntil: now)
        XCTAssertLessThanOrEqual(destination.since, finishedRun)
        XCTAssertGreaterThanOrEqual(destination.until, now)

        let trend = ExperimentNavigation.jumpToOverTime(
            experiment: "post_merge_review_sonnet",
            existingFilters: [:],
            period: .wholeLife,
            currentRange: .d7
        )
        XCTAssertEqual(trend.tab, .overTime)
        XCTAssertEqual(trend.range, .all)
        XCTAssertEqual(ExperimentPeriod.wholeLife.destinationRange(current: .d7), .all)
        XCTAssertEqual(ExperimentPeriod.windowRange.destinationRange(current: .d7), .d7)
    }

    func testQuotaShareRowsShowSeparateAllowancesGapsAndKiro() {
        let snapshot = ExperimentComparisonBuilder.previewSnapshotForDeltaColors()
        let rows = snapshot.quotaShareRows
        XCTAssertEqual(rows[0].detailEpochS, 1_800_000_000)
        XCTAssertEqual(rows.map(\.id), [
            "quota-claude-weekly:all",
            "quota-claude-weekly:sonnet",
            "quota-codex-codex:primary",
            "quota-kiro",
        ])
        XCTAssertTrue(
            rows[0].metric.contains("claude") && rows[0].metric.contains("Current week (all models)"),
            rows[0].metric
        )
        XCTAssertEqual(rows[0].treatment.text, "1.23% ± 0.0400")
        XCTAssertEqual(rows[1].treatment.text, "2.00% ± 0.100")
        XCTAssertTrue(rows[1].metric.contains("Current week (Sonnet)"), rows[1].metric)
        XCTAssertTrue(rows[2].treatment.isUnknown)
        XCTAssertEqual(rows[2].treatment.annotation, "not calibrated (too few samples: 3 blocks; 12 needed)")
        XCTAssertEqual(rows[3].metric, "% of Kiro credit allowance per merged family")
        XCTAssertEqual(rows[3].treatment.text, "1.50%")
        XCTAssertEqual(rows[3].treatment.annotation, "lower bound")
        XCTAssertEqual(rows[3].control.text, "0.400%")
        XCTAssertNil(rows[3].control.annotation)
        XCTAssertTrue(rows[3].delta?.isUnknown == true)
        XCTAssertEqual(rows[3].delta?.annotation, "the treatment arm has Kiro runs without recorded main credits")
        XCTAssertFalse(rows.contains { $0.metric.lowercased().contains("total") })
        XCTAssertEqual(rows.filter { $0.metric.contains("claude") }.count, 2)

        let unset = ExperimentComparisonBuilder.buildQuotaShareRows(
            treatment: ArmOutcomes(
                arm: "treatment",
                outcomes: FamilyOutcomeMetrics.empty,
                byDriver: [],
                kiroQuotaShare: KiroQuotaShare()
            ),
            control: ArmOutcomes(
                arm: "control",
                outcomes: FamilyOutcomeMetrics.empty,
                byDriver: [],
                kiroQuotaShare: KiroQuotaShare()
            ),
            deltas: [],
            kiroDelta: KiroQuotaShareDelta(notComparableReason: "allowance not set")
        )
        XCTAssertEqual(unset.count, 1)
        XCTAssertEqual(unset[0].id, "quota-kiro")
        XCTAssertTrue(unset[0].treatment.isUnknown)
        XCTAssertEqual(unset[0].treatment.annotation, "allowance not set")
        XCTAssertEqual(unset[0].delta?.annotation, "allowance not set")
    }

    func testQuotaShareRowsDisambiguateCollidingLabelsAndShowModelGroups() {
        let treatment = ArmOutcomes(
            arm: "treatment",
            outcomes: FamilyOutcomeMetrics.empty,
            byDriver: [],
            quotaShare: [
                QuotaShareLine(
                    driver: "codex",
                    limitId: "codex:primary",
                    limitLabel: "secondary",
                    modelGroup: "codex",
                    percentPerMergedFamily: 0.5
                ),
                QuotaShareLine(
                    driver: "codex",
                    limitId: "codex-spark:secondary",
                    limitLabel: "secondary",
                    modelGroup: "codex-spark",
                    percentPerMergedFamily: 0.25
                ),
            ]
        )
        let rows = ExperimentComparisonBuilder.buildQuotaShareRows(
            treatment: treatment,
            control: nil,
            deltas: [
                QuotaShareDelta(
                    driver: "codex",
                    limitId: "codex:primary",
                    limitLabel: "secondary",
                    modelGroup: "codex",
                    percentPerMergedFamily: 0.25
                )
            ],
            kiroDelta: nil
        )
        XCTAssertEqual(rows.map(\.id), [
            "quota-codex-codex:primary",
            "quota-codex-codex-spark:secondary",
        ])
        XCTAssertTrue(rows[0].metric.contains("(codex:primary)"), rows[0].metric)
        XCTAssertTrue(rows[0].metric.contains("model group: codex;"), rows[0].metric)
        XCTAssertTrue(rows[1].metric.contains("(codex-spark:secondary)"), rows[1].metric)
        XCTAssertTrue(rows[1].metric.contains("model group: codex-spark;"), rows[1].metric)
        XCTAssertEqual(rows[0].delta?.annotation?.contains("model group: codex"), true)
    }

    func testCaptureScenesParseExperimentScenes() {
        XCTAssertEqual(
            TokenUsageCapture.parseScene(from: ["Boss", "--capture-token-usage-scene=experiments"]),
            .experiments
        )
        XCTAssertEqual(
            TokenUsageCapture.parseScene(from: ["Boss", "--capture-token-usage-scene=experiments-per-driver"]),
            .experimentsPerDriver
        )
        XCTAssertEqual(
            TokenUsageCapture.parseScene(from: ["Boss", "--capture-token-usage-scene=experiments-sol"]),
            .experimentsSol
        )
        XCTAssertEqual(
            TokenUsageCapture.parseScene(from: ["Boss", "--capture-token-usage-scene=experiments-delta-colors"]),
            .experimentsDeltaColors
        )
    }

    func testCaptureAppearanceParsesLightAndDark() {
        XCTAssertEqual(
            TokenUsageCapture.parseAppearance(from: ["Boss", "--capture-appearance=dark"]).name,
            .darkAqua
        )
        XCTAssertEqual(
            TokenUsageCapture.parseAppearance(from: ["Boss", "--capture-appearance=light"]).name,
            .aqua
        )
        XCTAssertEqual(
            TokenUsageCapture.parseAppearance(from: ["Boss", "--capture-appearance", "dark"]).name,
            .darkAqua
        )
        XCTAssertEqual(
            TokenUsageCapture.parseAppearance(from: ["Boss"]).name,
            .aqua
        )
    }

    func testDriverScopedExperimentDecodesApplicableDriversAndNotApplicableCount() throws {
        let json = """
        {
          "master_switch_on": true,
          "experiments": [
            {
              "key": "claude_lean_environment",
              "state": "split",
              "lane": null,
              "splits": true,
              "requires": [],
              "waiting_on": [],
              "held_by": null,
              "applicable_drivers": ["claude"]
            }
          ],
          "outcomes": {
            "experiment": "claude_lean_environment",
            "applicable_drivers": ["claude"],
            "arms": [
              {
                "arm": "treatment",
                "outcomes": {
                  "families": 12,
                  "merged_families": 10,
                  "ci_observed_families": 12,
                  "first_attempt_ci_passes": 9,
                  "revisions_before_merge": 4,
                  "review_batches": 12,
                  "review_findings": 10,
                  "post_merge_followups": 1,
                  "merged_cost": {
                    "agent_active_ms": 0,
                    "estimated_usd_partial": false,
                    "runs_measured": 0,
                    "runs_total": 0,
                    "runs_unmeasured": 0,
                    "runs_zero": 0,
                    "total_tokens": 0
                  }
                },
                "by_driver": []
              },
              {
                "arm": "control",
                "outcomes": {
                  "families": 2,
                  "merged_families": 2,
                  "ci_observed_families": 2,
                  "first_attempt_ci_passes": 2,
                  "revisions_before_merge": 0,
                  "review_batches": 2,
                  "review_findings": 1,
                  "post_merge_followups": 0,
                  "merged_cost": {
                    "agent_active_ms": 0,
                    "estimated_usd_partial": false,
                    "runs_measured": 0,
                    "runs_total": 0,
                    "runs_unmeasured": 0,
                    "runs_zero": 0,
                    "total_tokens": 0
                  }
                },
                "by_driver": []
              }
            ],
            "mixed_families": 0,
            "stopped_families": 0,
            "not_enrolled_families": 1,
            "not_applicable_families": 8,
            "not_recorded_families": 0,
            "comparable": false,
            "min_comparable_families": 15,
            "not_comparable_reason": "treatment has 12 families and control has 2 families; need 15 per arm",
            "by_driver": [
              {
                "driver": "claude",
                "comparable": false,
                "not_comparable_reason": "treatment has 12 families and control has 2 families; need 15 per arm"
              }
            ],
            "notes": []
          }
        }
        """
        let report = try XCTUnwrap(ExperimentOutcomesReport.parse(data: Data(json.utf8)))
        XCTAssertEqual(report.experiments[0].applicableDrivers, ["claude"])
        XCTAssertEqual(report.outcomes.applicableDrivers, ["claude"])
        XCTAssertEqual(report.outcomes.notApplicableFamilies, 8)

        let snapshot = ExperimentComparisonBuilder.buildExperiment(
            key: "claude_lean_environment",
            usageReport: nil,
            outcomesReport: report,
            estimateUsd: false
        )
        XCTAssertEqual(snapshot.stateLabel, "split (50/50) · no lane · drivers: claude")
        XCTAssertTrue(snapshot.outcomeSubtitle.contains("applicable drivers: claude"))
        XCTAssertEqual(
            snapshot.excluded,
            ExperimentExcludedCounts(stopped: 0, notEnrolled: 1, notApplicable: 8, notRecorded: 0, mixed: 0)
        )
        XCTAssertFalse(snapshot.comparable)
        XCTAssertFalse(snapshot.showDeltaColumn)
    }

    // MARK: - Fixtures

    private func measurementJson(totalTokens: Int64, runsMeasured: UInt32, runsTotal: UInt32) -> [String: Any] {
        [
            "usage_unavailable": [],
            "tokens_partial": false,
            "agent_active_ms": 100_000,
            "cache_creation_tokens": 0,
            "cache_read_tokens": 10_000,
            "estimated_usd_partial": false,
            "input_tokens": totalTokens,
            "output_tokens": 0,
            "runs_measured": runsMeasured,
            "runs_total": runsTotal,
            "runs_unmeasured": runsTotal - runsMeasured,
            "runs_zero": 0,
            "total_tokens": totalTokens,
        ]
    }

    private func armJson(
        arm: String,
        families: UInt64,
        mergedFamilies: UInt64,
        mergeRate: Double,
        ciObserved: UInt64,
        ciPasses: UInt64,
        ciPassRate: Double,
        ciFixLoops: UInt64,
        ciFixLoopsPerFamily: Double,
        medianCiFixLoops: Double,
        revisions: UInt64,
        revisionsPerFamily: Double,
        revisionsBeforeMerge: UInt64,
        revisionsPerMergedPr: Double,
        reviewBatches: UInt64,
        reviewBatchesPerPr: Double,
        reviewFindings: UInt64,
        reviewFindingsPerPr: Double,
        postMergeFollowups: UInt64,
        postMergeFollowupsPerMergedPr: Double,
        medianTimeToMergeSecs: Double,
        tokensPerMergedFamily: Double,
        mergedUnmeasured: UInt64,
        byDriver: [[String: Any]]
    ) -> [String: Any] {
        [
            "arm": arm,
            "outcomes": [
                "families": families,
                "merged_families": mergedFamilies,
                "merge_rate": mergeRate,
                "ci_observed_families": ciObserved,
                "first_attempt_ci_passes": ciPasses,
                "ci_fix_loops": ciFixLoops,
                "revisions_before_merge": revisionsBeforeMerge,
                "revisions": revisions,
                "review_batches": reviewBatches,
                "review_findings": reviewFindings,
                "post_merge_followups": postMergeFollowups,
                "merged_cost": measurementJson(totalTokens: 1_000_000, runsMeasured: 10, runsTotal: 10),
                "first_attempt_ci_pass_rate": ciPassRate,
                "ci_fix_loops_per_family": ciFixLoopsPerFamily,
                "median_ci_fix_loops_per_family": medianCiFixLoops,
                "median_time_to_merge_secs": medianTimeToMergeSecs,
                "revisions_per_family": revisionsPerFamily,
                "revisions_per_merged_pr": revisionsPerMergedPr,
                "review_batches_per_pr": reviewBatchesPerPr,
                "review_findings_per_pr": reviewFindingsPerPr,
                "post_merge_followups_per_merged_pr": postMergeFollowupsPerMergedPr,
                "tokens_per_merged_family": tokensPerMergedFamily,
                "merged_families_tokens_unmeasured": mergedUnmeasured,
                "output_tokens_per_merged_family": tokensPerMergedFamily * 0.05,
                "merged_families_output_tokens_unmeasured": mergedUnmeasured,
                "cache_read_tokens_per_merged_family": tokensPerMergedFamily * 0.80,
                "merged_families_cache_read_tokens_unmeasured": mergedUnmeasured,
            ],
            "by_driver": byDriver,
        ]
    }

    private func driverJson(driver: String, families: UInt64, merged: UInt64) -> [String: Any] {
        [
            "driver": driver,
            "outcomes": [
                "families": families,
                "merged_families": merged,
                "merge_rate": Double(merged) / Double(families),
                "ci_observed_families": families,
                "first_attempt_ci_passes": merged,
                "ci_fix_loops": 0,
                "revisions_before_merge": 0,
                "revisions": 0,
                "review_batches": families,
                "review_findings": 0,
                "post_merge_followups": 0,
                "merged_cost": measurementJson(totalTokens: 500_000, runsMeasured: 5, runsTotal: 5),
                "first_attempt_ci_pass_rate": Double(merged) / Double(families),
                "ci_fix_loops_per_family": 0.0,
                "median_ci_fix_loops_per_family": 0.0,
                "median_time_to_merge_secs": 3_600.0,
                "revisions_per_family": 0.0,
                "revisions_per_merged_pr": 0.0,
                "review_batches_per_pr": 1.0,
                "review_findings_per_pr": 0.0,
                "post_merge_followups_per_merged_pr": 0.0,
                "tokens_per_merged_family": 100_000.0,
                "merged_families_tokens_unmeasured": 0,
            ],
        ]
    }

    private func sampleMetrics(families: UInt64, merged: UInt64) -> FamilyOutcomeMetrics {
        FamilyOutcomeMetrics(
            families: families,
            mergedFamilies: merged,
            mergeRate: families > 0 ? Double(merged) / Double(families) : nil,
            ciObservedFamilies: families,
            firstAttemptCiPasses: merged,
            ciFixLoops: 2,
            revisionsBeforeMerge: 3,
            revisions: 4,
            reviewBatches: families,
            reviewFindings: 5,
            postMergeFollowups: 1,
            mergedCost: .empty,
            firstAttemptCiPassRate: families > 0 ? Double(merged) / Double(families) : nil,
            ciFixLoopsPerFamily: 0.5,
            medianCiFixLoopsPerFamily: 0.0,
            medianTimeToMergeSecs: 3_600.0,
            revisionsPerFamily: 0.5,
            revisionsPerMergedPr: 0.4,
            reviewBatchesPerPr: 1.0,
            reviewFindingsPerPr: 0.6,
            postMergeFollowupsPerMergedPr: 0.1,
            tokensPerMergedFamily: 500_000.0,
            mergedFamiliesTokensUnmeasured: 0,
            outputTokensPerMergedFamily: 25_000.0,
            mergedFamiliesOutputTokensUnmeasured: 0,
            cacheReadTokensPerMergedFamily: 400_000.0,
            mergedFamiliesCacheReadTokensUnmeasured: 0
        )
    }

    private func sampleArmUsageReport(experiment: String) -> TokenUsageRowsReport {
        let treatmentMeasurement = CostMeasurement(
            usageUnavailable: [],
            tokensPartial: false,
            agentActiveMs: 3_500_000,
            cacheCreationTokens: 111_000,
            cacheReadTokens: 2_400_000,
            estimatedUsdPartial: false,
            inputTokens: 98_100,
            outputTokens: 22_300,
            runsMeasured: 4,
            runsTotal: 4,
            runsUnmeasured: 0,
            runsZero: 0,
            totalTokens: 2_631_400,
            estimatedUsd: nil
        )
        let controlMeasurement = CostMeasurement(
            usageUnavailable: [],
            tokensPartial: false,
            agentActiveMs: 1_980_000,
            cacheCreationTokens: 79_000,
            cacheReadTokens: 1_300_000,
            estimatedUsdPartial: false,
            inputTokens: 2_300,
            outputTokens: 13_500,
            runsMeasured: 2,
            runsTotal: 2,
            runsUnmeasured: 0,
            runsZero: 0,
            totalTokens: 1_394_800,
            estimatedUsd: nil
        )
        return TokenUsageRowsReport(
            captureStartEpochS: 1_785_144_180,
            coverage: UsageCoverage(
                runsComplete: 6, runsPartial: 0, runsTotal: 6,
                runsUnmeasured: 0, runsZero: 0, byCaveat: [], notes: [], runsPriceable: nil
            ),
            generatedAtEpochS: 1_800_000_000,
            overall: treatmentMeasurement,
            runCap: 5_000,
            sinceEpochS: 1_799_000_000,
            spansCaptureBoundary: false,
            truncated: false,
            untilEpochS: 1_800_000_000,
            dimensionValues: [],
            groupBy: [.experimentArm],
            groups: [
                UsageGroup(
                    key: [UsageGroupKey(dimension: .experimentArm, value: "treatment", label: "treatment")],
                    measurement: treatmentMeasurement,
                    subgroups: [],
                    tasks: [],
                    taskless: [],
                    calls: CallStats(
                        runsWithRounds: 4,
                        rounds: 100,
                        roundsPerRun: 25.0,
                        tokensPerRound: 25_000.0,
                        runsWithFirstCallContext: 4,
                        medianFirstCallContext: 19_000.0,
                        runsWithPeakContext: 4,
                        medianPeakContext: 88_000.0,
                        maxPeakContext: 205_000,
                        runsWithCompactionsRecorded: 4,
                        runsCompacted: 1
                    )
                ),
                UsageGroup(
                    key: [UsageGroupKey(dimension: .experimentArm, value: "control", label: "control")],
                    measurement: controlMeasurement,
                    subgroups: [],
                    tasks: [],
                    taskless: [],
                    calls: CallStats(
                        runsWithRounds: 2,
                        rounds: 50,
                        roundsPerRun: 25.0,
                        tokensPerRound: 27_896.0,
                        runsWithFirstCallContext: 2,
                        medianFirstCallContext: 20_000.0,
                        runsWithPeakContext: 2,
                        medianPeakContext: 115_000.0,
                        maxPeakContext: 190_400,
                        runsWithCompactionsRecorded: 2,
                        runsCompacted: 1
                    )
                ),
            ],
            pricingGaps: [],
            taskless: [],
            tasks: [],
            observedExperiments: [
                UsageObservedExperiment(
                    experiment: experiment,
                    arms: [
                        UsageExperimentArm(arm: "treatment", runs: 4, families: 2),
                        UsageExperimentArm(arm: "control", runs: 2, families: 1),
                    ]
                ),
            ],
            overallCalls: .empty
        )
    }

    func testReachedStageWireDecodeAndAffectedStageRunRowsAndDriverFilter() throws {
        let json = """
        {
          "master_switch_on": true,
          "experiments": [
            {
              "key": "ci_fix_standard_tier",
              "state": "split",
              "lane": null,
              "splits": true,
              "requires": [],
              "waiting_on": [],
              "held_by": null,
              "applicable_drivers": [],
              "primary_stage": "ci_fix_revision",
              "run_predicate_label": "CI-fix revision with no failing check attached"
            }
          ],
          "outcomes": {
            "experiment": "ci_fix_standard_tier",
            "primary_stage": "ci_fix_revision",
            "run_predicate_label": "CI-fix revision with no failing check attached",
            "reached_stage": true,
            "applicable_drivers": [],
            "arms": [
              {
                "arm": "treatment",
                "outcomes": {
                  "families": 16,
                  "enrolled_families": 40,
                  "qualifying_families": 16,
                  "affected_stage_runs": {
                    "stage": "ci_fix_revision",
                    "predicate_label": "CI-fix revision with no failing check attached",
                    "runs": 24,
                    "runs_measured": 22,
                    "runs_unmeasured": 2,
                    "mean_tokens_per_run": 400000.0,
                    "median_tokens_per_run": 350000.0,
                    "runs_per_qualifying_family": 1.5
                  },
                  "merged_families": 12,
                  "merge_rate": 0.75,
                  "ci_observed_families": 16,
                  "first_attempt_ci_passes": 4,
                  "revisions_before_merge": 12,
                  "review_batches": 16,
                  "review_findings": 8,
                  "post_merge_followups": 0,
                  "merged_cost": {
                    "agent_active_ms": 0,
                    "estimated_usd_partial": false,
                    "runs_measured": 0,
                    "runs_total": 0,
                    "runs_unmeasured": 0,
                    "runs_zero": 0,
                    "total_tokens": 0
                  }
                },
                "by_driver": [
                  {
                    "driver": "claude",
                    "outcomes": {
                      "families": 10,
                      "enrolled_families": 25,
                      "qualifying_families": 10,
                      "affected_stage_runs": {
                        "stage": "ci_fix_revision",
                        "predicate_label": "CI-fix revision with no failing check attached",
                        "runs": 15,
                        "runs_measured": 15,
                        "runs_unmeasured": 0,
                        "mean_tokens_per_run": 320000.0,
                        "median_tokens_per_run": 300000.0,
                        "runs_per_qualifying_family": 1.5
                      },
                      "merged_families": 8,
                      "merge_rate": 0.8,
                      "ci_observed_families": 10,
                      "first_attempt_ci_passes": 3,
                      "revisions_before_merge": 8,
                      "review_batches": 10,
                      "review_findings": 5,
                      "post_merge_followups": 0,
                      "merged_cost": {
                        "agent_active_ms": 0,
                        "estimated_usd_partial": false,
                        "runs_measured": 0,
                        "runs_total": 0,
                        "runs_unmeasured": 0,
                        "runs_zero": 0,
                        "total_tokens": 0
                      }
                    }
                  },
                  {
                    "driver": "codex",
                    "outcomes": {
                      "families": 6,
                      "enrolled_families": 15,
                      "qualifying_families": 6,
                      "merged_families": 4,
                      "merge_rate": 0.6667,
                      "ci_observed_families": 6,
                      "first_attempt_ci_passes": 1,
                      "revisions_before_merge": 4,
                      "review_batches": 6,
                      "review_findings": 3,
                      "post_merge_followups": 0,
                      "merged_cost": {
                        "agent_active_ms": 0,
                        "estimated_usd_partial": false,
                        "runs_measured": 0,
                        "runs_total": 0,
                        "runs_unmeasured": 0,
                        "runs_zero": 0,
                        "total_tokens": 0
                      }
                    }
                  }
                ]
              },
              {
                "arm": "control",
                "outcomes": {
                  "families": 18,
                  "enrolled_families": 45,
                  "qualifying_families": 18,
                  "affected_stage_runs": {
                    "stage": "ci_fix_revision",
                    "predicate_label": "CI-fix revision with no failing check attached",
                    "runs": 36,
                    "runs_measured": 36,
                    "runs_unmeasured": 0,
                    "mean_tokens_per_run": 600000.0,
                    "median_tokens_per_run": 550000.0,
                    "runs_per_qualifying_family": 2.0
                  },
                  "merged_families": 12,
                  "merge_rate": 0.6667,
                  "ci_observed_families": 18,
                  "first_attempt_ci_passes": 4,
                  "revisions_before_merge": 12,
                  "review_batches": 18,
                  "review_findings": 9,
                  "post_merge_followups": 0,
                  "merged_cost": {
                    "agent_active_ms": 0,
                    "estimated_usd_partial": false,
                    "runs_measured": 0,
                    "runs_total": 0,
                    "runs_unmeasured": 0,
                    "runs_zero": 0,
                    "total_tokens": 0
                  }
                },
                "by_driver": [
                  {
                    "driver": "claude",
                    "outcomes": {
                      "families": 12,
                      "enrolled_families": 30,
                      "qualifying_families": 12,
                      "affected_stage_runs": {
                        "stage": "ci_fix_revision",
                        "predicate_label": "CI-fix revision with no failing check attached",
                        "runs": 24,
                        "runs_measured": 24,
                        "runs_unmeasured": 0,
                        "mean_tokens_per_run": 580000.0,
                        "median_tokens_per_run": 520000.0,
                        "runs_per_qualifying_family": 2.0
                      },
                      "merged_families": 9,
                      "merge_rate": 0.75,
                      "ci_observed_families": 12,
                      "first_attempt_ci_passes": 3,
                      "revisions_before_merge": 9,
                      "review_batches": 12,
                      "review_findings": 6,
                      "post_merge_followups": 0,
                      "merged_cost": {
                        "agent_active_ms": 0,
                        "estimated_usd_partial": false,
                        "runs_measured": 0,
                        "runs_total": 0,
                        "runs_unmeasured": 0,
                        "runs_zero": 0,
                        "total_tokens": 0
                      }
                    }
                  }
                ]
              }
            ],
            "mixed_families": 0,
            "stopped_families": 0,
            "not_enrolled_families": 0,
            "not_applicable_families": 0,
            "not_recorded_families": 0,
            "comparable": true,
            "min_comparable_families": 15,
            "deltas": {
              "merge_rate": 0.0833,
              "affected_stage_runs": {
                "mean_tokens_per_run": -200000.0,
                "median_tokens_per_run": -200000.0,
                "runs_per_qualifying_family": -0.5
              }
            },
            "by_driver": [
              {
                "driver": "claude",
                "comparable": false,
                "not_comparable_reason": "treatment has 10 qualifying families and control has 12 qualifying families; need 15 per arm"
              },
              {
                "driver": "codex",
                "comparable": false,
                "not_comparable_reason": "treatment has 6 qualifying families and control has 0 qualifying families; need 15 per arm"
              }
            ],
            "notes": []
          }
        }
        """

        let report = try XCTUnwrap(ExperimentOutcomesReport.parse(data: Data(json.utf8)))
        XCTAssertEqual(report.experiments.first?.primaryStage, "ci_fix_revision")
        XCTAssertEqual(report.experiments.first?.runPredicateLabel, "CI-fix revision with no failing check attached")
        XCTAssertTrue(report.outcomes.reachedStage)

        let overall = ExperimentComparisonBuilder.buildExperiment(
            key: "ci_fix_standard_tier",
            usageReport: nil,
            outcomesReport: report,
            estimateUsd: false
        )
        XCTAssertTrue(overall.reachedStage)
        XCTAssertEqual(overall.primaryStage, "ci_fix_revision")
        XCTAssertTrue(overall.outcomeSubtitle.contains("cohort: families that reached ci_fix_revision"))
        XCTAssertEqual(overall.treatmentFamilies, 16)
        XCTAssertEqual(overall.treatmentEnrolledFamilies, 40)
        XCTAssertEqual(overall.treatmentQualifyingFamilies, 16)
        XCTAssertEqual(overall.controlFamilies, 18)
        XCTAssertEqual(overall.controlEnrolledFamilies, 45)
        XCTAssertEqual(overall.availableDrivers, ["claude", "codex"])
        XCTAssertTrue(overall.comparable)
        XCTAssertTrue(overall.supportsDriverSplit)
        XCTAssertEqual(overall.affectedStageRunRows.map(\.id), [
            "stage-runs-count",
            "stage-runs-mean-usd",
            "stage-runs-median-usd",
            "stage-runs-mean-tokens",
            "stage-runs-median-tokens",
            "stage-runs-per-qualifying-family",
        ])
        XCTAssertEqual(overall.affectedStageRunRows[0].treatment.text, "24")
        XCTAssertEqual(overall.affectedStageRunRows[0].treatment.annotation, "(22/24 measured)")
        let meanTokens = overall.affectedStageRunRows.first { $0.id == "stage-runs-mean-tokens" }
        XCTAssertEqual(meanTokens?.delta?.text, "-200,000")
        XCTAssertEqual(meanTokens?.displayedDeltaTone, .better)
        XCTAssertEqual(
            overall.affectedStageRunRows.first { $0.id == "stage-runs-per-qualifying-family" }?.delta?.text,
            "-0.50"
        )
        XCTAssertEqual(
            overall.affectedStageRunRows.first { $0.id == "stage-runs-mean-usd" }?.delta?.isUnknown,
            true
        )

        // Selecting driver filter "claude" switches to engine-computed claude cohort & gate.
        let claude = ExperimentComparisonBuilder.buildExperiment(
            key: "ci_fix_standard_tier",
            usageReport: nil,
            outcomesReport: report,
            estimateUsd: false,
            driverFilter: "claude"
        )
        XCTAssertEqual(claude.selectedDriverFilter, "claude")
        XCTAssertEqual(claude.treatmentFamilies, 10)
        XCTAssertEqual(claude.treatmentEnrolledFamilies, 25)
        XCTAssertEqual(claude.controlFamilies, 12)
        XCTAssertEqual(claude.controlEnrolledFamilies, 30)
        XCTAssertFalse(claude.comparable)
        XCTAssertFalse(claude.showDeltaColumn)
        XCTAssertFalse(claude.supportsDriverSplit)
        XCTAssertEqual(
            claude.notComparableReason,
            "treatment has 10 qualifying families and control has 12 qualifying families; need 15 per arm"
        )
        XCTAssertEqual(claude.affectedStageRunRows[0].treatment.text, "15")
        XCTAssertEqual(claude.affectedStageRunRows[0].control.text, "24")
        XCTAssertTrue(claude.outcomeSubtitle.contains("first driver: Claude"))
    }

    func testPerDriverAffectedStageRunCostDeltasAndPricingCoverageGate() throws {
        func metricsWithStageRuns(
            families: UInt64,
            runs: UInt64,
            priced: UInt64,
            unpriced: UInt64,
            meanUsd: Double?,
            medianUsd: Double?,
            meanTokens: Double,
            medianTokens: Double,
            runsPerFamily: Double
        ) -> FamilyOutcomeMetrics {
            FamilyOutcomeMetrics(
                families: families,
                affectedStageRuns: AffectedStageRunStats(
                    stage: "ci_fix_revision",
                    runs: runs,
                    runsMeasured: runs,
                    runsUnmeasured: 0,
                    meanTokensPerRun: meanTokens,
                    medianTokensPerRun: medianTokens,
                    runsPerQualifyingFamily: runsPerFamily,
                    runsUnpriced: unpriced,
                    runsPriced: priced,
                    meanEstimatedUsdPerRun: meanUsd,
                    medianEstimatedUsdPerRun: medianUsd
                ),
                mergedFamilies: families,
                mergeRate: 1.0,
                estimatedUsdPerMergedFamily: 5.0
            )
        }

        let codexReason = "treatment has 3/15 unpriced affected-stage runs (20%); need at most 5% unpriced per arm"
        let report = ExperimentOutcomesReport(
            masterSwitchOn: true,
            experiments: [
                ExperimentListEntry(
                    key: "ci_fix_standard_tier",
                    state: "split",
                    lane: "worker_prompt",
                    splits: true,
                    primaryStage: "ci_fix_revision"
                ),
            ],
            outcomes: ExperimentOutcomes(
                primaryStage: "ci_fix_revision",
                experiment: "ci_fix_standard_tier",
                arms: [
                    ArmOutcomes(
                        arm: "treatment",
                        outcomes: metricsWithStageRuns(
                            families: 30, runs: 30, priced: 30, unpriced: 0,
                            meanUsd: 1.60, medianUsd: 1.50, meanTokens: 300_000, medianTokens: 280_000, runsPerFamily: 1.0
                        ),
                        byDriver: [
                            DriverOutcomes(
                                driver: "claude",
                                outcomes: metricsWithStageRuns(
                                    families: 15, runs: 15, priced: 15, unpriced: 0,
                                    meanUsd: 1.00, medianUsd: 0.90, meanTokens: 200_000, medianTokens: 180_000, runsPerFamily: 1.0
                                )
                            ),
                            DriverOutcomes(
                                driver: "codex",
                                outcomes: metricsWithStageRuns(
                                    families: 15, runs: 15, priced: 12, unpriced: 3,
                                    meanUsd: 2.20, medianUsd: 2.10, meanTokens: 420_000, medianTokens: 400_000, runsPerFamily: 1.0
                                )
                            ),
                        ]
                    ),
                    ArmOutcomes(
                        arm: "control",
                        outcomes: metricsWithStageRuns(
                            families: 30, runs: 30, priced: 30, unpriced: 0,
                            meanUsd: 2.00, medianUsd: 1.85, meanTokens: 400_000, medianTokens: 370_000, runsPerFamily: 1.25
                        ),
                        byDriver: [
                            DriverOutcomes(
                                driver: "claude",
                                outcomes: metricsWithStageRuns(
                                    families: 15, runs: 15, priced: 15, unpriced: 0,
                                    meanUsd: 2.20, medianUsd: 2.00, meanTokens: 450_000, medianTokens: 380_000, runsPerFamily: 1.5
                                )
                            ),
                            DriverOutcomes(
                                driver: "codex",
                                outcomes: metricsWithStageRuns(
                                    families: 15, runs: 15, priced: 15, unpriced: 0,
                                    meanUsd: 1.80, medianUsd: 1.70, meanTokens: 300_000, medianTokens: 300_000, runsPerFamily: 0.9
                                )
                            ),
                        ]
                    ),
                ],
                comparable: true,
                minComparableFamilies: 15,
                deltas: ExperimentOutcomeDeltas(
                    affectedStageRuns: AffectedStageRunDeltas(
                        meanTokensPerRun: -100_000,
                        medianTokensPerRun: -90_000,
                        runsPerQualifyingFamily: -0.25,
                        meanEstimatedUsdPerRun: -0.40,
                        medianEstimatedUsdPerRun: -0.35
                    ),
                    estimatedUsdPerMergedFamily: -0.50
                ),
                byDriver: [
                    DriverComparison(
                        driver: "claude",
                        comparable: true,
                        deltas: ExperimentOutcomeDeltas(
                            affectedStageRuns: AffectedStageRunDeltas(
                                meanTokensPerRun: -250_000,
                                medianTokensPerRun: -200_000,
                                runsPerQualifyingFamily: -0.50,
                                meanEstimatedUsdPerRun: -1.20,
                                medianEstimatedUsdPerRun: -1.10
                            ),
                            estimatedUsdPerMergedFamily: -1.10
                        )
                    ),
                    DriverComparison(
                        driver: "codex",
                        comparable: true,
                        deltas: ExperimentOutcomeDeltas(
                            affectedStageRuns: AffectedStageRunDeltas(
                                meanTokensPerRun: 120_000,
                                medianTokensPerRun: 100_000,
                                runsPerQualifyingFamily: 0.10,
                                meanEstimatedUsdPerRun: nil,
                                medianEstimatedUsdPerRun: nil,
                                estimatedUsdNotComparableReason: codexReason
                            ),
                            estimatedUsdPerMergedFamily: 0.25
                        )
                    ),
                ]
            )
        )

        let snapshot = ExperimentComparisonBuilder.buildExperiment(
            key: "ci_fix_standard_tier",
            usageReport: nil,
            outcomesReport: report,
            estimateUsd: false
        )

        XCTAssertNil(snapshot.affectedStageRunCostNotComparableReason)
        XCTAssertEqual(
            snapshot.affectedStageRunRows.first { $0.id == "stage-runs-mean-usd" }?.delta?.text,
            "-est. $0.40"
        )

        let claude = try XCTUnwrap(snapshot.driverBreakdowns.first { $0.driver == "claude" })
        XCTAssertEqual(claude.affectedStageRunRows.map(\.id), [
            "stage-runs-count",
            "stage-runs-mean-usd",
            "stage-runs-median-usd",
            "stage-runs-mean-tokens",
            "stage-runs-median-tokens",
            "stage-runs-per-qualifying-family",
        ])
        XCTAssertNil(claude.affectedStageRunCostNotComparableReason)
        let claudeMeanUsd = try XCTUnwrap(claude.affectedStageRunRows.first { $0.id == "stage-runs-mean-usd" })
        XCTAssertEqual(claudeMeanUsd.treatment.text, "est. $1.00")
        XCTAssertEqual(claudeMeanUsd.control.text, "est. $2.20")
        XCTAssertEqual(claudeMeanUsd.delta?.text, "-est. $1.20")
        XCTAssertEqual(claudeMeanUsd.displayedDeltaTone, .better)
        XCTAssertEqual(
            claude.affectedStageRunRows.first { $0.id == "stage-runs-median-usd" }?.delta?.text,
            "-est. $1.10"
        )

        let codex = try XCTUnwrap(snapshot.driverBreakdowns.first { $0.driver == "codex" })
        XCTAssertEqual(codex.affectedStageRunCostNotComparableReason, codexReason)
        XCTAssertNil(codex.estimatedUsdNotComparableReason)
        let codexMeanUsd = try XCTUnwrap(codex.affectedStageRunRows.first { $0.id == "stage-runs-mean-usd" })
        XCTAssertEqual(codexMeanUsd.treatment.annotation, "3 unpriced runs")
        XCTAssertEqual(codexMeanUsd.delta?.isUnknown, true)
        let codexMeanTokens = try XCTUnwrap(codex.affectedStageRunRows.first { $0.id == "stage-runs-mean-tokens" })
        XCTAssertEqual(codexMeanTokens.delta?.text, "+120,000")
        XCTAssertEqual(codexMeanTokens.displayedDeltaTone, .worse)
    }

    func testDriverFilterEmptyCohortPlaceholderOmitsPredicateLabelAndRetitlesPrimaryStage() {
        let key = "ci_fix_standard_tier"
        let treatment = FamilyOutcomeMetrics(
            families: 4,
            enrolledFamilies: 10,
            qualifyingFamilies: 4,
            affectedStageRuns: AffectedStageRunStats(
                stage: "ci_fix_revision",
                runs: 6,
                runsMeasured: 6,
                runsUnmeasured: 0,
                meanTokensPerRun: 300_000,
                medianTokensPerRun: 250_000,
                runsPerQualifyingFamily: 1.5
            )
        )
        let control = FamilyOutcomeMetrics(
            families: 2,
            enrolledFamilies: 8,
            qualifyingFamilies: 2,
            affectedStageRuns: AffectedStageRunStats(
                stage: "ci_fix_revision",
                runs: 3,
                runsMeasured: 3,
                runsUnmeasured: 0,
                meanTokensPerRun: 400_000,
                medianTokensPerRun: 350_000,
                runsPerQualifyingFamily: 1.5
            )
        )
        // Control has no "claude" driver cohort so the builder creates an emptyCohort placeholder.
        let outcomes = ExperimentOutcomes(
            primaryStage: "ci_fix_revision",
            runPredicateLabel: "CI-fix revision with no failing check attached",
            experiment: key,
            arms: [
                ArmOutcomes(
                    arm: "treatment",
                    outcomes: treatment,
                    byDriver: [DriverOutcomes(driver: "claude", outcomes: treatment)]
                ),
                ArmOutcomes(
                    arm: "control",
                    outcomes: control,
                    byDriver: [DriverOutcomes(driver: "codex", outcomes: control)]
                ),
            ]
        )
        let report = ExperimentOutcomesReport(
            masterSwitchOn: true,
            experiments: [
                ExperimentListEntry(
                    key: key,
                    state: "split",
                    primaryStage: "ci_fix_revision",
                    runPredicateLabel: "CI-fix revision with no failing check attached"
                )
            ],
            outcomes: outcomes
        )
        let claude = ExperimentComparisonBuilder.buildExperiment(
            key: key,
            usageReport: nil,
            outcomesReport: report,
            estimateUsd: false,
            driverFilter: "claude"
        )
        XCTAssertEqual(claude.affectedStageRunTitle, "Primary stage per-run figures")
        XCTAssertEqual(
            claude.affectedStageRunSubtitle,
            "Per-run figures for all runs in stage ci_fix_revision across families that reached it (open and merged; includes runs outside the launch predicate)."
        )
        XCTAssertFalse(
            claude.affectedStageRunSubtitle?.contains("CI-fix revision with no failing check attached") ?? false
        )
        XCTAssertEqual(claude.affectedStageRunRows[0].metric, "Primary-stage runs (ci_fix_revision)")
        XCTAssertNil(claude.affectedStageRunRows[0].detail)
        let meanTokens = claude.affectedStageRunRows.first { $0.id == "stage-runs-mean-tokens" }
        XCTAssertEqual(meanTokens?.metric, "Mean tokens per ci_fix_revision run")
        let meanUsd = claude.affectedStageRunRows.first { $0.id == "stage-runs-mean-usd" }
        XCTAssertEqual(meanUsd?.metric, "Mean estimated cost per ci_fix_revision run")
    }

    func testPostCutoffAndMixedUnknownQualificationNotesAvoidFalsePreCutoffClaim() throws {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = try XCTUnwrap(TimeZone(identifier: "America/Chicago"))
        let now = Date(timeIntervalSince1970: 1_797_260_400) // Dec 14, 2026 09:00 CST
        let pending = ExperimentGateProjection(requiredPerArm: 15, unit: "families", observed: 10)
        let postCutoff = ExperimentArmHealth(
            arm: "treatment",
            qualifyingEvents: nil,
            unknownQualificationRuns: 2,
            unknownQualificationRunsBeforeRecording: 0,
            unknownQualificationRunsAfterRecording: 2,
            qualificationRecordedSince: "2026-12-03T17:50:39Z",
            comparisonProjection: pending
        )
        XCTAssertEqual(
            postCutoff.eventSummary(now: now, calendar: calendar),
            "Treatment: unknown qualifying events · rate unknown; 2 runs with unknown qualification (2 runs after Dec 3, 11:50 AM launched without a qualification record)"
        )
        XCTAssertFalse(postCutoff.eventSummary(now: now, calendar: calendar).contains("qualification not recorded before"))
        XCTAssertFalse(postCutoff.eventSummary(now: now, calendar: calendar).contains("2026-12-03"))

        let mixed = ExperimentArmHealth(
            arm: "control",
            qualifyingEvents: 1,
            unknownQualificationRuns: 3,
            unknownQualificationRunsBeforeRecording: 2,
            unknownQualificationRunsAfterRecording: 1,
            qualificationRecordedSince: "2026-12-03T17:50:39Z",
            qualifyingEventsPerDay: 1.0,
            windowDays: 1.0,
            comparisonProjection: pending
        )
        XCTAssertEqual(
            mixed.eventSummary(now: now, calendar: calendar),
            "Control: 1 known qualifying events · 1.00/day over 1.0 days; 3 runs with unknown qualification (count is a lower bound; 2 runs before Dec 3, 11:50 AM (qualification not recorded); 1 run after Dec 3, 11:50 AM launched without a qualification record)"
        )
    }
}
