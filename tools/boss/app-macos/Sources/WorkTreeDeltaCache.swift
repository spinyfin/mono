import Foundation

/// Lives on EngineClient's serial decode queue. The UI receives the reconciled
/// authoritative tree through its existing apply path, including cache eviction.
struct WorkTreeDeltaCache {
    private var sequence: UInt64?
    private var tree: [String: Any]?
    private var connectionGeneration: Int?

    mutating func startConnection(_ generation: Int) {
        guard connectionGeneration != generation else { return }
        connectionGeneration = generation
        resetBase()
    }

    mutating func resetBase() {
        sequence = nil
        tree = nil
    }

    /// The field each keyed collection is merged on; mirrors
    /// `boss_protocol::work_tree_delta`. Every other keyed field uses `id`.
    private static func recordKey(forField field: String) -> String {
        switch field {
        case "task_runtimes": return "work_item_id"
        case "planner_runs": return "project_id"
        default: return "id"
        }
    }

    mutating func apply(_ update: [String: Any]) -> [String: Any]? {
        guard let nextSequence = update["sequence"] as? UInt64,
              let productID = update["product_id"] as? String,
              let changes = update["changes"] as? [String: Any] else { return nil }
        if let base = update["base_sequence"] as? UInt64 {
            guard sequence == base, var next = tree,
                  (next["product"] as? [String: Any])?["id"] as? String == productID else { return nil }
            for (field, rawPatch) in changes {
                guard let patch = rawPatch as? [String: Any] else { return nil }
                if let replacement = patch["replace"] {
                    next[field] = replacement
                    continue
                }
                let key = Self.recordKey(forField: field)
                // The engine omits an empty collection from a snapshot, so an
                // absent field is an empty one.
                guard let before = (next[field] ?? [[String: Any]]()) as? [[String: Any]],
                      let upserts = patch["upserts"] as? [[String: Any]] else { return nil }
                var records: [String: [String: Any]] = [:]
                var oldOrder: [String] = []
                for row in before {
                    guard let id = row[key] as? String, records[id] == nil else { return nil }
                    records[id] = row
                    oldOrder.append(id)
                }
                for row in upserts {
                    guard let id = row[key] as? String else { return nil }
                    records[id] = row
                }
                let order = patch["order"] as? [String] ?? oldOrder
                guard Set(order).count == order.count else { return nil }
                var rows: [[String: Any]] = []
                for id in order {
                    guard let row = records[id] else { return nil }
                    rows.append(row)
                }
                next[field] = rows
            }
            tree = next
        } else {
            guard (changes["product"] as? [String: Any])?["id"] as? String == productID else { return nil }
            tree = changes
        }
        sequence = nextSequence
        return tree
    }
}

/// Maintains typed, parsed board collections on `EngineClient`'s serial decode
/// queue so a `work_tree_update` delta only parses its `upserts` rather than
/// re-parsing every unchanged row in the product.
struct ParsedWorkTreeDeltaCache {
    struct Parsers {
        var product: ([String: Any]) -> WorkProduct?
        var project: ([String: Any]) -> WorkProject?
        var task: ([String: Any]) -> WorkTask?
        var runtime: ([String: Any]) -> WorkTaskRuntime?
        var dependency: ([String: Any]) -> WorkItemDependency?
        var externalPeer: ([String: Any]) -> ExternalDependencyPeer?
        var idea: ([String: Any]) -> WorkIdea?
        var attentionItem: ([String: Any]) -> WorkAttentionItem?
        var attentionGroup: ([String: Any]) -> AttentionGroup?
        var attentionMember: ([String: Any]) -> Attention?
        var plannerRun: ([String: Any]) -> PlannerRunSummary?
        var doneSummary: ([String: Any]) -> WorkDoneSummary?
    }

    struct Collection<T> {
        private enum Entry {
            case value(T)
            case skipped
        }

