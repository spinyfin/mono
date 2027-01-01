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
}
