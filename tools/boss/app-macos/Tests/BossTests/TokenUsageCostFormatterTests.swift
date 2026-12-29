import XCTest
@testable import Boss

/// Pins the Top runs ranking and the work-item cost section: the engine's figures
/// are shown as given, unknown is never zero, and estimates say they are estimates.
final class TokenUsageCostFormatterTests: XCTestCase {
    func testErgoWorkItemShowsThirtyMinuteWritesAndMeteredEstimate() {
        let summary = TokenUsageFormatter.workItemCostSummary(TokenUsageBedrockCapture.taskReport(), estimateUsd: true)
        XCTAssertEqual(summary.classes.first { $0.title == "Cache write (30m)" }?.figure.display, "400,000")
        XCTAssertEqual(summary.usd?.display, "est. $3.10")
        XCTAssertTrue(summary.usdNote?.contains("Metered Bedrock") == true)
        XCTAssertEqual(summary.executions.first?.models, "global.amazon.ergo-1.0")
        XCTAssertEqual(TokenUsageFormatter.cacheWriteTitle(models: ["global.amazon.ergo-1.0", "claude-sonnet-5-5"]), "Cache write")
        XCTAssertEqual(TokenUsageFormatter.cacheWriteTitle(models: []), "Cache write")
        XCTAssertEqual(TokenUsageFormatter.caveatLabel(code: "metered_usage", detail: nil), "metered tokens")
    }

    @MainActor
    func testLegacySubscriptionInspectorKeepsItsOriginalDollarText() {
        var subscription = measurement(usd: 2.4)
        subscription.subscriptionEstimatedUsd = 2.4
        XCTAssertEqual(TokenUsageInspector.usdFigure(subscription)?.display, "est. $2.40")
        subscription.creditDerivedUsd = [CreditUsdDerivation(unit: "kiro_credit", credits: 4, usdPerCredit: 0.04, usd: 0.16)]
        subscription.estimatedUsd = 2.56
        XCTAssertEqual(TokenUsageInspector.usdFigure(subscription)?.display, "est. $2.56 (includes derived: ≈ $0.16 (4 credits at $0.04/credit))")
    }

    @MainActor
    func testCreditDollarColumnOnlyWidensForDerivedRows() {
        let legacy = CostCreditTopRow(
            executionId: "execution", runId: "run", workItemId: "work", shortId: nil,
            kind: "implementation", name: "Credit run", status: "completed", driver: "kiro",
            providerCredits: RunProviderCredits(unit: "kiro_credit", main: nil, auxiliary: nil, delegated: nil, basis: nil)
        )
        let narrow = TokenUsageTopRunsView.creditUsdColumnWidth(rows: [legacy], estimateUsd: true)
        XCTAssertEqual(narrow.min, 90)
        XCTAssertEqual(narrow.ideal, 160)
        var derived = legacy
        derived.creditDerivedUsd = CreditUsdDerivation(unit: "kiro_credit", credits: 4, usdPerCredit: 0.04, usd: 0.16)
        let wide = TokenUsageTopRunsView.creditUsdColumnWidth(rows: [legacy, derived], estimateUsd: true)
        XCTAssertEqual(wide.min, 220)
        XCTAssertEqual(wide.ideal, 280)
        let hidden = TokenUsageTopRunsView.creditUsdColumnWidth(rows: [derived], estimateUsd: false)
        XCTAssertEqual(hidden.min, 1)
        XCTAssertEqual(hidden.ideal, 1)
    }

    // MARK: - Fixtures

    private func topRow(
        runId: String = "run_1",
        total: Int64 = 1_234_567,
        partial: Bool = false,
        shortId: Int64? = 42,
        name: String = "Fix cursor flicker",
        workItemId: String = "task_1",
        driver: String? = "claude",
        caveats: [UsageCaveat] = [],
        convention: InputConvention = .unknown,
        usd: Double? = nil,
        unsplit: Bool = false
    ) -> CostTopRow {
        CostTopRow(
            tokensPartial: partial,
            executionId: "exec_1",
            runId: runId,
            workItemId: workItemId,
            shortId: shortId,
            cacheCreationTokens: partial ? nil : 100,
            cacheReadTokens: 200,
            inputTokens: 300,
            kind: "chore_implementation",
            name: name,
            outputTokens: 400,
            status: "completed",
            totalTokens: total,
            driver: driver,
            caveats: caveats,
            inputConvention: convention,
            estimatedUsd: usd,
            unsplitCacheWrite: unsplit,
            model: "opus"
        )
    }

    private func measurement(
        input: Int64? = 10,
        output: Int64? = 20,
        cacheWrite: Int64? = 30,
        cacheRead: Int64? = 40,
        total: Int64 = 100,
        measured: UInt32 = 2,
        runsTotal: UInt32 = 2,
        unmeasured: UInt32 = 0,
        zero: UInt32 = 0,
        partial: Bool = false,
        usd: Double? = nil,
        usdPartial: Bool = false,
        containsGross: Bool = false
    ) -> CostMeasurement {
        CostMeasurement(
            usageUnavailable: [],
            tokensPartial: partial,
            containsGross: containsGross,
            agentActiveMs: measured > 0 ? 90_000 : nil,
            runsWithActiveTime: measured,
            cacheCreationTokens: cacheWrite,
            cacheReadTokens: cacheRead,
            estimatedUsdPartial: usdPartial,
            inputTokens: input,
            outputTokens: output,
            runsMeasured: measured,
            runsTotal: runsTotal,
            runsUnmeasured: unmeasured,
            runsZero: zero,
            totalTokens: total,
            estimatedUsd: usd
        )
    }

    private func report(
        overall: CostMeasurement,
        revisions: UInt32 = 0,
        executions: [ExecutionCostRow] = [],
        gaps: [String] = [],
        firstRunCreatedAtEpochS: Int64? = nil,
        lastRunCreatedAtEpochS: Int64? = nil
    ) -> TaskCostReport {
        TaskCostReport(
            workItemId: "task_1",
            shortId: 42,
            byExecution: executions,
            generatedAtEpochS: 1_784_000_000,
            name: "Fix cursor flicker",
            overall: overall,
            pricingGaps: gaps,
            revisionsIncluded: revisions,
            firstRunCreatedAtEpochS: firstRunCreatedAtEpochS,
            lastRunCreatedAtEpochS: lastRunCreatedAtEpochS
        )
    }