        private var byID: [String: Entry] = [:]
        private var order: [String] = []
        private var indexByID: [String: Int] = [:]
        private(set) var values: [T] = []
        private(set) var parsedCount: Int = 0

        mutating func replace(rawRows: [[String: Any]], key: String, parse: ([String: Any]) -> T?) -> Bool {
            byID.removeAll(keepingCapacity: true)
            order.removeAll(keepingCapacity: true)
            indexByID.removeAll(keepingCapacity: true)
            values.removeAll(keepingCapacity: true)
            values.reserveCapacity(rawRows.count)
            parsedCount = 0
            for row in rawRows {
                guard let id = row[key] as? String, byID[id] == nil else { return false }
                order.append(id)
                if let parsed = parse(row) {
                    byID[id] = .value(parsed)
                    indexByID[id] = values.count
                    values.append(parsed)
                    parsedCount += 1
                } else {
                    byID[id] = .skipped
                }
            }
            return true
        }

        mutating func applyPatch(_ patch: [String: Any], key: String, parse: ([String: Any]) -> T?) -> Bool {
            guard let upserts = patch["upserts"] as? [[String: Any]] else { return false }
            parsedCount = 0
            var changedIDs: [String] = []
            var needsRebuild = false
            for row in upserts {
                guard let id = row[key] as? String else { return false }
                let previous = byID[id]
                if let parsed = parse(row) {
                    byID[id] = .value(parsed)
                    parsedCount += 1
                    if let previous {
                        if case .value = previous {
                            changedIDs.append(id)
                        } else {
                            needsRebuild = true
                        }
                    }
                } else {
                    byID[id] = .skipped
                    if case .value = previous {
                        needsRebuild = true
                    }
                }
            }
            if let nextOrder = patch["order"] as? [String] {
                guard Set(nextOrder).count == nextOrder.count else { return false }
                for id in nextOrder where byID[id] == nil { return false }
                order = nextOrder
                needsRebuild = true
            }
            if needsRebuild {
                values.removeAll(keepingCapacity: true)
                indexByID.removeAll(keepingCapacity: true)
                values.reserveCapacity(order.count)
                for id in order {
                    if case .value(let value) = byID[id] {
                        indexByID[id] = values.count
                        values.append(value)
                    }
                }
            } else {
                for id in changedIDs {
                    if let idx = indexByID[id], case .value(let value) = byID[id] {
                        values[idx] = value
                    }
                }
            }
            return true
        }

        mutating func reset() {
            byID.removeAll()
            order.removeAll()
            indexByID.removeAll()
            values.removeAll()
            parsedCount = 0
        }
    }

    struct Snapshot {
        var product: WorkProduct
        var projects: [WorkProject]
        var tasks: [WorkTask]
        var chores: [WorkTask]
        var taskRuntimes: [WorkTaskRuntime]
        var dependencies: [WorkItemDependency]
        var ideas: [WorkIdea]
        var attentionItems: [WorkAttentionItem]
        var attentionGroups: [AttentionGroup]
        var attentionMembers: [Attention]
        var plannerRuns: [PlannerRunSummary]
        var doneSummaries: [WorkDoneSummary]
        var doneReferences: [WorkTask]
        var parsedTaskCount: Int
        var parsedChoreCount: Int
    }

    private var sequence: UInt64?
    private var connectionGeneration: Int?
    private var product: WorkProduct?
    private var productID: String?
    private var projects = Collection<WorkProject>()
    private var tasks = Collection<WorkTask>()
    private var chores = Collection<WorkTask>()
    private var taskRuntimes = Collection<WorkTaskRuntime>()
    private var ideas = Collection<WorkIdea>()
    private var attentionItems = Collection<WorkAttentionItem>()
    private var attentionGroups = Collection<AttentionGroup>()
    private var attentionMembers = Collection<Attention>()
    private var plannerRuns = Collection<PlannerRunSummary>()
    private var doneSummaries = Collection<WorkDoneSummary>()
    private var doneReferences = Collection<WorkTask>()
    private var externalDependencyRefs = Collection<ExternalDependencyPeer>()
    private var rawDependencies: [[String: Any]] = []
    private var resolvedDependencies: [WorkItemDependency] = []

