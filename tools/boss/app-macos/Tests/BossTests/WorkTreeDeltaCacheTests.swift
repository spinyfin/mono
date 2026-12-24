import XCTest
@testable import Boss

final class WorkTreeDeltaCacheTests: XCTestCase {
    func testAttentionDeltasRetainUnchangedRowsAndRemoveDismissedGroups() throws {
        var cache = WorkTreeDeltaCache()
        let fields = ["attention_items", "attention_groups", "attention_members"]
        var initial: [String: Any] = ["product": ["id": "product"]]
        for field in fields { initial[field] = [["id": "old"], ["id": "kept"]] }
        XCTAssertNotNil(cache.apply(["product_id": "product", "sequence": UInt64(1), "changes": initial]))
        var changes: [String: Any] = [:]
        for field in fields {
            changes[field] = ["upserts": [["id": "new"]], "order": ["kept", "new"]]
        }
        let tree = try XCTUnwrap(cache.apply(["product_id": "product", "sequence": UInt64(2),
                                             "base_sequence": UInt64(1), "changes": changes]))
        for field in fields {
            XCTAssertEqual((tree[field] as? [[String: Any]])?.compactMap { $0["id"] as? String }, ["kept", "new"])
        }
    }

    func testPlannerRunDeltasMergeOnProjectIDAndTombstoneUndoneRuns() throws {
        var cache = WorkTreeDeltaCache()
        func summary(_ project: String, _ outcome: String) -> [String: Any] {
            ["run_id": "run_\(project)", "project_id": project, "outcome": outcome]
        }
        XCTAssertNotNil(cache.apply([
            "product_id": "product", "sequence": UInt64(1),
            "changes": ["product": ["id": "product"], "planner_runs": [summary("a", "staged"), summary("b", "staged")]]
        ]))
        let released = try XCTUnwrap(cache.apply([
            "product_id": "product", "sequence": UInt64(2), "base_sequence": UInt64(1),
            "changes": ["planner_runs": ["upserts": [summary("a", "applied")]]]
        ]))
        let rows = try XCTUnwrap(released["planner_runs"] as? [[String: Any]])
        XCTAssertEqual(rows.compactMap { $0["project_id"] as? String }, ["a", "b"])
        XCTAssertEqual(rows.first?["outcome"] as? String, "applied")
        XCTAssertEqual(rows.last?["outcome"] as? String, "staged", "an untouched project's row is retained")

        let undone = try XCTUnwrap(cache.apply([
            "product_id": "product", "sequence": UInt64(3), "base_sequence": UInt64(2),
            "changes": ["planner_runs": ["upserts": [], "order": ["b"]]]
        ]))
        XCTAssertEqual((undone["planner_runs"] as? [[String: Any]])?.compactMap { $0["project_id"] as? String }, ["b"])
    }

    func testUpsertPatchAddsACollectionTheSnapshotOmitted() throws {
        var cache = WorkTreeDeltaCache()
        XCTAssertNotNil(cache.apply([
            "product_id": "product", "sequence": UInt64(1),
            "changes": ["product": ["id": "product"]]
        ]))
        let tree = try XCTUnwrap(cache.apply([
            "product_id": "product", "sequence": UInt64(2), "base_sequence": UInt64(1),
            "changes": ["external_dependency_refs": ["upserts": [["id": "peer"]], "order": ["peer"]]]
        ]))
        let refs = try XCTUnwrap(tree["external_dependency_refs"] as? [[String: Any]])
        XCTAssertEqual(refs.compactMap { $0["id"] as? String }, ["peer"])
    }

    func testSnapshotPatchDeletionReorderAndGapRecovery() throws {
        var cache = WorkTreeDeltaCache()
        cache.startConnection(1)
        let snapshot: [String: Any] = [
            "product_id": "product", "sequence": UInt64(1),
            "changes": ["product": ["id": "product"], "tasks": [
                ["id": "root", "badge": "pending"], ["id": "revision"], ["id": "other"]
            ], "task_runtimes": [["work_item_id": "revision"]], "dependencies": []]
        ]
        XCTAssertNotNil(cache.apply(snapshot))
        cache.startConnection(1) // Another frame on the same connection retains the base.
        let patch: [String: Any] = [
            "product_id": "product", "sequence": UInt64(2), "base_sequence": UInt64(1),
            "changes": [
                "tasks": ["upserts": [["id": "root", "badge": "clean"]], "order": ["other", "root"]],
                "task_runtimes": ["upserts": [], "order": []],
                "dependencies": ["replace": [["dependent_id": "root", "prerequisite_id": "other"]]]
            ]
        ]
        let tree = try XCTUnwrap(cache.apply(patch))
        let tasks = try XCTUnwrap(tree["tasks"] as? [[String: Any]])
        XCTAssertEqual(tasks.compactMap { $0["id"] as? String }, ["other", "root"])
        XCTAssertEqual(tasks[1]["badge"] as? String, "clean")
        XCTAssertEqual((tree["task_runtimes"] as? [[String: Any]])?.count, 0)
        XCTAssertNil(cache.apply(patch), "Duplicate or missing bases must trigger full recovery")
        XCTAssertNotNil(cache.apply(snapshot), "Reconnect snapshots replace stale session state")
        var wrongProduct = patch
        wrongProduct["product_id"] = "different"
        XCTAssertNil(cache.apply(wrongProduct))
        XCTAssertNotNil(cache.apply(patch), "Rejected patches must not corrupt the base")
        XCTAssertNotNil(cache.apply(snapshot)) // Old connection's base sequence is one again.
        cache.startConnection(2)
        XCTAssertNil(cache.apply(patch), "A lost reconnect snapshot must not match the old connection's sequence")
        XCTAssertNotNil(cache.apply(snapshot))
        XCTAssertNotNil(cache.apply(patch))
        cache.resetBase()
        XCTAssertNotNil(cache.apply(snapshot))
        cache.startConnection(2)
        XCTAssertNotNil(cache.apply(patch), "Full recovery must retain the connection generation")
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
