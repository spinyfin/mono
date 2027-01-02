import XCTest
@testable import Boss

/// Pins every presentation invariant the Token Usage window must honour.
/// The formatter is the only code allowed to turn token fields into text;
/// these tests are the review checklist for "unknown is never zero".
final class TokenUsageFormatterTests: XCTestCase {
    func testActiveTimeDisplaysIndependentCoverageIncludingUnknownAndZero() {
        XCTAssertEqual(TokenUsageFormatter.activeTime(ms: 11_520_000, measuredRuns: 41, totalRuns: 50), "3h 12m (41/50 runs)")
        XCTAssertEqual(TokenUsageFormatter.activeTime(ms: nil, measuredRuns: 0, totalRuns: 50), "— (0/50 runs)")
        XCTAssertEqual(TokenUsageFormatter.activeTime(ms: 0, measuredRuns: 1, totalRuns: 1), "0s (1/1 runs)")
        XCTAssertEqual(TokenUsageFormatter.activeTime(ms: nil, measuredRuns: 0, totalRuns: 1), "— (0/1 runs)")
        XCTAssertEqual(TokenUsageFormatter.activeTime(ms: 1000, measuredRuns: nil, totalRuns: 50), "1s (coverage unknown)")
    }

    func testUnmeasuredRunIsEmDashNeverZero() {
        let pre = TokenUsageFormatter.runTotal(
            tokens: nil,
            coverage: .unmeasured,
            caveats: [UsageCaveat(code: "pre_capture", detail: nil)],
            inputConvention: .unknown
        )
        XCTAssertEqual(pre.text, "—")
        XCTAssertEqual(pre.annotation, "not instrumented")
        XCTAssertFalse(pre.display.contains("0"))

        let post = TokenUsageFormatter.runTotal(
            tokens: nil,
            coverage: .unmeasured,
            caveats: [UsageCaveat(code: "usage_unavailable", detail: "No provider token usage observed")],
            inputConvention: .net
        )
        XCTAssertEqual(post.text, "—")
        XCTAssertEqual(post.annotation, "No provider token usage observed")
        XCTAssertFalse(post.display.contains("0"))
    }

    func testMeasuredZeroIsTheOnlyPathToDisplayedZero() {
        let zero = TokenUsageFormatter.runTotal(
            tokens: 0,
            coverage: .zero,
            caveats: [],
            inputConvention: .net
        )
        XCTAssertEqual(zero.text, "0")
        XCTAssertNil(zero.annotation)
        XCTAssertTrue(zero.isZero)
    }

    func testPartialRunTotalIsFloor() {
        let figure = TokenUsageFormatter.runTotal(
            tokens: 2_486,
            coverage: .partial,
            caveats: [UsageCaveat(code: "tokens_partial", detail: "cache_creation")],
            inputConvention: .net
        )
        XCTAssertEqual(figure.text, "2,486")
        XCTAssertEqual(figure.annotation, "floor")
    }

    func testClassUnknownOnAMeasuredRunIsPerCell() {
        let input = TokenUsageFormatter.tokenClass(2_486, coverage: .partial)
        let cacheWrite = TokenUsageFormatter.tokenClass(nil, coverage: .partial)
        let cacheRead = TokenUsageFormatter.tokenClass(24_576, coverage: .partial)
        XCTAssertEqual(input.text, "2,486")
        XCTAssertFalse(input.isUnknown)
        XCTAssertEqual(cacheWrite.text, "—")
        XCTAssertEqual(cacheWrite.annotation, "unknown")
        XCTAssertTrue(cacheWrite.isUnknown)
        XCTAssertEqual(cacheRead.text, "24,576")
        XCTAssertNotEqual(cacheWrite.text, "0")
    }

    func testClassUnknownIsDistinctFromWholeNodeUnmeasured() {
        let unmeasuredCell = TokenUsageFormatter.tokenClass(nil, coverage: .unmeasured)
        let unknownClass = TokenUsageFormatter.tokenClass(nil, coverage: .partial)
        XCTAssertEqual(unmeasuredCell.annotation, "not recorded")
        XCTAssertEqual(unknownClass.annotation, "unknown")
        XCTAssertEqual(unmeasuredCell.text, "—")
        XCTAssertEqual(unknownClass.text, "—")
    }

    func testNodeWithNoMeasuredRunsIsEmDashAndReason() {
        var measurement = CostMeasurement.empty
        measurement.runsTotal = 2
        measurement.runsUnmeasured = 2
        measurement.usageUnavailable = ["No provider token usage observed"]
        let figure = TokenUsageFormatter.measurementTotal(measurement)
        XCTAssertEqual(figure.text, "—")
        XCTAssertEqual(figure.annotation, "No provider token usage observed")
        XCTAssertFalse(figure.display.contains("0"))
    }

    func testPartialCoverageMeasurementIsFloor() {
        var measurement = CostMeasurement.empty
        measurement.runsMeasured = 2
        measurement.runsTotal = 2
        measurement.tokensPartial = true
        measurement.totalTokens = 27_000
        measurement.cacheCreationTokens = nil
        measurement.inputTokens = 2_486
        let total = TokenUsageFormatter.measurementTotal(measurement)
        XCTAssertEqual(total.text, "27,000")
        XCTAssertEqual(total.annotation, "floor")
        let cache = TokenUsageFormatter.measurementClass(nil, measurement: measurement)
        XCTAssertEqual(cache.text, "—")
        XCTAssertEqual(cache.annotation, "unknown")
        let input = TokenUsageFormatter.measurementClass(2_486, measurement: measurement)
        XCTAssertEqual(input.text, "2,486")
    }