    private func topReport(
        rows: [CostTopRow] = [],
        excluded: UInt32 = 0,
        kinds: [UnmeasuredKindCount] = [],
        coordinators: [CostUnmeasuredCoordinatorRow] = [],
        truncated: Bool = false,
        gaps: [String] = [],
        driverCoverage: [DriverUsageCoverage] = []
    ) -> TopCostReport {
        TopCostReport(
            rows: rows,
            excludedUnmeasuredCount: excluded,
            unmeasuredCoordinator: coordinators,
            excludedUnmeasuredByKind: kinds,
            generatedAtEpochS: 1_784_000_000,
            limit: 100,
            pricingGaps: gaps,
            driverCoverage: driverCoverage,
            sinceEpochS: 1_783_000_000,
            truncated: truncated,
            untilEpochS: 1_784_000_000
        )
    }

    // MARK: - Wire decoding

    func testTopReportDecodesOmittedOptionalsAndDefaults() throws {
        let json: [String: Any] = [
            "rows": [[
                "tokens_partial": true,
                "execution_id": "exec_1",
                "run_id": "run_1",
                "work_item_id": "task_1",
                "short_id": 42,
                "cache_creation_tokens": NSNull(),
                "cache_read_tokens": 5,
                "input_tokens": 6,
                "kind": "chore_implementation",
                "name": "Fix cursor flicker",
                "output_tokens": 7,
                "status": "completed",
                "total_tokens": 18,
                "driver": "codex",
            ]],
            "excluded_unmeasured_count": 3,
            "unmeasured_coordinator": [],
            "excluded_unmeasured_by_kind": [["kind": "pr_review_guide", "count": 3]],
            "generated_at_epoch_s": 10,
            "limit": 100,
            "pricing_gaps": [],
            "since_epoch_s": 1,
            "truncated": false,
            "until_epoch_s": 2,
        ]
        let report = try XCTUnwrap(TopCostReport.parse(json))
        let row = try XCTUnwrap(report.rows.first)
        XCTAssertNil(row.cacheCreationTokens, "a null class stays unknown")
        XCTAssertEqual(row.driver, "codex")
        XCTAssertTrue(row.caveats.isEmpty, "omitted caveats decode as empty")
        XCTAssertEqual(row.inputConvention, .unknown)
        XCTAssertNil(row.estimatedUsd)
        XCTAssertNil(row.model)
        XCTAssertFalse(row.unsplitCacheWrite, "omitted by the engine when false")
        XCTAssertEqual(report.excludedUnmeasuredByKind, [UnmeasuredKindCount(kind: "pr_review_guide", count: 3)])
        XCTAssertEqual(report.excludedCreditBilledCount, 0)
        XCTAssertTrue(report.creditRows.isEmpty)
        XCTAssertFalse(report.creditRowsTruncated)
        XCTAssertTrue(report.creditTotals.isEmpty)
    }

    func testTopReportDecodesCreditRankingSeparatelyFromTokens() throws {
        let json: [String: Any] = [
            "rows": [],
            "excluded_unmeasured_count": 0,
            "unmeasured_coordinator": [],
            "excluded_unmeasured_by_kind": [],
            "generated_at_epoch_s": 10,
            "limit": 100,
            "pricing_gaps": [],
            "since_epoch_s": 1,
            "truncated": false,
            "until_epoch_s": 2,
            "excluded_credit_billed_count": 1,
            "credit_rows_truncated": false,
            "credit_totals": [[
                "unit": "kiro_credit",
                "runs_with_credits": 1,
                "main": 0.089119,
                "runs_with_main": 1,
            ]],
            "credit_rows": [[
                "execution_id": "exec_k",
                "run_id": "run_k",
                "work_item_id": "task_k",
                "short_id": 116,
                "kind": "chore_implementation",
                "name": "Kiro credit-billed run (seed)",
                "status": "completed",
                "driver": "kiro",
                "model": "claude-sonnet-5",
                "provider_credits": [
                    "unit": "kiro_credit",
                    "main": 0.0891193294527363,
                    "auxiliary": 0.0058450264013267,
                    "basis": "session_cumulative",
                ],
                "unpriceable_cause": "credit_billed_unpriced",
            ]],
        ]
        let report = try XCTUnwrap(TopCostReport.parse(json))
        XCTAssertTrue(report.rows.isEmpty)
        XCTAssertEqual(report.excludedCreditBilledCount, 1)
        XCTAssertEqual(report.creditRows.count, 1)
        let row = try XCTUnwrap(report.creditRows.first)
        XCTAssertEqual(row.driver, "kiro")
        XCTAssertEqual(row.unpriceableCause, "credit_billed_unpriced")
        XCTAssertEqual(
            TokenUsageFormatter.runCreditsCell(row.providerCredits, creditBilled: true),
            "0.089119 kiro_credit (aux 0.005845, session_cumulative)"
        )
        let notes = TokenUsageFormatter.topRunsNotes(report, estimateRequested: true)
        XCTAssertTrue(notes.contains { $0.contains("1 credit-billed run") }, notes.joined())
        XCTAssertEqual(
            TokenUsageFormatter.topCreditRunUsd(row, requested: true)?.display,
            "— unpriced (billed in credits)"
        )
        XCTAssertNil(TokenUsageFormatter.topCreditRunUsd(row, requested: false))
    }

    func testTaskReportDecodesWithoutRevisionsField() throws {
        let overall: [String: Any] = [
            "usage_unavailable": [],
            "tokens_partial": false,
            "agent_active_ms": 0,
            "cache_creation_tokens": NSNull(),
            "cache_read_tokens": NSNull(),
            "estimated_usd_partial": false,
            "input_tokens": NSNull(),
            "output_tokens": NSNull(),
            "runs_measured": 0,
            "runs_total": 1,
            "runs_unmeasured": 1,
            "runs_zero": 0,
            "total_tokens": 0,
        ]
        let json: [String: Any] = [
            "work_item_id": "task_1",
            "by_execution": [],
            "generated_at_epoch_s": 10,
            "name": "Old engine",
            "overall": overall,
            "pricing_gaps": [],
        ]
        let report = try XCTUnwrap(TaskCostReport.parse(json))
        XCTAssertEqual(report.revisionsIncluded, 0)
        XCTAssertNil(report.shortId)
        XCTAssertFalse(report.overall.containsGross)
        XCTAssertNil(report.firstRunCreatedAtEpochS)
        XCTAssertNil(report.lastRunCreatedAtEpochS)
    }

