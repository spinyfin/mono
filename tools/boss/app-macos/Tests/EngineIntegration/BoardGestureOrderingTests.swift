import AppKit
import SwiftUI
import XCTest
@testable import BoardGestureDiagnostics
@testable import Boss

/// Exercise the real card's tap handler, with an explicit tree apply
/// between input phases. No engine, timers, retries, or production connection.
@MainActor
final class BoardGestureOrderingTests: BoardGestureDiagnosticTestCase {
    func testGestureErrorMatchingIncludesDetailedContext() {
        XCTAssertTrue(BoardGestureJournal.matches(XCTIssue(type: .thrownError,
            compactDescription: "caught error: InvalidTransition { phase: idle targetPhase: failed(deinit) }")))
        XCTAssertTrue(BoardGestureJournal.matches(XCTIssue(type: .thrownError,
            compactDescription: "caught error", detailedDescription: "Gestures.GesturePhaseQueue failed")))
        XCTAssertFalse(BoardGestureJournal.matches(XCTIssue(type: .assertionFailure,
            compactDescription: "board did not settle")))
    }

    func testJournalRecordsPhasesWithoutRetainingOwners() {
        var ownerID = ""
        var gestureID = ""
        autoreleasepool {
            let owner = NSView()
            let gesture = PhaseProbe()
            ownerID = BoardGestureHooks.identity(owner)
            gestureID = BoardGestureHooks.identity(gesture)
            owner.addGestureRecognizer(gesture)
            gesture.fail()
        }
        let journal = BoardGestureJournal.shared.snapshot().joined(separator: "\n")
        XCTAssertTrue(journal.contains("owner=\(ownerID)"), journal)
        XCTAssertTrue(journal.contains("0->5"), journal)
        XCTAssertTrue(journal.contains("deallocated \(ownerID)"), journal)
        XCTAssertTrue(journal.contains("deallocated \(gestureID)"), journal)
    }

    func testBoardCardAndSectionCorrelationInLifecycleJournal() {
        let diagnostics = BoardDiagnostics()
        let token = diagnostics.token("card-42")
        var ownerBaseID = ""
        var gestureBaseID = ""
        autoreleasepool {
            let owner = NSView()
            let gesture = PhaseProbe()
            ownerBaseID = BoardGestureHooks.identity(owner)
            gestureBaseID = BoardGestureHooks.identity(gesture)
            diagnostics.register(owner, id: "card-42")
            diagnostics.present(column: "backlog", sections: [["section": "sec-abc", "count": "1"]])
            owner.addGestureRecognizer(gesture)
            gesture.fail()
            diagnostics.unregister(owner, id: "card-42")
            diagnostics.disappear(column: "backlog")
        }
        let lifecycle = BoardGestureJournal.shared.lifecycleSnapshot().joined(separator: "\n")
        XCTAssertTrue(lifecycle.contains("card-mounted card=card-42 token=\(token) owner=\(ownerBaseID)"), lifecycle)
        XCTAssertTrue(lifecycle.contains("column-presented column=backlog sections=[sec-abc(1)]"), lifecycle)
        XCTAssertTrue(lifecycle.contains("attach gesture=\(gestureBaseID) card=card-42 token=\(token)"), lifecycle)
        XCTAssertTrue(lifecycle.contains("phase gesture=\(gestureBaseID) card=card-42 token=\(token)"), lifecycle)
        XCTAssertTrue(lifecycle.contains("card-unmounted card=card-42 token=\(token) owner=\(ownerBaseID)"), lifecycle)
        XCTAssertTrue(lifecycle.contains("column-disappeared column=backlog"), lifecycle)
        XCTAssertTrue(lifecycle.contains("deallocated \(ownerBaseID) card=card-42 token=\(token)"), lifecycle)
        XCTAssertTrue(lifecycle.contains("deallocated \(gestureBaseID) card=card-42 token=\(token)"), lifecycle)
    }

    func testSaveGestureBoardTracePreservesEventsWhenTraceCleared() {
        BoardGestureJournal.shared.saveBoardEvents(["100.0 snapshot-apply [\"count\": \"2\"]"])
        gestureBoardTrace = nil
        saveGestureBoardTrace()
        XCTAssertEqual(BoardGestureJournal.shared.boardSnapshot(), ["100.0 snapshot-apply [\"count\": \"2\"]"])
    }