    func testUsdEstimateNeverZeroOnUnpriceableAndNamesSubscriptionShare() {
        let priced = TokenUsageFormatter.usd(estimated: 1.23, partial: false, subscriptionEstimated: nil)
        XCTAssertEqual(priced?.text, "est. $1.23")

        let partial = TokenUsageFormatter.usd(estimated: 4.0, partial: true, subscriptionEstimated: nil)
        XCTAssertEqual(partial?.text, "≥ est. $4.00 (some usage not priced)")
        XCTAssertEqual(
            TokenUsageFormatter.usd(estimated: 4.0, partial: true, unpricedShare: 0.0399)?.text,
            "≥ est. $4.00 (excl. 3.9% of tokens)"
        )

        let tiny = TokenUsageFormatter.usd(estimated: 0.001, partial: false, subscriptionEstimated: nil)
        XCTAssertEqual(tiny?.text, "est. <$0.01")

        let grok = TokenUsageFormatter.usd(
            estimated: 2.40,
            partial: false,
            subscriptionEstimated: 2.40
        )
        XCTAssertEqual(
            grok?.text,
            "est. $2.40 (of which $2.40 API-equivalent for subscription drivers)"
        )
        XCTAssertFalse(grok!.display.contains("$0.00"))

        let agy3p = TokenUsageFormatter.usd(
            estimated: 1.20,
            partial: false,
            subscriptionEstimated: 1.20
        )
        XCTAssertEqual(
            agy3p?.text,
            "est. $1.20 (of which $1.20 API-equivalent for subscription drivers)"
        )
        XCTAssertFalse(agy3p!.display.contains("$0.00"))

        let hidden = TokenUsageFormatter.usd(
            estimated: nil,
            partial: true,
            subscriptionEstimated: nil
        )
        XCTAssertEqual(hidden?.display, "— not priced")

        let kiro = TokenUsageFormatter.usd(
            estimated: nil,
            partial: false,
            unpriceableCause: "credit_billed_unpriced"
        )
        XCTAssertEqual(kiro?.text, "—")
        XCTAssertEqual(kiro?.annotation, "unpriced (billed in credits)")
        XCTAssertFalse(kiro!.display.contains("$"))
        XCTAssertFalse(kiro!.display.contains("0"))

        let grokFromCauses = TokenUsageFormatter.usd(
            estimated: nil,
            partial: false,
            unpriceableCause: "subscription_unpriced",
            unpricedCauses: [UnpricedCauseCount(cause: "subscription_unpriced", runs: 2)]
        )
        XCTAssertEqual(grokFromCauses?.display, "— unpriced (subscription)")

        let mixedCauses = TokenUsageFormatter.usd(
            estimated: nil,
            partial: false,
            unpriceableCause: nil,
            unpricedCauses: [
                UnpricedCauseCount(cause: "subscription_unpriced", runs: 2),
                UnpricedCauseCount(cause: "credit_billed_unpriced", runs: 1),
            ]
        )
        XCTAssertEqual(
            mixedCauses?.annotation,
            "unpriced (subscription ×2, billed in credits ×1)"
        )

        let pricedWithCreditExcluded = TokenUsageFormatter.usd(
            estimated: 1.23,
            partial: false,
            unpriceableCause: nil,
            unpricedCauses: [UnpricedCauseCount(cause: "credit_billed_unpriced", runs: 1)]
        )
        XCTAssertEqual(
            pricedWithCreditExcluded?.display,
            "est. $1.23 (excl. 1 credit-billed run)"
        )

        let pricedClaudePlusGrok = TokenUsageFormatter.usd(
            estimated: 1.25,
            partial: false,
            unpriceableCause: nil,
            unpricedCauses: [UnpricedCauseCount(cause: "subscription_unpriced", runs: 2)]
        )
        XCTAssertEqual(pricedClaudePlusGrok?.display, "est. $1.25")

        let pricedWithSubscriptionAndCredit = TokenUsageFormatter.usd(
            estimated: 1.23,
            partial: false,
            unpriceableCause: nil,
            unpricedCauses: [
                UnpricedCauseCount(cause: "subscription_unpriced", runs: 2),
                UnpricedCauseCount(cause: "credit_billed_unpriced", runs: 1),
            ]
        )
        XCTAssertEqual(
            pricedWithSubscriptionAndCredit?.display,
            "est. $1.23 (excl. 1 credit-billed run)"
        )

        let partialWithCreditExcluded = TokenUsageFormatter.usd(
            estimated: 4.0,
            partial: true,
            unpriceableCause: nil,
            unpricedCauses: [UnpricedCauseCount(cause: "credit_billed_unpriced", runs: 2)]
        )
        XCTAssertEqual(
            partialWithCreditExcluded?.display,
            "≥ est. $4.00 (some usage not priced, excl. 2 credit-billed runs)"
        )
    }

    func testCreditAmountPreservesSmallValuesZeroAndUnknownPortions() {
        XCTAssertEqual(TokenUsageFormatter.creditAmount(0), "0")
        XCTAssertEqual(TokenUsageFormatter.creditAmount(0.0891193294527363), "0.089119")
        XCTAssertEqual(TokenUsageFormatter.creditAmount(0.0058450264013267), "0.005845")
        XCTAssertEqual(TokenUsageFormatter.creditAmount(1.5), "1.5")

        let partial = ProviderCreditTotals(
            unit: "kiro_credit",
            runsWithCredits: 2,
            main: 0.089119,
            runsWithMain: 1,
            auxiliary: 0.018345,
            runsWithAuxiliary: 2
        )
        let line = TokenUsageFormatter.creditTotalsLine(partial)
        XCTAssertTrue(line.contains("kiro_credit (2 runs)"), line)
        XCTAssertTrue(line.contains("main=0.089119 (partial 1/2 runs)"), line)
        XCTAssertTrue(line.contains("auxiliary=0.018345"), line)
        XCTAssertTrue(line.contains("delegated=unknown"), line)
    }

