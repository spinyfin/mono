import SwiftUI

@MainActor
enum DoneHistoryComponentScene {
    static let scene = ComponentCaptureScene(
        name: "done-history",
        summary: "Navigator completed tasks and history paging",
        defaultSize: CGSize(width: 1000, height: 700),
        states: ["populated", "single", "empty", "loading", "error", "collapsed", "collapsed-legacy", "revealed", "revealed-legacy", "typed-search", "newly-landed"],
        makeView: { context in
            let model = ComponentCaptureContext.makeDisconnectedModel()
            let product = WorkProduct(
                id: "history-product", name: "Mono", slug: "mono", description: "",
                repoRemoteURL: "https://github.com/spinyfin/mono", status: "active",
                createdAt: "1", updatedAt: "1")
            let state = context.state ?? "populated"
            let legacy = state.hasSuffix("-legacy")
            let collapsed = state.hasPrefix("collapsed")
            let revealed = state.hasPrefix("revealed")
            let count = context.state == "empty" || (collapsed && !legacy) ? 0
                : context.state == "single" || revealed ? 1 : 3
            let names = ["Keep keyboard navigation consistent", "Show revision review progress", "Restore the selected work item"]
            let tasks = (0..<count).map { index -> WorkTask in
                var task = WorkTask(
                    id: "history-\(index)", productID: product.id, projectID: nil, kind: "chore",
                    name: names[index], description: "Completed work with its revision history available on demand.",
                    status: "done", priority: "medium", ordinal: index, prURL: nil, deletedAt: nil,
                    createdAt: "2026-12-14T12:00:00Z", updatedAt: "2026-12-16T12:00:00Z")
                task.shortID = 501 + index
                task.navigator = NavigatorProjection.parse([
                    "version": 1, "root_task_id": task.id,
                    "root": ["section": "landed", "sort_key": "\(index)", "default_detail": "history",
                             "reason": ["type": "completed"], "reason_label": "Completed",
                             "revisions": ["open": 0, "total": 2]] as [String: Any],
                ])
                return task
            }
            model.products = [product]
            model.selectedWorkProductID = product.id
            model.choresByProductID[product.id] = tasks
            model.navigator.mode = .navigator
            model.navigator.collapsedByScope[model.navigatorScopeKey] = collapsed ? [.landed] : []
            if legacy {
                model.featureFlags = [FeatureFlag(name: "paged_done_history", description: "", category: "board",
                    defaultEnabled: true, enabled: false, capabilityPresent: nil)]
            }
            let paged = context.state == "populated"
            model.doneHistory = WorkDoneHistoryState(
                scope: model.doneHistoryScope, tasks: tasks, rootIDs: tasks.map(\.id),
                nextCursor: paged ? WorkDoneHistoryCursor(completedEpochS: 100, id: "older") : nil,
                previous: paged ? [nil] : [],
                revealID: revealed ? tasks.first?.id : nil,
                requestID: context.state == "loading" ? "capture-loading" : nil,
                loaded: !collapsed,
                error: context.state == "error" ? "Completed tasks could not be loaded. Try again." : nil)
            model.isConnected = true
            model.engine.simulateConnectedForTesting = true
            if state == "typed-search" || state == "newly-landed" {
                model.doneHistory = WorkDoneHistoryState(scope: model.doneHistoryScope)
                model.choresByProductID[product.id] = []
                model.engine.outboundRecorder = { [weak model] message in
                    guard let model, message["type"] as? String == "get_done_history",
                          let query = message["query"] as? [String: Any] else { return }
                    let search = query["search"] as? String ?? ""
                    let results = state == "typed-search" ? (search == "ke" ? [tasks[0]] : [])
                        : query["reveal_id"] != nil ? [tasks[0]] : tasks
                    Task { @MainActor in
                        try? await Task.sleep(for: .milliseconds(50))
                        let request = query["reveal_id"] != nil && model.doneFamilyRefresh.requestID != nil
                            ? model.doneFamilyRefresh.requestID : model.doneHistory.requestID
                        model.receiveDoneHistory(WorkDoneHistoryPage(productID: product.id,
                            rootIDs: results.map(\.id), tasks: results, runtimes: [], nextCursor: nil), requestID: request)
                        model.presentationUpdates.flush()
                    }
                }
                if state == "typed-search" {
                    Task { @MainActor in
                        model.workSearchText = "k"
                        try? await Task.sleep(for: .milliseconds(400))
                        model.workSearchText = "ke"
                    }
                } else {
                    var live = tasks[0]
                    live.status = "in_review"
                    live.mergeQueueState = "queued"
                    live.navigator = NavigatorProjection.parse([
                        "version": 1, "root_task_id": live.id,
                        "root": ["section": "merging", "sort_key": "0", "default_detail": "history",
                                 "reason": ["type": "completed"], "reason_label": "Merging",
                                 "revisions": ["open": 0, "total": 0]] as [String: Any],
                    ])
                    model.choresByProductID[product.id] = [live]
                    model.invalidateWorkCache()
                    model.selectNavigatorRoot(live.id)
                    model.navigator.collapsedByScope[model.navigatorScopeKey] = [.landed]
                    model.choresByProductID[product.id] = []
                    model.invalidateWorkCache()
                    model.reconcileNavigatorSelection()
                    Task { @MainActor in
                        try? await Task.sleep(for: .milliseconds(200))
                        model.setNavigatorSection(.landed, expanded: true)
                        model.invalidateWorkCache(.boardLayout)
                        model.presentationUpdates.flush()
                    }
                }
            }
            model.presentationUpdates.flush()
            return AnyView(WorkNavigatorView(model: model)
                .frame(width: context.size.width, height: context.size.height))
        }
    )
}
