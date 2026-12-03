import AppKit
import SwiftUI
import XCTest
@testable import Boss

/// Real card renders at the default 280-point column width, including its insets.
@MainActor
final class RevisionFooterRenderTests: XCTestCase {
    private struct Fixture {
        var name: String
        let inRevision: Bool
        let review: Bool
        let rollups: Bool
        var parentPR = false
        var ownPR = true
        var conflictDeferred = false
        var mergeArmed = false
        var allActions = false
        var mergeOnly = false
        var requestingMerge = false
        var width: CGFloat = 252
        var guideLifecycle = "generating"
    }

    private func render(_ fixture: Fixture) throws -> (height: CGFloat, idFrames: [CGRect], prFrames: [CGRect], overflowFrames: [CGRect], actionFrames: [String: CGRect], symbolFrames: [CGRect], png: Data) {
        var task = WorkTask(
            id: "footer-fixture", productID: "fixture", projectID: nil,
            kind: fixture.parentPR ? "revision" : "chore",
            name: "Review card footer", description: "", status: "in_review",
            priority: "medium", ordinal: nil,
            prURL: "https://github.com/spinyfin/mono/pull/3040",
            deletedAt: nil, createdAt: "", updatedAt: ""
        )
        task.shortID = 1234
        if !fixture.ownPR { task.prURL = nil }
        if fixture.parentPR {
            task.revisionParentPrUrl = "https://github.com/spinyfin/mono/pull/3000"
        }
        task.ciRequiredState = "in_progress"
        task.prMergeableState = "conflicting"
        task.conflictResolutionDeferred = fixture.conflictDeferred
        if fixture.mergeArmed { task.mergeQueueState = "auto_merge_enabled" }
        task.hasInProgressRevision = fixture.inRevision
        if fixture.review {
            task.reviewRequiredState = "required"
        }
        var context = WorkCardSnapshotContext(column: .review)
        if fixture.rollups {
            context.inReviewRevisions = [
                WorkCardRevisionRollup(
                    id: "rev-1", revisionSeq: 1, name: "Revision one",
                    revisionParentPrUrl: nil
                ),
            ]
        }
        context.showsMergeWhenReady = fixture.mergeOnly
        if fixture.allActions {
            task.hasAttachments = true
            task.reviewGuideLifecycle = fixture.guideLifecycle
            task.reviewGuideReadableVersionId = "previous-guide"
            context.designDocPresentation = ProjectDesignDocAffordancePresentation(
                systemImage: "doc.text", tooltip: "Design doc",
                accessibilityLabel: "Open design doc", kind: .resolved
            )
            context.showsTerminalButton = true
            context.showsMergeWhenReady = true
            context.deferredScopeItems = [DeferredScopeAttention(
                item: WorkAttentionItem(
                    id: "attention", executionID: "fixture", workItemID: nil,
                    kind: "deferred_scope", status: "open", title: "Scope decision",
                    bodyMarkdown: "", createdAt: "", resolvedAt: nil, convertedTaskID: nil
                ), sourceWorkItemID: task.id
            )]
        }
        let snapshot = WorkCardSnapshot.build(task: task, context: context)
        if fixture.allActions {
            XCTAssertTrue(snapshot.showsDesignDocAffordance)
            XCTAssertTrue(snapshot.showsAttachmentsAffordance)
            XCTAssertTrue(snapshot.showsTerminalButton)
            XCTAssertTrue(snapshot.showsMergeWhenReady)
            XCTAssertTrue(snapshot.showsDeferredScopeBadge)
            XCTAssertEqual(snapshot.reviewGuidePresentation?.kind,
                           fixture.guideLifecycle == "failed" ? .refreshFailed : .refreshing)
        }
        var idFrames: [CGRect] = []
        var prFrames: [CGRect] = []
        var overflowFrames: [CGRect] = []
        var actionFrames: [String: CGRect] = [:]
        var symbolFrames: [CGRect] = []
        let card = WorkBoardCardView(
            snapshot: snapshot, onOpenDesignDoc: {}, onRevisionBadgeTap: {},
            onOpenTerminal: {}, onMergeWhenReady: {},
            isRequestingMerge: fixture.requestingMerge,
            onOpenReviewGuide: {}, onRetryReviewGuide: {}, onOpenAttachments: {},
            onAcceptDeferredScope: { _ in }, onCreateTaskFromDeferredScope: { _ in }
        )
            .frame(width: fixture.width)
            .padding(14)
            .background(Color(nsColor: .windowBackgroundColor))
            .onPreferenceChange(ShortIDFramePreferenceKey.self) { idFrames = $0 }
            .onPreferenceChange(FooterPRFramePreferenceKey.self) { prFrames = $0 }
            .onPreferenceChange(FooterOverflowFramePreferenceKey.self) { overflowFrames = $0 }
            .onPreferenceChange(FooterActionFramePreferenceKey.self) { actionFrames = $0 }
            .onPreferenceChange(FooterSymbolFramePreferenceKey.self) { symbolFrames = $0 }
        let host = NSHostingView(rootView: card)
        host.appearance = NSAppearance(named: .aqua)
        host.frame = NSRect(origin: .zero, size: host.fittingSize)
        host.layoutSubtreeIfNeeded()
        let rep = try XCTUnwrap(host.bitmapImageRepForCachingDisplay(in: host.bounds))
        host.cacheDisplay(in: host.bounds, to: rep)
        XCTAssertGreaterThan(rep.pixelsHigh, 50)
        let data = try XCTUnwrap(rep.representation(using: .png, properties: [:]))
        if let output = ProcessInfo.processInfo.environment["TEST_UNDECLARED_OUTPUTS_DIR"] {
            try data.write(to: URL(fileURLWithPath: output).appendingPathComponent(fixture.name + ".png"))
        }
        return (host.bounds.height, idFrames, prFrames, overflowFrames, actionFrames, symbolFrames, data)
    }