    func testCreditCellsNeverMixWithTokensOrInventZero() {
        let credits = RunProviderCredits(
            unit: "kiro_credit",
            main: 0.0891193294527363,
            auxiliary: 0.0058450264013267,
            delegated: nil,
            basis: "session_cumulative"
        )
        XCTAssertEqual(
            TokenUsageFormatter.runCreditsCell(credits, creditBilled: true),
            "0.089119 kiro_credit (aux 0.005845, session_cumulative)"
        )
        XCTAssertEqual(TokenUsageFormatter.runCreditsCell(nil, creditBilled: true), "unknown")
        XCTAssertEqual(TokenUsageFormatter.runCreditsCell(nil, creditBilled: false), "—")

        var creditOnly = CostMeasurement.empty
        creditOnly.runsTotal = 1
        creditOnly.runsExcludedCreditBilled = 1
        creditOnly.providerCredits = [
            ProviderCreditTotals(unit: "kiro_credit", runsWithCredits: 1, main: 0.089119, runsWithMain: 1),
        ]
        XCTAssertEqual(TokenUsageFormatter.measurementTotal(creditOnly).display, "— (credit-billed)")
        XCTAssertFalse(TokenUsageFormatter.measurementTotal(creditOnly).display.contains("0"))
        XCTAssertEqual(TokenUsageFormatter.measurementCreditsCell(creditOnly), "0.089119 kiro_credit")
        XCTAssertEqual(TokenUsageFormatter.coverageBadge(measurement: creditOnly), "credit-billed")

        let runTotal = TokenUsageFormatter.runTotal(
            tokens: nil,
            coverage: .unmeasured,
            caveats: [],
            inputConvention: .unknown,
            creditBilled: true
        )
        XCTAssertEqual(runTotal.display, "— (credit-billed)")
        XCTAssertFalse(runTotal.display.contains("0"))

        var mixedClaudeKiro = CostMeasurement.empty
        mixedClaudeKiro.runsTotal = 2
        mixedClaudeKiro.runsMeasured = 1
        mixedClaudeKiro.runsUnmeasured = 0
        mixedClaudeKiro.runsExcludedCreditBilled = 1
        mixedClaudeKiro.totalTokens = 4_200
        let mixedTotal = TokenUsageFormatter.measurementTotal(mixedClaudeKiro)
        XCTAssertEqual(mixedTotal.text, "4,200")
        XCTAssertNil(mixedTotal.annotation, "credit-billed exclusion must not mark complete token totals a floor")
        XCTAssertEqual(TokenUsageFormatter.coverageBadge(measurement: mixedClaudeKiro), "complete")
    }

    func testCoverageSummaryAppendsCreditBilledCount() {
        let coverage = UsageCoverage(
            runsComplete: 5, runsPartial: 0, runsTotal: 5,
            runsUnmeasured: 0, runsZero: 0, byCaveat: [], notes: [],
            runsPriceable: nil, runsExcludedCreditBilled: 2
        )
        XCTAssertEqual(
            TokenUsageFormatter.coverageSummary(coverage),
            "5 runs · 5 complete · 0 partial · 0 unmeasured · 2 credit-billed"
        )
    }

    func testGrossMarkerOnTotal() {
        let figure = TokenUsageFormatter.runTotal(
            tokens: 95_000,
            coverage: .measured,
            caveats: [UsageCaveat(code: "gross_input", detail: nil)],
            inputConvention: .gross
        )
        XCTAssertEqual(figure.annotation, "gross")
    }

    func testCaptureBoundaryLabelsEveryFigureAFloor() {
        var measurement = CostMeasurement.empty
        measurement.runsMeasured = 1
        measurement.runsTotal = 1
        measurement.totalTokens = 1_200
        measurement.inputTokens = 900
        let total = TokenUsageFormatter.measurementTotal(measurement, spansCaptureBoundary: true)
        XCTAssertEqual(total.text, "1,200")
        XCTAssertEqual(total.annotation, "floor")

        let aggClass = TokenUsageFormatter.measurementClass(900, measurement: measurement, spansCaptureBoundary: true)
        XCTAssertEqual(aggClass.text, "900")
        XCTAssertEqual(aggClass.annotation, "floor")

        let aggUnknownClass = TokenUsageFormatter.measurementClass(nil, measurement: measurement, spansCaptureBoundary: true)
        XCTAssertTrue(aggUnknownClass.isUnknown)
        XCTAssertEqual(aggUnknownClass.annotation, "unknown")

        var unmeasuredMeasurement = CostMeasurement.empty
        unmeasuredMeasurement.runsTotal = 1
        unmeasuredMeasurement.runsUnmeasured = 1
        let unmeasuredTotal = TokenUsageFormatter.measurementTotal(
            unmeasuredMeasurement,
            spansCaptureBoundary: true,
            dominantCaveat: "pre_capture"
        )
        XCTAssertTrue(unmeasuredTotal.isUnknown)
        XCTAssertEqual(unmeasuredTotal.annotation, "not instrumented")

        let runMeasured = TokenUsageFormatter.runTotal(
            tokens: 4_500,
            coverage: .measured,
            caveats: [],
            inputConvention: .net,
            spansCaptureBoundary: true
        )
        XCTAssertEqual(runMeasured.text, "4,500")
        XCTAssertEqual(runMeasured.annotation, "floor")

        let runGross = TokenUsageFormatter.runTotal(
            tokens: 4_500,
            coverage: .measured,
            caveats: [],
            inputConvention: .gross,
            spansCaptureBoundary: true
        )
        XCTAssertEqual(runGross.annotation, "floor gross")

        let runZero = TokenUsageFormatter.runTotal(
            tokens: 0,
            coverage: .zero,
            caveats: [],
            inputConvention: .net,
            spansCaptureBoundary: true
        )
        XCTAssertEqual(runZero.text, "0")
        XCTAssertTrue(runZero.isZero)
        XCTAssertEqual(runZero.annotation, "floor")

        let runUnmeasured = TokenUsageFormatter.runTotal(
            tokens: nil,
            coverage: .unmeasured,
            caveats: [UsageCaveat(code: "pre_capture", detail: nil)],
            inputConvention: .unknown,
            spansCaptureBoundary: true
        )
        XCTAssertTrue(runUnmeasured.isUnknown)
        XCTAssertEqual(runUnmeasured.annotation, "not instrumented")

        let classMeasured = TokenUsageFormatter.tokenClass(320, coverage: .measured, spansCaptureBoundary: true)
        XCTAssertEqual(classMeasured.text, "320")
        XCTAssertEqual(classMeasured.annotation, "floor")

        let classZero = TokenUsageFormatter.tokenClass(0, coverage: .zero, spansCaptureBoundary: true)
        XCTAssertEqual(classZero.text, "0")
        XCTAssertTrue(classZero.isZero)
        XCTAssertEqual(classZero.annotation, "floor")

        let classUnknown = TokenUsageFormatter.tokenClass(nil, coverage: .partial, spansCaptureBoundary: true)
        XCTAssertTrue(classUnknown.isUnknown)
        XCTAssertEqual(classUnknown.annotation, "unknown")

        let classUnmeasured = TokenUsageFormatter.tokenClass(nil, coverage: .unmeasured, spansCaptureBoundary: true)
        XCTAssertTrue(classUnmeasured.isUnknown)
        XCTAssertEqual(classUnmeasured.annotation, "not recorded")
    }

