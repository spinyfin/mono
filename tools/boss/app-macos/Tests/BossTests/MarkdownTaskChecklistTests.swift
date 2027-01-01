import AppKit
import SwiftUI
import XCTest

@testable import Boss

/// Checklist items in a task's description: which lines are boxes, what a click
/// sends, and what the window and the card show back.
@MainActor
final class MarkdownTaskChecklistTests: XCTestCase {
    private static let description = """
    - [ ] Restart the [agent](https://example.com)
    - [ ] Restart the [agent](https://example.com)
      - [x] Check `status` first

    ```
    - [ ] not a box
    ```
    """

    func testOnlyListItemMarkersAreBoxesAndEachKeepsItsLine() throws {
        let source = """
        1. [x] ordered
        2. [ ] identical
        2. [ ] identical
           - [X] nested

        > - [ ] quoted

        - \\[ ] escaped
        - `[ ]` code
        - [link](https://example.com)

        Prose [ ] and:

            - [ ] indented code
        """
        let document = try AttributedString(
            markdown: source, options: .init(appliesSourcePositionAttributes: true))
        var items: [Int: Bool] = [:]
        for (marker, _) in MarkdownTaskItems.annotate(document, source: source)
            .runs[MarkdownTaskMarkerAttribute.self]
        {
            if case .item(let line, let checked) = marker { items[line] = checked }
        }

        XCTAssertEqual(items, [1: true, 2: false, 3: false, 4: true, 6: false])
        XCTAssertEqual(MarkdownTaskItems.progress(of: source), MarkdownTaskProgress(done: 2, total: 5))
        XCTAssertNil(MarkdownTaskItems.progress(of: "```\n- [ ] not a box\n```"))
        XCTAssertEqual(
            MarkdownTaskItems.plainTextPreview(of: Self.description),
            Self.description
                .replacingOccurrences(of: "- [ ] Restart", with: "\u{2610} Restart")
                .replacingOccurrences(of: "- [x] Check", with: "\u{2611} Check"))
    }

    func testDescriptionWindowSendsTheClickedLineAndFollowsTheDescription() throws {
        let (model, task) = fixture(description: Self.description)
        var sent: [[String: Any]] = []
        model.openTaskDescription(task)
        model.outboundRecorder = { sent.append($0) }
        let window = host(
            AsyncMarkdownViewerView()
                .environmentObject(model)
                .environmentObject(model.asyncMarkdownViewerVM))
        defer { window.contentView = nil }

        try wait { self.boxes(in: window).count == 3 }
        let shown = boxes(in: window)
        XCTAssertEqual(shown.map(\.state), [.off, .off, .on])
        XCTAssertTrue(shown.allSatisfy(\.isEnabled))
        XCTAssertTrue(shown.allSatisfy(\.acceptsFirstResponder))
        // A pointer click reaches the box: the text selection overlay, which
        // covers the rest of the document, stays off it.
        let content = try XCTUnwrap(window.contentView)
        let frameView = try XCTUnwrap(content.superview)
        // Beside the box the overlay still takes the pointer, so text selects.
        for box in shown {
            let centre = box.convert(NSPoint(x: box.bounds.midX, y: box.bounds.midY), to: nil)
            XCTAssertIdentical(content.hitTest(frameView.convert(centre, from: nil)), box)
            let onText = box.convert(NSPoint(x: box.bounds.maxX + 40, y: box.bounds.midY), to: nil)
            let hit = try XCTUnwrap(content.hitTest(frameView.convert(onText, from: nil)))
            XCTAssertTrue(String(describing: type(of: hit)).contains("TextInteraction"), "\(type(of: hit))")
        }
        XCTAssertEqual(
            spokenCheckboxes(in: window),
            ["Restart the agent", "Restart the agent", "Check status first"])

        // The box takes keyboard focus; Space is the native button's own.
        XCTAssertTrue(window.makeFirstResponder(shown[1]))
        shown[1].performClick(nil)

        let request = try XCTUnwrap(
            sent.last { $0["type"] as? String == "set_description_checklist_item" })
        XCTAssertEqual(request["id"] as? String, task.id)
        XCTAssertEqual(request["line"] as? Int, 2)
        XCTAssertEqual(request["checked"] as? Bool, true)
        XCTAssertEqual(request["seen_description"] as? String, task.description)
        // The box waits for the description to change.
        XCTAssertEqual(shown[1].state, .off)

        var ticked = task
        var lines = task.description.components(separatedBy: "\n")
        lines[1] = lines[1].replacingOccurrences(of: "[ ]", with: "[x]")
        ticked.description = lines.joined(separator: "\n")
        model.applyEventForTest(.workItemUpdated(item: .chore(ticked)))

        try wait { self.boxes(in: window).map(\.state) == [.off, .on, .on] }
    }