    // MARK: - Top runs rows

    func testWorkItemLabelNamesTaskOrTasklessBinding() {
        XCTAssertEqual(
            TokenUsageFormatter.workItemLabel(shortId: 42, workItemId: "task_1", name: "Fix cursor flicker"),
            "T42 Fix cursor flicker"
        )
        XCTAssertEqual(
            TokenUsageFormatter.workItemLabel(shortId: nil, workItemId: "comment_1", name: "(no task)"),
            "(no task) · comment_1"
        )
        XCTAssertEqual(
            TokenUsageFormatter.workItemLabel(shortId: nil, workItemId: "proj_1", name: "A project"),
            "A project"
        )
    }

    func testRankedTotalIsAFloorOnlyWhenAClassWasNotRecorded() {
        XCTAssertEqual(TokenUsageFormatter.topRunTotal(topRow()).display, "1,234,567")
        XCTAssertEqual(TokenUsageFormatter.topRunTotal(topRow(partial: true)).display, "1,234,567 floor")
    }

    func testMissingClassIsUnknownNotZero() {
        let missing = TokenUsageFormatter.topRunClass(nil)
        XCTAssertTrue(missing.isUnknown)
        XCTAssertEqual(missing.text, "—")
        XCTAssertFalse(missing.display.contains("0"))
        XCTAssertEqual(TokenUsageFormatter.topRunClass(0).display, "0", "a recorded zero stays zero")
    }

    func testDriverIsLabelledOrNotRecorded() {
        XCTAssertEqual(TokenUsageFormatter.topRunDriver(topRow(driver: "codex")), "Codex")
        XCTAssertEqual(TokenUsageFormatter.topRunDriver(topRow(driver: nil)), "not recorded")
    }

    func testUsdColumnIsAbsentUnlessRequestedAndUnknownWhenUnpriced() throws {
        XCTAssertNil(TokenUsageFormatter.topRunUsd(topRow(usd: 1.5), requested: false))

        let priced = try XCTUnwrap(TokenUsageFormatter.topRunUsd(topRow(usd: 1.5), requested: true))
        XCTAssertEqual(priced.display, "est. $1.50")

        let unsplit = try XCTUnwrap(TokenUsageFormatter.topRunUsd(topRow(usd: 1.5, unsplit: true), requested: true))
        XCTAssertEqual(unsplit.display, "est. $1.50 unsplit cache write")

        let unpriced = try XCTUnwrap(TokenUsageFormatter.topRunUsd(topRow(usd: nil), requested: true))
        XCTAssertTrue(unpriced.isUnknown)
        XCTAssertFalse(unpriced.display.contains("$"), "never $0.00 for a run the engine could not price")
    }

    func testCaveatsFollowThePartialAndUnsplitFlags() {
        XCTAssertTrue(TokenUsageFormatter.topRunCaveats(topRow(), estimateRequested: true).isEmpty)
        XCTAssertEqual(
            TokenUsageFormatter.topRunCaveats(topRow(partial: true, unsplit: true), estimateRequested: true).map(\.code),
            ["tokens_partial", "unsplit_cache_write"]
        )
        XCTAssertEqual(
            TokenUsageFormatter.topRunCaveats(topRow(partial: true, unsplit: true), estimateRequested: false).map(\.code),
            ["tokens_partial"],
            "the cache-write pricing caveat only matters when an estimate is shown"
        )
        let fromEngine = topRow(caveats: [
            UsageCaveat(code: "subagents_excluded", detail: nil),
            UsageCaveat(code: "tokens_partial", detail: nil),
            UsageCaveat(code: "unsplit_cache_write", detail: nil),
        ])
        XCTAssertEqual(
            TokenUsageFormatter.topRunCaveats(fromEngine, estimateRequested: true).map(\.code),
            ["subagents_excluded", "tokens_partial", "unsplit_cache_write"]
        )
        XCTAssertEqual(
            TokenUsageFormatter.topRunCaveats(fromEngine, estimateRequested: false).map(\.code),
            ["subagents_excluded", "tokens_partial"]
        )
    }

    func testRankingKeepsTheEnginesOrderAndNumbersFromOne() {
        let report = topReport(rows: [topRow(runId: "a", total: 9), topRow(runId: "b", total: 5)])
        let rows = TopRunTableRow.rows(report)
        XCTAssertEqual(rows.map(\.id), ["a", "b"])
        XCTAssertEqual(rows.map(\.rank), [1, 2])
    }

    // MARK: - Top runs notes

    func testNotesSayWhatTheRankingLeavesOutAndNeverCallItZero() {
        let report = topReport(
            excluded: 4,
            kinds: [UnmeasuredKindCount(kind: "pr_review_guide", count: 3), UnmeasuredKindCount(kind: "coordinator", count: 1)],
            coordinators: [CostUnmeasuredCoordinatorRow(
                executionId: "coord_1",
                label: "Coordinator session abcd1234",
                status: "active",
                reason: "Coordinator transcript not found"
            )],
            truncated: true
        )
        let notes = TokenUsageFormatter.topRunsNotes(report, estimateRequested: false)
        XCTAssertEqual(notes.count, 2)
        XCTAssertTrue(notes[0].contains("4 runs"))
        XCTAssertTrue(notes[0].contains("not counted as zero"))
        XCTAssertTrue(notes[0].contains("3 × pr_review_guide"))
        let warning = UnmeasuredCoordinatorGroup.groups(report).first
        XCTAssertTrue(warning?.summary.contains("Usage unknown, not ranked") == true)
        XCTAssertTrue(warning?.summary.contains("transcript not found") == true)
        XCTAssertEqual(notes[1], "Showing the top 100 runs; more measured runs exist in this range.")
    }

