import Foundation

/// Maintains typed, parsed board collections on `EngineClient`'s serial decode
/// queue so a `work_tree_update` delta only parses its `upserts` rather than
/// re-parsing every unchanged row in the product. The UI receives the
/// reconciled tree through its existing apply path, including cache eviction.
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
        /// Ids the last patch upserted, added or removed.
        private(set) var lastChangedIDs: Set<String> = []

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
            lastChangedIDs = []
            let nextOrder = patch["order"] as? [String]
            var changedIDs: [String] = []
            var needsRebuild = false
            for row in upserts {
                guard let id = row[key] as? String else { return false }
                let previous = byID[id]
                // Membership only changes through `order`.
                if previous == nil && nextOrder == nil { continue }
                lastChangedIDs.insert(id)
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
            if let nextOrder {
                guard Set(nextOrder).count == nextOrder.count else { return false }
                for id in nextOrder where byID[id] == nil { return false }
                lastChangedIDs.formUnion(Set(order).symmetricDifference(nextOrder))
                order = nextOrder
                // Ids left out of the order are tombstones.
                let live = Set(nextOrder)
                byID = byID.filter { live.contains($0.key) }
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
            lastChangedIDs = []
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
        /// Work items a delta changed, including prerequisites it rewired and
        /// runtimes it replaced; `nil` for a full snapshot.
        var changedItemIDs: Set<String>? = nil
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

    static func enrichReference(_ row: [String: Any], productID: String) -> [String: Any] {
        var copy = row
        copy["product_id"] = productID
        copy["description"] = ""
        copy["created_at"] = ""
        copy["updated_at"] = ""
        return copy
    }

    static func attachExternalPeers(
        to dependencies: [WorkItemDependency],
        peers: [ExternalDependencyPeer]
    ) -> [WorkItemDependency] {
        var peersByID: [String: ExternalDependencyPeer] = [:]
        peersByID.reserveCapacity(peers.count)
        for peer in peers {
            peersByID[peer.id] = peer
        }
        return dependencies.map { edge in
            var edge = edge
            edge.externalPeer = peersByID[edge.prerequisiteID] ?? peersByID[edge.dependentID]
            return edge
        }
    }

    private mutating func rebuildDependencies(parseDependency: ([String: Any]) -> WorkItemDependency?) {
        resolvedDependencies = Self.attachExternalPeers(
            to: rawDependencies.compactMap(parseDependency),
            peers: externalDependencyRefs.values
        )
    }

    mutating func apply(_ update: [String: Any], parsers: Parsers) -> Snapshot? {
        guard let nextSequence = update["sequence"] as? UInt64,
              let nextProductID = update["product_id"] as? String,
              let changes = update["changes"] as? [String: Any] else { return nil }

        let taskParser = parsers.task
        let refParser: ([String: Any]) -> WorkTask? = { row in
            taskParser(Self.enrichReference(row, productID: nextProductID))
        }
        var changedItemIDs: Set<String>?

        if let base = update["base_sequence"] as? UInt64 {
            guard sequence == base,
                  productID == nextProductID,
                  var nextProduct = product else { return nil }

            // A malformed patch resets the cache so that the caller fetches a
            // clean full snapshot.
            var dependenciesDirty = false
            var changed = Set<String>()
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
                switch field {
                case "tasks": changed.formUnion(tasks.lastChangedIDs)
                case "chores": changed.formUnion(chores.lastChangedIDs)
                case "task_runtimes": changed.formUnion(taskRuntimes.lastChangedIDs)
                case "dependency_refs": changed.formUnion(doneReferences.lastChangedIDs)
                default: break
                }
            }
            if dependenciesDirty {
                let priorDependencies = Set(resolvedDependencies)
                rebuildDependencies(parseDependency: parsers.dependency)
                for edge in priorDependencies.symmetricDifference(Set(resolvedDependencies)) {
                    changed.insert(edge.dependentID)
                    changed.insert(edge.prerequisiteID)
                }
            }
            changedItemIDs = changed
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
            parsedChoreCount: chores.parsedCount,
            changedItemIDs: changedItemIDs
        )
    }
}

extension EngineClient {
    var workTreeParsers: ParsedWorkTreeDeltaCache.Parsers {
        ParsedWorkTreeDeltaCache.Parsers(
            product: { self.parseProduct($0) },
            project: { self.parseProject($0) },
            task: { self.parseTask($0) },
            runtime: { self.parseTaskRuntime($0) },
            dependency: { self.parseWorkItemDependency($0) },
            externalPeer: { self.decodeWire(ExternalDependencyPeer.self, from: $0) },
            idea: { self.decodeWire(WorkIdea.self, from: $0) },
            attentionItem: { self.parseAttentionItem($0) },
            attentionGroup: { self.parseAttentionGroup($0) },
            attentionMember: { self.parseAttention($0) },
            plannerRun: { self.decodeWire(PlannerRunSummary.self, from: $0) },
            doneSummary: { WorkDoneSummary($0) }
        )
    }
}
