import AppKit
import SwiftUI

/// Renders the production merge surfaces with isolated, representative state.
@MainActor
enum BossMergeActionCapture {
    private static var window: NSWindow?

    static func start(path: String) {
        let model = ChatViewModel(socketPath: "/tmp/boss-merge-capture-\(UUID().uuidString).sock")
        model.engine.onEvent = nil
        model.isConnected = true
        let states = ["eligible", "removed", "queued", "requesting", "blocked", "merged", "done", "feedback", "error", "no-guide"]
        let tasks = states.map { state in
            var task = WorkTask(id: state, productID: "capture", projectID: nil, kind: "task",
                                name: state, description: "", status: "in_review", priority: "medium", ordinal: 0,
                                prURL: "https://github.com/spinyfin/mono/pull/4920", deletedAt: nil,
                                createdAt: "", updatedAt: "")
            if state == "queued" { task.mergeQueueState = "queued" }
            if state == "done" { task.status = "done" }
            if state == "blocked" { task.status = "blocked"; task.blockedReason = "review_feedback" }
            if state == "merged" {
                task.navigator = NavigatorProjection.parse([
                    "version": 1, "root_task_id": state,
                    "root": ["section": "landed", "sort_key": "0", "default_detail": "review",
                             "reason": ["type": "merged"], "reason_label": "Merged",
                             "revisions": ["open": 0, "total": 0],
                             "merge_evidence": ["pr_url": task.prURL!, "observed_at": "now"]]])
            }
            return task
        }
        model.taskIndexByID = Dictionary(uniqueKeysWithValues: tasks.filter { $0.id != "removed" }.map { ($0.id, $0) })
        model.mergingWhenReadyIDs.insert("requesting")
        model.mergeFeedbackNotice = ChatViewModel.MergeFeedbackNotice(taskID: "feedback", message: "Merge request accepted")
        model.mergeErrorNoticesByTaskID["error"] = "Merge request could not be sent"
        let offline = ChatViewModel(socketPath: "/tmp/boss-offline-capture-\(UUID().uuidString).sock")
        offline.taskIndexByID = [tasks[0].id: tasks[0]]
        let view = VStack(alignment: .leading, spacing: 10) {
            ForEach(tasks, id: \.id) { task in
                VStack(alignment: .leading, spacing: 4) {
                    Text(task.id.capitalized).font(.headline)
                    WorkItemMergeAction(model: model, task: task, surface: "capture", showsFeedback: true)
                    if ["feedback", "error", "no-guide"].contains(task.id) {
                        ReviewGuideViewerHeader(chatModel: model, rootTaskId: task.id, generatedAt: nil,
                            inlineGuide: InlineReviewGuideHeader(versionID: task.id == "no-guide" ? nil : "guide",
                                                               comparisonID: nil, artifact: nil, openVersion: { _ in }))
                    }
                }
                Divider()
            }
            Text("Offline, read-only guide").font(.headline)
            WorkItemMergeAction(model: offline, task: tasks[0], surface: "capture", isReadOnly: true)
            Text("Queued, read-only guide").font(.headline)
            WorkItemMergeAction(model: model, task: tasks[2], surface: "capture", isReadOnly: true)
        }.padding(20).frame(width: 700, alignment: .topLeading)
        let hosting = NSHostingView(rootView: view)
        let size = hosting.fittingSize
        let capture = NSWindow(contentRect: NSRect(origin: .zero, size: size),
                               styleMask: [.borderless], backing: .buffered, defer: false)
        capture.contentView = hosting
        hosting.frame = NSRect(origin: .zero, size: size)
        hosting.layoutSubtreeIfNeeded()
        window = capture
        DispatchQueue.main.asyncAfter(deadline: .now() + 1) {
            capture.contentView?.layoutSubtreeIfNeeded()
            do { try BossWindowCapture.captureWindow(capture, to: path); NSApp.terminate(nil) }
            catch { fputs("merge action capture failed: \(error)\n", stderr); exit(1) }
        }
    }
}
