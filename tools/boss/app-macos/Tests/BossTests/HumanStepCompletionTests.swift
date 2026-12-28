import XCTest
@testable import Boss

@MainActor
final class HumanStepCompletionTests: XCTestCase {
    func testDragAndMoveCompleteImmediatelyWithoutClientSummary() {
        for useMoveButton in [false, true] {
            let (model, task) = fixture()
            var sent: [[String: Any]] = []
            model.outboundRecorder = { sent.append($0) }
            if useMoveButton {
                model.moveTask(task.id, to: .done)
            } else {
                XCTAssertTrue(model.attemptDrop(task.id, onColumn: .done, group: nil))
            }
            XCTAssertEqual(model.effectiveBoardColumn(for: task), .done)
            XCTAssertEqual(sent.count, 1)
            XCTAssertEqual(sent.first?["type"] as? String, "move_work_item_on_board")
            XCTAssertEqual(sent.first?["id"] as? String, task.id)
            XCTAssertNil(sent.first?["completion_summary"])
            var completed = task
            completed.status = "done"
            completed.completionSummary = "Marked done in the app"
            model.applyEventForTest(.workItemUpdated(item: .chore(completed)))
            XCTAssertEqual(model.effectiveBoardColumn(for: completed), .done)
            XCTAssertNil(model.optimisticColumnByTaskID[task.id])
            XCTAssertNil(model.dragRefusalNotice)
        }
    }

    func testRefusedHumanStepDropBouncesBackAndShowsReason() {
        let (model, task) = fixture()
        XCTAssertTrue(model.attemptDrop(task.id, onColumn: .done, group: nil))
        model.applyEventForTest(.workItemRefused(
            id: task.id, code: "drop_refused", message: "A prerequisite is unfinished", suggestedAction: nil
        ))
        XCTAssertEqual(model.effectiveBoardColumn(for: task), .doing)
        XCTAssertEqual(model.dragRefusalNotice?.message, "A prerequisite is unfinished")
    }

    private func fixture() -> (ChatViewModel, WorkTask) {
        let model = ChatViewModel(socketPath: "/tmp/human-step-\(UUID().uuidString).sock")
        let product = WorkProduct(
            id: "human-product", name: "Example", slug: "example", description: "",
            repoRemoteURL: nil, status: "active", createdAt: "2026-12-28T12:00:00Z", updatedAt: "2026-12-28T12:00:00Z"
        )
        var task = WorkTask(
            id: "human-step", productID: product.id, projectID: nil, kind: "chore",
            name: "Reconnect network", description: "", status: "active", priority: "medium",
            ordinal: nil, prURL: nil, deletedAt: nil,
            createdAt: "2026-12-28T12:00:00Z", updatedAt: "2026-12-28T12:00:00Z", autostart: false
        )
        task.humanDriven = true
        model.products = [product]
        model.selectedWorkProductID = product.id
        model.choresByProductID = [product.id: [task]]
        return (model, task)
    }
}
