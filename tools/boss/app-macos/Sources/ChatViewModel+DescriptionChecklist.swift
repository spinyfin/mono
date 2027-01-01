import Foundation

/// Ticking the checklist items of a task's description. The description is the
/// only record, so the app never changes it itself: it names the item and the
/// text that was on screen, and shows whatever the engine sends back.
extension ChatViewModel {
    func setDescriptionChecklistItem(taskID: String, line: Int, checked: Bool, seenDescription: String) {
        checklistNoticeByTaskID.removeValue(forKey: taskID)
        guard let requestID = engine.sendSetDescriptionChecklistItem(
            id: taskID, line: line, checked: checked, seenDescription: seenDescription)
        else { return }
        checklistRequestTaskIDs[requestID] = taskID
    }

    /// The tick handler for a view showing `task`'s description. `nil` for a
    /// deleted or archived task, whose boxes show their state and do not
    /// respond.
    func checklistToggle(for task: WorkTask) -> MarkdownTaskToggleHandler? {
        guard task.deletedAt == nil, task.status != "archived" else { return nil }
        let taskID = task.id
        return { [weak self] line, checked, seen in
            self?.setDescriptionChecklistItem(
                taskID: taskID, line: line, checked: checked, seenDescription: seen)
        }
    }

    /// The engine refused a tick: say why beside that checklist and fetch the
    /// description it was refused against.
    func settleChecklistWorkError(message: String, requestId: String?) -> Bool {
        guard let requestId, let taskID = checklistRequestTaskIDs.removeValue(forKey: requestId)
        else { return false }
        checklistNoticeByTaskID[taskID] = message
        if let productID = task(withID: taskID)?.productID {
            scheduleWorkTreeRefetch(productID: productID, flow: .itemRefetch)
        }
        return true
    }

    /// Clear tracked checklist requests for `taskID` once an updated item
    /// arrives from the engine.
    func clearChecklistRequests(for taskID: String) {
        guard !checklistRequestTaskIDs.isEmpty else { return }
        checklistRequestTaskIDs = checklistRequestTaskIDs.filter { $0.value != taskID }
    }

    /// Products that currently have an open task description viewer.
    var openDescriptionProductIDs: Set<String> {
        Set(openDescriptionConsumersByToken.values.map(\.productID))
    }

    func beginDescriptionConsumer(taskID: String, productID: String, token: UUID) {
        if let existing = openDescriptionConsumersByToken[token],
           existing.taskID == taskID, existing.productID == productID
        {
            return
        }
        openDescriptionConsumersByToken[token] = (taskID: taskID, productID: productID)
        refreshWorkSubscriptions(refreshRemediation: false)
    }

    func endDescriptionConsumer(token: UUID) {
        guard openDescriptionConsumersByToken.removeValue(forKey: token) != nil else { return }
        refreshWorkSubscriptions(refreshRemediation: false)
    }

    /// When another product is selected on the board, `RefetchScope.offBoard`
    /// skips `get_work_tree`. Refetch any off-board product whose open
    /// description was invalidated so outside checklist ticks still appear.
    func refreshOpenDescriptionIfInvalidated(productID: String?, itemIDs: [String]) {
        var productsToRefetch: Set<String> = []
        for consumer in openDescriptionConsumersByToken.values {
            guard consumer.productID != currentSelectedProductID else { continue }
            if let productID, productID != consumer.productID { continue }
            if itemIDs.isEmpty || itemIDs.contains(consumer.taskID) {
                productsToRefetch.insert(consumer.productID)
            }
        }
        for targetProductID in productsToRefetch.sorted() {
            scheduleWorkTreeRefetch(productID: targetProductID, flow: .invalidationRefetch)
        }
    }
}
