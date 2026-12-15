import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class MergeRepairReviewTests: XCTestCase {
    func testEndedRequestKeepsPinnedComparisonAndEngineSummary() throws {
        let payload: [String: Any] = [
            "summary": "Merge request ended: an automatic fix changed an unrelated file — review and merge again",
            "detail": "Review the request handling change.", "tone": "neutral", "request_merge": true,
            "ended_request": [
                "reason": "outside_scope", "files": ["src/extra.rs"],
                "approved_head": "aaaa", "repaired_head": "bbbb", "detail": "Review the request handling change.",
                "comparison": ["approved_base": "1111", "repaired_base": "2222", "files": [
                    ["file": "src/extra.rs", "approved_patch": "No contribution", "repaired_patch": "+allow();"],
                ]],
            ],
        ]
        let status = try XCTUnwrap(WorkMergePopoverStatus.parse(payload))
        let note = try XCTUnwrap(status.endedRequest)
        let decodedAgain = try XCTUnwrap(WorkMergePopoverStatus.parse(payload)?.endedRequest)
        XCTAssertEqual(note, decodedAgain)
        XCTAssertEqual(Set([note, decodedAgain]).count, 1)
        XCTAssertEqual(note.files, ["src/extra.rs"])
        XCTAssertEqual(note.comparison?.files.first?.repairedPatch, "+allow();")
        XCTAssertEqual(note.contributionURL(prURL: URL(string: "https://github.com/example/repo/pull/1"),
            base: "2222", head: note.repairedHead)?.absoluteString, "https://github.com/example/repo/compare/2222...bbbb")
        XCTAssertNil(note.contributionURL(prURL: URL(string: "https://github.com/example/repo/pull/1"), base: "main", head: "bbbb"))
        var task = WorkTask(id: "ending", productID: "fixture", projectID: nil, kind: "chore", name: "Repair",
                            description: "", status: "in_review", priority: "medium", ordinal: nil,
                            prURL: "https://github.com/example/repo/pull/1", deletedAt: nil, createdAt: "", updatedAt: "")
        task.mergePopoverStatus = status
        let card = try XCTUnwrap(WorkCardStatus.build(task: task, context: WorkCardSnapshotContext(column: .review)).first { $0.id == .merge })
        XCTAssertEqual(card.summary, status.summary)
        XCTAssertEqual(card.endedRequest, note)
        XCTAssertTrue(card.requestMerge)
        var legacy = payload
        legacy.removeValue(forKey: "ended_request")
        XCTAssertNil(WorkMergePopoverStatus.parse(legacy)?.endedRequest)
        task.mergePopoverStatus = WorkMergePopoverStatus.parse(legacy)
        let refreshed = WorkCardStatus.build(task: task, context: WorkCardSnapshotContext(column: .review))
        XCTAssertTrue(refreshed.allSatisfy { $0.endedRequest == nil })
    }

    func testEndedRequestAllowsUnavailableEvidenceAndFutureEngineReasons() throws {
        let note = try XCTUnwrap(WorkMergeRequestEnded.parse([
            "reason": "future_engine_reason", "files": [], "approved_head": "aaaa", "repaired_head": "bbbb",
            "detail": "The engine explanation remains authoritative.",
        ]))
        XCTAssertEqual(note.reason, "future_engine_reason")
        XCTAssertTrue(note.files.isEmpty)
        XCTAssertNil(note.comparison)
        XCTAssertNil(note.contributionURL(prURL: nil, base: "aaaa", head: "bbbb"))
        XCTAssertNil(WorkMergeRequestEnded.parse(["reason": "outside_scope"]))
    }

    func testEndedRequestDetailsShowMissingEvidenceWithoutAQuestion() throws {
        _ = NSApplication.shared.perform(NSSelectorFromString("accessibilitySetValue:forAttribute:"),
                                         with: NSNumber(value: true), with: "AXEnhancedUserInterface")
        defer {
            _ = NSApplication.shared.perform(NSSelectorFromString("accessibilitySetValue:forAttribute:"),
                                             with: NSNumber(value: false), with: "AXEnhancedUserInterface")
        }
        let note = WorkMergeRequestEnded(reason: "missing_main_snapshot", files: [], approvedHead: "aaaa",
                                         repairedHead: "bbbb", detail: "The main snapshot was unavailable.", comparison: nil)
        let window = MergeRequestEndedWindow.makeWindow(
            summary: "Merge request ended: review the rebased fix", note: note, prURL: nil, actions: nil
        )
        defer { window.close() }
        let host = try XCTUnwrap(window.contentView)
        host.layoutSubtreeIfNeeded()
        let bitmap = try XCTUnwrap(host.bitmapImageRepForCachingDisplay(in: host.bounds))
        host.cacheDisplay(in: host.bounds, to: bitmap)
        let labels = accessibilityText(in: host)
        XCTAssertTrue(labels.contains(note.detail))
        XCTAssertTrue(labels.contains("No affected file list was recorded."))
        XCTAssertTrue(labels.contains("The pinned automatic-fix comparison is not available yet."))
        XCTAssertFalse(labels.contains("View automatic-fix diff"))
        XCTAssertFalse(labels.contains("Leave in review without merging"))
        XCTAssertNil(window.sheetParent)
        XCTAssertEqual(window.tabbingMode, .disallowed)
    }

    func testDetailWindowIsIndependentOfTransientBoardPopover() throws {
        let popover = NSPopover()
        popover.behavior = .transient
        popover.contentViewController = NSHostingController(rootView: WorkCardStatusPopoverContent(
            status: BossMergeRepairCapture.status(count: 20)
        ))
        let detail = MergeRepairReviewWindow.makeWindow(review: BossMergeRepairCapture.review(count: 20))
        defer { detail.close() }
        popover.close()
        popover.contentViewController = nil
        XCTAssertNotNil(detail.contentViewController)
        XCTAssertNil(detail.sheetParent)
        XCTAssertNil(detail.parent)
        XCTAssertFalse(detail.isReleasedWhenClosed)
        XCTAssertEqual(detail.title, "Merge review details")
        XCTAssertEqual(detail.tabbingMode, .disallowed)
    }

    func testEnginePayloadCarriesConcernAndPerFileEvidence() throws {
        let review = try XCTUnwrap(WorkMergePopoverStatus.parse([
            "summary": "Merge: review needed", "detail": "The conflict fix needs review.", "tone": "attention",
            "repair_review": ["summary": "The conflict fix needs review.", "items": [
                ["file": "src/feature.rs", "description": "Allows more requests"],
            ], "detail": "The conflict fix changes request handling.", "primary_concern": "Previously rejected requests can resume."],
        ])?.repairReview)
        XCTAssertEqual(review.items.first?.file, "src/feature.rs")
        XCTAssertEqual(review.detail, "The conflict fix changes request handling.")
        XCTAssertEqual(review.primaryConcern, "Previously rejected requests can resume.")
        for count in [1, 5, 20] {
            let status = BossMergeRepairCapture.status(count: count)
            XCTAssertTrue(status.detail.contains("Accept the fix and request the merge, or request a revision."))
            XCTAssertTrue(status.detail.contains("allows requests"))
            XCTAssertNil(status.findingSummary)
            XCTAssertTrue(status.findingDetails.isEmpty)
            XCTAssertEqual(status.repairReview?.visibleItems.count, min(5, count))
            XCTAssertEqual(status.repairReview?.remainingCount, max(0, count - 5))
            XCTAssertEqual(status.linkTitle, "Open pull request")
            XCTAssertNotNil(status.link)
        }
    }

    func testRenderedPopoversStayBoundedForOneFiveTwentyAndOversizedItems() throws {
        var heights: [CGFloat] = []
        for (count, oversized) in [(1, false), (5, false), (20, false), (1, true)] {
            let host = NSHostingView(rootView: WorkCardStatusPopoverContent(
                status: BossMergeRepairCapture.status(count: count, oversized: oversized)
            ))
            let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 340, height: 500),
                                  styleMask: [.borderless], backing: .buffered, defer: false)
            window.contentView = host
            host.layoutSubtreeIfNeeded()
            RunLoop.current.run(until: Date().addingTimeInterval(0.05))
            let size = host.fittingSize
            heights.append(size.height)
            XCTAssertGreaterThan(size.height, 80)
            XCTAssertLessThanOrEqual(size.height, 480, "count=\(count), oversized=\(oversized)")
            XCTAssertLessThanOrEqual(size.width, 360)
            host.frame.size = size
            host.layoutSubtreeIfNeeded()
            let bitmap = try XCTUnwrap(host.bitmapImageRepForCachingDisplay(in: host.bounds))
            host.cacheDisplay(in: host.bounds, to: bitmap)
        }
        XCTAssertLessThanOrEqual(abs(heights[2] - heights[1]), 40, "twenty items add only the remaining-count row")
        XCTAssertLessThan(heights[3], heights[1], "a huge item cannot become a text wall")
    }
    func testFileLinksPointAtSpecificDiffsInThePullRequest() throws {
        let item = WorkMergeRepairReview.Item(file: "src/feature.rs", description: "Changes enrollment")
        let url = try XCTUnwrap(item.diffURL(prURL: URL(string: "https://github.com/example/repo/pull/42")))
        XCTAssertEqual(url.path, "/example/repo/pull/42/files")
        XCTAssertEqual(url.fragment, "diff-47b1fd015f1608a25132b6d4786cc415eba1290eba28719287d0fd7f2915d0b7")
        XCTAssertNil(item.diffURL(prURL: nil))
        XCTAssertNil(item.diffURL(prURL: URL(string: "file:///tmp/not-a-pr")))
    }

    func testReportedReviewDetailRendersConcernFilesAndDecisionControls() throws {
        let review = BossMergeRepairCapture.reportedReview
        XCTAssertEqual(review.items.count, 6)
        XCTAssertTrue(try XCTUnwrap(review.primaryConcern).contains("which this PR removed"))
        let window = MergeRepairReviewWindow.makeWindow(
            review: review, prURL: URL(string: "https://github.com/spinyfin/mono/pull/4502"),
            actions: MergeRepairReviewActions(workItemID: "fixture", presentConfirmation: {}, merge: {}, requestRevision: {})
        )
        defer { window.close() }
        let view = try XCTUnwrap(window.contentView)
        view.layoutSubtreeIfNeeded()
        let bitmap = try XCTUnwrap(view.bitmapImageRepForCachingDisplay(in: view.bounds))
        view.cacheDisplay(in: view.bounds, to: bitmap)
        XCTAssertGreaterThan(bitmap.pixelsWide, 600)
        XCTAssertGreaterThan(bitmap.pixelsHigh, 400)
    }

    func testDecisionActionsUseExistingMergeAndRevisionFlowAndRejectStaleReview() throws {
        let model = ChatViewModel(socketPath: "/tmp/boss-repair-review-\(UUID().uuidString).sock")
        var task = WorkTask(id: "repair", productID: "product", projectID: nil,
                            kind: "chore", name: "Review fix", description: "", status: "in_review",
                            priority: "medium", ordinal: nil, prURL: "https://github.com/example/repo/pull/1",
                            deletedAt: nil, createdAt: "", updatedAt: "")
        model.choresByProductID = ["product": [task]]
        model.engine.simulateConnectedForTesting = true
        var sends = 0
        model.engine.outboundRecorder = { _ in sends += 1 }
        let actions = model.repairReviewActions(for: task)
        actions.requestRevision()
        XCTAssertEqual(model.revisionComposerTaskID, task.id)
        actions.merge()
        XCTAssertEqual(sends, 1)
        task.prURL = "https://github.com/example/repo/pull/2"
        model.choresByProductID = ["product": [task]]
        actions.merge()
        XCTAssertEqual(sends, 1)
        XCTAssertTrue(try XCTUnwrap(model.workErrorMessage).contains("Reopen the merge details"))
    }

    func testLegacyRecoveredAndMissingDetailPopoversRenderActionableExplanationWithoutReferringToUnshownChanges() throws {
        _ = NSApplication.shared.perform(NSSelectorFromString("accessibilitySetValue:forAttribute:"),
                                         with: NSNumber(value: true), with: "AXEnhancedUserInterface")
        defer {
            _ = NSApplication.shared.perform(NSSelectorFromString("accessibilitySetValue:forAttribute:"),
                                             with: NSNumber(value: false), with: "AXEnhancedUserInterface")
        }
        let legacy = try decodedReviewStatus(items: [
            ["file": "tools/boss/a.rs", "description": "Changed since approval"],
            ["file": "tools/boss/b.rs", "description": "Changed since approval"],
        ], concern: "The patches are too large to compare automatically.")
        XCTAssertEqual(legacy.summary, "Merge: review needed")
        XCTAssertTrue(legacy.detail.contains("too large to compare automatically"))
        XCTAssertFalse(legacy.detail.localizedCaseInsensitiveContains("changes above"))
        XCTAssertEqual(legacy.repairReview?.items.count, 2)

        let missing = try decodedReviewStatus(items: [], concern:
            "Automatic merge review paused before per-file difference details were recorded.")
        XCTAssertEqual(missing.summary, "Merge: review needed")
        XCTAssertTrue(missing.detail.contains("before per-file difference details were recorded"))
        XCTAssertFalse(missing.detail.contains("Inspect the file differences below."))
        XCTAssertFalse(missing.detail.localizedCaseInsensitiveContains("changes above"))
        XCTAssertEqual(missing.repairReview?.items.count, 0)
        XCTAssertEqual(
            WorkMergeRepairReview.filesURL(prURL: missing.link)?.absoluteString,
            "https://github.com/spinyfin/mono/pull/4494/files"
        )

        for variant in [legacy, missing] {
            let host = NSHostingView(rootView: WorkCardStatusPopoverContent(status: variant))
            let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 340, height: 420),
                                  styleMask: [.borderless], backing: .buffered, defer: false)
            window.contentView = host
            host.layoutSubtreeIfNeeded()
            let size = host.fittingSize
            XCTAssertGreaterThan(size.height, 80)
            XCTAssertLessThanOrEqual(size.height, 420)
            host.frame.size = size
            host.layoutSubtreeIfNeeded()
            let bitmap = try XCTUnwrap(host.bitmapImageRepForCachingDisplay(in: host.bounds))
            host.cacheDisplay(in: host.bounds, to: bitmap)
            let labels = accessibilityText(in: host)
            XCTAssertEqual(labels.contains("Open changed files"), variant.repairReview?.items.isEmpty == true)
        }

        let missingDetailWindow = MergeRepairReviewWindow.makeWindow(
            review: try XCTUnwrap(missing.repairReview),
            prURL: missing.link,
            actions: MergeRepairReviewActions(workItemID: "missing", presentConfirmation: {}, merge: {}, requestRevision: {})
        )
        defer { missingDetailWindow.close() }
        let detailView = try XCTUnwrap(missingDetailWindow.contentView)
        detailView.layoutSubtreeIfNeeded()
        let detailBitmap = try XCTUnwrap(detailView.bitmapImageRepForCachingDisplay(in: detailView.bounds))
        detailView.cacheDisplay(in: detailView.bounds, to: detailBitmap)
        XCTAssertGreaterThan(detailBitmap.pixelsWide, 600)
        XCTAssertTrue(accessibilityText(in: detailView).contains("No per-file difference list"))
        let legacyWindow = MergeRepairReviewWindow.makeWindow(review: try XCTUnwrap(legacy.repairReview), prURL: legacy.link)
        defer { legacyWindow.close() }
        let legacyView = try XCTUnwrap(legacyWindow.contentView)
        legacyView.layoutSubtreeIfNeeded()
        XCTAssertFalse(accessibilityText(in: legacyView).contains("No per-file difference list"))
    }

    private func decodedReviewStatus(items: [[String: String]], concern: String) throws -> WorkCardStatus {
        let payload: [String: Any] = [
            "id": "repair", "product_id": "product", "kind": "chore", "name": "Review repair",
            "description": "", "status": "in_review", "created_at": "", "updated_at": "",
            "pr_url": "https://github.com/spinyfin/mono/pull/4494",
            "merge_popover_status": [
                "summary": "Merge: review needed", "detail": concern, "tone": "attention",
                "repair_review": ["summary": "Review the automatic repair.", "primary_concern": concern,
                                  "detail": concern, "items": items],
            ],
        ]
        let data = try JSONSerialization.data(withJSONObject: payload)
        let decoded = try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? [String: Any])
        let client = EngineClient(socketPath: "/tmp/boss-review-decode-\(UUID().uuidString).sock")
        let task = try XCTUnwrap(client.parseTask(decoded))
        return try XCTUnwrap(WorkCardStatus.build(task: task, context: WorkCardSnapshotContext(column: .review))
            .first { $0.id == .merge })
    }

    private func accessibilityText(in element: Any) -> String {
        guard let node = element as? NSObject else { return "" }
        func property(_ name: String) -> Any? {
            let selector = NSSelectorFromString(name)
            guard node.responds(to: selector) else { return nil }
            return node.perform(selector)?.takeUnretainedValue()
        }
        let ownText = [property("accessibilityLabel"), property("accessibilityValue")]
            .compactMap { $0 as? String }.joined(separator: " ")
        let children = property("accessibilityChildren") as? [Any] ?? []
        return ([ownText] + children.map { accessibilityText(in: $0) }).joined(separator: " ")
    }

    func testCompatibilityFallbackNeverReferencesChangesAboveWhenNoChangesAreShown() {
        var task = WorkTask(id: "compat", productID: "product", projectID: nil,
                            kind: "chore", name: "Compat review", description: "", status: "in_review",
                            priority: "medium", ordinal: nil, prURL: "https://github.com/example/repo/pull/4494",
                            deletedAt: nil, createdAt: "", updatedAt: "")
        task.mergeBlockingState = WorkMergeBlockingState(
            kind: MergeBlockingKind.mergeBlocked,
            badgeLabel: "Merge blocked",
            statusLine: "Review before merging: The conflict fix needs your review before merging.",
            tooltip: "Review before merging",
            nextActor: "human",
            nextStep: "Your action: review the changes above, then merge again.",
            popoverTitle: "Merge blocked: review needed"
        )
        let merge = WorkCardStatus.build(task: task, context: WorkCardSnapshotContext(column: .review)).first { $0.id == .merge }!
        XCTAssertFalse(merge.detail.localizedCaseInsensitiveContains("changes above"), merge.detail)
        XCTAssertTrue(merge.detail.contains("changed files"), merge.detail)
    }

    func testDetailBodyRendersMarkdownWithoutLiteralBackticksOrDashBullets() throws {
        try AccessibilityTestHelpers.withAccessibilityTree {
            let review = WorkMergeRepairReview(
                summary: "Summary",
                items: [],
                detail: """
                    Check `coordinator_tmux/version.rs` for re-export changes.

                    Differences:
                    - `version.rs` — Replaced implementation with `pub use`
                    """,
                primaryConcern: "Concern"
            )
            let window = MergeRepairReviewWindow.makeWindow(review: review)
            defer { window.close() }
            let view = try XCTUnwrap(window.contentView)
            view.layoutSubtreeIfNeeded()
            RunLoop.current.run(until: Date().addingTimeInterval(0.05))
            let rendered = accessibilityText(in: view)
            XCTAssertTrue(rendered.contains("coordinator_tmux/version.rs"), rendered)
            XCTAssertFalse(rendered.contains("`coordinator_tmux/version.rs`"), rendered)
            XCTAssertFalse(rendered.contains("- `version.rs`"), rendered)
        }
    }

    func testDetailShowsSingleFileFindingOnlyOnce() throws {
        let review = WorkMergeRepairReview(
            summary: "The conflict fix changes enrollment.",
            items: [.init(file: "src/feature.rs", description: "Enrolls every driver")],
            detail: "",
            primaryConcern: "The fix admits every driver."
        )
        XCTAssertEqual(review.additionalDetail, "")

        try AccessibilityTestHelpers.withAccessibilityTree {
            let window = MergeRepairReviewWindow.makeWindow(review: review)
            defer { window.close() }
            let view = try XCTUnwrap(window.contentView)
            view.layoutSubtreeIfNeeded()
            RunLoop.current.run(until: Date().addingTimeInterval(0.05))
            let rendered = accessibilityText(in: view)
            XCTAssertEqual(occurrences(of: "src/feature.rs", in: rendered), 1, rendered)
            XCTAssertEqual(occurrences(of: "Enrolls every driver", in: rendered), 1, rendered)
            XCTAssertEqual(occurrences(of: "The fix admits every driver.", in: rendered), 1, rendered)
        }
    }

    func testDetailRendersEngineOwnedAdditionalBodyAsReceived() {
        let additional = """
            The conflict fix changes enrollment in a way that also affects retry timing.

            Differences:
            - `src/c.rs` — Removed tests: Drops the retry coverage

            Files:
            - `src/d.rs`
            """
        let review = WorkMergeRepairReview(
            summary: "The conflict fix changes enrollment.",
            items: [
                .init(file: "src/a.rs", description: "Allows every driver"),
                .init(file: "src/b.rs", description: "Drops the retry bound"),
            ],
            detail: additional,
            primaryConcern: "The fix admits every driver."
        )
        XCTAssertEqual(review.additionalDetail, additional)
    }

    private func occurrences(of needle: String, in haystack: String) -> Int {
        guard !needle.isEmpty else { return 0 }
        return haystack.components(separatedBy: needle).count - 1
    }
}