    func testLifecycleEventsAndPreTeardownSnapshotSurviveChurn() {
        var ownerID = ""
        autoreleasepool {
            let owner = NSView()
            let gesture = PhaseProbe()
            ownerID = BoardGestureHooks.identity(owner)
            owner.addGestureRecognizer(gesture)
            gesture.fail()
        }
        BoardGestureJournal.shared.preservePreTeardownSnapshot()
        for index in 0..<320 {
            BoardGestureJournal.shared.record("view inserted churn=\(index)")
        }
        let combined = BoardGestureJournal.shared.snapshot().joined(separator: "\n")
        let lifecycle = BoardGestureJournal.shared.lifecycleSnapshot().joined(separator: "\n")
        let preTeardown = BoardGestureJournal.shared.preTeardownSnapshot().joined(separator: "\n")
        XCTAssertFalse(combined.contains("owner=\(ownerID)"), "combined ring should have rolled over under churn")
        XCTAssertTrue(lifecycle.contains("attach gesture="), lifecycle)
        XCTAssertTrue(lifecycle.contains("0->5"), lifecycle)
        XCTAssertTrue(lifecycle.contains("deallocated \(ownerID)"), lifecycle)
        XCTAssertTrue(preTeardown.contains("deallocated \(ownerID)"), preTeardown)
    }

    func testSnapshotRemovalBetweenInputPhases() async throws {
        try await exercise(phase: "pressed", mutation: "control-click")
        for phase in ["idle", "pressed"] {
            for mutation in ["remove-card", "replace-card", "remove-section"] {
                try await exercise(phase: phase, mutation: mutation)
            }
        }
    }