    func testMeasurementTotalWithUnmeasuredRunsIsFloor() {
        var measurement = CostMeasurement.empty
        measurement.runsMeasured = 2
        measurement.runsTotal = 3
        measurement.runsUnmeasured = 1
        measurement.tokensPartial = false
        measurement.totalTokens = 18_400
        let figure = TokenUsageFormatter.measurementTotal(measurement, spansCaptureBoundary: false)
        XCTAssertEqual(figure.text, "18,400")
        XCTAssertEqual(figure.annotation, "floor")
    }

    func testMeasurementTotalContainsGrossAddsGrossMarker() {
        var measurement = CostMeasurement.empty
        measurement.runsMeasured = 2
        measurement.runsTotal = 2
        measurement.totalTokens = 95_000
        let figure = TokenUsageFormatter.measurementTotal(measurement, containsGross: true)
        XCTAssertEqual(figure.annotation, "gross")
    }

    func testNoMeasuredAggregateUsesDominantCaveat() {
        var preCapture = CostMeasurement.empty
        preCapture.runsTotal = 2
        preCapture.runsUnmeasured = 2
        let total = TokenUsageFormatter.measurementTotal(preCapture, dominantCaveat: "pre_capture")
        XCTAssertEqual(total.text, "—")
        XCTAssertEqual(total.annotation, "not instrumented")
        let cell = TokenUsageFormatter.measurementClass(nil, measurement: preCapture, dominantCaveat: "pre_capture")
        XCTAssertEqual(cell.text, "—")
        XCTAssertEqual(cell.annotation, "not instrumented")

        var unavailable = CostMeasurement.empty
        unavailable.runsTotal = 1
        unavailable.runsUnmeasured = 1
        unavailable.usageUnavailable = ["No provider token usage observed"]
        let unavailableTotal = TokenUsageFormatter.measurementTotal(unavailable, dominantCaveat: "usage_unavailable")
        XCTAssertEqual(unavailableTotal.annotation, "No provider token usage observed")
    }

    func testLocalDateAndTimestampStringsUseFriendlyDateAndOmitCurrentYear() {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = TimeZone(identifier: "America/Chicago")!
        let now = Date(timeIntervalSince1970: 1_797_260_400) // Dec 14, 2026 09:00 CST

        let sameYear = TokenUsageFormatter.localDateString(epochS: 1_785_144_180, now: now, calendar: calendar)
        XCTAssertEqual(sameYear, "Jul 27")
        XCTAssertFalse(sameYear.contains("2026"))
        XCTAssertFalse(sameYear.contains("UTC"))

        let nextYear = TokenUsageFormatter.localDateString(epochS: 1_800_000_000, now: now, calendar: calendar)
        XCTAssertEqual(nextYear, "Jan 15, 2027")
        XCTAssertFalse(nextYear.contains("UTC"))

        let ts = TokenUsageFormatter.localTimestampString(epochS: 1_785_144_180, now: now, calendar: calendar)
        XCTAssertFalse(ts.contains("UTC"))
        XCTAssertFalse(ts.contains("2026-"))
    }

    func testUsageUnavailableCaveatIsTheReasonNotAGrokSpecificMessage() {
        let caveat = UsageCaveat(
            code: "usage_unavailable",
            detail: "No provider token usage observed"
        )
        XCTAssertEqual(
            TokenUsageFormatter.caveatLabel(code: caveat.code, detail: caveat.detail),
            "No provider token usage observed"
        )
        XCTAssertEqual(TokenUsageFormatter.caveatSentence(caveat), "No provider token usage observed")
        XCTAssertFalse(TokenUsageFormatter.caveatSentence(caveat).localizedCaseInsensitiveContains("grok"))
    }

    func testUnknownCaveatCodeIsShownVerbatim() {
        XCTAssertEqual(
            TokenUsageFormatter.caveatLabel(code: "capture_skipped", detail: "containment"),
            "capture_skipped: containment"
        )
        XCTAssertEqual(
            TokenUsageFormatter.caveatSentence(UsageCaveat(code: "capture_skipped", detail: nil)),
            "capture_skipped"
        )
    }

    func testCaptureSceneParsesFromFlag() {
        XCTAssertEqual(
            TokenUsageCapture.parseScene(from: ["Boss", "--capture-token-usage-scene", "grouped"]),
            .grouped
        )
        XCTAssertEqual(
            TokenUsageCapture.parseScene(from: ["Boss", "--capture-token-usage-scene=inspector"]),
            .inspector
        )
        XCTAssertEqual(
            TokenUsageCapture.parseScene(from: ["Boss", "--capture-token-usage-scene=capture-boundary"]),
            .captureBoundary
        )
        XCTAssertEqual(
            TokenUsageCapture.parseScene(from: ["Boss", "--capture-token-usage-scene=end-reason"]),
            .endReason
        )
        XCTAssertEqual(
            TokenUsageCapture.parseScene(from: ["Boss", "--capture-token-usage-scene=by-arm"]),
            .byArm
        )
        XCTAssertEqual(
            TokenUsageCapture.parseScene(from: ["Boss", "--capture-token-usage-scene=arm-then-stage"]),
            .armThenStage
        )
        XCTAssertEqual(
            TokenUsageCapture.parseScene(from: ["Boss", "--capture-token-usage-scene=no-experiments"]),
            .noExperiments
        )
        XCTAssertNil(TokenUsageCapture.parseScene(from: ["Boss", "--capture-token-usage"]))
        XCTAssertEqual(
            TokenUsageCapture.parseScene(from: ["Boss", "--capture-token-usage-scene=over-time-agy-3p"]),
            .overTimeAgy3p
        )
    }

