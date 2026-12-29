import XCTest
@testable import Boss

final class WorkTreeDeltaCacheTests: XCTestCase {
    private let parsers = EngineClient(socketPath: "/tmp/boss-delta-cache-unused.sock").workTreeParsers

    private func productRow(_ id: String = "product", name: String = "Product") -> [String: Any] {
        ["id": id, "name": name, "slug": id, "description": "", "status": "active", "created_at": "", "updated_at": ""]
    }
    private func taskRow(_ id: String, name: String? = nil) -> [String: Any] {
        ["id": id, "product_id": "product", "kind": "chore", "name": name ?? id, "description": "",
         "status": "todo", "created_at": "", "updated_at": ""]
    }
    private func itemRow(_ id: String) -> [String: Any] {
        ["id": id, "kind": "k", "status": "open", "title": id, "body_markdown": "", "created_at": ""]
    }
    private func groupRow(_ id: String) -> [String: Any] {
        ["id": id, "product_id": "product", "kind": "question", "source_kind": "task",
         "grouping_key": id, "generation": 1, "state": "open", "created_at": ""]
    }
    private func memberRow(_ id: String) -> [String: Any] {
        ["id": id, "group_id": "g", "ordinal": 1, "answer_state": "open", "created_at": "",
         "confidence_source": "agent", "score": 0]
    }
    private func plannerRow(_ project: String, _ outcome: String) -> [String: Any] {
        ["run_id": "run_\(project)", "project_id": project, "outcome": outcome, "created_at": "", "updated_at": ""]
    }
    private func update(_ sequence: UInt64, base: UInt64? = nil, product: String = "product",
                        _ changes: [String: Any]) -> [String: Any] {
        var update: [String: Any] = ["product_id": product, "sequence": sequence, "changes": changes]
        if let base { update["base_sequence"] = base }
        return update
    }

    func testAttentionDeltasRetainUnchangedRowsAndRemoveDismissedGroups() throws {
        var cache = ParsedWorkTreeDeltaCache()
        _ = try XCTUnwrap(cache.apply(update(1, [
            "product": productRow(),
            "attention_items": [itemRow("old"), itemRow("kept")],
            "attention_groups": [groupRow("old"), groupRow("kept")],
            "attention_members": [memberRow("old"), memberRow("kept")],
        ]), parsers: parsers))
        let order = ["kept", "new"]
        let next = try XCTUnwrap(cache.apply(update(2, base: 1, [
            "attention_items": ["upserts": [itemRow("new")], "order": order],
            "attention_groups": ["upserts": [groupRow("new")], "order": order],
            "attention_members": ["upserts": [memberRow("new")], "order": order],
        ]), parsers: parsers))
        XCTAssertEqual(next.attentionItems.map(\.id), order)
        XCTAssertEqual(next.attentionGroups.map(\.id), order)
        XCTAssertEqual(next.attentionMembers.map(\.id), order)
    }

    func testPlannerRunsAndRuntimesMergeOnTheirOwnKeys() throws {
        var cache = ParsedWorkTreeDeltaCache()
        _ = try XCTUnwrap(cache.apply(update(1, [
            "product": productRow(),
            "planner_runs": [plannerRow("a", "staged"), plannerRow("b", "staged")],
            "task_runtimes": [["work_item_id": "t", "run_status": "running"]],
        ]), parsers: parsers))
        let released = try XCTUnwrap(cache.apply(update(2, base: 1, [
            "planner_runs": ["upserts": [plannerRow("a", "applied")]],
            "task_runtimes": ["upserts": [["work_item_id": "t", "run_status": "done"]]],
        ]), parsers: parsers))
        XCTAssertEqual(released.plannerRuns.map(\.projectID), ["a", "b"])
        XCTAssertEqual(released.plannerRuns.map(\.outcome), ["applied", "staged"])
        XCTAssertEqual(released.taskRuntimes.map(\.runStatus), ["done"])
        let undone = try XCTUnwrap(cache.apply(update(3, base: 2, [
            "planner_runs": ["upserts": [], "order": ["b"]],
            "task_runtimes": ["upserts": [], "order": []],
        ]), parsers: parsers))
        XCTAssertEqual(undone.plannerRuns.map(\.projectID), ["b"])
        XCTAssertTrue(undone.taskRuntimes.isEmpty)
    }

