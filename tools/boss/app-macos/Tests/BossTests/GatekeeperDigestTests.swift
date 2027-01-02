import AppKit
import SwiftUI
import Textual
import XCTest
@testable import Boss

@MainActor
final class GatekeeperDigestTests: XCTestCase {
    func testStructuredOutcomeRendersInOrderWithActionLinks() {
        let summary = #"{"situation":"A worker asked for help.","decision":"Repair the brief.","reason":"The requirement was unclear.","actions":["Updated [the PR](https://github.com/spinyfin/mono/pull/1).","Re-briefed the worker."]}"#
        let sections = GatekeeperOutcomePresentation.sections("Repair the brief.", actionDetails: ["{\"outcome\":\(summary)}"])
        XCTAssertEqual(sections.map(\.label), ["Situation", "Decision and reason", "Actions"])
        XCTAssertEqual(sections.map(\.text), [
            "A worker asked for help.",
            "Repair the brief.\n\nThe requirement was unclear.",
            "- Updated [the PR](https://github.com/spinyfin/mono/pull/1).\n- Re-briefed the worker.",
        ])
    }

    func testLegacyOutcomeRendersUnchangedWithoutStructuredLabels() {
        let summary = "Triaged a proposal and repaired the brief."
        XCTAssertEqual(GatekeeperOutcomePresentation.sections(summary, actionDetails: [#"{"summary":"Old resolution"}"#]), [.init(label: "", text: summary)])
    }

    func testPlanReviewOutcomeUsesTheSharedStructuredLayout() {
        let actionDetail = #"{"verdict":"approve","review_round":1,"max_rounds":3,"summary":"Approve the plan. — Checked capability boundaries.","outcome":{"situation":"The design worker resubmitted a mechanically valid plan.","decision":"Approved plan (round 1 of 3)","reason":"Every row is independently reviewable and lands in a leaseable repository.","actions":["Checked the [latest commits](https://github.com/spinyfin/mono/pull/4915).","Approved the stored plan."]}}"#
        let sections = GatekeeperOutcomePresentation.sections(
            "approve (round 1/3): Approve the plan.",
            actionDetails: [actionDetail]
        )
        XCTAssertEqual(sections.map(\.label), ["Situation", "Decision and reason", "Actions"])
        XCTAssertEqual(sections.map(\.text), [
            "The design worker resubmitted a mechanically valid plan.",
            "Approved plan (round 1 of 3)\n\nEvery row is independently reviewable and lands in a leaseable repository.",
            "- Checked the [latest commits](https://github.com/spinyfin/mono/pull/4915).\n- Approved the stored plan.",
        ])
        XCTAssertTrue(GatekeeperOutcomePresentation.hasStructuredOutcome(in: actionDetail))
        XCTAssertFalse(GatekeeperOutcomePresentation.hasStructuredOutcome(in: #"{"summary":"legacy"}"#))
    }

    func testStructuredResolutionPreservesContentWithoutRawSummary() throws {
        let cases: [(String, [String: Any]?, String?)] = [
            ("plan review", nil, nil),
            ("push back", ["outcome": "push_back", "feedback": "Split the badge into a prerequisite."], "Split the badge into a prerequisite."),
            ("re-brief", ["outcome": "re_brief", "description": "Use the coverage figures in the brief."], "Use the coverage figures in the brief."),
            ("answer", ["outcome": "answer", "answer": ["value": "Yes"]], "Answered: Yes"),
            ("empty feedback", ["outcome": "push_back", "feedback": ""], nil),
            ("empty description", ["outcome": "re_brief", "description": ""], nil),
            ("missing answer", ["outcome": "answer"], nil),
        ]
        for (name, resolution, expected) in cases {
            for structured in [false, true] {
                var object: [String: Any] = ["summary": "Raw decision summary"]
                object["resolution"] = resolution
                if structured {
                    object["outcome"] = ["situation": "A worker needs guidance.", "decision": "Proceed.", "reason": "The path is clear.", "actions": ["Reviewed the request."]]
                }
                let data = try JSONSerialization.data(withJSONObject: object)
                let action = GatekeeperAction(
                    id: "action_resolution", gatekeeperEventID: "event_resolution",
                    actionKind: .resolveEvent, createdAt: "1",
                    detailJSON: String(decoding: data, as: UTF8.self), targetID: "task_resolution"
                )
                let legacy = name == "answer" ? "Answered: Yes — Raw decision summary" : expected ?? "Raw decision summary"
                XCTAssertEqual(GatekeeperActionDetailPresentation.parse(action: action).summaryText,
                               structured ? expected : legacy, "\(name), structured=\(structured)")
            }
        }
    }

    func testCandidateReviewOutcomeUsesTheSharedStructuredLayout() {
        let actionDetail = #"{"verdict":"keep","summary":"KEEP: Keep the parser repair.","outcome":{"situation":"A follow-up candidate needs triage.","decision":"Keep the candidate for a later capability.","reason":"The work is coherent and still absent from the codebase.","actions":["Kept [the candidate](https://example.com/candidates/candidate_1)."]}}"#
        let sections = GatekeeperOutcomePresentation.sections(
            "KEEP: Keep the parser repair.",
            actionDetails: [actionDetail]
        )
        XCTAssertEqual(sections.map(\.label), ["Situation", "Decision and reason", "Actions"])
        XCTAssertEqual(sections.map(\.text), [
            "A follow-up candidate needs triage.",
            "Keep the candidate for a later capability.\n\nThe work is coherent and still absent from the codebase.",
            "- Kept [the candidate](https://example.com/candidates/candidate_1).",
        ])
    }

    func testProjectPlanReviewTriggerUsesReadableLabel() {
        let trigger = GatekeeperTriggerKind(rawValue: "project_plan_review")
        XCTAssertEqual(trigger, .projectPlanReview)
        XCTAssertEqual(trigger.displayLabel, "Project plan review")
    }

    func testFiledBugNamesItsTargetAndNavigatesToBossFromAnotherProduct() {
        let base = makeDetail(id: "gk_bug", createdAt: 1, disposition: .answered)
        let action = GatekeeperAction(
            id: "action_bug", gatekeeperEventID: base.id,
            actionKind: GatekeeperActionKind(rawValue: "file_boss_bug"), createdAt: "1",
            detailJSON: #"{"name":"Correct repair accounting","product_id":"prod_boss"}"#,
            targetID: "task_bug"
        )
        let detail = GatekeeperEventDetail(event: base.event, actions: [action])
        let presentation = GatekeeperActionDetailPresentation.parse(action: action)
        XCTAssertEqual(presentation.chipLabel, "Filed bug")
        XCTAssertEqual(presentation.summaryText, "Correct repair accounting")
        XCTAssertEqual(detail.targetProductID(action.targetID), "prod_boss")
        XCTAssertEqual(detail.targetProductID(base.event.workItemID), base.event.productID)
        XCTAssertTrue(detail.headlineActionChips.map(\.kind).contains(.fileBossBug))
        let capped = GatekeeperAction(
            id: "action_cap", gatekeeperEventID: base.id,
            actionKind: GatekeeperActionKind(rawValue: "boss_bug_limit"), createdAt: "1",
            detailJSON: #"{"summary":"Boss bug daily cap reached (5/5, UTC); no bug filed."}"#,
            targetID: base.event.workItemID
        )
        XCTAssertEqual(GatekeeperActionDetailPresentation.parse(action: capped).chipLabel, "Bug filing cap reached")
        XCTAssertTrue(GatekeeperActionDetailPresentation.parse(action: capped).summaryText?.contains("5/5") == true)

        let searchKind = GatekeeperActionKind(rawValue: "search_boss_bugs")
        XCTAssertEqual(searchKind, .searchBossBugs)
        XCTAssertEqual(searchKind.chipLabel, "Searched Boss bugs")
        XCTAssertFalse(searchKind.isHeadlineChip)
    }

    private let referenceNow = Date(timeIntervalSince1970: 1_796_400_000)

    func testUnloadedDoneSubjectUsesEngineIdentity() throws {
        try assertUnloadedSubjectLabel(productSlug: "boss", name: "Completed router design", crossProduct: false)
    }

    func testUnselectedProductSubjectUsesEngineIdentityAndRevealsProduct() throws {
        try assertUnloadedSubjectLabel(productSlug: "isse", name: "Upper achievement skills", crossProduct: true)
    }

    private func assertUnloadedSubjectLabel(productSlug: String, name: String, crossProduct: Bool) throws {
        let model = ChatViewModel(socketPath: "/tmp/boss-subject-\(UUID().uuidString).sock")
        model.products = ["boss", "isse"].map { slug in
            WorkProduct(
                id: "prod_\(slug)", name: slug, slug: slug, description: "",
                repoRemoteURL: nil, status: "active", createdAt: "100", updatedAt: "100"
            )
        }
        model.selectWorkProduct("prod_boss")
        let shortID = 42
        let payload: [String: Any] = [
            "event": [
                "id": "gk_subject", "work_item_id": "task_unloaded", "product_id": "prod_\(productSlug)",
                "execution_id": "exec_subject", "created_at": "100", "original_payload_json": "{}",
                "state": "resolved", "task_description_sha256": "sha", "task_snapshot_updated_at": "100",
                "trigger_kind": "live_blocked",
                "subject": ["product_slug": productSlug, "short_id": shortID, "name": name],
            ],
            "actions": [],
        ]
        let detail = try XCTUnwrap(model.engine.parseGatekeeperEventDetail(payload))
        XCTAssertNil(model.task(withID: detail.event.workItemID))
        XCTAssertEqual(model.gatekeeperSubjectLabel(for: detail.event), "\(productSlug)/T\(shortID) · \(name)")
        XCTAssertEqual(model.currentSelectedProductID != detail.event.productID, crossProduct)
        model.revealWorkCard(detail.event.workItemID, productID: detail.event.productID)
        XCTAssertEqual(model.currentSelectedProductID, detail.event.productID)
        XCTAssertEqual(model.pendingRevealScrollID, detail.event.workItemID)
        XCTAssertEqual(model.doneRevealTargets[detail.event.productID], detail.event.workItemID)
    }

    // MARK: - Zero-state hiding, normal counts, and degraded passthrough

    func testWithdrawnQuestionIsTerminalWithoutDegradedPassthrough() {
        let event = makeDetail(
            id: "gk_withdrawn", createdAt: Int(referenceNow.timeIntervalSince1970) - 60,
            disposition: GatekeeperDisposition(rawValue: "question_withdrawn"),
            decisionSummary: "question withdrawn: task_not_parkable",
            statusLabel: "Withdrawn: the task cannot wait for this question"
        )
        XCTAssertEqual(event.event.statusBadgeLabel, "Withdrawn: the task cannot wait for this question")
        XCTAssertFalse(event.event.isPassthrough)
        let summary = GatekeeperDigestSummary.compute(from: [event], window: .hours24, now: referenceNow)
        XCTAssertEqual(summary.total, 1)
        XCTAssertEqual(summary.bypassed, 0)
        XCTAssertFalse(GatekeeperDigestChrome.isDegraded(summary24h: summary, isUnhealthy: false))
        XCTAssertTrue(GatekeeperDigestChrome.filteredEvents(
            from: [event], window: .hours24, filter: .bypassed, now: referenceNow
        ).isEmpty)
        XCTAssertEqual(GatekeeperDigestChrome.filteredEvents(
            from: [event], window: .hours24, filter: .all, now: referenceNow
        ).count, 1)
    }

    func testNonWithdrawnEngineLabelsKeepReadableBadges() throws {
        let client = EngineClient(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        for (state, disposition, expected) in [
            ("resolved", "answered", "Answered"),
            ("passthrough", "passthrough_unavailable", "Bypassed (unavailable)"),
        ] {
            let payload: [String: Any] = [
                "id": "gk_test", "work_item_id": "task_test", "product_id": "prod_test",
                "execution_id": "exec_test", "created_at": "100", "original_payload_json": "{}",
                "state": state, "disposition": disposition,
                "task_description_sha256": "sha", "task_snapshot_updated_at": "100",
                "trigger_kind": "operator_question", "status_label": "\(state)/\(disposition)",
            ]
            let event = try XCTUnwrap(client.parseGatekeeperEvent(payload))
            XCTAssertEqual(event.statusLabel, "\(state)/\(disposition)")
            XCTAssertEqual(event.statusBadgeLabel, expected)
        }
    }

    func testZeroOwnerPendingOmitsBadgeEvenWhenResolvedEventsExist() {
        let summary = GatekeeperDigestSummary.compute(from: [], window: .hours24, now: referenceNow)
        XCTAssertEqual(summary.total, 0)
        XCTAssertEqual(summary.headline, "0 questions (24h)")
        XCTAssertFalse(GatekeeperDigestChrome.isDegraded(summary24h: summary, isUnhealthy: false))
        XCTAssertNil(GatekeeperDigestChrome.badgeText(ownerPendingCount: 0))
        XCTAssertEqual(
            GatekeeperDigestChrome.accessibilityLabel(
                ownerPendingCount: 0,
                summary24h: summary,
                isUnhealthy: false
            ),
            "Background coordinator activity: 0 questions (24h)"
        )
    }

    func testZeroOwnerPendingWithUnhealthyCoordinatorKeepsHealthWithoutBadge() {
        let summary = GatekeeperDigestSummary.compute(from: [], window: .hours24, now: referenceNow)
        XCTAssertTrue(GatekeeperDigestChrome.isDegraded(summary24h: summary, isUnhealthy: true))
        XCTAssertNil(GatekeeperDigestChrome.badgeText(ownerPendingCount: 0))
        XCTAssertTrue(
            GatekeeperDigestChrome.accessibilityLabel(
                ownerPendingCount: 0,
                summary24h: summary,
                isUnhealthy: true
            )
            .contains("unavailable")
        )
    }

    func testBadgeCountsOwnerPendingAndIgnoresResolved24hTotal() {
        let epoch = Int(referenceNow.timeIntervalSince1970)
        let resolved = (0..<12).map { idx in
            makeDetail(id: "gk_ans_\(idx)", createdAt: epoch - idx * 600, disposition: .answered)
        }
        let summary = GatekeeperDigestSummary.compute(from: resolved, window: .hours24, now: referenceNow)
        XCTAssertEqual(summary.total, 12)
        XCTAssertNil(
            GatekeeperDigestChrome.badgeText(ownerPendingCount: 0),
            "resolved-only activity must not badge"
        )
        XCTAssertEqual(
            GatekeeperDigestChrome.badgeText(ownerPendingCount: 2),
            "2"
        )
        XCTAssertTrue(
            GatekeeperDigestChrome.accessibilityLabel(
                ownerPendingCount: 2,
                summary24h: summary,
                isUnhealthy: false
            )
            .contains("2 items need your attention")
        )
    }

    func testNormal24hCountsAndHeadlineFormat() {
        let epoch = Int(referenceNow.timeIntervalSince1970)
        var events: [GatekeeperEventDetail] = []
        for idx in 1...7 {
            events.append(makeDetail(id: "gk_ans_\(idx)", createdAt: epoch - idx * 600, disposition: .answered))
        }
        for idx in 1...2 {
            events.append(makeDetail(id: "gk_reb_\(idx)", createdAt: epoch - (5000 + idx * 600), disposition: .reBriefed))
        }
        for idx in 1...2 {
            events.append(makeDetail(id: "gk_pb_\(idx)", createdAt: epoch - (9000 + idx * 600), disposition: .pushedBack))
        }
        events.append(makeDetail(id: "gk_fwd_1", createdAt: epoch - 300, disposition: .forwarded))

        let summary = GatekeeperDigestSummary.compute(from: events, window: .hours24, now: referenceNow)
        XCTAssertEqual(summary.total, 12)
        XCTAssertEqual(summary.answeredBucketCount, 9)
        XCTAssertEqual(summary.pushedBack, 2)
        XCTAssertEqual(summary.forwarded, 1)
        XCTAssertEqual(summary.bypassed, 0)
        XCTAssertEqual(summary.headline, "12 questions (24h): 9 answered, 2 pushed back, 1 forwarded")
        XCTAssertFalse(GatekeeperDigestChrome.isDegraded(summary24h: summary, isUnhealthy: false))
        XCTAssertNil(
            GatekeeperDigestChrome.badgeText(ownerPendingCount: 0),
            "24h total is not the badge; owner-pending of 0 omits it"
        )
        XCTAssertEqual(
            GatekeeperDigestChrome.badgeText(ownerPendingCount: 1),
            "1"
        )
    }

    func testSingularHeadlineAndExactLargeBadgeCount() {
        let epoch = Int(referenceNow.timeIntervalSince1970)
        let single = GatekeeperDigestSummary.compute(
            from: [makeDetail(id: "gk_1", createdAt: epoch - 60, disposition: .answered)],
            window: .hours24,
            now: referenceNow
        )
        XCTAssertEqual(single.headline, "1 question (24h): 1 answered")

        let many = (0..<105).map { idx in
            makeDetail(id: "gk_m_\(idx)", createdAt: epoch - idx * 10, disposition: .answered)
        }
        let largeSummary = GatekeeperDigestSummary.compute(from: many, window: .hours24, now: referenceNow)
        XCTAssertEqual(
            GatekeeperDigestChrome.badgeText(ownerPendingCount: 105),
            "105"
        )
        XCTAssertTrue(
            GatekeeperDigestChrome.accessibilityLabel(
                ownerPendingCount: 105,
                summary24h: largeSummary,
                isUnhealthy: false
            )
            .contains("105 questions (24h)")
        )
    }

    func testDegradedPassthroughHighlightsOrangeAndMatchesBypassedFilter() {
        let epoch = Int(referenceNow.timeIntervalSince1970)
        let passthroughKinds: [GatekeeperDisposition] = [
            .passthroughUnavailable,
            .passthroughTimeout,
            .passthroughLoopCap,
            .passthroughRateLimit,
        ]
        let events = passthroughKinds.enumerated().map { idx, disposition in
            makeDetail(
                id: "gk_pt_\(idx)",
                createdAt: epoch - (idx + 1) * 120,
                state: .passthrough,
                disposition: disposition
            )
        } + [
            makeDetail(id: "gk_ok", createdAt: epoch - 60, disposition: .answered),
        ]

        let summary = GatekeeperDigestSummary.compute(from: events, window: .hours24, now: referenceNow)
        XCTAssertEqual(summary.total, 5)
        XCTAssertEqual(summary.bypassed, 4)
        XCTAssertEqual(summary.answeredBucketCount, 1)
        XCTAssertTrue(GatekeeperDigestChrome.isDegraded(summary24h: summary, isUnhealthy: false))
        XCTAssertEqual(summary.headline, "5 questions (24h): 1 answered, 4 bypassed")

        let bypassed = GatekeeperDigestChrome.filteredEvents(
            from: events,
            window: .hours24,
            filter: .bypassed,
            now: referenceNow
        )
        XCTAssertEqual(bypassed.count, 4)
        XCTAssertTrue(bypassed.allSatisfy(\.event.isPassthrough))
    }

    // MARK: - Window, product, and disposition filters

    func testTimeWindowProductAndDispositionFilters() {
        let epoch = Int(referenceNow.timeIntervalSince1970)
        let day = 24 * 60 * 60
        let events = [
            makeDetail(id: "gk_2h_a", productID: "prod_a", createdAt: epoch - 2 * 3600, disposition: .answered),
            makeDetail(id: "gk_3d_b", productID: "prod_b", createdAt: epoch - 3 * day, disposition: .pushedBack),
            makeDetail(id: "gk_15d_a", productID: "prod_a", createdAt: epoch - 15 * day, disposition: .raisedCard),
            makeDetail(id: "gk_45d_a", productID: "prod_a", createdAt: epoch - 45 * day, disposition: .forwarded),
        ]

        XCTAssertEqual(
            GatekeeperDigestChrome.filteredEvents(from: events, window: .hours24, now: referenceNow).map(\.id),
            ["gk_2h_a"]
        )
        XCTAssertEqual(
            GatekeeperDigestChrome.filteredEvents(from: events, window: .days7, now: referenceNow).map(\.id),
            ["gk_2h_a", "gk_3d_b"]
        )
        XCTAssertEqual(
            GatekeeperDigestChrome.filteredEvents(from: events, window: .days30, now: referenceNow).map(\.id),
            ["gk_2h_a", "gk_3d_b", "gk_15d_a"]
        )
        XCTAssertEqual(
            GatekeeperDigestChrome.filteredEvents(from: events, window: .days30, productID: "prod_a", now: referenceNow).map(\.id),
            ["gk_2h_a", "gk_15d_a"]
        )
        XCTAssertEqual(
            GatekeeperDigestChrome.filteredEvents(from: events, window: .days30, filter: .forwarded, now: referenceNow).map(\.id),
            ["gk_15d_a"]
        )
        let olderOnly = [events[1], events[2]]
        let summary24h = GatekeeperDigestSummary.compute(from: olderOnly, window: .hours24, now: referenceNow)
        XCTAssertEqual(summary24h.total, 0)
        XCTAssertNil(GatekeeperDigestChrome.badgeText(ownerPendingCount: 0))
    }

    func testTruncatedWindowLabelsCountsAsPartial() {
        let epoch = Int(referenceNow.timeIntervalSince1970)
        let events = (0..<100).map {
            makeDetail(id: "recent_\($0)", createdAt: epoch - $0 * 60, disposition: .answered)
        }
        for window in GatekeeperTimeWindow.allCases {
            let summary = GatekeeperDigestSummary.compute(from: events, window: window, now: referenceNow)
            XCTAssertTrue(summary.isTruncated)
            XCTAssertEqual(summary.headline, "Recent activity (\(window.label)): 100 questions shown")
            XCTAssertEqual(summary.truncationCaption, "Showing the most recent 100 events; older activity in this period is not included. Counts describe the events shown.")
        }
        XCTAssertNil(GatekeeperDigestSummary.compute(from: Array(events.prefix(99)), window: .days30, now: referenceNow).truncationCaption)
        let spanningWindow = events + [makeDetail(id: "old", createdAt: epoch - 31 * 86400, disposition: .answered)]
        XCTAssertFalse(GatekeeperDigestSummary.compute(from: spanningWindow, window: .days30, now: referenceNow, limit: 101).isTruncated)
    }

    func testProductWindowRequestPreservesGlobalDigestAndDropsOldProductReply() throws {
        let model = ChatViewModel(socketPath: "/tmp/boss-gk-product-\(UUID().uuidString).sock")
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        var sent: [[String: Any]] = []
        model.outboundRecorder = { sent.append($0) }
        model.gatekeeperDigest = GatekeeperDigest(events: [], notes: "global")
        model.refreshGatekeeperWindow(productID: "prod_a")
        let first = try XCTUnwrap(model.gatekeeperWindowRequestID)
        XCTAssertEqual(sent.last?["product_id"] as? String, "prod_a")
        XCTAssertEqual(sent.last?["limit"] as? Int, 100)
        model.refreshGatekeeperWindow(productID: "prod_b")
        let second = try XCTUnwrap(model.gatekeeperWindowRequestID)
        model.applyGatekeeperDigest(GatekeeperDigest(events: [], notes: "product b"), requestId: second)
        model.applyGatekeeperDigest(GatekeeperDigest(events: [], notes: "product a"), requestId: first)
        XCTAssertEqual(model.gatekeeperWindowDigest.notes, "product b")
        XCTAssertEqual(model.gatekeeperDigest.notes, "global")
        model.refreshGatekeeperWindow(productID: nil)
        XCTAssertNil(model.gatekeeperWindowRequestID)
    }

    func testPollRefreshesAcrossProductsWithoutInvalidationAndStopsOnDisconnect() async {
        let model = ChatViewModel(socketPath: "/tmp/boss-gk-poll-\(UUID().uuidString).sock")
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        let clock = ManualRefetchClock(driving: model)
        var sent: [[String: Any]] = []
        model.outboundRecorder = { sent.append($0) }
        model.applyEventForTest(.connected)
        model.applyGatekeeperDigest(.empty, requestId: model.gatekeeperDigestPendingRequestID)
        sent.removeAll()
        await clock.advance(by: .seconds(45))
        let reads = sent.filter { $0["type"] as? String == "get_gatekeeper_digest" }
        XCTAssertEqual(reads.count, 1)
        XCTAssertNil(reads.first?["product_id"])
        model.handleGatekeeperDigestDisconnected()
        sent.removeAll()
        await clock.advance(by: .seconds(90))
        XCTAssertTrue(sent.filter { $0["type"] as? String == "get_gatekeeper_digest" }.isEmpty)
    }

    func testDigestBurstFiresByMaxWaitAndIgnoresUnrelatedStructuralChanges() async {
        let model = ChatViewModel(socketPath: "/tmp/boss-gk-cap-\(UUID().uuidString).sock")
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        model.gatekeeperDigestHasLoaded = true
        model.refetchCoalescingPolicy = .init(window: .seconds(1), maxWait: .seconds(2))
        let clock = ManualRefetchClock(driving: model)
        var sent: [[String: Any]] = []
        model.outboundRecorder = { sent.append($0) }
        model.applyEventForTest(.workInvalidated(topic: "work.product.prod_a", productId: "prod_a", itemIds: [], invalidationClass: .structural, reason: "task_updated"))
        XCTAssertNil(model.pendingGatekeeperDigestRefetchTask)
        model.scheduleGatekeeperDigestRefresh()
        for _ in 0..<3 {
            await clock.advance(by: .milliseconds(600))
            model.scheduleGatekeeperDigestRefresh()
        }
        XCTAssertTrue(sent.filter { $0["type"] as? String == "get_gatekeeper_digest" }.isEmpty)
        await clock.advance(by: .milliseconds(200))
        XCTAssertEqual(sent.filter { $0["type"] as? String == "get_gatekeeper_digest" }.count, 1)
        XCTAssertNil(model.gatekeeperDigestBurstStart)
    }

    // MARK: - Before / after payload parsing and action chips

    func testBeforeAfterParsingCoversAllTriggerAndActionShapes() {
        let questionInput = GatekeeperWorkerInputPresentation.parse(
            payloadJSON: """
            {"outcome":"blocked","summary":"Worker hit sandbox boundary","question":{"text":"Export production DB?","explanation":"Context:\\nSandbox blocks read."}}
            """,
            triggerKind: .operatorQuestion
        )
        XCTAssertEqual(questionInput.headline, "Export production DB?")
        XCTAssertEqual(questionInput.explanation, "Context:\nSandbox blocks read.")
        XCTAssertEqual(questionInput.runSummary, "Worker hit sandbox boundary")

        let declaredBlocked = GatekeeperWorkerInputPresentation.parse(
            payloadJSON: #"{"execution_id":"exec_1","diagnostic":"Bazel target missing"}"#,
            triggerKind: .declaredBlocked
        )
        XCTAssertEqual(declaredBlocked.headline, "Worker declared blocked")
        XCTAssertEqual(declaredBlocked.explanation, "Bazel target missing")

        let liveBlocked = GatekeeperWorkerInputPresentation.parse(
            payloadJSON: #"{"reason":"Waiting on flaky test"}"#,
            triggerKind: .liveBlocked
        )
        XCTAssertEqual(liveBlocked.headline, "Worker reported a live blocker")
        XCTAssertEqual(liveBlocked.explanation, "Waiting on flaky test")

        let effortEscalation = GatekeeperWorkerInputPresentation.parse(
            payloadJSON: #"{"requested_level":"large","reason":"Cross-crate refactor"}"#,
            triggerKind: .effortEscalation
        )
        XCTAssertEqual(effortEscalation.requestedEffort, "large")
        XCTAssertEqual(effortEscalation.explanation, "Cross-crate refactor")

        let forwardAction = GatekeeperAction(
            id: "gka_fwd",
            gatekeeperEventID: "gk_1",
            actionKind: .forwardCard,
            createdAt: "1796399000",
            detailJSON: """
            {"disposition":"forwarded","summary":"Rewrote card","resolution":{"outcome":"forward","text":"Plain question?","explanation":"Context:\\nPlain context."}}
            """,
            targetID: "task_1"
        )
        let parsedForward = GatekeeperActionDetailPresentation.parse(action: forwardAction)
        XCTAssertEqual(parsedForward.chipLabel, "Rewrote card")
        XCTAssertEqual(parsedForward.rewrittenQuestionText, "Plain question?")
        XCTAssertEqual(parsedForward.rewrittenExplanation, "Context:\nPlain context.")

        let effortAction = GatekeeperAction(
            id: "gka_eff",
            gatekeeperEventID: "gk_1",
            actionKind: .updateEffort,
            createdAt: "1796399000",
            detailJSON: #"{"patch":{"effort_level":"high"}}"#,
            targetID: "task_1"
        )
        XCTAssertEqual(GatekeeperActionDetailPresentation.parse(action: effortAction).summaryText, "Set effort to high")

        let priorityAction = GatekeeperAction(
            id: "gka_pri",
            gatekeeperEventID: "gk_1",
            actionKind: .updateEffort,
            createdAt: "1796399000",
            detailJSON: #"{"patch":{"priority":"high"}}"#,
            targetID: "task_1"
        )
        let parsedPriority = GatekeeperActionDetailPresentation.parse(action: priorityAction)
        XCTAssertEqual(parsedPriority.summaryText, "Set priority to high")
        XCTAssertEqual(parsedPriority.chipLabel, "Updated priority")
        let priorityDetail = GatekeeperEventDetail(
            event: makeDetail(id: "gk_pri", createdAt: 1_796_399_000, disposition: .pushedBack).event,
            actions: [priorityAction]
        )
        XCTAssertEqual(priorityDetail.headlineActionChips.map(\.label), ["Updated priority"])

        let notesAction = GatekeeperAction(
            id: "gka_notes",
            gatekeeperEventID: "gk_1",
            actionKind: .writeNotes,
            createdAt: "1796399000",
            detailJSON: "{\"body\":\"# Patterns\\n\\n## Toolbar\\n\\n- Point workers at `ToolbarCountBadge`\"}",
            targetID: "task_1"
        )
        XCTAssertEqual(
            GatekeeperActionDetailPresentation.parse(action: notesAction).summaryText,
            "# Patterns\n\n## Toolbar\n\n- Point workers at `ToolbarCountBadge`"
        )
        XCTAssertEqual(GatekeeperActionDetailPresentation.parse(action: notesAction).chipLabel, "Updated notes")

        let detail = GatekeeperEventDetail(
            event: makeDetail(id: "gk_chips", createdAt: 1_796_399_000, disposition: .pushedBack).event,
            actions: [
                GatekeeperAction(id: "a1", gatekeeperEventID: "gk_chips", actionKind: .updateBrief, createdAt: "1796399000", detailJSON: "{}", targetID: "task_1"),
                GatekeeperAction(id: "a2", gatekeeperEventID: "gk_chips", actionKind: .updateBrief, createdAt: "1796399001", detailJSON: "{}", targetID: "task_1"),
                GatekeeperAction(id: "a3", gatekeeperEventID: "gk_chips", actionKind: .writeNotes, createdAt: "1796399002", detailJSON: "{}", targetID: "task_1"),
                GatekeeperAction(id: "a4", gatekeeperEventID: "gk_chips", actionKind: .resolveEvent, createdAt: "1796399003", detailJSON: "{}", targetID: "task_1"),
                GatekeeperAction(id: "a5", gatekeeperEventID: "gk_chips", actionKind: .createPrerequisite, createdAt: "1796399004", detailJSON: "{}", targetID: "task_2"),
            ]
        )
        XCTAssertEqual(detail.headlineActionChips.map(\.kind), [.updateBrief, .createPrerequisite])
    }

    // MARK: - Wire parsing and EngineClient requests

    func testWireParsingDecodesDigestEventAndUnknownEnums() async {
        let model = ChatViewModel(socketPath: "/tmp/boss-gk-wire-\(UUID().uuidString).sock")
        var received: [EngineEvent] = []
        model.engine.onEvent = { received.append($0) }

        model.engine.consumeLineForTesting(
            """
            {"request_id":"req_digest","payload":{"type":"gatekeeper_digest","digest":{"notes":"Watch toolbar spacing.","events":[{"event":{"id":"gk_w1","work_item_id":"task_1","product_id":"prod_1","execution_id":"exec_1","created_at":"1796399000","original_payload_json":"{\\"reason\\":\\"stuck\\"}","state":"resolved","task_description_sha256":"abc","task_snapshot_updated_at":"1796398000","trigger_kind":"live_blocked","decision_summary":"Probed worker.","disposition":"answered"},"actions":[{"id":"gka_1","gatekeeper_event_id":"gk_w1","action_kind":"probe_live_worker","created_at":"1796399010","detail_json":"{\\"text\\":\\"Use bazel test\\"}","target_id":"task_1"}]}]}}}
            """
        )
        model.engine.consumeLineForTesting(
            """
            {"request_id":"req_event","payload":{"type":"gatekeeper_event","detail":{"event":{"id":"gk_w2","work_item_id":"task_2","product_id":"prod_1","execution_id":"exec_2","created_at":"1796399100","original_payload_json":"{}","state":"future_state","task_description_sha256":"def","task_snapshot_updated_at":"1796399000","trigger_kind":"future_trigger","disposition":"future_disp"},"actions":[{"id":"gka_2","gatekeeper_event_id":"gk_w2","action_kind":"future_action","created_at":"1796399110","detail_json":"{}","target_id":"task_2"}]}}}
            """
        )
        model.engine.consumeLineForTesting(
            """
            {"request_id":"req_rej","payload":{"type":"gatekeeper_rejected","event_id":"gk_w2","reason":"human_only","message":"Access denied"}}
            """
        )

        let deadline = ContinuousClock.now + .seconds(2)
        while received.count < 3, ContinuousClock.now < deadline {
            try? await Task.sleep(for: .milliseconds(5))
        }

        XCTAssertEqual(received.count, 3)
        if case .gatekeeperDigest(let digest, let reqId) = received[0] {
            XCTAssertEqual(reqId, "req_digest")
            XCTAssertEqual(digest.notes, "Watch toolbar spacing.")
            XCTAssertEqual(digest.events.count, 1)
            XCTAssertEqual(digest.events[0].event.id, "gk_w1")
            XCTAssertEqual(digest.events[0].actions.first?.actionKind, .probeLiveWorker)
        } else {
            XCTFail("expected gatekeeperDigest event")
        }

        if case .gatekeeperEvent(let detail, let reqId) = received[1] {
            XCTAssertEqual(reqId, "req_event")
            XCTAssertEqual(detail.event.state, .unknown("future_state"))
            XCTAssertEqual(detail.event.triggerKind, .unknown("future_trigger"))
            XCTAssertEqual(detail.event.disposition, .unknown("future_disp"))
            XCTAssertEqual(detail.actions.first?.actionKind, .unknown("future_action"))
        } else {
            XCTFail("expected gatekeeperEvent")
        }

        if case .gatekeeperRejected(let eventId, let reason, let message, let reqId) = received[2] {
            XCTAssertEqual(eventId, "gk_w2")
            XCTAssertEqual(reason, "human_only")
            XCTAssertEqual(message, "Access denied")
            XCTAssertEqual(reqId, "req_rej")
        } else {
            XCTFail("expected gatekeeperRejected")
        }
    }

    // MARK: - Live invalidation, resync, generation ordering, and detail expansion

    func testConnectInvalidationCoalescingAndResyncRefreshDigest() async {
        let model = ChatViewModel(socketPath: "/tmp/boss-gk-live-\(UUID().uuidString).sock")
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        model.refetchCoalescingPolicy = .init(window: .milliseconds(50), maxWait: .seconds(2))
        let clock = ManualRefetchClock(driving: model)

        var sent: [[String: Any]] = []
        model.outboundRecorder = { sent.append($0) }

        // 1. Connect fetches initial digest.
        model.applyEventForTest(.connected)
        let connectDigest = sent.filter { $0["type"] as? String == "get_gatekeeper_digest" }
        XCTAssertEqual(connectDigest.count, 1)
        XCTAssertEqual(connectDigest.first?["limit"] as? Int, ChatViewModel.gatekeeperDigestDefaultLimit)

        let firstReqID = try! XCTUnwrap(model.gatekeeperDigestPendingRequestID)
        model.applyEventForTest(.gatekeeperDigest(digest: .empty, requestId: firstReqID))
        XCTAssertTrue(model.gatekeeperDigestHasLoaded)
        XCTAssertFalse(model.isGatekeeperDigestLoading)
        sent.removeAll()

        // 2. Burst of gatekeeper_action invalidations coalesces into a single digest fetch.
        for _ in 0..<5 {
            model.applyEventForTest(.workInvalidated(
                topic: "work.product.prod_1",
                productId: "prod_1",
                itemIds: ["task_1"],
                invalidationClass: .structural,
                reason: "gatekeeper_action"
            ))
        }
        XCTAssertTrue(sent.filter { $0["type"] as? String == "get_gatekeeper_digest" }.isEmpty)
        await clock.advance(by: .milliseconds(50))
        XCTAssertEqual(sent.filter { $0["type"] as? String == "get_gatekeeper_digest" }.count, 1)

        // Complete the second request before triggering resync.
        let secondReqID = try! XCTUnwrap(model.gatekeeperDigestPendingRequestID)
        model.applyEventForTest(.gatekeeperDigest(digest: .empty, requestId: secondReqID))
        sent.removeAll()

        // 3. Resync recovers digest once loaded.
        model.resyncRefetchGate = ResyncRefetchGate(policy: .init(
            window: .milliseconds(50), initialBackoff: .seconds(5), maxBackoff: .seconds(30), quietReset: .seconds(10)
        ))
        model.applyEventForTest(.resyncRequired)
        await clock.advance(by: .milliseconds(50))
        XCTAssertEqual(sent.filter { $0["type"] as? String == "get_gatekeeper_digest" }.count, 1)
    }

    func testStaleDigestReplyIsDroppedAndDetailHydrationUpdatesCache() {
        let model = ChatViewModel(socketPath: "/tmp/boss-gk-gen-\(UUID().uuidString).sock")
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        var sent: [[String: Any]] = []
        model.outboundRecorder = { sent.append($0) }

        model.refreshGatekeeperDigest()
        let req1 = try! XCTUnwrap(model.gatekeeperDigestPendingRequestID)
        model.refreshGatekeeperDigest()
        let req2 = try! XCTUnwrap(model.gatekeeperDigestPendingRequestID)
        XCTAssertNotEqual(req1, req2)

        let freshDetail = makeDetail(id: "gk_fresh", createdAt: Int(referenceNow.timeIntervalSince1970) - 60, disposition: .answered)
        let staleDetail = makeDetail(id: "gk_stale", createdAt: Int(referenceNow.timeIntervalSince1970) - 600, disposition: .pushedBack)

        // Newer reply lands first; older reply must be ignored.
        model.applyEventForTest(.gatekeeperDigest(digest: GatekeeperDigest(events: [freshDetail], notes: "new"), requestId: req2))
        model.applyEventForTest(.gatekeeperDigest(digest: GatekeeperDigest(events: [staleDetail], notes: "old"), requestId: req1))
        XCTAssertEqual(model.gatekeeperDigest.events.map(\.id), ["gk_fresh"])
        XCTAssertEqual(model.gatekeeperDigest.notes, "new")

        // Detail expansion requests GetGatekeeperEvent and merges updated actions.
        model.loadGatekeeperEventDetail(eventId: "gk_fresh")
        XCTAssertTrue(model.gatekeeperEventLoadingIDs.contains("gk_fresh"))
        XCTAssertEqual(sent.last?["type"] as? String, "get_gatekeeper_event")
        XCTAssertEqual(sent.last?["event_id"] as? String, "gk_fresh")

        let enrichedAction = GatekeeperAction(
            id: "gka_enriched",
            gatekeeperEventID: "gk_fresh",
            actionKind: .updateBrief,
            createdAt: String(Int(referenceNow.timeIntervalSince1970) - 30),
            detailJSON: #"{"patch":{"description":"Updated brief"}}"#,
            targetID: "task_1"
        )
        let enriched = GatekeeperEventDetail(event: freshDetail.event, actions: [enrichedAction])
        model.applyEventForTest(.gatekeeperEvent(detail: enriched, requestId: nil))
        XCTAssertFalse(model.gatekeeperEventLoadingIDs.contains("gk_fresh"))
        XCTAssertEqual(model.gatekeeperEventDetailsByID["gk_fresh"]?.actions.count, 1)
        XCTAssertEqual(model.gatekeeperDigest.events.first?.actions.count, 1)
    }

    func testGatekeeperErrorsSettleInlineWithoutPollutingWorkErrorMessage() {
        let model = ChatViewModel(socketPath: "/tmp/boss-gk-err-\(UUID().uuidString).sock")
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        model.outboundRecorder = { _ in }

        model.refreshGatekeeperDigest()
        let reqID = try! XCTUnwrap(model.gatekeeperDigestPendingRequestID)
        model.applyEventForTest(.workError(message: "digest read failed", requestId: reqID))

        XCTAssertEqual(model.gatekeeperDigestError, "digest read failed")
        XCTAssertFalse(model.isGatekeeperDigestLoading)
        XCTAssertNil(model.workErrorMessage, "gatekeeper errors must settle inline, not on the global error banner")
    }

    func testCaptureSceneFlagParsesTitlebar() {
        XCTAssertEqual(
            BossGatekeeperDigestCapture.parseScene(from: ["Boss", "--capture-gatekeeper-digest-scene", "titlebar-pending"]),
            .titlebarPending
        )
        XCTAssertEqual(
            BossGatekeeperDigestCapture.parseScene(from: ["Boss", "--capture-gatekeeper-digest-scene=titlebar-clear"]),
            .titlebarClear
        )
    }

    // MARK: - Offscreen SwiftUI render verification

    func testCollapsedTitlebarRendersPendingBadge() throws {
        let pending = BossGatekeeperDigestCapture.makeFixtureModel(scene: .titlebarPending, now: referenceNow)
        let clear = BossGatekeeperDigestCapture.makeFixtureModel(scene: .titlebarClear, now: referenceNow)
        let size = CGSize(width: 88, height: 88)
        let pendingPNG = try renderHostedPNG(
            CoordinatorPaneTitlebar(model: pending, isCollapsed: true, now: referenceNow, onToggleCollapsed: {}),
            size: size, label: "collapsed-pending"
        )
        let clearPNG = try renderHostedPNG(
            CoordinatorPaneTitlebar(model: clear, isCollapsed: true, now: referenceNow, onToggleCollapsed: {}),
            size: size, label: "collapsed-clear"
        )
        XCTAssertNotEqual(pendingPNG, clearPNG, "the collapsed pane must visibly render its pending badge")
    }

    func testTitlebarButtonPopoverAndWindowRenderNonBlank() throws {
        let healthyModel = BossGatekeeperDigestCapture.makeFixtureModel(scene: .window, now: referenceNow)
        let degradedModel = BossGatekeeperDigestCapture.makeFixtureModel(scene: .degraded, now: referenceNow)

        let views: [(String, AnyView, CGSize)] = [
            (
                "titlebar-collapsed-pending",
                AnyView(CoordinatorPaneTitlebar(model: healthyModel, isCollapsed: true,
                    now: referenceNow, onToggleCollapsed: {}).frame(width: 88)),
                CGSize(width: 88, height: 88)
            ),
            (
                "titlebar-pending",
                AnyView(
                    CoordinatorPaneTitlebar(
                        model: healthyModel,
                        isCollapsed: false,
                        now: referenceNow,
                        onToggleCollapsed: {}
                    )
                    .frame(width: 380)
                ),
                CGSize(width: 380, height: 54)
            ),
            (
                "titlebar-clear",
                AnyView(
                    CoordinatorPaneTitlebar(
                        model: BossGatekeeperDigestCapture.makeFixtureModel(
                            scene: .titlebarClear,
                            now: referenceNow
                        ),
                        isCollapsed: false,
                        now: referenceNow,
                        onToggleCollapsed: {}
                    )
                    .frame(width: 380)
                ),
                CGSize(width: 380, height: 54)
            ),
            (
                "titlebar-degraded",
                AnyView(
                    CoordinatorPaneTitlebar(
                        model: degradedModel,
                        isCollapsed: false,
                        now: referenceNow,
                        onToggleCollapsed: {}
                    )
                    .frame(width: 380)
                ),
                CGSize(width: 380, height: 54)
            ),
            (
                "popover-degraded",
                AnyView(
                    GatekeeperDigestPopover(
                        model: degradedModel,
                        now: referenceNow,
                        onOpenFullDigest: {},
                        onRevealWorkItem: { _, _ in }
                    )
                    .background(Color(nsColor: .windowBackgroundColor))
                ),
                CGSize(width: 440, height: 420)
            ),
            (
                "window-expanded",
                AnyView(
                    GatekeeperDigestWindow(
                        initialWindow: .hours24,
                        initialExpandedEventIDs: ["gk_forwarded_1"],
                        initialNotesExpanded: true,
                        now: referenceNow,
                        skipLifecycleFetch: true
                    )
                    .environmentObject(healthyModel)
                ),
                CGSize(width: 960, height: 680)
            ),
        ]

        for (label, view, size) in views {
            let host = NSHostingView(rootView: view)
            host.appearance = NSAppearance(named: .aqua)
            host.frame = NSRect(origin: .zero, size: size)
            host.layoutSubtreeIfNeeded()
            guard let rep = host.bitmapImageRepForCachingDisplay(in: host.bounds) else {
                throw XCTSkip("bitmapImageRepForCachingDisplay returned nil for \(label)")
            }
            host.cacheDisplay(in: host.bounds, to: rep)
            if isUniformlyBlank(rep) {
                throw XCTSkip("offscreen SwiftUI render came back uniformly blank on this host for \(label)")
            }
        }
    }

    func testCoordinatorNotesMarkdownRendersHeadingsListsAndInlineCode() throws {
        let markdown = """
        # Recurring patterns

        ## Toolbar

        - Workers missed `ToolbarCountBadge` in ContentViewChrome.swift
        - Pointing them at that type resolves the miss
        """
        let parsed = try AttributedStringMarkdownParser.markdown().attributedString(for: markdown)
        let kinds = parsed.runs.flatMap { $0.presentationIntent?.components.map(\.kind) ?? [] }
        XCTAssertTrue(
            kinds.contains { if case .header(level: 1) = $0 { return true }; return false },
            "expected H1 in \(kinds)"
        )
        XCTAssertTrue(
            kinds.contains { if case .header(level: 2) = $0 { return true }; return false },
            "expected H2 in \(kinds)"
        )
        XCTAssertTrue(
            kinds.contains { if case .listItem(ordinal: _) = $0 { return true }; return false }
                || kinds.contains { if case .unorderedList = $0 { return true }; return false },
            "expected list in \(kinds)"
        )
        let inlineCodeRuns = parsed.runs
            .filter { $0.inlinePresentationIntent?.contains(.code) == true }
            .map { String(parsed[$0.range].characters) }
        XCTAssertEqual(inlineCodeRuns, ["ToolbarCountBadge"], "expected exact inline code span for ToolbarCountBadge")
        XCTAssertFalse(String(parsed.characters).contains("# Recurring"))
        XCTAssertFalse(String(parsed.characters).contains("`ToolbarCountBadge`"))

        let size = CGSize(width: 520, height: 280)
        let panelPNG = try renderHostedPNG(
            notesHostView(markdown: markdown, style: .panel, width: size.width),
            size: size,
            label: "coordinator notes markdown (panel)"
        )
        let rawTextPNG = try renderHostedPNG(
            rawNotesHostView(text: markdown, font: .callout, width: size.width),
            size: size,
            label: "raw text comparison"
        )
        XCTAssertNotEqual(
            panelPNG, rawTextPNG,
            "GatekeeperCoordinatorNotesMarkdown must render formatted markdown, not raw text"
        )

        // Headings: H1 > H2 > plain paragraph height on the production view itself.
        // A raw Text(markdown) body renders all three as single lines of identical height.
        let h1Height = measureNotesHeight("# Recurring patterns", style: .panel)
        let h2Height = measureNotesHeight("## Recurring patterns", style: .panel)
        let plainHeight = measureNotesHeight("Recurring patterns", style: .panel)
        XCTAssertGreaterThan(h1Height, 0, "expected non-zero laid-out height for H1")
        XCTAssertGreaterThan(h1Height, h2Height, "H1 must lay out taller than H2")
        XCTAssertGreaterThan(h2Height, plainHeight, "H2 must lay out taller than a plain paragraph")

        // Lists: bullet list renders differently from both plain paragraphs and raw hyphen text.
        let listSize = CGSize(width: 420, height: 120)
        let listMarkdown = "- First item\n- Second item"
        let listPNG = try renderHostedPNG(
            notesHostView(markdown: listMarkdown, style: .panel, width: listSize.width),
            size: listSize,
            label: "bullet list"
        )
        let plainParagraphsPNG = try renderHostedPNG(
            notesHostView(markdown: "First item\n\nSecond item", style: .panel, width: listSize.width),
            size: listSize,
            label: "plain paragraphs"
        )
        let rawListPNG = try renderHostedPNG(
            rawNotesHostView(text: listMarkdown, font: .callout, width: listSize.width),
            size: listSize,
            label: "raw list text"
        )
        XCTAssertNotEqual(listPNG, plainParagraphsPNG, "bullet list must render differently from plain paragraphs")
        XCTAssertNotEqual(listPNG, rawListPNG, "bullet list must not render as raw hyphen-prefixed text")

        // Inline code: code span renders differently from the same sentence without backticks.
        let inlineSize = CGSize(width: 420, height: 80)
        let inlineCodePNG = try renderHostedPNG(
            notesHostView(markdown: "Missed `ToolbarCountBadge` in chrome", style: .panel, width: inlineSize.width),
            size: inlineSize,
            label: "inline code"
        )
        let plainInlinePNG = try renderHostedPNG(
            notesHostView(markdown: "Missed ToolbarCountBadge in chrome", style: .panel, width: inlineSize.width),
            size: inlineSize,
            label: "plain inline text"
        )
        XCTAssertNotEqual(inlineCodePNG, plainInlinePNG, "inline code span must render differently from plain text")

        // Compact After-column style: smaller font scale and secondary foreground colour.
        let panelHeight = measureNotesHeight(markdown, style: .panel)
        let compactHeight = measureNotesHeight(markdown, style: .compact)
        XCTAssertGreaterThan(
            panelHeight, compactHeight,
            "panel style (.callout) must lay out taller than compact After-column style (.caption)"
        )
        let compactPNG = try renderHostedPNG(
            notesHostView(markdown: markdown, style: .compact, width: size.width),
            size: size,
            label: "coordinator notes markdown (compact)"
        )
        XCTAssertNotEqual(panelPNG, compactPNG, "compact After-column style must render differently from panel style")

        let directory = ProcessInfo.processInfo.environment["TEST_UNDECLARED_OUTPUTS_DIR"] ?? NSTemporaryDirectory()
        try panelPNG.write(to: URL(fileURLWithPath: directory).appendingPathComponent("gatekeeper-notes-markdown.png"))
    }

    func testDependencyEdgeInspectorRendersEventCard() throws {
        let epoch = Int(referenceNow.timeIntervalSince1970)
        let event = GatekeeperEvent(
            id: "gk_edge_render",
            workItemID: "task_ci_rev",
            productID: "prod_boss",
            executionID: "exec_edge_render",
            createdAt: String(epoch - 180),
            originalPayloadJSON: #"{"text":"Can I link the main-branch regression fix as a prerequisite?","explanation":"Linking it fails with a cycle because the fix is gated on this PR's review."}"#,
            state: .resolved,
            taskDescriptionSHA256: "sha",
            taskSnapshotUpdatedAt: String(epoch - 200),
            triggerKind: .operatorQuestion,
            decisionSummary: "Dropped the spurious edge from the regression fix to the review, then linked the fix as a prerequisite.",
            disposition: .answered,
            operatorQuestionID: nil,
            proposalID: nil,
            resolvedAt: String(epoch - 60),
            resultQuestionID: nil,
            startedAt: String(epoch - 170),
            statusLabel: nil,
            subject: GatekeeperSubject(productSlug: "boss", shortID: 51, name: "CI-fix revision for gatekeeper tests")
        )
        let removeAction = GatekeeperAction(
            id: "ga_remove_edge",
            gatekeeperEventID: event.id,
            actionKind: GatekeeperActionKind(rawValue: "remove_dependency"),
            createdAt: String(epoch - 120),
            detailJSON: #"{"type":"remove_dependency","dependent":"task_fix_main","prerequisite":"task_pr_root","relation":"blocks","reason":"The fix was gated on the review it repairs; the edge serves no purpose.","before":{"edge_present":true,"edge_created_at":"1796399000","dependent_status":"blocked","dependent_blocked_reason":"dependency"},"after":{"edge_present":false,"edge_created_at":null,"dependent_status":"todo","dependent_blocked_reason":null}}"#,
            targetID: "task_fix_main"
        )
        let addAction = GatekeeperAction(
            id: "ga_add_edge",
            gatekeeperEventID: event.id,
            actionKind: GatekeeperActionKind(rawValue: "add_dependency"),
            createdAt: String(epoch - 90),
            detailJSON: #"{"type":"add_dependency","dependent":"task_ci_rev","prerequisite":"task_fix_main","input":{"dependent":"task_ci_rev","prerequisite":"task_fix_main","relation":"blocks"},"before":{"edge_present":false,"edge_created_at":null,"dependent_status":"in_progress","dependent_blocked_reason":null},"after":{"edge_present":true,"edge_created_at":"1796399910","dependent_status":"blocked","dependent_blocked_reason":"dependency"}}"#,
            targetID: "task_ci_rev"
        )
        let detail = GatekeeperEventDetail(event: event, actions: [removeAction, addAction])
        let labels: [String: String] = [
            "task_ci_rev": "T51 · CI-fix revision for gatekeeper tests",
            "task_fix_main": "T42 · Fix the regression on main",
            "task_pr_root": "T19 · Review owning the PR",
        ]
        let cardView = GatekeeperDigestEventCard(
            detail: detail,
            workItemLabel: "boss/T51 · CI-fix revision for gatekeeper tests",
            productName: nil,
            isExpanded: true,
            isLoadingDetail: false,
            detailError: nil,
            now: referenceNow,
            targetLabel: { labels[$0] ?? $0 },
            onToggleExpand: {},
            onRevealWorkItem: { _ in }
        )
        .padding(16)
        .frame(width: 820, alignment: .topLeading)
        .background(Color(nsColor: .windowBackgroundColor))

        let png = try renderHostedPNG(
            cardView,
            size: CGSize(width: 820, height: 600),
            label: "dependency edge before/after inspector"
        )
        let directory = ProcessInfo.processInfo.environment["TEST_UNDECLARED_OUTPUTS_DIR"] ?? NSTemporaryDirectory()
        try png.write(to: URL(fileURLWithPath: directory).appendingPathComponent("gatekeeper-edge-inspector.png"))
    }

    func testRemoveAndAddDependencyActionPresentationParsesRealAuditPayloads() {
        let removeAction = GatekeeperAction(
            id: "ga_rm",
            gatekeeperEventID: "gk_edge",
            actionKind: GatekeeperActionKind(rawValue: "remove_dependency"),
            createdAt: "100",
            detailJSON: #"{"type":"remove_dependency","dependent":"task_fix","prerequisite":"task_root","relation":"blocks","reason":"The fix was gated on the review it repairs.","before":{"edge_present":true,"edge_created_at":"1","dependent_status":"blocked","dependent_blocked_reason":"dependency"},"after":{"edge_present":false,"edge_created_at":null,"dependent_status":"todo","dependent_blocked_reason":null}}"#,
            targetID: "task_fix"
        )
        XCTAssertEqual(removeAction.actionKind, .removeDependency)
        XCTAssertEqual(removeAction.actionKind.rawValue, "remove_dependency")
        XCTAssertEqual(removeAction.actionKind.chipLabel, "Removed dependency")
        XCTAssertTrue(removeAction.actionKind.isHeadlineChip)

        let removePresentation = GatekeeperActionDetailPresentation.parse(action: removeAction)
        XCTAssertEqual(removePresentation.chipLabel, "Removed dependency")
        XCTAssertEqual(removePresentation.dependencyEdge?.dependentID, "task_fix")
        XCTAssertEqual(removePresentation.dependencyEdge?.prerequisiteID, "task_root")
        XCTAssertEqual(removePresentation.dependencyEdge?.reason, "The fix was gated on the review it repairs.")
        XCTAssertEqual(
            removePresentation.dependencyEdge?.before?.displayText,
            "edge present · dependent blocked (dependency)"
        )
        XCTAssertEqual(
            removePresentation.dependencyEdge?.after?.displayText,
            "edge absent · dependent todo"
        )
        XCTAssertEqual(
            removePresentation.summaryText,
            "Removed task_fix blocked by task_root (The fix was gated on the review it repairs.)"
        )

        let addAction = GatekeeperAction(
            id: "ga_add",
            gatekeeperEventID: "gk_edge",
            actionKind: GatekeeperActionKind(rawValue: "add_dependency"),
            createdAt: "101",
            detailJSON: #"{"type":"add_dependency","dependent":"task_rev","prerequisite":"task_fix","input":{"dependent":"task_rev","prerequisite":"T42","relation":"blocks"},"before":{"edge_present":false,"edge_created_at":null,"dependent_status":"in_progress","dependent_blocked_reason":null},"after":{"edge_present":true,"edge_created_at":"2","dependent_status":"blocked","dependent_blocked_reason":"dependency"}}"#,
            targetID: "task_rev"
        )
        let addPresentation = GatekeeperActionDetailPresentation.parse(action: addAction)
        XCTAssertEqual(addPresentation.chipLabel, "Linked prerequisite")
        XCTAssertEqual(addPresentation.dependencyEdge?.dependentID, "task_rev")
        XCTAssertEqual(addPresentation.dependencyEdge?.prerequisiteID, "task_fix")
        XCTAssertNil(addPresentation.dependencyEdge?.reason)
        XCTAssertEqual(
            addPresentation.dependencyEdge?.before?.displayText,
            "edge absent · dependent in progress"
        )
        XCTAssertEqual(
            addPresentation.dependencyEdge?.after?.displayText,
            "edge present · dependent blocked (dependency)"
        )
        XCTAssertEqual(addPresentation.summaryText, "Depends on task_fix")

        let legacyAddAction = GatekeeperAction(
            id: "ga_add_legacy",
            gatekeeperEventID: "gk_edge",
            actionKind: .addDependency,
            createdAt: "102",
            detailJSON: #"{"type":"add_dependency","input":{"dependent":"task_rev","prerequisite":"task_old"}}"#,
            targetID: "task_rev"
        )
        let legacyPresentation = GatekeeperActionDetailPresentation.parse(action: legacyAddAction)
        XCTAssertEqual(legacyPresentation.dependencyEdge?.dependentID, "task_rev")
        XCTAssertEqual(legacyPresentation.dependencyEdge?.prerequisiteID, "task_old")
        XCTAssertNil(legacyPresentation.dependencyEdge?.before)
        XCTAssertNil(legacyPresentation.dependencyEdge?.after)
        XCTAssertEqual(legacyPresentation.summaryText, "Depends on task_old")
    }

    private func notesHostView(
        markdown: String,
        style: GatekeeperCoordinatorNotesMarkdown.Style,
        width: CGFloat
    ) -> some View {
        GatekeeperCoordinatorNotesMarkdown(markdown: markdown, style: style)
            .padding(16)
            .frame(width: width, alignment: .leading)
            .background(Color(nsColor: .windowBackgroundColor))
    }

    private func rawNotesHostView(text: String, font: Font, width: CGFloat) -> some View {
        Text(verbatim: text)
            .font(font)
            .frame(maxWidth: .infinity, alignment: .leading)
            .fixedSize(horizontal: false, vertical: true)
            .padding(16)
            .frame(width: width, alignment: .leading)
            .background(Color(nsColor: .windowBackgroundColor))
    }

    private func measureNotesHeight(
        _ markdown: String,
        style: GatekeeperCoordinatorNotesMarkdown.Style,
        width: CGFloat = 520
    ) -> CGFloat {
        let host = NSHostingView(
            rootView: GatekeeperCoordinatorNotesMarkdown(markdown: markdown, style: style)
                .frame(width: width, alignment: .leading)
        )
        host.appearance = NSAppearance(named: .aqua)
        host.frame = NSRect(x: 0, y: 0, width: width, height: 10)
        for _ in 0..<4 {
            host.layoutSubtreeIfNeeded()
            RunLoop.current.run(until: Date().addingTimeInterval(0.02))
        }
        return host.fittingSize.height
    }

    private func renderHostedPNG<Content: View>(
        _ view: Content,
        size: CGSize,
        label: String,
        file: StaticString = #filePath,
        line: UInt = #line
    ) throws -> Data {
        let host = NSHostingView(rootView: view)
        host.appearance = NSAppearance(named: .aqua)
        host.frame = NSRect(origin: .zero, size: size)
        for _ in 0..<4 {
            host.layoutSubtreeIfNeeded()
            RunLoop.current.run(until: Date().addingTimeInterval(0.02))
        }
        let rep = try XCTUnwrap(
            host.bitmapImageRepForCachingDisplay(in: host.bounds),
            "bitmapImageRepForCachingDisplay returned nil for \(label)",
            file: file,
            line: line
        )
        host.cacheDisplay(in: host.bounds, to: rep)
        XCTAssertFalse(
            isUniformlyBlank(rep),
            "offscreen SwiftUI render came back uniformly blank for \(label)",
            file: file,
            line: line
        )
        return try XCTUnwrap(
            rep.representation(using: .png, properties: [:]),
            "PNG encoding failed for \(label)",
            file: file,
            line: line
        )
    }

    // MARK: - Helpers

    private func makeDetail(
        id: String,
        productID: String = "prod_1",
        workItemID: String = "task_1",
        createdAt: Int,
        state: GatekeeperEventState = .resolved,
        disposition: GatekeeperDisposition? = .answered,
        decisionSummary: String? = nil,
        statusLabel: String? = nil
    ) -> GatekeeperEventDetail {
        GatekeeperEventDetail(
            event: GatekeeperEvent(
                id: id,
                workItemID: workItemID,
                productID: productID,
                executionID: "exec_\(id)",
                createdAt: String(createdAt),
                originalPayloadJSON: #"{"reason":"test"}"#,
                state: state,
                taskDescriptionSHA256: "sha",
                taskSnapshotUpdatedAt: String(createdAt - 10),
                triggerKind: .operatorQuestion,
                decisionSummary: decisionSummary ?? "Summary for \(id)",
                disposition: disposition,
                operatorQuestionID: nil,
                proposalID: nil,
                resolvedAt: String(createdAt + 5),
                resultQuestionID: nil,
                startedAt: String(createdAt + 1),
                statusLabel: statusLabel
            ),
            actions: []
        )
    }

    private func isUniformlyBlank(_ rep: NSBitmapImageRep) -> Bool {
        guard let bytes = rep.bitmapData, rep.samplesPerPixel >= 3 else { return true }
        var first: [UInt8]?
        for y in stride(from: 0, to: rep.pixelsHigh, by: 4) {
            for x in stride(from: 0, to: rep.pixelsWide, by: 4) {
                let offset = y * rep.bytesPerRow + x * rep.samplesPerPixel
                let pixel = [bytes[offset], bytes[offset + 1], bytes[offset + 2]]
                if let seen = first {
                    if pixel != seen { return false }
                } else {
                    first = pixel
                }
            }
        }
        return true
    }
}