    func testOverlappingExecutionCaveatHasReadableSentenceLabelTooltipAndFooter() {
        let withDetail = UsageCaveat(code: "overlapping_execution", detail: "exec_seed_l2")
        let sentence = TokenUsageFormatter.caveatSentence(withDetail)
        XCTAssertEqual(
            sentence,
            "This implementation execution overlapped another live implementation execution on the same work item (exec_seed_l2)."
        )
        XCTAssertFalse(sentence.contains("overlapping_execution:"))
        XCTAssertEqual(
            TokenUsageFormatter.caveatLabel(code: withDetail.code, detail: withDetail.detail),
            "overlapped exec_seed_l2"
        )

        let withoutDetail = UsageCaveat(code: "overlapping_execution", detail: nil)
        XCTAssertEqual(
            TokenUsageFormatter.caveatSentence(withoutDetail),
            "This implementation execution overlapped another live implementation execution on the same work item."
        )
        XCTAssertEqual(
            TokenUsageFormatter.caveatLabel(code: withoutDetail.code, detail: nil),
            "overlapping execution"
        )

        let tooltip = TokenUsageFormatter.caveatColumnTooltip(for: [
            withDetail,
            UsageCaveat(code: "overlapping_execution", detail: nil),
            UsageCaveat(code: "subagents_excluded", detail: nil),
        ])
        XCTAssertEqual(
            tooltip,
            "\(sentence)\nClaude subagent tokens are not included in this figure."
        )

        let noOverlap = UsageCoverage(
            runsComplete: 2, runsPartial: 0, runsTotal: 2,
            runsUnmeasured: 0, runsZero: 0, byCaveat: [], notes: [], runsPriceable: nil
        )
        XCTAssertNil(TokenUsageFormatter.overlappingExecutionFooterSentence(for: noOverlap))

        let singleOverlap = UsageCoverage(
            runsComplete: 2, runsPartial: 0, runsTotal: 2,
            runsUnmeasured: 0, runsZero: 0,
            byCaveat: [UsageCaveatCount(code: "overlapping_execution", runs: 1)],
            notes: [], runsPriceable: nil
        )
        XCTAssertEqual(
            TokenUsageFormatter.overlappingExecutionFooterSentence(for: singleOverlap),
            "1 run belonged to an implementation execution whose active interval overlapped another live implementation execution on the same work item."
        )

        let multipleOverlaps = UsageCoverage(
            runsComplete: 2, runsPartial: 0, runsTotal: 2,
            runsUnmeasured: 0, runsZero: 0,
            byCaveat: [UsageCaveatCount(code: "overlapping_execution", runs: 3)],
            notes: [], runsPriceable: nil
        )
        XCTAssertEqual(
            TokenUsageFormatter.overlappingExecutionFooterSentence(for: multipleOverlaps),
            "3 runs belonged to implementation executions whose active intervals overlapped another live implementation execution on the same work item."
        )
    }

    func testEndReasonDimensionPickerLabelAndRawValue() {
        XCTAssertEqual(UsageDimension.endReason.rawValue, "end_reason")
        XCTAssertEqual(UsageDimension.endReason.pickerLabel, "End reason")
        XCTAssertTrue(UsageDimension.allCases.contains(.endReason))
    }

    func testCallStatFiguresUseEngineFieldsAndNeverInventZero() {
        XCTAssertEqual(TokenUsageFormatter.recordedCount(nil).text, "—")
        XCTAssertEqual(TokenUsageFormatter.recordedCount(nil).annotation, "not recorded")
        XCTAssertEqual(TokenUsageFormatter.recordedCount(0).text, "0")
        XCTAssertEqual(TokenUsageFormatter.recordedCount(12_000).text, "12,000")

        XCTAssertEqual(TokenUsageFormatter.roundsPerRun(.empty).text, "—")
        XCTAssertEqual(TokenUsageFormatter.roundsPerRun(.empty).annotation, "not recorded")
        let rounds = CallStats(runsWithRounds: 3, rounds: 9, roundsPerRun: 3.0)
        XCTAssertEqual(TokenUsageFormatter.roundsPerRun(rounds).text, "3.0/run")
        XCTAssertEqual(TokenUsageFormatter.roundsPerRun(rounds).annotation, "3 runs")

        XCTAssertEqual(TokenUsageFormatter.tokensPerRound(.empty).text, "—")
        XCTAssertEqual(TokenUsageFormatter.tokensPerRound(.empty).annotation, "not recorded")
        XCTAssertTrue(TokenUsageFormatter.tokensPerRound(.empty).isUnknown)
        let tpr = CallStats(runsWithRounds: 2, rounds: 10, tokensPerRound: 2_345.6)
        XCTAssertEqual(TokenUsageFormatter.tokensPerRound(tpr).text, "2,346")
        XCTAssertNil(TokenUsageFormatter.tokensPerRound(tpr).annotation)

        XCTAssertEqual(TokenUsageFormatter.medianFirstCallContext(.empty).text, "—")
        XCTAssertEqual(TokenUsageFormatter.medianFirstCallContext(.empty).annotation, "not recorded")
        XCTAssertTrue(TokenUsageFormatter.medianFirstCallContext(.empty).isUnknown)
        let firstCtx = CallStats(runsWithFirstCallContext: 1, medianFirstCallContext: 18_920.4)
        XCTAssertEqual(TokenUsageFormatter.medianFirstCallContext(firstCtx).text, "med 18,920")
        XCTAssertEqual(TokenUsageFormatter.medianFirstCallContext(firstCtx).annotation, "1 run")

        XCTAssertEqual(TokenUsageFormatter.medianPeakContext(.empty).text, "—")
        XCTAssertEqual(TokenUsageFormatter.medianPeakContext(.empty).annotation, "not recorded")
        XCTAssertTrue(TokenUsageFormatter.medianPeakContext(.empty).isUnknown)
        let medPeak = CallStats(runsWithPeakContext: 4, medianPeakContext: 64_500.5)
        XCTAssertEqual(TokenUsageFormatter.medianPeakContext(medPeak).text, "med 64,501")
        XCTAssertEqual(TokenUsageFormatter.medianPeakContext(medPeak).annotation, "4 runs")

        XCTAssertEqual(TokenUsageFormatter.maxPeakContext(.empty).text, "—")
        let peak = CallStats(runsWithPeakContext: 2, maxPeakContext: 19_400)
        XCTAssertEqual(TokenUsageFormatter.maxPeakContext(peak).text, "max 19,400")
        XCTAssertEqual(TokenUsageFormatter.maxPeakContext(peak).annotation, "2 runs")

        XCTAssertEqual(TokenUsageFormatter.compactedRuns(.empty).text, "—")
        let noneCompacted = CallStats(runsWithCompactionsRecorded: 4, runsCompacted: 0)
        XCTAssertEqual(TokenUsageFormatter.compactedRuns(noneCompacted).text, "0/4")
        let someCompacted = CallStats(runsWithCompactionsRecorded: 4, runsCompacted: 1)
        XCTAssertEqual(TokenUsageFormatter.compactedRuns(someCompacted).text, "1/4")

        XCTAssertNil(TokenUsageFormatter.overallCallsSummary(.empty))
        let summary = TokenUsageFormatter.overallCallsSummary(CallStats(
            runsWithRounds: 2,
            rounds: 10,
            roundsPerRun: 5.0,
            tokensPerRound: 1_250.0,
            runsWithFirstCallContext: 2,
            medianFirstCallContext: 12_000.0,
            runsWithPeakContext: 2,
            medianPeakContext: 40_000.0,
            maxPeakContext: 60_000,
            runsWithCompactionsRecorded: 2,
            runsCompacted: 1
        ))
        XCTAssertEqual(
            summary,
            "Rounds: 5.0/run 2 runs · Tok/round: 1,250 · First ctx: med 12,000 2 runs · Med peak: med 40,000 2 runs · Peak ctx: max 60,000 2 runs · Compact: 1/2"
        )
    }

