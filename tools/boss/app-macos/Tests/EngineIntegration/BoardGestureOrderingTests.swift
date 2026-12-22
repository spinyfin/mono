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
        model.selectedWorkProductID = "gesture-product"
        model.setNavigationMode(.work, refreshWorkOnEntry: false)
        gestureBoardTrace = model.boardDiagnostics
        defer { saveGestureBoardTrace() }
        let product = WorkProduct(id: "gesture-product", name: "Gesture fixture", slug: "gesture-fixture",
            description: "", repoRemoteURL: nil, status: "active", createdAt: "100", updatedAt: "100")
        func card(_ id: String) -> WorkTask {
            WorkTask(id: id, productID: product.id, projectID: nil, kind: "task", name: id,
                description: "", status: "todo", priority: "medium", ordinal: 0,
                prURL: nil, deletedAt: nil, createdAt: "100", updatedAt: "100")
        }
        func apply(_ cards: [WorkTask]) {
            model.applyEventForTest(.workTree(product: product, projects: [], tasks: cards, chores: [],
                taskRuntimes: [], dependencies: [], ideas: []))
            model.presentationUpdates.flush()
        }
        apply([card("gesture-card"), card("survivor")])
        let host = NSHostingView(rootView: WorkBoardView(model: model, style: .classic).environmentObject(model))
        host.frame = NSRect(x: 0, y: 0, width: 1700, height: 900)
        let window = NSWindow(contentRect: host.frame, styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = host
        // SwiftUI installs input routing only for ordered windows. Keep this
        // test window invisible and behind other windows; never activate it.
        window.alphaValue = 0
        window.orderBack(nil)
        defer { window.close() }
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
        default: apply([])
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