    func testHundredsOfUnmeasuredSessionsBecomeOneDisclosureWithoutLosingDetailsOrCounts() {
        let coordinators = (0..<412).map { index in
            CostUnmeasuredCoordinatorRow(
                executionId: "bg_coord_sess_spawn:\(index)",
                label: "Background coordinator session \(index)", status: "completed",
                reason: "Coordinator transcript not found in /example/\(index)"
            )
        }
        let report = topReport(rows: [topRow()], excluded: 412, coordinators: coordinators)
        let groups = UnmeasuredCoordinatorGroup.groups(report)
        XCTAssertEqual(groups.count, 1)
        XCTAssertEqual(groups[0].summary,
            "412 background-coordinator sessions unmeasured: transcript not found. Usage unknown, not ranked.")
        XCTAssertEqual(groups[0].rows, coordinators)
        XCTAssertTrue(UnmeasuredCoordinatorGroup.detail(groups[0].rows[411]).contains("/example/411"))
        XCTAssertEqual(TopRunTableRow.rows(report).first?.row, report.rows.first)
        XCTAssertEqual(report.excludedUnmeasuredCount, 412)
        XCTAssertEqual(TokenUsageFormatter.topRunsNotes(report, estimateRequested: false).count, 1)
    }

    func testJournalCaptureReasonsDoNotRepeatUsageUnknown() {
        let report = topReport(coordinators: [
            CostUnmeasuredCoordinatorRow(
                executionId: "bg_coord_sess_spawn:launch",
                label: "Background coordinator session abcd1234",
                status: "completed",
                reason: "Background coordinator launch has no established driver session; usage unknown"
            )
        ])
        let group = UnmeasuredCoordinatorGroup.groups(report)[0]
        XCTAssertEqual(
            group.summary,
            "1 background-coordinator session unmeasured: Background coordinator launch has no established driver session. Usage unknown, not ranked.")
        XCTAssertEqual(
            UnmeasuredCoordinatorGroup.detail(group.rows[0]),
            "Background coordinator session abcd1234 (completed): usage unknown, not ranked — Background coordinator launch has no established driver session")
        let withoutSuffix = topReport(coordinators: [
            CostUnmeasuredCoordinatorRow(
                executionId: "bg_coord_sess_spawn:launch",
                label: "Background coordinator session abcd1234",
                status: "completed",
                reason: "Background coordinator driver has not reported token usage"
            )
        ])
        XCTAssertTrue(
            UnmeasuredCoordinatorGroup.groups(withoutSuffix)[0].summary
                .contains("Background coordinator driver has not reported token usage. Usage unknown, not ranked."))
    }

    func testUnmeasuredGroupsKeepKindsAndMixedReasonsAndHandleEmptyReports() {
        XCTAssertTrue(UnmeasuredCoordinatorGroup.groups(topReport()).isEmpty)
        let report = topReport(coordinators: [
            CostUnmeasuredCoordinatorRow(executionId: "bg_coord_sess_a", label: "Background a",
                status: "completed", reason: "Driver did not report usage"),
            CostUnmeasuredCoordinatorRow(executionId: "bg_coord_sess_b", label: "Background b",
                status: "active", reason: nil),
            CostUnmeasuredCoordinatorRow(executionId: "coord_sess_c", label: "Coordinator c",
                status: "active", reason: "Unreadable transcript")
        ])
        let groups = UnmeasuredCoordinatorGroup.groups(report)
        XCTAssertEqual(groups.count, 2)
        XCTAssertTrue(groups[0].summary.contains("2 background-coordinator sessions unmeasured: multiple capture issues"))
        XCTAssertTrue(groups[1].summary.contains("1 coordinator session unmeasured"))
        XCTAssertTrue(UnmeasuredCoordinatorGroup.detail(groups[0].rows[1]).contains("(active)"))
    }

    func testSingularExclusionAndPricingGapsOnlyWhenEstimating() {
        let report = topReport(excluded: 1, gaps: ["mystery-model"])
        let quiet = TokenUsageFormatter.topRunsNotes(report, estimateRequested: false)
        XCTAssertEqual(quiet.count, 1)
        XCTAssertTrue(quiet[0].hasPrefix("1 run in this range has no recorded tokens"))

        let estimating = TokenUsageFormatter.topRunsNotes(report, estimateRequested: true)
        XCTAssertEqual(estimating.count, 2)
        XCTAssertTrue(estimating[1].contains("mystery-model"))
    }

    func testDriverCoverageUnpricedModelsSuppressLegacyPricingGapsNote() {
        var coverage = DriverUsageCoverage(
            driver: "claude",
            runsTotal: 4,
            runsMeasured: 4,
            runsPriced: 3,
            runsUnpriced: 1,
            runsCreditBilled: 0,
            runsUnmeasured: 0,
            runsNeverLaunched: 0,
            classes: [],
            unpricedCauses: [UnpricedCauseCount(cause: "unknown_model", runs: 1)]
        )
        coverage.unpricedModels = [
            UnpricedModelUsage(cause: "unknown_model", model: "claude-opus-5-7", runs: 1, tokens: 250, tokenShare: 0.25)
        ]
        let report = topReport(gaps: ["claude-opus-5-7"], driverCoverage: [coverage])
        XCTAssertTrue(TokenUsageFormatter.topRunsNotes(report, estimateRequested: true).isEmpty)
        XCTAssertEqual(
            TokenUsageUnpricedNotice.lines(report.driverCoverage),
            ["claude: claude-opus-5-7 has no list price — 25.0% of claude tokens (1 run)"]
        )
    }

    func testNoNotesWhenNothingWasLeftOut() {
        XCTAssertTrue(TokenUsageFormatter.topRunsNotes(topReport(), estimateRequested: true).isEmpty)
    }

