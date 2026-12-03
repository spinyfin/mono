import AppKit
import SwiftUI
import XCTest
@testable import Boss

/// Real card renders at the default 280-point column width, including its insets.
@MainActor
final class RevisionFooterRenderTests: XCTestCase {
    private struct Fixture {
        let name: String
        let inRevision: Bool
        let review: Bool
        let rollups: Bool
        var parentPR = false
        var ownPR = true
        var conflictDeferred = false
        var mergeArmed = false
    }

    private func render(_ fixture: Fixture) throws -> (height: CGFloat, idFrames: [CGRect], png: Data) {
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
        let snapshot = WorkCardSnapshot.build(task: task, context: context)
        var idFrames: [CGRect] = []
        let card = WorkBoardCardView(snapshot: snapshot, onRevisionBadgeTap: {})
            .frame(width: 252)
            .padding(14)
            .background(Color(nsColor: .windowBackgroundColor))
            .onPreferenceChange(ShortIDFramePreferenceKey.self) { idFrames = $0 }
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
        return (host.bounds.height, idFrames, data)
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