    func testReplacePatchesAndCollectionsTheSnapshotOmitted() throws {
        var cache = ParsedWorkTreeDeltaCache()
        _ = try XCTUnwrap(cache.apply(update(1, ["product": productRow()]), parsers: parsers))
        let peer: [String: Any] = ["id": "peer", "kind": "task", "name": "Peer", "product_id": "other",
                                   "product_slug": "other", "status": "todo"]
        let next = try XCTUnwrap(cache.apply(update(2, base: 1, [
            "product": ["replace": productRow(name: "Renamed")],
            "dependencies": ["replace": [["dependent_id": "root", "prerequisite_id": "peer"]]],
            "external_dependency_refs": ["upserts": [peer], "order": ["peer"]],
        ]), parsers: parsers))
        XCTAssertEqual(next.product.name, "Renamed")
        XCTAssertEqual(next.dependencies.map(\.prerequisiteID), ["peer"])
        XCTAssertEqual(next.dependencies.first?.externalPeer?.name, "Peer")
    }

    func testRemovedRowsArePrunedAndCannotBeReorderedBackIn() throws {
        var cache = ParsedWorkTreeDeltaCache()
        _ = try XCTUnwrap(cache.apply(update(1, ["product": productRow(), "tasks": [taskRow("a"), taskRow("b")]]),
                                      parsers: parsers))
        _ = try XCTUnwrap(cache.apply(update(2, base: 1, ["tasks": ["upserts": [], "order": ["a"]]]), parsers: parsers))
        XCTAssertNil(cache.apply(update(3, base: 2, ["tasks": ["upserts": [], "order": ["a", "b"]]]), parsers: parsers))
    }

    // MARK: - Changed ids

    private func edgeRow(_ dependent: String, _ prerequisite: String) -> [String: Any] {
        ["dependent_id": dependent, "prerequisite_id": prerequisite]
    }

    func testAFullSnapshotLeavesChangedItemIDsNil() throws {
        var cache = ParsedWorkTreeDeltaCache()
        let snapshot = try XCTUnwrap(cache.apply(update(1, [
            "product": productRow(), "tasks": [taskRow("a")], "chores": [taskRow("b")],
        ]), parsers: parsers))
        XCTAssertNil(snapshot.changedItemIDs)
    }

    func testDeltaChangedIDsCoverTasksChoresRuntimesAndDoneReferences() throws {
        var cache = ParsedWorkTreeDeltaCache()
        _ = try XCTUnwrap(cache.apply(update(1, [
            "product": productRow(),
            "tasks": [taskRow("t1"), taskRow("t2")],
            "chores": [taskRow("c1"), taskRow("c2")],
            "task_runtimes": [["work_item_id": "t1", "run_status": "running"]],
            "dependency_refs": [taskRow("r1"), taskRow("r2")],
        ]), parsers: parsers))
        func changed(_ field: String, _ patch: [String: Any], sequence: UInt64, base: UInt64) throws -> Set<String>? {
            try XCTUnwrap(cache.apply(update(sequence, base: base, [field: patch]), parsers: parsers)).changedItemIDs
        }
        XCTAssertEqual(try changed("tasks", ["upserts": [taskRow("t2", name: "renamed")]], sequence: 2, base: 1), ["t2"])
        XCTAssertEqual(try changed("chores", ["upserts": [taskRow("c1", name: "renamed")]], sequence: 3, base: 2), ["c1"])
        XCTAssertEqual(try changed("task_runtimes",
                                   ["upserts": [["work_item_id": "t1", "run_status": "done"]]], sequence: 4, base: 3), ["t1"])
        XCTAssertEqual(try changed("dependency_refs", ["upserts": [taskRow("r2", name: "renamed")]], sequence: 5, base: 4), ["r2"])
        // Membership changes through `order` count as changes, for additions and removals.
        XCTAssertEqual(try changed("tasks", ["upserts": [taskRow("t3")], "order": ["t1", "t3"]], sequence: 6, base: 5),
                       ["t2", "t3"])
        XCTAssertEqual(try changed("chores", ["upserts": [], "order": ["c1"]], sequence: 7, base: 6), ["c2"])
    }