    func testHeadlineNamesTheCountAndRange() {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = TimeZone(identifier: "America/Chicago")!
        let now = Date(timeIntervalSince1970: 1_797_260_400) // Dec 14, 2026 09:00 CST
        var one = topReport(rows: [topRow()])
        one.sinceEpochS = 1_796_968_800 // Dec 11, 2026 00:00 CST
        one.untilEpochS = 1_797_055_200 // Dec 12, 2026 00:00 CST
        let headline = TokenUsageFormatter.topRunsHeadline(one, now: now, calendar: calendar)
        XCTAssertEqual(headline, "Top 1 run by total tokens · Dec 11 to Dec 12")
        XCTAssertFalse(headline.contains("UTC"))
        XCTAssertFalse(headline.contains("2026"))

        let two = topReport(rows: [topRow(runId: "a"), topRow(runId: "b")])
        XCTAssertTrue(TokenUsageFormatter.topRunsHeadline(two, now: now, calendar: calendar).hasPrefix("Top 2 runs by total tokens"))
    }

    func testMixedConventionNoteNeedsGrossNextToNetAndIgnoresUnknown() {
        let mixed = topReport(rows: [
            topRow(runId: "a", convention: .gross),
            topRow(runId: "b", convention: .net),
        ])
        XCTAssertNotNil(TokenUsageFormatter.topRunsMixedConventionNote(mixed))
        let grossOnly = topReport(rows: [
            topRow(runId: "a", convention: .gross),
            topRow(runId: "b", convention: .gross),
        ])
        XCTAssertNil(TokenUsageFormatter.topRunsMixedConventionNote(grossOnly))
        let grossAndUnknown = topReport(rows: [
            topRow(runId: "a", convention: .gross),
            topRow(runId: "b", driver: nil, convention: .unknown),
        ])
        XCTAssertNil(
            TokenUsageFormatter.topRunsMixedConventionNote(grossAndUnknown),
            "an unknown convention is not a second convention"
        )
    }

    // MARK: - Work-item cost

    func testSummaryShowsClassesRunsAndRevisions() {
        let summary = TokenUsageFormatter.workItemCostSummary(
            report(overall: measurement(total: 12_345), revisions: 2),
            estimateUsd: false
        )
        XCTAssertEqual(summary.total.display, "12,345")
        XCTAssertEqual(summary.classes.map(\.title), ["Input", "Output", "Cache write", "Cache read"])
        XCTAssertEqual(summary.classes.map(\.figure.text), ["10", "20", "30", "40"])
        XCTAssertEqual(summary.runs, "2 of 2 runs measured")
        XCTAssertEqual(summary.revisions, "Includes 2 revisions")
        XCTAssertEqual(summary.activeTime, "1m 30s (2/2 runs)")
        XCTAssertNil(summary.usd, "no USD row until the estimate toggle is on")
        XCTAssertNil(summary.usdNote)
        XCTAssertFalse(summary.total.display.contains("gross"))
    }

    func testCodexItemTotalIsMarkedGross() {
        let summary = TokenUsageFormatter.workItemCostSummary(
            report(overall: measurement(containsGross: true)),
            estimateUsd: false
        )
        XCTAssertTrue(summary.total.display.contains("gross"))
    }

    func testRevisionsSentence() {
        XCTAssertEqual(TokenUsageFormatter.revisionsSentence(0), "No revisions")
        XCTAssertEqual(TokenUsageFormatter.revisionsSentence(1), "Includes 1 revision")
        XCTAssertEqual(TokenUsageFormatter.revisionsSentence(3), "Includes 3 revisions")
    }

    func testUnmeasuredItemIsUnknownNeverZero() {
        let summary = TokenUsageFormatter.workItemCostSummary(
            report(overall: measurement(
                input: nil, output: nil, cacheWrite: nil, cacheRead: nil,
                total: 0, measured: 0, runsTotal: 2, unmeasured: 2
            )),
            estimateUsd: false
        )
        XCTAssertTrue(summary.total.isUnknown)
        XCTAssertFalse(summary.total.display.contains("0"))
        XCTAssertTrue(summary.classes.allSatisfy { $0.figure.isUnknown })
        XCTAssertEqual(summary.activeTime, "— (0/2 runs)")
        XCTAssertEqual(summary.runsDetail, "2 with no recorded tokens (unknown, not zero)")
    }

    func testPartialItemIsAFloorAndUnknownClassIsPerCell() {
        let summary = TokenUsageFormatter.workItemCostSummary(
            report(overall: measurement(cacheWrite: nil, total: 70, measured: 2, runsTotal: 3, unmeasured: 1, partial: true)),
            estimateUsd: false
        )
        XCTAssertEqual(summary.total.display, "70 floor")
        XCTAssertEqual(summary.classes[2].figure.text, "—", "an unreported class is unknown on its own")
        XCTAssertEqual(summary.classes[0].figure.text, "10")
        XCTAssertEqual(summary.notes, ["Some token classes were not recorded on some runs, so these totals are a floor."])
    }

    func testRecordedZeroRunsAreCountedAsZeroNotUnknown() {
        let summary = TokenUsageFormatter.workItemCostSummary(
            report(overall: measurement(total: 0, measured: 1, runsTotal: 1, zero: 1)),
            estimateUsd: false
        )
        XCTAssertEqual(summary.total.text, "0")
        XCTAssertEqual(summary.runsDetail, "1 recorded zero")
    }

    func testUsdIsLabelledAnEstimateAndPartialIsSaid() throws {
        let priced = TokenUsageFormatter.workItemCostSummary(
            report(overall: measurement(usd: 3.456, usdPartial: true), gaps: ["mystery-model"]),
            estimateUsd: true
        )
        XCTAssertEqual(try XCTUnwrap(priced.usd).display, "≥ est. $3.46 (some usage not priced)")
        XCTAssertEqual(priced.usdNote, "Estimate from a rate table, not billing.")
        XCTAssertEqual(
            priced.notes,
            ["USD estimate leaves out models with no complete price: mystery-model."]
        )

        let unpriced = TokenUsageFormatter.workItemCostSummary(report(overall: measurement(usd: nil)), estimateUsd: true)
        let figure = try XCTUnwrap(unpriced.usd)
        XCTAssertTrue(figure.isUnknown)
        XCTAssertFalse(figure.display.contains("$"), "an unpriced item is never $0.00")

        let tiny = TokenUsageFormatter.workItemCostSummary(report(overall: measurement(usd: 0.001)), estimateUsd: true)
        XCTAssertEqual(try XCTUnwrap(tiny.usd).display, "est. <$0.01")
    }