    func testBoxesDoNotRespondWithoutAWorkItemToChange() throws {
        let (model, task) = fixture(description: Self.description)
        model.openLoadedMarkdown(title: "PR description", markdown: task.description)
        let window = host(
            AsyncMarkdownViewerView()
                .environmentObject(model)
                .environmentObject(model.asyncMarkdownViewerVM))
        defer { window.contentView = nil }

        try wait { self.boxes(in: window).count == 3 }
        XCTAssertEqual(boxes(in: window).map(\.state), [.off, .off, .on])
        XCTAssertTrue(boxes(in: window).allSatisfy { !$0.isEnabled })

        var archived = task
        archived.status = "archived"
        XCTAssertNil(model.checklistToggle(for: archived))
        XCTAssertNotNil(model.checklistToggle(for: task))
    }

    func testARefusedTickSaysWhyUntilTheNextOne() throws {
        let (model, task) = fixture(description: Self.description)
        model.setDescriptionChecklistItem(
            taskID: task.id, line: 1, checked: true, seenDescription: task.description)
        let requestID = try XCTUnwrap(model.checklistRequestTaskIDs.keys.first)

        model.applyEventForTest(.workError(message: "The description changed.", requestId: requestID))

        XCTAssertEqual(model.checklistNoticeByTaskID[task.id], "The description changed.")
        XCTAssertNil(model.workErrorMessage)
        model.setDescriptionChecklistItem(
            taskID: task.id, line: 1, checked: true, seenDescription: task.description)
        XCTAssertNil(model.checklistNoticeByTaskID[task.id])
    }

    func testCardShowsProgressOnlyForATaskAPersonDoes() {
        let (_, task) = fixture(description: Self.description)
        let context = WorkCardSnapshotContext(column: .doing, projectName: "Boss")

        XCTAssertEqual(
            WorkCardSnapshot.build(task: task, context: context).checklistProgress,
            MarkdownTaskProgress(done: 1, total: 3))
        var workers = task
        workers.humanDriven = false
        XCTAssertNil(WorkCardSnapshot.build(task: workers, context: context).checklistProgress)
    }

    func testSuccessfulTickClearsChecklistRequestTracking() throws {
        let (model, task) = fixture(description: Self.description)
        model.setDescriptionChecklistItem(
            taskID: task.id, line: 1, checked: true, seenDescription: task.description)
        XCTAssertEqual(model.checklistRequestTaskIDs.count, 1)

        var ticked = task
        ticked.description = task.description.replacingOccurrences(
            of: "- [ ] Restart", with: "- [x] Restart")
        model.applyEventForTest(.workItemUpdated(item: .chore(ticked)))

        XCTAssertTrue(model.checklistRequestTaskIDs.isEmpty)
    }

    func testOpenDescriptionKeepsSubscriptionAndRefreshesAfterProductSwitch() async throws {
        let (model, taskA) = fixture(description: Self.description)
        let productB = WorkProduct(
            id: "product-b", name: "Other", slug: "other", description: "",
            repoRemoteURL: nil, status: "active",
            createdAt: "2026-12-30T12:00:00Z", updatedAt: "2026-12-30T12:00:00Z")
        model.products.append(productB)
        var sent: [[String: Any]] = []
        model.outboundRecorder = { sent.append($0) }
        model.refetchCoalescingPolicy = RefetchCoalescingPolicy(window: .milliseconds(10), maxWait: .milliseconds(50))

        model.openTaskDescription(taskA)
        let window = host(
            AsyncMarkdownViewerView()
                .environmentObject(model)
                .environmentObject(model.asyncMarkdownViewerVM))
        defer { window.contentView = nil }

        try wait { self.boxes(in: window).count == 3 }
        try wait { model.openDescriptionProductIDs == ["product"] }

        // Switch the board to product B. The open description for product A
        // must keep A's work topic subscribed.
        model.selectedWorkProductID = "product-b"
        model.refreshWorkSubscriptions(refreshRemediation: false)
        XCTAssertTrue(model.subscribedWorkTopics.contains(model.workTopic(forProductID: "product")))
        XCTAssertTrue(model.subscribedWorkTopics.contains(model.workTopic(forProductID: "product-b")))

        sent.removeAll()
        model.applyEventForTest(.workInvalidated(
            topic: model.workTopic(forProductID: "product"),
            productId: "product",
            itemIds: [taskA.id],
            invalidationClass: .runtime))

        let settled = await model.waitForRefetchBurstsForTest(timeout: .seconds(2))
        XCTAssertTrue(settled)
        XCTAssertTrue(sent.contains {
            $0["type"] as? String == "get_work_tree" && $0["product_id"] as? String == "product"
        })

        // Apply the external checklist update and verify the open description
        // updates even though product B is selected on the board.
        var ticked = taskA
        var lines = taskA.description.components(separatedBy: "\n")
        lines[0] = lines[0].replacingOccurrences(of: "[ ]", with: "[x]")
        ticked.description = lines.joined(separator: "\n")
        model.applyEventForTest(.workItemUpdated(item: .chore(ticked)))

        try wait { self.boxes(in: window).map(\.state) == [.on, .off, .on] }
        XCTAssertEqual(MarkdownTaskItems.progress(of: model.task(withID: taskA.id)!.description),
                       MarkdownTaskProgress(done: 2, total: 3))
    }