    func testExperimentArmsLabelDoesNotRewriteTheRecordedSet() {
        XCTAssertEqual(TokenUsageFormatter.experimentArms(nil), "not recorded")
        XCTAssertEqual(TokenUsageFormatter.experimentArms("{}"), "none running")
        XCTAssertEqual(
            TokenUsageFormatter.experimentArms("{\"batched_search\":\"treatment\",\"worker_autocompact\":\"control\"}"),
            "{\"batched_search\":\"treatment\",\"worker_autocompact\":\"control\"}"
        )
    }

    func testNewDimensionPickerLabels() {
        XCTAssertEqual(UsageDimension.experimentArm.pickerLabel, "Experiment arm")
        XCTAssertEqual(UsageDimension.pipelineStage.pickerLabel, "Pipeline stage")
        XCTAssertEqual(UsageDimension.experimentArm.rawValue, "experiment_arm")
        XCTAssertEqual(UsageDimension.pipelineStage.rawValue, "pipeline_stage")
    }

    func testFiveDriverLabelsIncludeAntigravityClaudeGptShare() {
        XCTAssertEqual(TokenUsageFormatter.driverLabel("claude"), "Claude")
        XCTAssertEqual(TokenUsageFormatter.driverLabel("codex"), "Codex")
        XCTAssertEqual(TokenUsageFormatter.driverLabel("grok"), "Grok")
        XCTAssertEqual(TokenUsageFormatter.driverLabel("agy"), "Antigravity")
        XCTAssertEqual(TokenUsageFormatter.driverLabel("kiro"), "Kiro")
        XCTAssertEqual(TokenUsageFormatter.driverLabel("agy-3p"), "Antigravity (Claude)")
        XCTAssertEqual(TokenUsageFormatter.driverLabel(nil), "not recorded")
        XCTAssertEqual(
            TokenUsageFormatter.driverLabel("agy-3p", source: .resolved),
            "Antigravity (Claude) (current routing)"
        )
        XCTAssertEqual(
            TokenUsageFormatter.driverGroupLabel(value: "agy-3p", engineLabel: "agy-3p"),
            "Antigravity (Claude)"
        )
        XCTAssertEqual(
            TokenUsageFormatter.driverGroupLabel(value: "agy-3p", engineLabel: nil),
            "Antigravity (Claude)"
        )
        XCTAssertEqual(
            TokenUsageFormatter.driverGroupLabel(value: "(none)", engineLabel: nil),
            "not recorded"
        )
    }

    func testDurationIsUnitConversionOnly() {
        XCTAssertEqual(TokenUsageFormatter.duration(ms: nil), "—")
        XCTAssertEqual(TokenUsageFormatter.duration(ms: 0), "0s")
        XCTAssertEqual(TokenUsageFormatter.duration(ms: 1_260_000), "21m")
        XCTAssertEqual(TokenUsageFormatter.duration(ms: 3_600_000), "1h")
    }

    func testCoverageBadgeFromMeasurementUsesEngineCounts() {
        var complete = CostMeasurement.empty
        complete.runsMeasured = 4
        complete.runsTotal = 4
        XCTAssertEqual(TokenUsageFormatter.coverageBadge(measurement: complete), "complete")

        var partial = CostMeasurement.empty
        partial.runsMeasured = 2
        partial.runsTotal = 3
        partial.runsUnmeasured = 1
        partial.tokensPartial = true
        XCTAssertEqual(TokenUsageFormatter.coverageBadge(measurement: partial), "partial 2/3")

        var none = CostMeasurement.empty
        none.runsTotal = 2
        none.runsUnmeasured = 2
        XCTAssertEqual(
            TokenUsageFormatter.coverageBadge(measurement: none, reason: "not recorded"),
            "none (not recorded)"
        )
    }

    func testCoverageBadgeCompletePartialNone() {
        XCTAssertEqual(
            TokenUsageFormatter.coverageBadge(complete: 4, partial: 0, zero: 0, unmeasured: 0, total: 4),
            "complete"
        )
        XCTAssertEqual(
            TokenUsageFormatter.coverageBadge(complete: 1, partial: 0, zero: 1, unmeasured: 0, total: 2),
            "complete"
        )
        XCTAssertEqual(
            TokenUsageFormatter.coverageBadge(complete: 2, partial: 1, zero: 0, unmeasured: 1, total: 4),
            "partial 3/4"
        )
        XCTAssertEqual(
            TokenUsageFormatter.coverageBadge(
                complete: 0, partial: 0, zero: 0, unmeasured: 2, total: 2, reason: "not recorded"
            ),
            "none (not recorded)"
        )
    }

    func testNoMeasuredReasonReturnsNoRunsWhenTotalIsZeroBeforeCaveat() {
        let empty = CostMeasurement.empty
        XCTAssertEqual(
            TokenUsageFormatter.noMeasuredReason(empty, dominantCaveat: "subagents_excluded"),
            "no runs"
        )
        XCTAssertEqual(
            TokenUsageFormatter.measurementTotal(empty, dominantCaveat: "subagents_excluded").display,
            "— no runs"
        )
    }