    func testDeltaChangedIDsNameBothEndsOfAddedAndRemovedDependencyEdges() throws {
        var cache = ParsedWorkTreeDeltaCache()
        _ = try XCTUnwrap(cache.apply(update(1, [
            "product": productRow(), "dependencies": [edgeRow("a", "b"), edgeRow("x", "y")],
        ]), parsers: parsers))
        let added = try XCTUnwrap(cache.apply(update(2, base: 1, [
            "dependencies": ["replace": [edgeRow("a", "b"), edgeRow("x", "y"), edgeRow("p", "q")]],
        ]), parsers: parsers))
        XCTAssertEqual(added.changedItemIDs, ["p", "q"])
        let rewired = try XCTUnwrap(cache.apply(update(3, base: 2, [
            "dependencies": ["replace": [edgeRow("a", "c"), edgeRow("x", "y"), edgeRow("p", "q")]],
        ]), parsers: parsers))
        XCTAssertEqual(rewired.changedItemIDs, ["a", "b", "c"])
        let removed = try XCTUnwrap(cache.apply(update(4, base: 3, [
            "dependencies": ["replace": [edgeRow("a", "c"), edgeRow("p", "q")]],
        ]), parsers: parsers))
        XCTAssertEqual(removed.changedItemIDs, ["x", "y"])
    }

    func testSkippedRowsKeepTheirPlaceUntilTheyParse() throws {
        var cache = ParsedWorkTreeDeltaCache()
        let initial = try XCTUnwrap(cache.apply(update(1, [
            "product": productRow(), "tasks": [taskRow("a"), ["id": "bad"], taskRow("c")],
        ]), parsers: parsers))
        XCTAssertEqual(initial.tasks.map(\.id), ["a", "c"])
        let fixed = try XCTUnwrap(cache.apply(update(2, base: 1, ["tasks": ["upserts": [taskRow("bad")]]]),
                                              parsers: parsers))
        XCTAssertEqual(fixed.tasks.map(\.id), ["a", "bad", "c"])
        let broken = try XCTUnwrap(cache.apply(update(3, base: 2, ["tasks": ["upserts": [["id": "a"]]]]),
                                               parsers: parsers))
        XCTAssertEqual(broken.tasks.map(\.id), ["bad", "c"])
    }

    func testMalformedPatchResetsTheBase() throws {
        let malformed: [[String: Any]] = [
            ["tasks": "not a patch"],
            ["tasks": ["order": ["a"]]],
            ["tasks": ["upserts": [["name": "no id"]]]],
            ["tasks": ["upserts": [], "order": ["a", "a"]]],
            ["tasks": ["upserts": [], "order": ["unknown"]]],
            ["product": ["replace": productRow("different")]],
            ["dependencies": ["upserts": []]],
        ]
        for changes in malformed {
            var cache = ParsedWorkTreeDeltaCache()
            _ = try XCTUnwrap(cache.apply(update(1, ["product": productRow(), "tasks": [taskRow("a")]]),
                                          parsers: parsers))
            XCTAssertNil(cache.apply(update(2, base: 1, changes), parsers: parsers), "\(changes)")
            XCTAssertNil(cache.apply(update(2, base: 1, [:]), parsers: parsers), "base survived \(changes)")
        }
    }

    func testGapAndConnectionRecovery() throws {
        var cache = ParsedWorkTreeDeltaCache()
        cache.startConnection(1)
        let snapshot = update(1, ["product": productRow(), "tasks": [taskRow("a")]])
        let patch = update(2, base: 1, ["tasks": ["upserts": [taskRow("a", name: "Renamed")]]])
        XCTAssertNotNil(cache.apply(snapshot, parsers: parsers))
        cache.startConnection(1) // Another frame on the same connection retains the base.
        XCTAssertNotNil(cache.apply(patch, parsers: parsers))
        XCTAssertNil(cache.apply(patch, parsers: parsers), "Duplicate or missing bases must trigger full recovery")
        XCTAssertNotNil(cache.apply(snapshot, parsers: parsers))
        var wrongProduct = patch
        wrongProduct["product_id"] = "different"
        XCTAssertNil(cache.apply(wrongProduct, parsers: parsers))
        XCTAssertNotNil(cache.apply(patch, parsers: parsers), "Rejected patches must not corrupt the base")
        XCTAssertNotNil(cache.apply(snapshot, parsers: parsers))
        cache.startConnection(2)
        XCTAssertNil(cache.apply(patch, parsers: parsers), "A new connection must not match the old base")
        XCTAssertNotNil(cache.apply(snapshot, parsers: parsers))
        cache.resetBase()
        XCTAssertNil(cache.apply(patch, parsers: parsers))
        XCTAssertNotNil(cache.apply(snapshot, parsers: parsers))
        XCTAssertNotNil(cache.apply(patch, parsers: parsers))
    }

