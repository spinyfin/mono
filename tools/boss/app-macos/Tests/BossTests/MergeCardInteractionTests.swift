import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class MergeCardInteractionTests: XCTestCase {
    func testReadyCardMergeClickShowsConfirmationFeedbackAcrossReviewStates() throws {
        try AccessibilityTestHelpers.withAccessibilityTree {
            let states = ["conflict", "blocked-revision"] + ReviewSection.allCases.map(\.rawValue)
            for state in states {
                let model = ChatViewModel(socketPath: "/tmp/boss-card-click-\(UUID().uuidString).sock")
                var task = WorkTask(id: "merge-card", productID: "product", projectID: nil,
                                    kind: "chore", name: "Merge reviewed changes", description: "", status: "in_review",
                                    priority: "medium", ordinal: nil, prURL: "https://github.com/example/repo/pull/1",
                                    deletedAt: nil, createdAt: "", updatedAt: "")
                task.reviewSection = ReviewSection(rawValue: state) ?? .ready
                task.ciRequiredState = "success"
                task.readyForReview = state == "ready"
                if state == "conflict" {
                    task.prMergeableState = "conflicting"
                    task.conflictResolutionDeferred = true
                    task.mergeBlockingState = WorkMergeBlockingState(
                        kind: MergeBlockingKind.conflict, badgeLabel: "Conflict",
                        statusLine: "Pull request has merge conflicts", tooltip: "Merge to resolve conflicts."
                    )
                }
                if state == "blocked-revision" {
                    var revision = WorkTask(id: "revision", productID: "product", projectID: nil,
                                            kind: "revision", name: "Address review", description: "", status: "blocked",
                                            priority: "medium", ordinal: nil, prURL: task.prURL,
                                            deletedAt: nil, createdAt: "", updatedAt: "")
                    revision.parentTaskId = task.id
                    revision.boardFoldedRevision = true
                    revision.blockedReason = "review_feedback"
                    model.productLevelRevisionsByProductID = ["product": [revision]]
                    task.reviewSection = .blocked
                }
                model.choresByProductID = ["product": [task]]
                let host = NSHostingView(rootView: WorkBoardObservedCard(
                    id: task.id, column: .review, style: .classic, model: model
                ))
                let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 320, height: 440),
                                      styleMask: [.borderless], backing: .buffered, defer: false)
                window.contentView = host
                host.frame = NSRect(x: 0, y: 0, width: 320, height: 440)
                host.layoutSubtreeIfNeeded()
                RunLoop.current.run(until: Date().addingTimeInterval(0.05))
                host.layoutSubtreeIfNeeded()
                if let bitmap = host.bitmapImageRepForCachingDisplay(in: host.bounds) {
                    host.cacheDisplay(in: host.bounds, to: bitmap)
                }
                let button = try XCTUnwrap(
                    AccessibilityTestHelpers.findButton(labeled: "Merge when ready", in: host),
                    "state=\(state)"
                )
                XCTAssertTrue(
                    AccessibilityTestHelpers.performPress(button),
                    "Merge control must expose its press action: state=\(state)"
                )
                RunLoop.current.run(until: Date().addingTimeInterval(0.05))
                host.layoutSubtreeIfNeeded()
                model.presentationUpdates.flush()
                XCTAssertNil(model.mergeFeedbackNotice, "state=\(state)")
                XCTAssertTrue(model.mergingWhenReadyIDs.isEmpty, "consent must precede the RPC")
                XCTAssertNil(model.selectedWorkCardID, "Merge must not select the containing card")
            }
        }
    }

    // Covers footer action routing and selection only: an accessibility press
    // does not reproduce mouse or keyboard focus. Verify the rounded keyboard
    // indicator and footer focus effects visually in an interactive window.
    func testDesignDocButtonClickDoesNotSelectCard() throws {
        try AccessibilityTestHelpers.withAccessibilityTree {
            let model = ChatViewModel(socketPath: "/tmp/boss-card-doc-\(UUID().uuidString).sock")
            var task = WorkTask(id: "doc-card", productID: "product", projectID: nil,
                                kind: "chore", name: "Card with design doc", description: "", status: "in_review",
                                priority: "medium", ordinal: nil, prURL: "https://github.com/example/repo/pull/2",
                                deletedAt: nil, createdAt: "", updatedAt: "")
            task.docLinkState = .broken(reason: "Missing doc")
            model.choresByProductID = ["product": [task]]
            let host = NSHostingView(rootView: WorkBoardObservedCard(
                id: task.id, column: .review, style: .classic, model: model
            ))
            let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 320, height: 440),
                                  styleMask: [.borderless], backing: .buffered, defer: false)
            window.contentView = host
            host.frame = NSRect(x: 0, y: 0, width: 320, height: 440)
            host.layoutSubtreeIfNeeded()
            RunLoop.current.run(until: Date().addingTimeInterval(0.05))
            host.layoutSubtreeIfNeeded()
            if let bitmap = host.bitmapImageRepForCachingDisplay(in: host.bounds) {
                host.cacheDisplay(in: host.bounds, to: bitmap)
            }
            let button = try XCTUnwrap(
                AccessibilityTestHelpers.findButton(labeled: "Design doc pointer is broken", in: host)
            )
            XCTAssertTrue(
                AccessibilityTestHelpers.performPress(button),
                "Design doc control must expose its press action"
            )
            RunLoop.current.run(until: Date().addingTimeInterval(0.05))
            host.layoutSubtreeIfNeeded()
            model.presentationUpdates.flush()
            XCTAssertEqual(model.workErrorMessage, "Doc pointer is broken: Missing doc")
            XCTAssertNil(model.selectedWorkCardID, "Design doc button must not select the containing card")
        }
    }
}