    func testCoverageSummaryPreservesDistinctCountsAndPriceableTriple() {
        let mixed = UsageCoverage(
            runsComplete: 5,
            runsPartial: 2,
            runsTotal: 9,
            runsUnmeasured: 1,
            runsZero: 1,
            byCaveat: [],
            notes: [],
            runsPriceable: 4
        )
        XCTAssertEqual(
            TokenUsageFormatter.coverageSummary(mixed),
            "9 runs · 5 complete · 2 partial · 1 unmeasured · 1 zero · 4 priceable"
        )

        let noZeroNoUsd = UsageCoverage(
            runsComplete: 3,
            runsPartial: 1,
            runsTotal: 5,
            runsUnmeasured: 1,
            runsZero: 0,
            byCaveat: [],
            notes: [],
            runsPriceable: nil
        )
        XCTAssertEqual(
            TokenUsageFormatter.coverageSummary(noZeroNoUsd),
            "5 runs · 3 complete · 1 partial · 1 unmeasured"
        )

        let empty = UsageCoverage(
            runsComplete: 0, runsPartial: 0, runsTotal: 0,
            runsUnmeasured: 0, runsZero: 0, byCaveat: [], notes: [], runsPriceable: nil
        )
        XCTAssertEqual(TokenUsageFormatter.coverageSummary(empty), "0 runs")
    }

    func testFooterNotesOmitsCaptureStartedWhenBannerShownAndPreCaptureOverallUsesDominantCaveat() {
        var preCaptureOverall = CostMeasurement.empty
        preCaptureOverall.runsTotal = 2
        preCaptureOverall.runsUnmeasured = 2
        let coverage = UsageCoverage(
            runsComplete: 0,
            runsPartial: 0,
            runsTotal: 2,
            runsUnmeasured: 2,
            runsZero: 0,
            byCaveat: [
                UsageCaveatCount(code: "driver_not_recorded", runs: 2),
                UsageCaveatCount(code: "pre_capture", runs: 2),
            ],
            notes: [
                UsageNote(code: "capture_started", detail: "epoch 1785144180"),
                UsageNote(code: "retention_bounded", detail: "older than 14 days"),
            ],
            runsPriceable: nil
        )
        let report = TokenUsageRowsReport(
            captureStartEpochS: 1_785_144_180,
            coverage: coverage,
            generatedAtEpochS: 1_790_000_000,
            overall: preCaptureOverall,
            runCap: 5_000,
            sinceEpochS: 0,
            spansCaptureBoundary: true,
            truncated: false,
            untilEpochS: 1_785_144_000,
            dimensionValues: [],
            groupBy: [],
            groups: [],
            pricingGaps: [],
            taskless: [],
            tasks: []
        )

        let notes = TokenUsageFormatter.footerNotes(for: report)
        XCTAssertEqual(notes.map(\.code), ["retention_bounded"])

        let dominant = TokenUsageFormatter.dominantCaveatCode(from: report.coverage.byCaveat)
        XCTAssertEqual(dominant, "pre_capture")
        let overall = TokenUsageFormatter.measurementTotal(
            report.overall,
            spansCaptureBoundary: report.spansCaptureBoundary,
            dominantCaveat: dominant
        )
        XCTAssertEqual(overall.display, "— not instrumented")
    }

    func testFooterNotesLeavesTheCappedListingToItsBanner() {
        var report = TokenUsageRowsReport(
            captureStartEpochS: 1_785_144_180,
            coverage: UsageCoverage(
                runsComplete: 0, runsPartial: 0, runsTotal: 6_150,
                runsUnmeasured: 0, runsZero: 0, byCaveat: [],
                notes: [
                    UsageNote(code: "listing_capped", detail: "6150 runs matched"),
                    UsageNote(code: "retention_bounded", detail: "older than 14 days"),
                ],
                runsPriceable: nil
            ),
            generatedAtEpochS: 1_790_000_000,
            overall: .empty,
            runCap: 5_000,
            sinceEpochS: 1_785_200_000,
            spansCaptureBoundary: false,
            truncated: true,
            untilEpochS: 1_790_000_000,
            dimensionValues: [],
            groupBy: [],
            groups: [],
            pricingGaps: [],
            taskless: [],
            tasks: []
        )

        XCTAssertEqual(TokenUsageFormatter.footerNotes(for: report).map(\.code), ["retention_bounded"])

        report.truncated = false
        XCTAssertEqual(
            TokenUsageFormatter.footerNotes(for: report).map(\.code),
            ["listing_capped", "retention_bounded"]
        )
    }