    mutating func startConnection(_ generation: Int) {
        guard connectionGeneration != generation else { return }
        connectionGeneration = generation
        resetBase()
    }

    mutating func resetBase() {
        sequence = nil
        product = nil
        productID = nil
        projects.reset()
        tasks.reset()
        chores.reset()
        taskRuntimes.reset()
        ideas.reset()
        attentionItems.reset()
        attentionGroups.reset()
        attentionMembers.reset()
        plannerRuns.reset()
        doneSummaries.reset()
        doneReferences.reset()
        externalDependencyRefs.reset()
        rawDependencies.removeAll()
        resolvedDependencies.removeAll()
    }

    private static func enrichReference(_ row: [String: Any], productID: String) -> [String: Any] {
        var copy = row
        copy["product_id"] = productID
        copy["description"] = ""
        copy["created_at"] = ""
        copy["updated_at"] = ""
        return copy
    }

    private mutating func rebuildDependencies(parseDependency: ([String: Any]) -> WorkItemDependency?) {
        var peers: [String: ExternalDependencyPeer] = [:]
        peers.reserveCapacity(externalDependencyRefs.values.count)
        for peer in externalDependencyRefs.values {
            peers[peer.id] = peer
        }
        resolvedDependencies = rawDependencies.compactMap(parseDependency).map { edge in
            var edge = edge
            edge.externalPeer = peers[edge.prerequisiteID] ?? peers[edge.dependentID]
            return edge
        }
    }