    private func exercise(phase: String, mutation: String) async throws {
        let model = ChatViewModel(socketPath: "/tmp/board-gesture-unused-\(UUID().uuidString).sock")
        let isRemoveSection = mutation == "remove-section"
        model.selectedWorkProductID = "gesture-product"
        model.workBoardGrouping = isRemoveSection ? .project : .none
        model.setNavigationMode(.work, refreshWorkOnEntry: false)
        gestureBoardTrace = model.boardDiagnostics
        defer { saveGestureBoardTrace() }
        let product = WorkProduct(id: "gesture-product", name: "Gesture fixture", slug: "gesture-fixture",
            description: "", repoRemoteURL: nil, status: "active", createdAt: "100", updatedAt: "100")
        let removableProject = WorkProject(id: "removable-project", productID: product.id, name: "Removable",
            slug: "removable", description: "", goal: "", status: "active", priority: "medium",
            createdAt: "100", updatedAt: "100")
        let survivorProject = WorkProject(id: "survivor-project", productID: product.id, name: "Survivor",
            slug: "survivor", description: "", goal: "", status: "active", priority: "medium",
            createdAt: "100", updatedAt: "100")
        let projects = isRemoveSection ? [removableProject, survivorProject] : []
        func card(_ id: String, projectID: String? = nil) -> WorkTask {
            WorkTask(id: id, productID: product.id, projectID: projectID, kind: "task", name: id,
                description: "", status: "todo", priority: "medium", ordinal: 0,
                prURL: nil, deletedAt: nil, createdAt: "100", updatedAt: "100")
        }
        func apply(_ cards: [WorkTask]) {
            model.applyEventForTest(.workTree(product: product, projects: projects, tasks: cards, chores: [],
                taskRuntimes: [], dependencies: [], ideas: []))
            model.presentationUpdates.flush()
        }
        if isRemoveSection {
            apply([card("gesture-card", projectID: removableProject.id),
                   card("survivor", projectID: survivorProject.id)])
            let beforeSections = model.workSections(in: .backlog)
            XCTAssertTrue(beforeSections.contains { $0.id == "backlog-Removable" && $0.isCollapsible },
                "expected removable collapsible section before apply: \(beforeSections.map(\.id))")
            XCTAssertTrue(beforeSections.contains { $0.id == "backlog-Survivor" && $0.isCollapsible },
                "expected sibling collapsible section before apply: \(beforeSections.map(\.id))")
        } else {
            apply([card("gesture-card"), card("survivor")])
        }
        let host = NSHostingView(rootView: WorkBoardView(model: model, style: .classic).environmentObject(model))
        host.frame = NSRect(x: 0, y: 0, width: 1700, height: 900)
        let window = NSWindow(contentRect: host.frame, styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = host
        // SwiftUI installs input routing only for ordered windows. Keep this
        // test window invisible and behind other windows; never activate it.
        window.alphaValue = 0
        window.orderBack(nil)
        defer {
            BoardGestureJournal.shared.preservePreTeardownSnapshot()
            BoardGestureJournal.shared.record("window close", operation: "teardown")
            window.close()
        }
        for _ in 0..<10 {
            host.layoutSubtreeIfNeeded()
            await Task.yield()
        }
        // Scope the strong reference so the probe cannot keep the removed card alive.
        let point: NSPoint = try {
            let viewport = try XCTUnwrap(model.boardDiagnostics.viewport(for: "gesture-card"))
            BoardGestureJournal.shared.record("card viewport bounds=\(viewport.bounds) visible=\(viewport.visibleRect)")
            return viewport.convert(NSPoint(x: viewport.bounds.midX, y: viewport.bounds.midY), to: nil)
        }()
        XCTAssertNotNil(host.hitTest(host.convert(point, from: nil)))
        BoardGestureJournal.shared.record("input point=\(point) hit=\(String(describing: host.hitTest(host.convert(point, from: nil))))")
        func send(_ type: NSEvent.EventType) throws {
            let event = try XCTUnwrap(NSEvent.mouseEvent(with: type,
                location: point, modifierFlags: [],
                timestamp: ProcessInfo.processInfo.systemUptime, windowNumber: window.windowNumber,
                context: nil, eventNumber: 1, clickCount: 1, pressure: type == .leftMouseUp ? 0 : 1))
            BoardGestureJournal.shared.record("input \(type.rawValue)", operation: "\(phase)/\(mutation)")
            window.sendEvent(event)
        }
        if phase != "idle" { try send(.leftMouseDown) }
        if mutation == "control-click" {
            try send(.leftMouseUp)
            try await Task.sleep(for: .milliseconds(50))
            for _ in 0..<10 { host.layoutSubtreeIfNeeded(); await Task.yield() }
            XCTAssertEqual(model.selectedWorkCardID, "gesture-card",
                "control click must reach the real card: \(BoardGestureJournal.shared.snapshot())")
            return
        }
        BoardGestureJournal.shared.record("snapshot apply begin", operation: "\(phase)/\(mutation)")
        switch mutation {
        case "remove-card": apply([card("survivor")])
        case "replace-card": apply([card("replacement"), card("survivor")])
        default:
            apply([card("survivor", projectID: survivorProject.id)])
            let afterSections = model.workSections(in: .backlog)
            XCTAssertFalse(afterSections.contains { $0.id == "backlog-Removable" },
                "removable section must be absent after apply: \(afterSections.map(\.id))")
            XCTAssertTrue(afterSections.contains { $0.id == "backlog-Survivor" },
                "sibling section must remain mounted after apply: \(afterSections.map(\.id))")
        }
        host.layoutSubtreeIfNeeded()
        XCTAssertNil(model.task(withID: "gesture-card"))
        XCTAssertNil(model.boardDiagnostics.viewport(for: "gesture-card"), "card must unmount before mouse-up")
        BoardGestureJournal.shared.record("snapshot apply complete")
        if phase != "idle" { try send(.leftMouseUp) }
        try await Task.sleep(for: .milliseconds(50))
        let events = BoardGestureJournal.shared.snapshot()
        print("BOARD_GESTURE_ORDERING completed phase=\(phase) mutation=\(mutation) recognizer_transitions=\(events.filter { $0.contains("phase gesture=") }.count) attachments=\(events.filter { $0.contains("attach gesture=") }.count)")
    }
}

private final class PhaseProbe: NSGestureRecognizer {
    func fail() { state = .failed }
}