    func testAllActionsStayWithinSingleFooterRow() throws {
        var baseline = Fixture(name: "merge-only", inRevision: false, review: false, rollups: false)
        baseline.mergeOnly = true
        let plain = try render(baseline)
        let plainPR = try XCTUnwrap(plain.prFrames.first)
        for lifecycle in ["generating", "failed"] {
            for requesting in [false, true] {
                var fixture = Fixture(name: "all-actions-\(lifecycle)-\(requesting)",
                                      inRevision: false, review: false, rollups: false)
                fixture.allActions = true
                fixture.guideLifecycle = lifecycle
                fixture.requestingMerge = requesting
                let result = try render(fixture)
                XCTAssertEqual(result.height, plain.height, accuracy: 0.5)
                let pr = try XCTUnwrap(result.prFrames.first)
                let id = try XCTUnwrap(result.idFrames.first)
                XCTAssertEqual(pr.width, plainPR.width, accuracy: 0.5, "PR link remains fully visible")
                XCTAssertEqual(pr.minX, plainPR.minX, accuracy: 0.5)
                XCTAssertGreaterThan(pr.width, 20)
                XCTAssertLessThan(pr.maxX, id.minX)
                let merge = try XCTUnwrap(result.actionFrames["merge"])
                XCTAssertGreaterThanOrEqual(merge.minX, pr.maxX)
                for frame in result.actionFrames.values {
                    XCTAssertEqual(frame.midY, id.midY, accuracy: 0.5)
                    XCTAssertEqual(frame.height, 24, accuracy: 0.5)
                }
                XCTAssertFalse(result.symbolFrames.isEmpty)
                for frame in result.symbolFrames {
                    XCTAssertEqual(frame.midY, id.midY, accuracy: 0.5)
                    XCTAssertEqual(frame.size, CGSize(width: 16, height: 16))
                }
                XCTAssertEqual(pr.midY, id.midY, accuracy: 0.5)
                XCTAssertNotNil(result.actionFrames["reviewGuide"])
                XCTAssertNil(result.actionFrames["deferredScope"])
                let overflow = try XCTUnwrap(result.overflowFrames.first, "Lower priority actions use overflow")
                XCTAssertGreaterThanOrEqual(overflow.width, 24)
                XCTAssertGreaterThanOrEqual(overflow.height, 24)
                XCTAssertEqual(overflow.midY, id.midY, accuracy: 0.5)
                XCTAssertGreaterThanOrEqual(overflow.minX, pr.maxX)
                XCTAssertLessThanOrEqual(overflow.maxX, id.minX)
                XCTAssertEqual(id.maxX, 254, accuracy: 1)
                XCTAssertEqual(id.maxY, try XCTUnwrap(plain.idFrames.first).maxY, accuracy: 0.5)
            }
        }
    }

    func testAvailableWidthKeepsActionsInlineInPriorityOrder() throws {
        let priority = ["merge", "reviewGuide", "terminal", "designDoc", "attachments", "deferredScope"]
        var previousCount = 0
        for width: CGFloat in [180, 200, 252, 280, 320, 380, 440] {
            var fixture = Fixture(name: "footer-width-\(width)", inRevision: false, review: false, rollups: false)
            fixture.allActions = true
            fixture.width = width
            let result = try render(fixture)
            fixture.allActions = false
            fixture.name += "-merge-only"
            fixture.mergeOnly = true
            let plain = try render(fixture)
            XCTAssertEqual(result.height, plain.height, accuracy: 0.5)
            let visible = priority.filter { result.actionFrames[$0] != nil }
            XCTAssertEqual(visible, Array(priority.prefix(visible.count)))
            XCTAssertGreaterThanOrEqual(visible.count, previousCount)
            previousCount = visible.count
            let id = try XCTUnwrap(result.idFrames.first)
            let pr = try XCTUnwrap(result.prFrames.first)
            for frame in result.actionFrames.values {
                XCTAssertEqual(frame.midY, id.midY, accuracy: 0.5)
                XCTAssertGreaterThanOrEqual(frame.minX, pr.maxX)
                XCTAssertLessThanOrEqual(frame.maxX, id.minX)
            }
            XCTAssertNotNil(result.actionFrames["merge"])
            if width <= 200 {
                XCTAssertEqual(visible, ["merge"])
                let overflow = try XCTUnwrap(result.overflowFrames.first)
                XCTAssertEqual(overflow.midY, id.midY, accuracy: 0.5)
            }
            if width >= 280 {
                XCTAssertEqual(visible, priority)
                XCTAssertTrue(result.overflowFrames.isEmpty)
            }
        }
    }