    func testExecutionRowsCarryTheirOwnTotalsAndModels() {
        let rows = [
            ExecutionCostRow(
                executionId: "exec_a",
                kind: "chore_implementation",
                models: ["opus", "sonnet"],
                status: "completed",
                measurement: measurement(total: 100)
            ),
            ExecutionCostRow(
                executionId: "exec_b",
                kind: "revision_implementation",
                models: [],
                status: "completed",
                measurement: measurement(
                    input: nil, output: nil, cacheWrite: nil, cacheRead: nil,
                    total: 0, measured: 0, runsTotal: 1, unmeasured: 1
                )
            ),
        ]
        let summary = TokenUsageFormatter.workItemCostSummary(
            report(overall: measurement(), executions: rows),
            estimateUsd: false
        )
        XCTAssertEqual(summary.executions.map(\.id), ["exec_a", "exec_b"])
        XCTAssertEqual(summary.executions[0].models, "opus, sonnet")
        XCTAssertEqual(summary.executions[0].total.display, "100")
        XCTAssertEqual(summary.executions[1].models, "model not recorded")
        XCTAssertTrue(summary.executions[1].total.isUnknown)
        XCTAssertEqual(summary.executions[1].runs, "0/1")
    }

    // MARK: - Tree lookups

    private func usageRun(id: String) -> RunUsageRow {
        RunUsageRow(
            runId: id,
            coverage: .measured,
            createdAtEpochS: 10,
            hostId: "local",
            inputConvention: .net,
            status: "completed",
            caveats: [],
            models: [],
            tokens: TokenClasses(input: 5, output: 5, cacheCreation: 0, cacheCreation5m: nil, cacheCreation1h: nil, cacheRead: 0),
            totalTokens: 10
        )
    }

    private func usageTask(id: String, executionId: String, runId: String, revisions: [TaskUsageNode] = []) -> TaskUsageNode {
        TaskUsageNode(
            taskId: id,
            chainRootId: "task_root",
            direct: measurement(),
            isChainRoot: revisions.isEmpty == false,
            kind: revisions.isEmpty ? "revision" : "chore",
            name: "Task \(id)",
            productId: "prod",
            runsOutsideWindow: 0,
            status: "done",
            bySpendClass: [],
            executions: [ExecutionUsageNode(
                executionId: executionId,
                workItemId: id,
                createdAtEpochS: 10,
                driverSource: .launchTuple,
                kind: "chore_implementation",
                measurement: measurement(),
                spendClass: .implementation,
                status: "completed",
                runs: [usageRun(id: runId)],
                driver: "claude"
            )],
            revisions: revisions
        )
    }

    func testRunAndWorkItemLookupsFindNestedNodes() throws {
        let revision = usageTask(id: "task_rev", executionId: "exec_rev", runId: "run_rev")
        let root = usageTask(id: "task_root", executionId: "exec_root", runId: "run_root", revisions: [revision])
        let rows = TokenUsageRowsReport(
            captureStartEpochS: 1,
            coverage: UsageCoverage(
                runsComplete: 2, runsPartial: 0, runsTotal: 2,
                runsUnmeasured: 0, runsZero: 0, byCaveat: [], notes: [], runsPriceable: nil
            ),
            generatedAtEpochS: 3,
            overall: measurement(),
            runCap: 5_000,
            sinceEpochS: 0,
            spansCaptureBoundary: false,
            truncated: false,
            untilEpochS: 4,
            dimensionValues: [],
            groupBy: [],
            groups: [],
            pricingGaps: [],
            taskless: [],
            tasks: [root]
        )
        let nodes = TokenUsageTree.build(rows)

        let run = try XCTUnwrap(TokenUsageTree.runNode(runId: "run_rev", in: nodes))
        XCTAssertEqual(run.kind, .run)
        XCTAssertTrue(run.id.hasSuffix("/run:run_rev"))
        XCTAssertNotNil(TokenUsageTree.runNode(runId: "run_root", in: nodes))
        XCTAssertNil(TokenUsageTree.runNode(runId: "run_missing", in: nodes))
        XCTAssertNil(TokenUsageTree.runNode(runId: "exec_root", in: nodes), "only run rows match a run id")

        XCTAssertEqual(TokenUsageTree.workItemNode(workItemId: "task_root", in: nodes)?.kind, .task)
        XCTAssertEqual(TokenUsageTree.workItemNode(workItemId: "task_rev", in: nodes)?.kind, .revision)
        XCTAssertNil(TokenUsageTree.workItemNode(workItemId: "task_missing", in: nodes))
    }

    // MARK: - View-model routing

    @MainActor
    func testTopRunsAndWorkItemRepliesRouteByRequestId() {
        let model = ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        model.engine.simulateConnectedForTesting = true
        model.isConnected = true

        model.requestTopRuns(TopCostQuery(sinceEpochS: 1, untilEpochS: 2, estimateUsd: false))
        let topId = model.topRuns.pendingRequestId
        XCTAssertNotNil(topId)
        XCTAssertTrue(model.topRuns.loading)

        model.requestWorkItemCost(workItemId: "task_a", estimateUsd: false)
        model.requestWorkItemCost(workItemId: "task_b", estimateUsd: true)
        let idA = model.workItemCosts["task_a"]?.pendingRequestId
        let idB = model.workItemCosts["task_b"]?.pendingRequestId
        XCTAssertNotNil(idA)
        XCTAssertNotNil(idB)
        XCTAssertNotEqual(idA, idB)

        // A reply lands on the item whose request carries its id, and no other.
        var other = report(overall: measurement())
        other.workItemId = "task_b"
        model.receiveWorkItemCost(other, requestId: idB)
        XCTAssertNotNil(model.workItemCosts["task_b"]?.report)
        XCTAssertNil(model.workItemCosts["task_a"]?.report)
        XCTAssertTrue(model.workItemCosts["task_a"]?.loading ?? false)

        // A reply with an id nobody is waiting for is dropped.
        model.receiveWorkItemCost(report(overall: measurement()), requestId: "stale")
        XCTAssertNil(model.workItemCosts["task_a"]?.report)

        // An error claims only the request it answers.
        XCTAssertFalse(model.receiveTokenUsageError(message: "nope", requestId: "unknown"))
        XCTAssertTrue(model.receiveTokenUsageError(message: "engine said no", requestId: idA))
        XCTAssertEqual(model.workItemCosts["task_a"]?.error, "engine said no")
        XCTAssertNil(model.workItemCosts["task_b"]?.error)

        XCTAssertTrue(model.receiveTokenUsageError(message: "top failed", requestId: topId))
        XCTAssertEqual(model.topRuns.error, "top failed")

        model.failTokenUsageOnDisconnect()
        XCTAssertFalse(model.topRuns.loading)
    }