    mutating func apply(_ update: [String: Any], parsers: Parsers) -> Snapshot? {
        guard let nextSequence = update["sequence"] as? UInt64,
              let nextProductID = update["product_id"] as? String,
              let changes = update["changes"] as? [String: Any] else { return nil }

        let taskParser = parsers.task
        let refParser: ([String: Any]) -> WorkTask? = { row in
            taskParser(Self.enrichReference(row, productID: nextProductID))
        }

        if let base = update["base_sequence"] as? UInt64 {
            guard sequence == base,
                  productID == nextProductID,
                  var nextProduct = product else { return nil }

            // Save deltas? If a patch is malformed, reset so the caller
            // fetches a clean full snapshot (same recovery contract as raw cache).
            var dependenciesDirty = false
            for (field, rawPatch) in changes {
                guard let patch = rawPatch as? [String: Any] else {
                    resetBase()
                    return nil
                }
                if field == "product" {
                    guard let replacement = patch["replace"] as? [String: Any],
                          let parsed = parsers.product(replacement),
                          parsed.id == nextProductID else {
                        resetBase()
                        return nil
                    }
                    nextProduct = parsed
                    continue
                }
                if field == "dependencies" {
                    guard let replacement = patch["replace"] as? [[String: Any]] else {
                        resetBase()
                        return nil
                    }
                    rawDependencies = replacement
                    dependenciesDirty = true
                    continue
                }
                let ok: Bool
                switch field {
                case "projects": ok = projects.applyPatch(patch, key: "id", parse: parsers.project)
                case "tasks": ok = tasks.applyPatch(patch, key: "id", parse: parsers.task)
                case "chores": ok = chores.applyPatch(patch, key: "id", parse: parsers.task)
                case "task_runtimes": ok = taskRuntimes.applyPatch(patch, key: "work_item_id", parse: parsers.runtime)
                case "ideas": ok = ideas.applyPatch(patch, key: "id", parse: parsers.idea)
                case "attention_items": ok = attentionItems.applyPatch(patch, key: "id", parse: parsers.attentionItem)
                case "attention_groups": ok = attentionGroups.applyPatch(patch, key: "id", parse: parsers.attentionGroup)
                case "attention_members": ok = attentionMembers.applyPatch(patch, key: "id", parse: parsers.attentionMember)
                case "planner_runs": ok = plannerRuns.applyPatch(patch, key: "project_id", parse: parsers.plannerRun)
                case "done_sections": ok = doneSummaries.applyPatch(patch, key: "id", parse: parsers.doneSummary)
                case "dependency_refs": ok = doneReferences.applyPatch(patch, key: "id", parse: refParser)
                case "external_dependency_refs":
                    ok = externalDependencyRefs.applyPatch(patch, key: "id", parse: parsers.externalPeer)
                    dependenciesDirty = true
                default:
                    // Ignore unknown/unkeyed replacement fields.
                    ok = patch["replace"] != nil || patch["upserts"] != nil
                }
                guard ok else {
                    resetBase()
                    return nil
                }
            }
            if dependenciesDirty {
                rebuildDependencies(parseDependency: parsers.dependency)
            }
            product = nextProduct
        } else {
            guard let productPayload = changes["product"] as? [String: Any],
                  let parsedProduct = parsers.product(productPayload),
                  parsedProduct.id == nextProductID else { return nil }
            resetBase()
            guard projects.replace(rawRows: changes["projects"] as? [[String: Any]] ?? [], key: "id", parse: parsers.project),
                  tasks.replace(rawRows: changes["tasks"] as? [[String: Any]] ?? [], key: "id", parse: parsers.task),
                  chores.replace(rawRows: changes["chores"] as? [[String: Any]] ?? [], key: "id", parse: parsers.task),
                  taskRuntimes.replace(rawRows: changes["task_runtimes"] as? [[String: Any]] ?? [], key: "work_item_id", parse: parsers.runtime),
                  ideas.replace(rawRows: changes["ideas"] as? [[String: Any]] ?? [], key: "id", parse: parsers.idea),
                  attentionItems.replace(rawRows: changes["attention_items"] as? [[String: Any]] ?? [], key: "id", parse: parsers.attentionItem),
                  attentionGroups.replace(rawRows: changes["attention_groups"] as? [[String: Any]] ?? [], key: "id", parse: parsers.attentionGroup),
                  attentionMembers.replace(rawRows: changes["attention_members"] as? [[String: Any]] ?? [], key: "id", parse: parsers.attentionMember),
                  plannerRuns.replace(rawRows: changes["planner_runs"] as? [[String: Any]] ?? [], key: "project_id", parse: parsers.plannerRun),
                  doneSummaries.replace(rawRows: changes["done_sections"] as? [[String: Any]] ?? [], key: "id", parse: parsers.doneSummary),
                  doneReferences.replace(rawRows: changes["dependency_refs"] as? [[String: Any]] ?? [], key: "id", parse: refParser),
                  externalDependencyRefs.replace(rawRows: changes["external_dependency_refs"] as? [[String: Any]] ?? [], key: "id", parse: parsers.externalPeer)
            else {
                resetBase()
                return nil
            }
            rawDependencies = changes["dependencies"] as? [[String: Any]] ?? []
            rebuildDependencies(parseDependency: parsers.dependency)
            product = parsedProduct
            productID = nextProductID
        }

        sequence = nextSequence
        guard let currentProduct = product else { return nil }
        return Snapshot(
            product: currentProduct,
            projects: projects.values,
            tasks: tasks.values,
            chores: chores.values,
            taskRuntimes: taskRuntimes.values,
            dependencies: resolvedDependencies,
            ideas: ideas.values,
            attentionItems: attentionItems.values,
            attentionGroups: attentionGroups.values,
            attentionMembers: attentionMembers.values,
            plannerRuns: plannerRuns.values,
            doneSummaries: doneSummaries.values,
            doneReferences: doneReferences.values,
            parsedTaskCount: tasks.parsedCount,
            parsedChoreCount: chores.parsedCount
        )
    }
}