    func testNoActionsPreservesCompactFooterHeight() throws {
        var task = WorkTask(
            id: "compact-footer", productID: "fixture", projectID: nil,
            kind: "chore", name: "Compact footer", description: "", status: "in_review",
            priority: "medium", ordinal: nil, prURL: nil,
            deletedAt: nil, createdAt: "", updatedAt: ""
        )
        task.shortID = 1234
        for prURL in [nil, "https://github.com/spinyfin/mono/pull/3040"] {
            task.prURL = prURL
            let snapshot = WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(column: .review))
            let footer = WorkBoardCardFooter(slice: WorkBoardCardFooterSlice(snapshot: snapshot))
            XCTAssertEqual(NSHostingView(rootView: footer.frame(width: 252)).fittingSize.height, 16, accuracy: 0.5)
        }
        var fixture = Fixture(name: "compact-no-actions", inRevision: false, review: false, rollups: false)
        let plain = try render(fixture)
        fixture.mergeOnly = true
        fixture.name = "compact-merge-only"
        let merge = try render(fixture)
        XCTAssertEqual(merge.height - plain.height, 8, accuracy: 0.5)
    }

    func testCompactMergeRequestKeepsIconDimensions() {
        func size(requesting: Bool) -> NSSize {
            NSHostingView(rootView: MergeWhenReadyControl(isRequesting: requesting, onConfirm: {})).fittingSize
        }
        XCTAssertEqual(size(requesting: false), size(requesting: true))
    }

    func testDeferredConflictRendersAtColumnWidth() throws {
        for armed in [false, true] {
            var fixture = Fixture(name: armed ? "deferred-conflict-merge-armed" : "deferred-conflict",
                                  inRevision: false, review: false, rollups: false)
            fixture.conflictDeferred = true
            fixture.mergeArmed = armed
            let result = try render(fixture)
            XCTAssertFalse(result.png.isEmpty)
            let frame = try XCTUnwrap(result.idFrames.first)
            XCTAssertEqual(frame.maxX, 254, accuracy: 1)
            XCTAssertLessThan(frame.maxY, result.height)
        }
    }

    func testRevisionActivityKeepsCardHeightStable() throws {
        let plain = try render(Fixture(name: "without-revision", inRevision: false, review: false, rollups: false))
        let badge = try render(Fixture(name: "with-revision", inRevision: true, review: false, rollups: false))
        XCTAssertEqual(badge.height, plain.height, accuracy: 0.5,
                       "Revision activity changes a fixed status icon, not card height")
        XCTAssertNotEqual(badge.png, plain.png, "The active revision icon must visibly change")
        XCTAssertEqual(badge.idFrames, plain.idFrames, "The footer must not move")
    }

    func testShortIDStaysBottomRight() throws {
        let width: CGFloat = 252 + 28
        var fixtures: [Fixture] = []
        for inRevision in [false, true] {
            for review in [false, true] {
                for rollups in [false, true] {
                    for parentPR in [false, true] {
                        fixtures.append(Fixture(
                            name: "anchor-\(inRevision)-\(review)-\(rollups)-\(parentPR)",
                            inRevision: inRevision, review: review, rollups: rollups,
                            parentPR: parentPR
                        ))
                    }
                }
            }
        }
        fixtures.append(Fixture(
            name: "standalone-with-parent-and-rollup", inRevision: false,
            review: false, rollups: true, parentPR: true, ownPR: false
        ))
        let plain = try render(Fixture(
            name: "single-line-reference", inRevision: false, review: false, rollups: false
        ))
        let lineHeight = try XCTUnwrap(plain.idFrames.first).height
        XCTAssertGreaterThan(lineHeight, 0)
        for fixture in fixtures {
            let result = try render(fixture)
            XCTAssertEqual(result.idFrames.count, 1, "\(fixture.name): duplicate or missing id")
            let frame = try XCTUnwrap(result.idFrames.first, fixture.name)
            // Outer padding is 14pt; card padding is 12pt horizontal / 10pt vertical.
            XCTAssertEqual(frame.maxX, width - 26, accuracy: 1, "\(fixture.name): trailing edge")
            // Inline labels are centered in a slightly taller badge/PR row;
            // the tolerance is smaller than any subsequent footer row.
            XCTAssertEqual(frame.maxY, result.height - 24, accuracy: 6, "\(fixture.name): final row")
            XCTAssertEqual(frame.height, lineHeight, accuracy: 0.5, "\(fixture.name): single line")
        }
    }
}
