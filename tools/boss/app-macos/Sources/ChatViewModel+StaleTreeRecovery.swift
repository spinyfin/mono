import Foundation

/// The parts of a `work_tree` that in-place updates can get ahead of.
struct TreeRows {
    var product: WorkProduct
    var projects: [WorkProject]
    var tasks: [WorkTask]
    var chores: [WorkTask]
    var runtimes: [WorkTaskRuntime]
}

/// Recovery after stale snapshots are rejected without an immediate refetch
/// (`coalesce_rejected_work_tree_refetch`). Two things must stay bounded: a
/// replacement owed to a read that then fails or never answers, and the time
/// steady writes can keep new, removed and reordered rows off the board.
extension ChatViewModel {
    /// A known, stale snapshot was dropped: send one coalesced replacement now,
    /// or remember that one is owed while another read is in flight.
    func deferStaleTreeReplacement(productID: String) {
        guard var fence = boardReadFences[productID] else { return }
        fence.starvedSince = fence.starvedSince ?? .now
        let alreadyWatching = fence.owesReplacement
        fence.owesReplacement = true
        boardReadFences[productID] = fence
        if !settleOwedTreeReplacement(productID: productID) && !alreadyWatching {
            watchOwedTreeReplacement(productID: productID)
        }
    }

    /// Schedule the owed replacement once no read is left to supply it. Returns
    /// false while one is still outstanding.
    @discardableResult
    func settleOwedTreeReplacement(productID: String) -> Bool {
        guard var fence = boardReadFences[productID], fence.owesReplacement else { return true }
        fence.expire(isQueued: engine.isReadQueued(requestId:))
        let settled = fence.trees.isEmpty
        if settled { fence.owesReplacement = false }
        boardReadFences[productID] = fence
        if settled && coalesceRejectedWorkTreeRefetchEnabled && productID == currentSelectedProductID {
            scheduleWorkTreeRefetch(productID: productID, flow: .invalidationRefetch)
        }
        return settled
    }

    /// Nothing else expires an unanswered read on a quiet board.
    private func watchOwedTreeReplacement(productID: String) {
        Task { @MainActor [weak self] in
            repeat {
                try? await Task.sleep(for: BoardReadFence.staleAfter)
                guard let self else { return }
                if self.settleOwedTreeReplacement(productID: productID) { return }
            } while !Task.isCancelled
        }
    }

    /// `tree`, with everything updated in place after `revision` kept as the
    /// board holds it and deleted rows left out. A fresh snapshot is unchanged.
    /// Only rows, projects, the product and runtimes are held back this way:
    /// dependencies, ideas, attentions and planner runs are applied as read,
    /// until the read that follows a pause in writes corrects them.
    func preservingNewerRows(_ tree: TreeRows, revision: UInt64?) -> TreeRows {
        guard let revision, let fence = boardReadFences[tree.product.id] else { return tree }
        let newer = Set(fence.rowRevisions.filter { $0.value > revision }.keys)
        let deleted = fence.deletedRowIDs
        guard !newer.isEmpty || !deleted.isEmpty else { return tree }
        var result = tree
        if newer.contains(tree.product.id), let held = products.first(where: { $0.id == tree.product.id }) {
            result.product = held
        }
        let heldProjects = (projectsByProductID[tree.product.id] ?? []).filter { newer.contains($0.id) }
        let heldProjectIDs = Set(heldProjects.map(\.id))
        result.projects = tree.projects.filter { !heldProjectIDs.contains($0.id) && !deleted.contains($0.id) }
            + heldProjects
        let heldRows = newer.subtracting(deleted).compactMap { boardTask(withID: $0) }
        let replaced = deleted.union(heldRows.map(\.id))
        result.tasks = tree.tasks.filter { !replaced.contains($0.id) }
        result.chores = tree.chores.filter { !replaced.contains($0.id) }
        for row in heldRows {
            if row.isChore && row.projectID == nil {
                result.chores.append(row)
            } else {
                result.tasks.append(row)
            }
        }
        let heldRuntimes = fence.runtimeRevisions.filter { $0.value > revision }.keys
            .compactMap { taskRuntimesByID[$0] }
        let replacedRuntimes = deleted.union(heldRuntimes.map(\.workItemID))
        result.runtimes = tree.runtimes.filter { !replacedRuntimes.contains($0.workItemID) } + heldRuntimes
        return result
    }
}
