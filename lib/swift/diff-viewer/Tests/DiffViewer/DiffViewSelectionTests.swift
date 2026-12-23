import AppKit
import DiffModel
import DiffViewer
import SwiftUI
import XCTest

@MainActor
final class DiffViewSelectionTests: XCTestCase {
    func testPendingClickWinsButAnAppliedTargetDoesNotSuppressLaterScrolling() {
        let document = diffDocument(
            addedFile("first.swift", lines: (1...40).map { "first \($0)" }),
            addedFile("second.swift", lines: (1...40).map { "second \($0)" })
        )
        let first = document.files[0].id
        let second = document.files[1].id
        var target: DiffFileID?
        var reported: [DiffFileID] = []
        let wrapper = DiffView(document: document,
                               scrollTarget: Binding(get: { target }, set: { target = $0 }),
                               onVisibleFileChange: { reported.append($0) })
        let coordinator = wrapper.makeCoordinator()
        let view = wrapper.makeView(coordinator: coordinator)
        view.frame = NSRect(x: 0, y: 0, width: 600, height: 300)
        wrapper.update(view, coordinator: coordinator)
        view.layoutSubtreeIfNeeded()

        // Deliver the old event after a click but before SwiftUI applies it.
        target = second
        coordinator.reportVisibleFile(first, in: view)
        XCTAssertTrue(reported.isEmpty)

        wrapper.update(view, coordinator: coordinator)
        // Also deliver it after the scroll, independently of executor order.
        coordinator.reportVisibleFile(first, in: view)
        XCTAssertTrue(reported.isEmpty)
        coordinator.reportVisibleFile(second, in: view)
        XCTAssertEqual(reported, [second])

        // The target-clearing task has not run yet. A genuine subsequent
        // scroll must still update selection, even with that binding set.
        view.scroll(to: first)
        coordinator.reportVisibleFile(first, in: view)
        XCTAssertEqual(reported, [second, first])
    }

    func testDeferredNotificationsDoNotRestoreAFileThatHasAlreadyBeenLeft() async {
        let document = diffDocument(
            addedFile("first.swift", lines: (1...40).map { "first \($0)" }),
            addedFile("second.swift", lines: (1...40).map { "second \($0)" })
        )
        let second = document.files[1].id
        let delivered = expectation(description: "Current visible file delivered")
        var reported: [DiffFileID] = []
        let wrapper = DiffView(document: document, onVisibleFileChange: { file in
            reported.append(file)
            XCTAssertEqual(file, second, "A deferred notification must not restore the previous selection")
            if file == second { delivered.fulfill() }
        })
        let coordinator = wrapper.makeCoordinator()
        let view = wrapper.makeView(coordinator: coordinator)
        view.frame = NSRect(x: 0, y: 0, width: 600, height: 300)

        // Keep the main actor until both native events have happened. This
        // deterministically delays the initial notification past the scroll;
        // no load, sleeps, or assumptions about task ordering are needed.
        wrapper.update(view, coordinator: coordinator)
        view.layoutSubtreeIfNeeded()
        XCTAssertEqual(view.visibleFile, document.files[0].id)
        view.scroll(to: second)
        XCTAssertEqual(view.visibleFile, second)
        XCTAssertTrue(reported.isEmpty)

        await fulfillment(of: [delivered], timeout: 10)
        XCTAssertEqual(reported, [second])
        XCTAssertEqual(view.visibleFile, second)
    }
}
