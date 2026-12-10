import Combine
import XCTest
@testable import Boss

@MainActor
final class DoingSectionTests: XCTestCase {
    private func item(_ id: String) -> WorkTask {
        WorkTask(
            id: id, productID: "product", projectID: nil, kind: "chore",
            name: id, description: "", status: "active", priority: "medium", ordinal: nil,
            prURL: nil, deletedAt: nil, createdAt: "2026-10-01", updatedAt: "2026-10-01"
        )
    }

    func testOrderCountsAndEmptySectionsUseSharedSectionShape() {
        let rows = [item("queued"), item("review"), item("code"), item("code2")]
        let sections = ChatViewModel.doingSections(items: rows, membership: [
            "review": .reviewing, "code": .coding, "code2": .coding,
        ])
        XCTAssertEqual(sections.map(\.title), ["Coding", "Reviewing", "Queued"])
        XCTAssertEqual(sections.map(\.id), ["doing-coding", "doing-reviewing", "doing-queued"])
        XCTAssertEqual(sections.map { $0.items.count }, [2, 1, 1])
        XCTAssertEqual(sections[0].items.map(\.id), ["code", "code2"])
        XCTAssertTrue(sections.allSatisfy { $0.isCollapsible && $0.defaultExpanded })
        XCTAssertTrue(ChatViewModel.doingSections(items: [], membership: [:]).isEmpty)
        XCTAssertEqual(ChatViewModel.doingSections(items: [item("code")], membership: ["code": .coding]).map(\.title), ["Coding"])
    }

    func testAwaitingOperatorAnswerRoutesToNeedsAttentionEvenWhenExecutionIsLive() {
        var liveBlocked = item("live-blocked")
        liveBlocked.status = "blocked"
        liveBlocked.blockedReason = "awaiting_operator_answer"
        liveBlocked.operatorQuestion = OperatorQuestion(
            id: "oq_live",
            text: "Worker blocked: need input",
            answerType: .multipleChoice,
            explanation: "Context:\nNeed input",
            askedAt: "1790000100",
            executionID: "exec_live",
            choices: ["Unblock with guidance", "Cancel"]
        )
        let sections = ChatViewModel.doingSections(
            items: [liveBlocked, item("other")],
            membership: ["live-blocked": .coding, "other": .coding]
        )
        XCTAssertEqual(sections.map(\.title), ["Needs Attention", "Coding"])
        XCTAssertEqual(sections[0].items.map(\.id), ["live-blocked"])
        XCTAssertEqual(sections[1].items.map(\.id), ["other"])
    }

    func testLiveSnapshotMovesCachedCardsAndOnlyPublishesMembershipChanges() {
        let model = ChatViewModel(socketPath: "/tmp/doing-test-\(UUID().uuidString).sock")
        model.selectedWorkProductID = "product"
        model.choresByProductID = ["product": [item("card")]]
        model.workBoardGrouping = .project
        XCTAssertEqual(model.workSections(in: .doing).map(\.title), ["Queued"])
        var publishes = 0
        let subscription = model.$doingSectionsByID.dropFirst().sink { _ in publishes += 1 }
        for section in [DoingSection.coding, .reviewing, .queued] {
            let membership: [String: DoingSection] = section == .queued ? [:] : ["card": section]
            model.applyEventForTest(.workerLiveStatesList(states: [], doingSections: membership))
            XCTAssertEqual(model.workSections(in: .doing).map(\.title), [section.title])
            XCTAssertEqual(model.workSections(in: .doing).flatMap(\.items).map(\.id), ["card"])
            model.applyEventForTest(.workerLiveStatesList(states: [], doingSections: membership))
        }
        XCTAssertEqual(publishes, 3, "tool events with unchanged membership must not rebuild the board")
        withExtendedLifetime(subscription) {}
    }

    func testPreferencesAreIsolatedFromStandardAndCaptureDomains() throws {
        let key = "test-preference-\(UUID().uuidString)"
        let capture = try XCTUnwrap(UserDefaults(suiteName: BossDefaults.captureSuiteName))
        defer { BossDefaults.store.removeObject(forKey: key) }
        BossDefaults.store.set(true, forKey: key)
        XCTAssertTrue(BossDefaults.store.bool(forKey: key))
        XCTAssertNil(UserDefaults.standard.object(forKey: key))
        XCTAssertNil(capture.object(forKey: key))
    }

    func testCollapsePreferenceUsesTheExistingPersistentKey() {
        let id = "doing-coding"
        let key = WorkBoardSectionCollapse.storageKey(sectionID: id)
        let previous = BossDefaults.store.object(forKey: key)
        defer {
            if let previous { BossDefaults.store.set(previous, forKey: key) }
            else { BossDefaults.store.removeObject(forKey: key) }
        }
        BossDefaults.store.set(true, forKey: key)
        for _ in 0..<2 {
            let section = ChatViewModel.doingSections(items: [item("code")], membership: ["code": .coding])[0]
            XCTAssertFalse(WorkBoardSectionCollapse.isExpanded(sectionID: section.id, defaultExpanded: section.defaultExpanded))
        }
        BossDefaults.store.set(false, forKey: key)
        XCTAssertTrue(WorkBoardSectionCollapse.isExpanded(sectionID: id, defaultExpanded: true))
    }
}

final class DoingSectionWireTests: XCTestCase {
    func testEngineMembershipIsDecodedWithoutInferringFromStates() {
        let client = EngineClient(socketPath: "/tmp/doing-wire-\(UUID().uuidString).sock")
        let delivered = expectation(description: "board membership")
        client.onEvent = { event in
            guard case .workerLiveStatesList(let states, let sections, let dispatch, let requestID) = event else {
                XCTFail("expected worker board snapshot")
                return
            }
            XCTAssertEqual(requestID, "worker-recheck")
            XCTAssertTrue(states.isEmpty)
            XCTAssertEqual(sections, ["code": .coding, "review": .reviewing, "queue": .queued])
            XCTAssertEqual(dispatch, [
                "queue": QueuedDispatch(pool: .main, position: 0, nextUp: true),
                "held": QueuedDispatch(pool: .automation, position: nil),
            ])
            delivered.fulfill()
        }
        client.consumeLineForTesting("""
        {"request_id":"worker-recheck","payload":{"type":"worker_live_states_list","states":[],"doing_sections":{"code":"coding","review":"reviewing","queue":"queued"},"queued_dispatch":{"queue":{"pool":"main","position":0,"next_up":true},"held":{"pool":"automation","position":null,"next_up":false},"bad":{"pool":"nowhere","position":1}}}}
        """)
        wait(for: [delivered], timeout: 2)
    }
}
