import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class TokenUsageReviewTests: XCTestCase {
    func testRejectionRefreshKeepsLastReportThroughLoadingAndFailure() throws {
        let model = ChatViewModel(socketPath: "/tmp/boss-review-refresh-\(UUID().uuidString).sock")
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        defer { model.applyEventForTest(.disconnected) }
        model.requestFindingRejections(since: 100, until: 200, product: "product")
        let request = try XCTUnwrap(model.findingRejections.pendingRequestId)
        let report = try rejections()
        model.applyEventForTest(.findingDispositionReport(report: report, requestId: request))
        model.requestFindingRejections(since: 100, until: 200, product: "product")
        XCTAssertTrue(model.findingRejections.loading)
        XCTAssertEqual(model.findingRejections.report, report)
        let refresh = try XCTUnwrap(model.findingRejections.pendingRequestId)
        XCTAssertTrue(model.receiveTokenUsageError(message: "Refresh failed", requestId: refresh))
        XCTAssertFalse(model.findingRejections.loading)
        XCTAssertEqual(model.findingRejections.report, report)
    }

    func testProductBreakdownUsesNamesAndPreservesUnknownIds() throws {
        var known = try XCTUnwrap(rejections().stats.byProduct.first)
        known.key = "product_known_id"
        var unknown = known
        unknown.key = "product_unknown_id"
        let table = TokenUsageReviewFormatter.rejectionProducts([known, unknown], products: [("product_known_id", "Example product")])
        XCTAssertEqual(table.rows.map { $0[0] }, ["Example product", "product_unknown_id"])
    }

    func testWireCountsAreFormattedWithoutReplacingUnknownWithZero() throws {
        let report = try fixture()
        let role = try XCTUnwrap(report.arms.first?.phases.first?.roles.first)
        XCTAssertEqual(TokenUsageReviewFormatter.roles([role]).rows.first?[2], "1")
        XCTAssertEqual(TokenUsageReviewFormatter.remediation(role.revisions), ["4", "3", "2", "1", "1"])
        XCTAssertEqual(TokenUsageReviewFormatter.rate(nil), "Unknown")
        XCTAssertNotEqual(TokenUsageReviewFormatter.rate(0), "Unknown")
        XCTAssertEqual(TokenUsageReviewFormatter.duration(nil), "Unknown")
        XCTAssertEqual(TokenUsageReviewFormatter.duration(0), "0 s")
        XCTAssertEqual(report.scopeDecisions?.products.first?.bucket.answerRates["unanswered"], 0.5)
        let rejected = try rejections()
        XCTAssertEqual(TokenUsageReviewFormatter.ownerAnswer(rejected.rows[0]), "Unanswered")
        XCTAssertEqual(TokenUsageReviewFormatter.ownerAnswer(rejected.rows[1]), "Overturned")
        var payload = try fixturePayload()
        payload.removeValue(forKey: "scope_decisions")
        XCTAssertNil(ReviewYieldReport.parse(payload)?.scopeDecisions)
        payload["arms"] = [["batches": "corrupt"]]
        XCTAssertNil(ReviewYieldReport.parse(payload), "corrupt figures must fail decoding")
    }

    func testModelCorrelatesRepliesAndPreservesWindowAndProductFilters() throws {
        let model = ChatViewModel(socketPath: "/tmp/boss-review-tests-\(UUID().uuidString).sock")
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        var sent: [[String: Any]] = []
        model.engine.outboundRecorder = { sent.append($0) }
        defer { model.applyEventForTest(.disconnected); model.engine.outboundRecorder = nil }
        model.requestReviewYield(since: 100, until: 200, experiment: "batched_search")
        let old = try XCTUnwrap(model.reviewYield.pendingRequestId)
        model.reviewYield.invalidatePending(clearingReport: true)
        model.requestReviewYield(since: 300, until: 400, experiment: nil)
        let current = try XCTUnwrap(model.reviewYield.pendingRequestId)
        model.applyEventForTest(.reviewYieldReport(report: try fixture(), requestId: old))
        XCTAssertNil(model.reviewYield.report)
        model.applyEventForTest(.reviewYieldReport(report: try fixture(), requestId: current))
        XCTAssertNotNil(model.reviewYield.report)
        model.requestFindingRejections(since: 300, until: 400, product: "product")
        let filter = try XCTUnwrap(sent.last?["filter"] as? [String: Any])
        XCTAssertEqual(filter["product_id"] as? String, "product")
        XCTAssertEqual(filter["since_epoch_secs"] as? Int64, 300)
        XCTAssertEqual(filter["until_epoch_secs"] as? Int64, 400)
        let request = try XCTUnwrap(model.findingRejections.pendingRequestId)
        XCTAssertTrue(model.receiveTokenUsageError(message: "query failed", requestId: request))
        XCTAssertEqual(model.findingRejections.error, "query failed")
        model.applyEventForTest(.findingDispositionReport(report: try rejections(), requestId: request))
        XCTAssertNil(model.findingRejections.report, "late success cannot overwrite a settled error")
        model.requestFindingRejections(since: 400, until: 500, product: nil)
        model.failTokenUsageOnDisconnect()
        XCTAssertFalse(model.findingRejections.loading)
        XCTAssertNotNil(model.findingRejections.error)
    }

    func testReviewDateLineAndExactHoverUseLocalTime() throws {
        var report = try fixture()
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = try XCTUnwrap(TimeZone(identifier: "America/Chicago"))
        let now = try XCTUnwrap(FriendlyDate.parse("2026-12-14T18:00:00Z"))
        report.sinceEpochS = Int64(try XCTUnwrap(FriendlyDate.parse("2026-12-03T01:00:00Z")).timeIntervalSince1970)
        report.untilEpochS = Int64(now.timeIntervalSince1970)
        report.generatedAtEpochS = report.untilEpochS
        let line = TokenUsageReviewView.dateLine(report, now: now, calendar: calendar)
        XCTAssertEqual(line, "Reviews created Dec 2, 7 PM – 12:00 PM; outcomes as of 12:00 PM.")
        XCTAssertFalse(line.contains("2026"))
        XCTAssertFalse(line.contains("UTC"))
        XCTAssertFalse(line.contains("2026-12"))
        XCTAssertEqual(TokenUsageReviewView.dateLine(report, exact: true, now: now, calendar: calendar),
                       "Reviews created Dec 2, 2026 at 7:00:00 PM GMT-06:00 – Dec 14, 2026 at 12:00:00 PM GMT-06:00; outcomes as of Dec 14, 2026 at 12:00:00 PM GMT-06:00.")
    }

    func testRenderReviewStates() throws {
        let report = try fixture()
        let rejectionReport = try rejections()
        for section in ReviewYieldSection.allCases {
            let view = TokenUsageReviewView(state: UsageRequestState(report: report), rejections: UsageRequestState(report: rejectionReport), connected: true, product: .constant(nil), products: [("product", "Example product")], reveal: { _, _ in }, section: section)
            try render(view, name: "review-\(section.id)-populated")
            var empty = report
            empty.arms = []
            empty.scopeDecisions = try emptyScope()
            let emptyRejections = try XCTUnwrap(FindingDispositionReport.parse([
                "rows": [], "stats": ["findings_total": 0, "rejected_total": 0, "by_product": [], "by_disposition": [], "by_severity": [], "by_source": [],
                                      "confirmations": ["raised": 0, "confirmed": 0, "overturned": 0, "pending": 0]],
            ]))
            try render(TokenUsageReviewView(state: UsageRequestState(report: empty), rejections: UsageRequestState(report: emptyRejections), connected: true, product: .constant(nil), products: [], reveal: { _, _ in }, section: section), name: "review-\(section.id)-empty")
            try render(TokenUsageReviewView(state: UsageRequestState(error: "Report unavailable"), rejections: UsageRequestState(error: "Report unavailable"), connected: true, product: .constant(nil), products: [], reveal: { _, _ in }, section: section), name: "review-\(section.id)-error")
        }
        try render(ReviewScopeView(report: report.scopeDecisions, product: nil, reveal: { _, _ in }, showingFindings: true), name: "review-scope-findings")
        try render(ReviewRejectionsView(state: UsageRequestState(report: rejectionReport), reveal: { _, _ in }, showingFindings: true), name: "review-rejected-findings")
        var single = report
        single.experiment = nil
        single.arms = [report.arms[0]]
        single.arms[0].arm = nil
        single.arms[0].phases[0].roles = [report.arms[0].phases[0].roles[0]]
        try render(TokenUsageReviewView(state: UsageRequestState(report: single), rejections: UsageRequestState(), connected: true, product: .constant(nil), products: [], reveal: { _, _ in }), name: "review-single-role-no-experiment")
        var singleRejection = rejectionReport
        singleRejection.rows = [rejectionReport.rows[0]]
        try render(ReviewRejectionsView(state: UsageRequestState(report: singleRejection), reveal: { _, _ in }, showingFindings: true), name: "review-single-rejection")
        var clearedRefresh = UsageRequestState(report: rejectionReport)
        clearedRefresh.beginRequest(requestId: "refresh", clearingReport: true)
        try render(ReviewRejectionsView(state: clearedRefresh, products: [("product", "Example product")], reveal: { _, _ in }, showingFindings: true), name: "review-rejections-before-refresh")
        try render(ReviewRejectionsView(state: UsageRequestState(report: rejectionReport, loading: true), products: [("product", "Example product")], reveal: { _, _ in }, showingFindings: true), name: "review-rejections-refreshing")
        var multiple = report
        var criterion = report.arms[0].deep.criteria[0]
        criterion.criterion = "changed_files"
        criterion.rule = "More than 25 changed files"
        multiple.arms[0].deep.criteria.append(criterion)
        try render(TokenUsageReviewView(state: UsageRequestState(report: multiple), rejections: UsageRequestState(), connected: true, product: .constant(nil), products: [], reveal: { _, _ in }, section: .deep), name: "review-multiple-deep-criteria")
        var scope = try XCTUnwrap(report.scopeDecisions)
        var answered = scope.rows[0]
        answered.id = "answered"
        answered.answer = "in_scope"
        answered.timeToAnswerSecs = 60
        scope.rows.append(answered)
        try render(ReviewScopeView(report: scope, product: "product", reveal: { _, _ in }, showingFindings: true), name: "review-multiple-scope-findings")
        try render(TokenUsageReviewView(state: UsageRequestState(loading: true), rejections: UsageRequestState(), connected: true, product: .constant(nil), products: [], reveal: { _, _ in }), name: "review-loading")
        try render(TokenUsageReviewView(state: UsageRequestState(report: report, error: "Connection lost"), rejections: UsageRequestState(), connected: false, product: .constant(nil), products: [], reveal: { _, _ in }), name: "review-disconnected")
    }

    func testCategorySortingSummaryTooltipAndRoleBreakdown() {
        let categories = [
            ReviewLabelCount(label: "architecture", count: 2),
            ReviewLabelCount(label: "correctness", count: 119),
            ReviewLabelCount(label: "duplication", count: 4),
            ReviewLabelCount(label: "edgecase", count: 65),
            ReviewLabelCount(label: "tests", count: 34),
            ReviewLabelCount(label: "deferred_scope", count: 12),
        ]
        XCTAssertEqual(
            TokenUsageReviewFormatter.categorySummary(categories),
            "Correctness: 119; Edgecase: 65; Tests: 34 (+3 more)"
        )
        XCTAssertEqual(
            TokenUsageReviewFormatter.categoryTooltip(categories),
            "Correctness: 119\nEdgecase: 65\nTests: 34\nDeferred Scope: 12\nDuplication: 4\nArchitecture: 2"
        )
        XCTAssertEqual(TokenUsageReviewFormatter.categorySummary([]), "None recorded")
        XCTAssertNil(TokenUsageReviewFormatter.categoryTooltip([]))

        let emptySeverity = SeverityCounts(critical: 0, high: 0, medium: 0, low: 0)
        let emptyRemediation = RemediationYield(minted: 0, stillOpen: 0, changedCode: 0, merged: 0, changedCodeAndMerged: 0)
        let r1 = ReviewYieldRoleRow(
            role: "claude_reviewer",
            reviews: 1,
            unreadableReports: 0,
            findings: 10,
            bySeverity: emptySeverity,
            passingGate: 1,
            passingOnAlwaysOnCategoryOnly: 0,
            byCategory: categories,
            revisions: emptyRemediation,
            followups: emptyRemediation
        )
        let r2 = ReviewYieldRoleRow(
            role: "supervisor",
            reviews: 1,
            unreadableReports: 0,
            findings: 5,
            bySeverity: emptySeverity,
            passingGate: 1,
            passingOnAlwaysOnCategoryOnly: 0,
            byCategory: [ReviewLabelCount(label: "tests", count: 10), ReviewLabelCount(label: "regression", count: 7)],
            revisions: emptyRemediation,
            followups: emptyRemediation
        )
        let rolesTable = TokenUsageReviewFormatter.roles([r1, r2])
        XCTAssertEqual(rolesTable.rows[0].last, "Correctness: 119; Edgecase: 65; Tests: 34 (+3 more)")
        XCTAssertEqual(rolesTable.tooltip(row: 0, column: 10), TokenUsageReviewFormatter.categoryTooltip(categories))
        XCTAssertEqual(rolesTable.rows[1].last, "Tests: 10; Regression: 7")

        let breakdown = TokenUsageReviewFormatter.roleCategories([r1, r2])
        XCTAssertEqual(breakdown?.headers, ["Category", "Claude Reviewer", "Supervisor", "Total"])
        XCTAssertEqual(breakdown?.rows.first, ["Correctness", "119", "0", "119"])
        XCTAssertEqual(breakdown?.rows[2], ["Tests", "34", "10", "44"])
        XCTAssertEqual(breakdown?.rows.last, ["Architecture", "2", "0", "2"])
    }

    func testRenderLongCategoriesAtDefaultWidth() throws {
        var payload = try fixturePayload()
        let longCategories: [[String: Any]] = [
            ["label": "architecture", "count": 2],
            ["label": "correctness", "count": 119],
            ["label": "duplication", "count": 4],
            ["label": "edgecase", "count": 65],
            ["label": "tests", "count": 34],
            ["label": "readability", "count": 18],
            ["label": "deferred_scope", "count": 12],
            ["label": "agent_isms", "count": 9],
            ["label": "regression", "count": 6],
        ]
        var arms = try XCTUnwrap(payload["arms"] as? [[String: Any]])
        var phases = try XCTUnwrap(arms[0]["phases"] as? [[String: Any]])
        var roles = try XCTUnwrap(phases[0]["roles"] as? [[String: Any]])
        roles[0]["by_category"] = longCategories
        roles[1]["by_category"] = longCategories
        phases[0]["roles"] = roles
        arms[0]["phases"] = phases
        payload["arms"] = arms
        let report = try XCTUnwrap(ReviewYieldReport.parse(payload))
        let rejectionReport = try rejections()
        for section in ReviewYieldSection.allCases {
            let view = TokenUsageReviewView(
                state: UsageRequestState(report: report),
                rejections: UsageRequestState(report: rejectionReport),
                connected: true,
                product: .constant(nil),
                products: [("product", "Example product")],
                reveal: { _, _ in },
                section: section
            )
            try render(view, name: "review-default-width-\(section.id)", width: 1180, height: 1100)
        }
        let phasesView = TokenUsageReviewView(
            state: UsageRequestState(report: report),
            rejections: UsageRequestState(report: rejectionReport),
            connected: true,
            product: .constant(nil),
            products: [("product", "Example product")],
            reveal: { _, _ in },
            section: .phases
        )
        try render(phasesView, name: "review-min-width-Phases and roles", width: 900, height: 1100)
    }

    func testRenderWindowNavigation() throws {
        let model = ChatViewModel(socketPath: "/tmp/boss-review-window-\(UUID().uuidString).sock")
        try render(TokenUsageWindow(chatModel: model), name: "token-usage-navigation")
    }

    private func render<V: View>(_ view: V, name: String, width: CGFloat = 1400, height: CGFloat = 1500) throws {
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

    private func fixture() throws -> ReviewYieldReport {
        try XCTUnwrap(ReviewYieldReport.parse(try fixturePayload()))
    }

    private func emptyScope() throws -> ReviewScopeStatsReport {
        try XCTUnwrap(UsageWireDecoder.decode(ReviewScopeStatsReport.self, from: [
            "products": [], "rows": [], "totals": [
                "decisions_raised": 0, "findings_held": 0,
                "by_trigger": ["a": 0, "b": 0, "c": 0, "d": 0],
                "by_answer": ["in_scope": 0, "dropped": 0, "follow_up": 0, "unanswered": 0],
                "by_trigger_answer": [:], "trigger_rates": [:], "answer_rates": [:],
            ],
        ]))
    }

    private func fixturePayload() throws -> [String: Any] {
        let remediation: [String: Any] = ["minted": 4, "changed_code": 3, "merged": 2, "changed_code_and_merged": 1, "still_open": 1]
        let post: [String: Any] = ["batches": 6, "verdicts": 5, "findings": 12, "critical_or_high_findings": 3, "passed_gate": 4, "remediation": remediation, "from_critical_or_high": remediation]
        let role: [String: Any] = ["role": "claude_reviewer", "reviews": 7, "unreadable_reports": 1, "findings": 12, "by_severity": ["critical": 1, "high": 2, "medium": 5, "low": 4], "passing_gate": 4, "passing_on_always_on_category_only": 1, "by_category": [["label": "correctness", "count": 8], ["label": "tests", "count": 4]], "revisions": remediation, "followups": remediation]
        var second = role
        second["role"] = "supervisor"
        let decisions: [String: Any] = ["remediations_without_source_attribution": 1, "verdicts": 6, "unreadable_verdicts": 1, "passed_gate": 4, "passed_on_critical_or_high": 3, "passed_on_always_on_category_only": 1, "gate_outcomes": [["label": "completed_with_findings", "count": 4]], "revisions": remediation, "followups": remediation, "from_critical_or_high": remediation, "from_always_on_category_only": remediation]
        let arm: [String: Any] = ["arm": "treatment", "batches": 8, "phases": [["phase": "pre_merge_round_1", "batches": 8, "batches_without_verdict": 2, "roles": [role, second], "decisions": decisions]], "deep": ["pre_merge_batches": 3, "post_merge_batches": 2, "no_current_criterion": 1, "unreadable_classifications": 1, "criteria": [["criterion": "changed_lines", "rule": "More than 1000 changed lines", "pre_merge_batches": 3, "post_merge": post]]], "post_merge_eligibility": ["rule": "Stored size rule", "stays_eligible": post, "would_be_excluded": post, "unknown_size": post]]
        var control = arm
        control["arm"] = "control"
        let answers = ["in_scope": 1, "dropped": 0, "follow_up": 0, "unanswered": 1]
        let bucket: [String: Any] = ["decisions_raised": 1, "findings_held": 2, "median_time_to_answer_secs": 60, "by_trigger": ["a": 2, "b": 0, "c": 2, "d": 0], "by_answer": answers, "by_trigger_answer": ["a": answers, "c": answers], "trigger_rates": ["a": 1.0, "b": 0.0, "c": 1.0, "d": 0.0], "answer_rates": ["in_scope": 0.5, "dropped": 0.0, "follow_up": 0.0, "unanswered": 0.5]]
        var product = bucket
        product["product_id"] = "product"
        product["product_name"] = "Example product"
        product["product_slug"] = "example"
        let held: [String: Any] = ["id": "held", "product_id": "product", "work_item_id": "work", "work_item_name": "Repair synchronization", "pr_url": "https://github.com/example/repo/pull/1", "finding_id": "C1", "finding_title": "Reconcile existing stored rows", "scope_reason": "A+C", "answer": "unanswered", "raised_at": 100]
        return ["generated_at_epoch_s": 300, "since_epoch_s": 100, "until_epoch_s": 200, "experiment": "batched_search", "arms": [arm, control], "notes": ["Recent remediation outcomes are lower bounds while work is still open."], "scope_decisions": ["since_epoch_s": 100, "until_epoch_s": 199, "totals": bucket, "products": [product], "rows": [held]]]
    }

    private func rejections() throws -> FindingDispositionReport {
        let group: [String: Any] = ["key": "rejected_premise", "findings": 8, "rejected": 2, "rejection_rate": 0.25]
        let pending: [String: Any] = ["id": "pending", "work_item_id": "revision", "work_item_name": "Repair synchronization", "product_id": "product", "pr_url": "https://github.com/example/repo/pull/1", "review_round": 1, "finding_id": "C1", "severity": "high", "reviewer_sources": ["claude-1"], "disposition": "rejected_premise", "evidence": "The fixture proves no persisted rows exist before synchronization.", "triggered_confirmation": true, "created_at": "100"]
        var answered = pending
        answered["id"] = "answered"
        answered["finding_id"] = "C2"
        answered["owner_answer"] = "overturned"
        return try XCTUnwrap(FindingDispositionReport.parse(["rows": [pending, answered], "stats": ["findings_total": 8, "rejected_total": 2, "rejection_rate": 0.25, "by_product": [["key": "product", "findings": 8, "rejected": 2, "rejection_rate": 0.25]], "by_disposition": [group], "by_severity": [group], "by_source": [group], "confirmations": ["raised": 2, "confirmed": 0, "overturned": 1, "pending": 1, "overturn_rate": 1.0]]]))
    }
}