    func testChecklistStatusBarDisablesMarkDoneWhenReadOnly() throws {
        let allTicked = """
        - [x] One
        - [x] Two
        """
        let (model, task) = fixture(description: allTicked)
        let readOnlyWindow = host(ChecklistStatusBar(
            task: task, source: allTicked, model: model, isReadOnly: true))
        defer { readOnlyWindow.contentView = nil }
        try wait { self.markDoneEnabled(in: readOnlyWindow) != nil }
        XCTAssertEqual(markDoneEnabled(in: readOnlyWindow), false)

        let editableWindow = host(ChecklistStatusBar(
            task: task, source: allTicked, model: model, isReadOnly: false))
        defer { editableWindow.contentView = nil }
        try wait { self.markDoneEnabled(in: editableWindow) != nil }
        XCTAssertEqual(markDoneEnabled(in: editableWindow), true)
    }

    private func markDoneEnabled(in window: NSWindow) -> Bool? {
        AccessibilityTestHelpers.withAccessibilityTree {
            guard let root = window.contentView else { return nil }
            root.layoutSubtreeIfNeeded()
            guard let button = AccessibilityTestHelpers.findIdentifier("checklist-mark-done", in: root)
            else { return nil }
            return AccessibilityTestHelpers.isEnabled(button)
        }
    }

    private func fixture(description: String) -> (ChatViewModel, WorkTask) {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        model.engine.simulateConnectedForTesting = true
        model.isConnected = true
        model.asyncMarkdownViewerOpener = {}
        var task = WorkTask(
            id: "checklist", productID: "product", projectID: nil, kind: "chore",
            name: "Restart agents", description: description, status: "active", priority: "medium",
            ordinal: nil, prURL: nil, deletedAt: nil,
            createdAt: "2026-12-30T12:00:00Z", updatedAt: "2026-12-30T12:00:00Z"
        )
        task.humanDriven = true
        model.products = [
            WorkProduct(
                id: "product", name: "Example", slug: "example", description: "",
                repoRemoteURL: nil, status: "active",
                createdAt: "2026-12-30T12:00:00Z", updatedAt: "2026-12-30T12:00:00Z")
        ]
        model.selectedWorkProductID = "product"
        model.choresByProductID = ["product": [task]]
        return (model, task)
    }

    private func host(_ view: some View) -> NSWindow {
        let hosting = NSHostingView(rootView: view.frame(width: 760, height: 600))
        hosting.frame = NSRect(x: 0, y: 0, width: 760, height: 600)
        let window = NSWindow(
            contentRect: hosting.frame, styleMask: [], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = hosting
        hosting.layoutSubtreeIfNeeded()
        return window
    }

    /// The checkboxes in `window`, top to bottom.
    private func boxes(in window: NSWindow) -> [NSButton] {
        func find(_ view: NSView) -> [NSButton] {
            if let button = view as? NSButton,
               button.accessibilityIdentifier() == "markdown-task-checkbox"
            {
                return [button]
            }
            return view.subviews.flatMap(find)
        }
        guard let root = window.contentView else { return [] }
        root.layoutSubtreeIfNeeded()
        return find(root).sorted {
            $0.convert($0.bounds, to: nil).midY > $1.convert($1.bounds, to: nil).midY
        }
    }

    /// The names of the elements VoiceOver is offered as checkboxes.
    private func spokenCheckboxes(in window: NSWindow) -> [String] {
        AccessibilityTestHelpers.withAccessibilityTree {
            var names: [String] = []
            guard let root = window.contentView else { return names }
            AccessibilityTestHelpers.walk(root) { node in
                if AccessibilityTestHelpers.role(of: node) == NSAccessibility.Role.checkBox.rawValue {
                    names.append(AccessibilityTestHelpers.label(of: node) ?? "")
                }
            }
            return names
        }
    }

    private func wait(
        file: StaticString = #filePath, line: UInt = #line, until condition: () -> Bool
    ) throws {
        let deadline = Date().addingTimeInterval(5)
        while !condition(), Date() < deadline {
            RunLoop.current.run(until: Date().addingTimeInterval(0.01))
        }
        _ = try XCTUnwrap(condition() ? true : nil, "condition not met", file: file, line: line)
    }
}