    func testParsedCacheReusesUnchangedRowsOnDelta() throws {
        var cache = ParsedWorkTreeDeltaCache()
        let product = WorkProduct(
            id: "product", name: "P", slug: "p", description: "",
            repoRemoteURL: nil, status: "active", createdAt: "1", updatedAt: "1"
        )
        var taskParseCalls = 0
        let parsers = ParsedWorkTreeDeltaCache.Parsers(
            product: { ($0["id"] as? String) == "product" ? product : nil },
            project: { _ in nil },
            task: { row in
                taskParseCalls += 1
                guard let id = row["id"] as? String else { return nil }
                return WorkTask(
                    id: id, productID: "product", projectID: nil, kind: "project_task",
                    name: row["name"] as? String ?? id,
                    description: row["description"] as? String ?? "",
                    status: "todo", priority: "medium", ordinal: 0,
                    prURL: nil, deletedAt: nil, createdAt: "1", updatedAt: "1"
                )
            },
            runtime: { _ in nil },
            dependency: { _ in nil },
            externalPeer: { _ in nil },
            idea: { _ in nil },
            attentionItem: { _ in nil },
            attentionGroup: { _ in nil },
            attentionMember: { _ in nil },
            plannerRun: { _ in nil },
            doneSummary: { WorkDoneSummary($0) }
        )

        let total = 3_173
        let rawTasks: [[String: Any]] = (0..<total).map { idx in
            ["id": "t-\(idx)", "name": "Card \(idx)", "description": "Initial \(idx)"]
        }
        let initial = try XCTUnwrap(cache.apply([
            "product_id": "product",
            "sequence": UInt64(1),
            "changes": ["product": ["id": "product"], "tasks": rawTasks],
        ], parsers: parsers))
        XCTAssertEqual(initial.tasks.count, total)
        XCTAssertEqual(taskParseCalls, total)

        taskParseCalls = 0
        let delta = try XCTUnwrap(cache.apply([
            "product_id": "product",
            "sequence": UInt64(2),
            "base_sequence": UInt64(1),
            "changes": [
                "tasks": [
                    "upserts": [["id": "t-42", "name": "Card 42", "description": "Observation 42"]],
                ],
            ],
        ], parsers: parsers))
        XCTAssertEqual(taskParseCalls, 1, "delta must parse only the upserted task")
        XCTAssertEqual(delta.parsedTaskCount, 1)
        XCTAssertEqual(delta.tasks.count, total)
        XCTAssertEqual(delta.tasks[42].description, "Observation 42")
        XCTAssertEqual(delta.tasks[41].description, "Initial 41")
        XCTAssertEqual(delta.tasks[43].description, "Initial 43")

        // Reorder and tombstone.
        taskParseCalls = 0
        let reordered = try XCTUnwrap(cache.apply([
            "product_id": "product",
            "sequence": UInt64(3),
            "base_sequence": UInt64(2),
            "changes": [
                "tasks": [
                    "upserts": [],
                    "order": ["t-42", "t-0"],
                ],
            ],
        ], parsers: parsers))
        XCTAssertEqual(taskParseCalls, 0)
        XCTAssertEqual(reordered.tasks.map(\.id), ["t-42", "t-0"])

        // Mismatched base sequence returns nil for full recovery.
        XCTAssertNil(cache.apply([
            "product_id": "product",
            "sequence": UInt64(4),
            "base_sequence": UInt64(99),
            "changes": [:],
        ], parsers: parsers))
    }
}