    @MainActor
    func testOpenInTokenUsageWithNoRunsIsDistinctFromUnloaded() throws {
        let model = ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        model.engine.simulateConnectedForTesting = true
        model.isConnected = true
        model.requestWorkItemCost(workItemId: "task_a", estimateUsd: false)
        let requestId = model.workItemCosts["task_a"]?.pendingRequestId
        var empty = report(overall: measurement(measured: 0, runsTotal: 0))
        empty.workItemId = "task_a"
        model.receiveWorkItemCost(empty, requestId: requestId)
        XCTAssertNotNil(model.workItemCosts["task_a"]?.report)
        XCTAssertNil(model.workItemCosts["task_a"]?.report?.firstRunCreatedAtEpochS)

        model.openWorkItemInTokenUsage(workItemId: "task_a")
        let request = try XCTUnwrap(model.tokenUsageFocus)
        XCTAssertEqual(request.workItemId, "task_a")
        XCTAssertNil(request.firstRunCreatedAtEpochS)
        XCTAssertNil(request.lastRunCreatedAtEpochS)
        XCTAssertNil(TokenUsageFocus.jumpBounds(from: request))
    }

    @MainActor
    func testFocusRequestIsDistinctPerAsk() {
        let model = ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        model.requestTokenUsageFocus(workItemId: "task_a")
        let first = model.tokenUsageFocus
        XCTAssertEqual(first?.workItemId, "task_a")
        model.tokenUsageFocus = nil
        model.requestTokenUsageFocus(workItemId: "task_a")
        XCTAssertNotEqual(model.tokenUsageFocus, first, "asking again for the same item is a new request")
    }

    func testFocusJumpQueryIsUnscopedAllHistory() {
        let request = TokenUsageFocusRequest(workItemId: "task_1")
        XCTAssertTrue(TokenUsageFocus.queryMatchesJump(focusJumpQuery(), request: request))
        var filtered = focusJumpQuery()
        filtered.filters = [UsageFilter(dimension: .driver, values: ["claude"])]
        XCTAssertFalse(
            TokenUsageFocus.queryMatchesJump(filtered, request: request),
            "a filtered all-history query is not the jump's query"
        )
        var grouped = focusJumpQuery()
        grouped.groupBy = [.driver]
        XCTAssertFalse(TokenUsageFocus.queryMatchesJump(grouped, request: request))
        var recent = focusJumpQuery()
        recent.sinceEpochS = 1_784_000_000
        XCTAssertFalse(TokenUsageFocus.queryMatchesJump(recent, request: request))
        var experiment = focusJumpQuery()
        experiment.experiment = "batched_search"
        XCTAssertFalse(TokenUsageFocus.queryMatchesJump(experiment, request: request))
        var rolledDown = focusJumpQuery()
        rolledDown.rollUpRevisions = false
        XCTAssertFalse(
            TokenUsageFocus.queryMatchesJump(rolledDown, request: request),
            "a leftover all-history report with roll-up off is not the jump's query"
        )
    }

    func testFocusJumpRangeCoversTheItemsRunSpan() throws {
        let request = TokenUsageFocusRequest(
            workItemId: "task_1",
            firstRunCreatedAtEpochS: 100,
            lastRunCreatedAtEpochS: 250
        )
        let bounds = try XCTUnwrap(TokenUsageFocus.jumpBounds(from: request))
        XCTAssertEqual(bounds.since, 100)
        XCTAssertEqual(bounds.until, 251)
        var matching = focusJumpQuery()
        matching.sinceEpochS = 100
        matching.untilEpochS = 251
        XCTAssertTrue(TokenUsageFocus.queryMatchesJump(matching, request: request))
        XCTAssertFalse(
            TokenUsageFocus.queryMatchesJump(focusJumpQuery(), request: request),
            "all-history is not the jump's query when the item has a run span"
        )
        XCTAssertNil(TokenUsageFocus.jumpBounds(from: TokenUsageFocusRequest(workItemId: "task_1")))
    }

    func testFocusSettlementWaitsForMatchingReport() {
        let filteredAllHistory = focusRowsReport(sinceEpochS: 0, truncated: false)
        XCTAssertEqual(
            TokenUsageFocus.outcome(
                itemPresent: false,
                report: filteredAllHistory,
                matchesIntendedQuery: false
            ),
            .wait,
            "a leftover filtered all-history tree must not drop the jump"
        )
        XCTAssertEqual(
            TokenUsageFocus.outcome(itemPresent: false, report: nil, matchesIntendedQuery: false),
            .wait
        )
        XCTAssertEqual(
            TokenUsageFocus.outcome(itemPresent: true, report: filteredAllHistory, matchesIntendedQuery: false),
            .wait,
            "presence in a stale tree is not a settle"
        )
    }

    func testFocusSettlementSelectsWhenMatchingReportContainsItem() {
        XCTAssertEqual(
            TokenUsageFocus.outcome(
                itemPresent: true,
                report: focusRowsReport(sinceEpochS: 0, truncated: false),
                matchesIntendedQuery: true
            ),
            .select
        )
    }

    func testFocusSettlementDropsOnlyWhenMatchingReportIsComplete() {
        XCTAssertEqual(
            TokenUsageFocus.outcome(
                itemPresent: false,
                report: focusRowsReport(sinceEpochS: 0, truncated: false),
                matchesIntendedQuery: true
            ),
            .drop
        )
    }