    func testCoordinatorContextFiguresNeverRenderUnknownAsZero() {
        XCTAssertEqual(TokenUsageFormatter.peakContext(173_801), "173,801 tokens")
        XCTAssertEqual(TokenUsageFormatter.peakContext(nil), "Unknown")
        XCTAssertEqual(TokenUsageFormatter.contextCount(0), "0")
        XCTAssertEqual(TokenUsageFormatter.contextCount(nil), "Not recorded")
        XCTAssertEqual(TokenUsageFormatter.coordinatorArms(nil), "Not recorded")
        XCTAssertEqual(TokenUsageFormatter.coordinatorArms("{}"), "No coordinator experiments")
        XCTAssertEqual(
            TokenUsageFormatter.coordinatorArms(#"{"coordinator_size_rotation":"treatment"}"#),
            #"{"coordinator_size_rotation":"treatment"}"#
        )
        let day = CoordinatorDayUsage(
            dayStartEpochS: 1_795_478_400,
            peakContextTokens: nil,
            compactions: 2,
            inboundTurns: 5
        )
        var utc = Calendar(identifier: .gregorian)
        utc.timeZone = .gmt
        let nowSameYear = Date(timeIntervalSince1970: 1_797_260_400) // Dec 14, 2026
        let nowNextYear = Date(timeIntervalSince1970: 1_800_000_000) // Jan 15, 2027
        XCTAssertEqual(
            TokenUsageFormatter.coordinatorDayLine(day, now: nowSameYear, calendar: utc),
            "Nov 24 · peak Unknown · compactions 2 · inbound turns 5"
        )
        XCTAssertEqual(
            TokenUsageFormatter.coordinatorDayLine(day, usageKind: TokenUsageTree.bgCoordinatorKind, now: nowSameYear, calendar: utc),
            "Nov 24 · peak Unknown · compactions 2 · resolved questions 5"
        )
        XCTAssertEqual(
            TokenUsageFormatter.coordinatorDayLine(day, now: nowNextYear, calendar: utc),
            "Nov 24, 2026 · peak Unknown · compactions 2 · inbound turns 5"
        )
        XCTAssertEqual(
            TokenUsageFormatter.inboundTurnsInspectorLabel(usageKind: TokenUsageTree.coordinatorKind),
            "Inbound-message turns"
        )
        XCTAssertEqual(
            TokenUsageFormatter.inboundTurnsInspectorLabel(usageKind: TokenUsageTree.bgCoordinatorKind),
            "Resolved questions"
        )
    }

    func testCreditUsdDerivationDecodesAndFormatsKiroOnlyMixedPartialAndAbsent() throws {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase

        // Field absent decodes cleanly to empty / nil with existing display.
        let absentMeasurement = try decoder.decode(CostMeasurement.self, from: Data("""
        {"runs_measured": 1, "runs_total": 1, "runs_unmeasured": 0, "runs_zero": 0,
         "total_tokens": 1000, "estimated_usd": 1.25}
        """.utf8))
        XCTAssertTrue(absentMeasurement.creditDerivedUsd.isEmpty)
        XCTAssertEqual(TokenUsageFormatter.usd(measurement: absentMeasurement)?.display, "est. $1.25")

        let absentRun = try decoder.decode(RunUsageRow.self, from: Data("""
        {"run_id": "r1", "coverage": "unmeasured", "created_at_epoch_s": 1, "host_id": "h",
         "input_convention": "unknown", "status": "completed", "caveats": [], "models": []}
        """.utf8))
        XCTAssertNil(absentRun.creditDerivedUsd)

        // Wire decoding of credit_derived_usd with snake_case keys.
        let decoded = try decoder.decode(CostMeasurement.self, from: Data("""
        {"runs_measured": 0, "runs_total": 1, "runs_unmeasured": 0, "runs_zero": 0,
         "total_tokens": 0, "runs_excluded_credit_billed": 1, "estimated_usd": 0.16,
         "credit_derived_usd": [{"unit": "kiro_credit", "credits": 4.0, "usd_per_credit": 0.04, "usd": 0.16}]}
        """.utf8))
        XCTAssertEqual(decoded.creditDerivedUsd.count, 1)
        XCTAssertEqual(decoded.creditDerivedUsd[0].label, "≈ $0.16 (4 credits at $0.04/credit)")
        // Kiro-only figure replaces est. $0.16 with the derived label.
        XCTAssertEqual(
            TokenUsageFormatter.usd(measurement: decoded)?.display,
            "≈ $0.16 (4 credits at $0.04/credit)"
        )

        // Sub-cent derived figure uses 4 decimals.
        let tiny = CreditUsdDerivation(unit: "kiro_credit", credits: 0.125, usdPerCredit: 0.04, usd: 0.005)
        XCTAssertEqual(tiny.label, "≈ $0.0050 (0.125 credits at $0.04/credit)")

        // Kiro-only with partial flag keeps the ≥ prefix.
        var kiroPartial = decoded
        kiroPartial.estimatedUsdPartial = true
        XCTAssertEqual(
            TokenUsageFormatter.usd(measurement: kiroPartial)?.display,
            "≥ ≈ $0.16 (4 credits at $0.04/credit) (some usage not priced)"
        )

        // Mixed figure appends (includes derived: ...).
        var mixed = decoded
        mixed.runsMeasured = 1
        mixed.runsTotal = 2
        mixed.totalTokens = 5_000
        mixed.estimatedUsd = 2.16
        XCTAssertEqual(
            TokenUsageFormatter.usd(measurement: mixed)?.display,
            "est. $2.16 (includes derived: ≈ $0.16 (4 credits at $0.04/credit))"
        )

        // Mixed + partial keeps ≥ and excluded token share.
        mixed.estimatedUsdPartial = true
        mixed.unpricedTokens = 250
        XCTAssertEqual(
            TokenUsageFormatter.usd(measurement: mixed)?.display,
            "≥ est. $2.16 (includes derived: ≈ $0.16 (4 credits at $0.04/credit)) (excl. 5.0% of tokens)"
        )
    }
}

extension TokenUsageFormatterTests {
    func testHarnessAndModelVendorDimensionPickerLabels() {
        XCTAssertEqual(UsageDimension.harness.rawValue, "harness")
        XCTAssertEqual(UsageDimension.harness.pickerLabel, "Harness")
        XCTAssertEqual(UsageDimension.modelVendor.rawValue, "model_vendor")
        XCTAssertEqual(UsageDimension.modelVendor.pickerLabel, "Model vendor")
        XCTAssertTrue(UsageDimension.allCases.contains(.harness))
        XCTAssertTrue(UsageDimension.allCases.contains(.modelVendor))
    }

    func testHarnessAndModelVendorGroupLabels() {
        XCTAssertEqual(TokenUsageFormatter.harnessLabel("claude"), "Claude Code")
        XCTAssertEqual(TokenUsageFormatter.harnessLabel("agy"), "Antigravity")
        XCTAssertEqual(TokenUsageFormatter.harnessLabel("opencode"), "OpenCode")
        XCTAssertEqual(TokenUsageFormatter.harnessLabel(nil), "not recorded")
        XCTAssertEqual(
            TokenUsageFormatter.harnessGroupLabel(value: "agy", engineLabel: "agy"),
            "Antigravity"
        )
        XCTAssertEqual(
            TokenUsageFormatter.harnessGroupLabel(value: "agy", engineLabel: "Antigravity"),
            "Antigravity"
        )
        XCTAssertEqual(
            TokenUsageFormatter.harnessGroupLabel(value: "(none)", engineLabel: nil),
            "not recorded"
        )

        XCTAssertEqual(TokenUsageFormatter.modelVendorLabel("anthropic"), "Anthropic")
        XCTAssertEqual(TokenUsageFormatter.modelVendorLabel("openai"), "OpenAI")
        XCTAssertEqual(TokenUsageFormatter.modelVendorLabel("xai"), "xAI")
        XCTAssertEqual(TokenUsageFormatter.modelVendorLabel("other"), "Other")
        XCTAssertEqual(
            TokenUsageFormatter.modelVendorGroupLabel(value: "anthropic", engineLabel: "anthropic"),
            "Anthropic"
        )
        XCTAssertEqual(
            TokenUsageFormatter.modelVendorGroupLabel(value: "(none)", engineLabel: nil),
            "no model recorded"
        )
    }
}
