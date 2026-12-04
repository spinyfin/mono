import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class MergeCardInteractionTests: XCTestCase {
    func testReadyCardMergeClickShowsConfirmationFeedbackAcrossReviewStates() throws {
        // SwiftUI builds its virtual accessibility tree only while an AX client is active.
        _ = NSApplication.shared.perform(NSSelectorFromString("accessibilitySetValue:forAttribute:"),
                                         with: NSNumber(value: true), with: "AXEnhancedUserInterface")
        defer {
            _ = NSApplication.shared.perform(NSSelectorFromString("accessibilitySetValue:forAttribute:"),
                                             with: NSNumber(value: false), with: "AXEnhancedUserInterface")
        }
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
            let button = try XCTUnwrap(findButton(labeled: "Merge when ready", in: host), "state=\(state)")
            let press = NSSelectorFromString("accessibilityPerformPress")
            guard button.responds(to: press) else {
                XCTFail("Merge control must expose its press action: state=\(state)")
                return
            }
            typealias Press = @convention(c) (AnyObject, Selector) -> Bool
            let performPress = unsafeBitCast(button.method(for: press), to: Press.self)
            XCTAssertTrue(performPress(button, press))
            RunLoop.current.run(until: Date().addingTimeInterval(0.05))
            host.layoutSubtreeIfNeeded()
            model.presentationUpdates.flush()
            XCTAssertTrue(try XCTUnwrap(model.mergeFeedbackNotice?.message).contains("Confirm Merge When Ready"), "state=\(state)")
            XCTAssertTrue(model.mergingWhenReadyIDs.isEmpty, "consent must precede the RPC")
            XCTAssertNil(model.selectedWorkCardID, "Merge must not select the containing card")
        }
    }

    // Covers footer action routing and selection only: an accessibility press
    // does not reproduce mouse or keyboard focus. Verify the rounded keyboard
    // indicator and footer focus effects visually in an interactive window.
    func testDesignDocButtonClickDoesNotSelectCard() throws {
        _ = NSApplication.shared.perform(NSSelectorFromString("accessibilitySetValue:forAttribute:"),
                                         with: NSNumber(value: true), with: "AXEnhancedUserInterface")
        defer {
            _ = NSApplication.shared.perform(NSSelectorFromString("accessibilitySetValue:forAttribute:"),
                                             with: NSNumber(value: false), with: "AXEnhancedUserInterface")
        }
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
        let button = try XCTUnwrap(findButton(labeled: "Design doc pointer is broken", in: host))
        let press = NSSelectorFromString("accessibilityPerformPress")
        guard button.responds(to: press) else {
            XCTFail("Design doc control must expose its press action")
            return
        }
        typealias Press = @convention(c) (AnyObject, Selector) -> Bool
        let performPress = unsafeBitCast(button.method(for: press), to: Press.self)
        XCTAssertTrue(performPress(button, press))
        RunLoop.current.run(until: Date().addingTimeInterval(0.05))
        host.layoutSubtreeIfNeeded()
        model.presentationUpdates.flush()
        XCTAssertEqual(model.workErrorMessage, "Doc pointer is broken: Missing doc")
        XCTAssertNil(model.selectedWorkCardID, "Design doc button must not select the containing card")
    }

    private func findButton(labeled targetLabel: String, in element: Any) -> NSObject? {
        guard let node = element as? NSObject else { return nil }
        let role: String?
        let label: String?
        let children: [Any]
        if let accessible = node as? any NSAccessibilityProtocol {
            role = accessible.accessibilityRole()?.rawValue
            label = accessible.accessibilityLabel()
            children = accessible.accessibilityChildren() ?? []
        } else {
            role = property("accessibilityRole", of: node) as? String
            label = property("accessibilityLabel", of: node) as? String
                ?? property("accessibilityTitle", of: node) as? String
            children = property("accessibilityChildren", of: node) as? [Any] ?? []
        }
        if role == NSAccessibility.Role.button.rawValue, label == targetLabel { return node }
        for child in children {
            if let button = findButton(labeled: targetLabel, in: child) { return button }
        }
        return nil
    }

    // SwiftUI virtual nodes implement accessibility selectors without declaring
    // conformance to the complete AppKit protocol.
    private func property(_ name: String, of node: NSObject) -> Any? {
        let selector = NSSelectorFromString(name)
        guard node.responds(to: selector) else { return nil }
        return node.perform(selector)?.takeUnretainedValue()
    }
}