    func testFocusSettlementTreatsTruncatedMissAsTruncatedNotNoRuns() {
        XCTAssertEqual(
            TokenUsageFocus.outcome(
                itemPresent: false,
                report: focusRowsReport(sinceEpochS: 0, truncated: true),
                matchesIntendedQuery: true
            ),
            .truncated
        )
        XCTAssertEqual(
            TokenUsageFocus.outcome(
                itemPresent: true,
                report: focusRowsReport(sinceEpochS: 0, truncated: true),
                matchesIntendedQuery: true
            ),
            .select
        )
    }

    func testWorkItemCostSummaryPreservesSubscriptionLabelAndMixedCreditExclusions() {
        var grokOverall = measurement(measured: 2, runsTotal: 2, usd: nil, usdPartial: false)
        grokOverall.unpricedCauses = [UnpricedCauseCount(cause: "subscription_unpriced", runs: 2)]
        let grokSummary = TokenUsageFormatter.workItemCostSummary(report(overall: grokOverall), estimateUsd: true)
        XCTAssertEqual(grokSummary.usd?.display, "— no estimate")

        var mixedOverall = measurement(measured: 1, runsTotal: 2, usd: 1.25, usdPartial: false)
        mixedOverall.runsExcludedCreditBilled = 1
        mixedOverall.unpricedCauses = [UnpricedCauseCount(cause: "credit_billed_unpriced", runs: 1)]
        let mixedSummary = TokenUsageFormatter.workItemCostSummary(report(overall: mixedOverall), estimateUsd: true)
        XCTAssertEqual(mixedSummary.usd?.display, "est. $1.25 (excl. 1 credit-billed run)")
        XCTAssertNil(mixedSummary.total.annotation)

        var claudePlusGrok = measurement(measured: 2, runsTotal: 2, usd: 1.25, usdPartial: false)
        claudePlusGrok.unpricedCauses = [UnpricedCauseCount(cause: "subscription_unpriced", runs: 1)]
        let mixedDrivers = TokenUsageFormatter.workItemCostSummary(report(overall: claudePlusGrok), estimateUsd: true)
        XCTAssertEqual(mixedDrivers.usd?.display, "est. $1.25")
    }

    func testTopCreditRunAndWorkItemCostShowDerivedKiroDollars() throws {
        let derived = CreditUsdDerivation(unit: "kiro_credit", credits: 4, usdPerCredit: 0.04, usd: 0.16)
        let rowJson: [String: Any] = [
            "execution_id": "exec_k",
            "run_id": "run_k",
            "work_item_id": "task_k",
            "kind": "chore_implementation",
            "name": "Kiro run",
            "status": "completed",
            "driver": "kiro",
            "provider_credits": ["unit": "kiro_credit", "main": 4.0],
            "credit_derived_usd": [
                "unit": "kiro_credit",
                "credits": 4.0,
                "usd_per_credit": 0.04,
                "usd": 0.16,
            ],
        ]
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let row = try decoder.decode(CostCreditTopRow.self, from: JSONSerialization.data(withJSONObject: rowJson))
        XCTAssertEqual(
            TokenUsageFormatter.topCreditRunUsd(row, requested: true)?.display,
            "≈ $0.16 (4 credits at $0.04/credit)"
        )
        XCTAssertNil(TokenUsageFormatter.topCreditRunUsd(row, requested: false))

        // Absent field still renders existing unpriced label.
        let legacyRow = CostCreditTopRow(
            executionId: "exec_old",
            runId: "run_old",
            workItemId: "task_old",
            kind: "chore_implementation",
            name: "Old engine row",
            status: "completed",
            driver: "kiro",
            unpriceableCause: "credit_billed_unpriced"
        )
        XCTAssertNil(legacyRow.creditDerivedUsd)
        XCTAssertEqual(
            TokenUsageFormatter.topCreditRunUsd(legacyRow, requested: true)?.display,
            "— unpriced (billed in credits)"
        )

        // Kiro-only work item (with partial flag).
        var kiroOnly = measurement(
            input: nil, output: nil, cacheWrite: nil, cacheRead: nil,
            total: 0, measured: 0, runsTotal: 1, usd: 0.16, usdPartial: true
        )
        kiroOnly.runsExcludedCreditBilled = 1
        kiroOnly.creditDerivedUsd = [derived]
        let kiroSummary = TokenUsageFormatter.workItemCostSummary(report(overall: kiroOnly), estimateUsd: true)
        XCTAssertEqual(
            kiroSummary.usd?.display,
            "≥ ≈ $0.16 (4 credits at $0.04/credit) (some usage not priced)"
        )
        XCTAssertTrue(kiroSummary.notes.contains { $0.contains("configured per-credit rate as a derived view") })

        // Mixed work item.
        var mixed = measurement(usd: 2.16, usdPartial: false)
        mixed.runsTotal = 3
        mixed.runsExcludedCreditBilled = 1
        mixed.creditDerivedUsd = [derived]
        let mixedSummary = TokenUsageFormatter.workItemCostSummary(report(overall: mixed), estimateUsd: true)
        XCTAssertEqual(
            mixedSummary.usd?.display,
            "est. $2.16 (includes derived: ≈ $0.16 (4 credits at $0.04/credit))"
        )
    }

    private func focusJumpQuery() -> TokenUsageQuery {
        TokenUsageQuery(
            sinceEpochS: 0,
            untilEpochS: 1_784_000_000,
            filters: [],
            groupBy: [],
            rollUpRevisions: true,
            estimateUsd: false
        )
    }

    private func focusRowsReport(sinceEpochS: Int64, truncated: Bool) -> TokenUsageRowsReport {
        TokenUsageRowsReport(
            captureStartEpochS: 1,
            coverage: UsageCoverage(
                runsComplete: 0, runsPartial: 0, runsTotal: 0,
                runsUnmeasured: 0, runsZero: 0, byCaveat: [], notes: [], runsPriceable: nil
            ),
            generatedAtEpochS: 3,
            overall: measurement(),
            runCap: 5_000,
            sinceEpochS: sinceEpochS,
            spansCaptureBoundary: false,
            truncated: truncated,
            untilEpochS: 4,
            dimensionValues: [],
            groupBy: [],
            groups: [],
            pricingGaps: [],
            taskless: [],
            tasks: []
        )
    }
}
