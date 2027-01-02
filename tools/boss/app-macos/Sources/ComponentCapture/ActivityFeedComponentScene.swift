import SwiftUI

/// Engine-shaped Activity feed fixtures, shared by the capture scene and tests.
enum ActivityFeedFixtures {
    static let boss = ActivityFeedProduct(id: "prod_boss", name: "Boss", slug: "boss")
    static let docs = ActivityFeedProduct(id: "prod_docs", name: "Docs site", slug: "docs-site")

    static let pullRequestBase = "https://github.com/spinyfin/mono/pull/"

    /// A Started entry for an execution. `coordinator` puts Picard ahead of
    /// the worker when the coordinator asked for the start.
    static func startedWork(at epoch: Int64, coordinator: Bool) -> ActivityFeedEvent {
        let item = Item(id: "task_retry", shortID: 5602, name: "Add a retry around artifact upload")
        let worker = ActivityActor(name: "Data", role: "did the work", agentType: "claude")
        let actors = coordinator
            ? [ActivityActor(name: "Picard", role: "started it as the coordinator"), worker]
            : [worker]
        return event(
            ledger: 132, kind: "work_item_started", title: "Started work", item: item,
            at: epoch, actors: actors)
    }

    struct Item {
        let id: String
        let shortID: Int64
        let name: String
    }

    static func event(
        ledger: Int64, kind: String, title: String, item: Item, at epoch: Int64,
        product: ActivityFeedProduct = boss, importance: String = "normal", pullRequest: Int? = nil,
        extraLinks: [WorkItemHistoryLink] = [],
        actors: [ActivityActor] = []
    ) -> ActivityFeedEvent {
        var links = [WorkItemHistoryLink(kind: "work_item", label: item.name, target: item.id)]
        if let pullRequest {
            links.append(WorkItemHistoryLink(
                kind: "pull_request", label: item.name, target: pullRequestBase + String(pullRequest)))
        }
        links.append(contentsOf: extraLinks)
        var history = WorkItemHistoryEvent(id: "audit:\(ledger)", workItemId: item.id, kind: kind, title: title)
        history.links = links
        history.occurredAtEpochS = epoch
        history.workItemShortId = item.shortID
        return ActivityFeedEvent(event: history, ledgerId: ledger, importance: importance, product: product,
                                 actors: actors)
    }

    /// Midnight today in the local calendar plus `seconds`.
    static func today(_ seconds: Int64, calendar: Calendar = .current) -> Int64 {
        Int64(calendar.startOfDay(for: Date()).timeIntervalSince1970) + seconds
    }

    /// The same created events worded from `created_via` (before) and from
    /// recorded provenance (after), for the feed before/after evidence.
    static func createdOrigins(usingProvenance: Bool, calendar: Calendar = .current) -> [ActivityFeedEvent] {
        let coordinator = Item(id: "task_coord", shortID: 5610, name: "Add cache metrics")
        let terminal = Item(id: "task_term", shortID: 5611, name: "Fix flaky reconnect test")
        let app = Item(id: "task_app", shortID: 5612, name: "Polish empty state copy")
        let followup = Item(id: "task_followup", shortID: 5613, name: "Follow up on review finding")
        let agent = Item(id: "task_agent", shortID: 5614, name: "Document retry policy")
        let plan = Item(id: "task_plan", shortID: 5615, name: "Implement approved plan")
        let hour: Int64 = 3600
        func at(_ h: Int64, _ m: Int64) -> Int64 { today(h * hour + m * 60, calendar: calendar) }
        let chatLink = WorkItemHistoryLink(
            kind: "coordinator_chat",
            label: "Coordinator chat",
            target: #"{"session_id":"sess_1","generation_id":"gen_1","transport":"chat"}"#)
        let originLink = WorkItemHistoryLink(kind: "work_item", label: "Source item", target: "task_source")
        let planLink = WorkItemHistoryLink(
            kind: "origin", label: "PR #5600", target: pullRequestBase + "5600")
        return [
            event(ledger: 220, kind: "work_item_created",
                  title: usingProvenance ? "Created from the approved plan in PR #5600"
                    : "Work item created from the command line",
                  item: plan, at: at(17, 40),
                  extraLinks: usingProvenance ? [planLink] : []),
            event(ledger: 219, kind: "work_item_created",
                  title: usingProvenance ? "Agent on Source item proposed this"
                    : "Work item created from a follow-up proposal",
                  item: agent, at: at(16, 25),
                  extraLinks: usingProvenance ? [originLink] : []),
            event(ledger: 218, kind: "work_item_created",
                  title: usingProvenance ? "Background coordinator created a follow-up"
                    : "Work item created from a follow-up card",
                  item: followup, at: at(15, 10)),
            event(ledger: 217, kind: "work_item_created",
                  title: usingProvenance ? "You created a task in the app"
                    : "Work item created in the Boss app",
                  item: app, at: at(13, 55)),
            event(ledger: 216, kind: "work_item_created",
                  title: usingProvenance ? "You created a task from the command line"
                    : "Work item created from the command line",
                  item: terminal, at: at(12, 30)),
            event(ledger: 215, kind: "work_item_created",
                  title: usingProvenance ? "Coordinator created a task"
                    : "Work item created from the command line",
                  item: coordinator, at: at(11, 5),
                  extraLinks: usingProvenance ? [chatLink] : []),
        ]
    }

    /// A busy day for one product, newest first.
    static func busyDay(calendar: Calendar = .current) -> [ActivityFeedEvent] {
        let cache = Item(id: "task_cache", shortID: 5601, name: "Cache the file list between checks")
        let retry = Item(id: "task_retry", shortID: 5602, name: "Add a retry around artifact upload")
        let flaky = Item(id: "task_flaky", shortID: 5603, name: "Stabilise the reconnect test")
        let docs = Item(id: "task_docs", shortID: 5604, name: "Document the remote cache settings")
        let shim = Item(id: "task_shim", shortID: 5605, name: "Remove the unused compatibility shim")
        let hours: Int64 = 3600
        func at(_ hour: Int64, _ minute: Int64) -> Int64 { today(hour * hours + minute * 60, calendar: calendar) }
        return [
            event(ledger: 140, kind: "pr_merged", title: "Pull request merged: PR #5612", item: cache,
                  at: at(17, 42), importance: "key", pullRequest: 5612),
            event(ledger: 139, kind: "merge_requested", title: "Set to merge", item: cache, at: at(17, 30), importance: "key"),
            event(ledger: 138, kind: "work_item_deleted", title: "Deleted", item: shim, at: at(16, 58)),
            event(ledger: 137, kind: "review_completed", title: "Review completed: 3 findings, revision created",
                  item: cache, at: at(16, 20),
                  actors: [ActivityActor(name: "Phlox", role: "reviewed", agentType: "claude"),
                           ActivityActor(name: "Kira", role: "reviewed", agentType: "codex"),
                           ActivityActor(name: "Seven", role: "combined the reviews", reconciler: true, agentType: "claude")]),
            event(ledger: 136, kind: "review_started", title: "Review started", item: cache, at: at(15, 55),
                  actors: [ActivityActor(name: "Phlox", role: "reviewing", agentType: "claude"),
                           ActivityActor(name: "Kira", role: "reviewing", agentType: "codex")]),
            event(ledger: 135, kind: "pr_opened", title: "Pull request opened: PR #5615", item: retry,
                  at: at(15, 31), importance: "key", pullRequest: 5615,
                  actors: [ActivityActor(name: "Data", role: "did the work", agentType: "claude")]),
            event(ledger: 134, kind: "work_item_failed", title: "Work failed", item: flaky, at: at(14, 12), importance: "key"),
            event(ledger: 133, kind: "merge_ended", title: "Merge intent cleared", item: docs, at: at(13, 40), importance: "key"),
            startedWork(at: at(11, 5), coordinator: true),
            event(ledger: 131, kind: "work_item_created", title: "Created", item: retry, at: at(10, 48),
                  actors: [ActivityActor(name: "Picard", role: "filed it as the coordinator")]),
            event(ledger: 130, kind: "pr_opened", title: "Pull request opened: PR #5612", item: cache,
                  at: at(10, 2), importance: "key", pullRequest: 5612,
                  actors: [ActivityActor(name: "Worf", role: "did the work", agentType: "claude")]),
            event(ledger: 129, kind: "work_item_started", title: "Started work", item: flaky, at: at(9, 36),
                  actors: [ActivityActor(name: "Odo", role: "did the work", agentType: "claude")]),
            event(ledger: 128, kind: "work_item_started", title: "Started work", item: cache, at: at(9, 10),
                  actors: [ActivityActor(name: "Worf", role: "did the work", agentType: "claude")]),
            event(ledger: 127, kind: "work_item_created", title: "Created", item: cache, at: at(9, 2)),
        ]
    }

    /// Events from two products, newest first, for the all-products view.
    static func allProducts(calendar: Calendar = .current) -> [ActivityFeedEvent] {
        let site = Item(id: "task_theme", shortID: 312, name: "Refresh the landing page theme")
        let links = Item(id: "task_links", shortID: 313, name: "Fix broken links in the install guide")
        let busy = busyDay(calendar: calendar)
        let extra = [
            event(ledger: 141, kind: "pr_opened", title: "Pull request opened: PR #88", item: site,
                  at: today(17 * 3600 + 50 * 60, calendar: calendar), product: docs, importance: "key", pullRequest: 88),
            event(ledger: 126, kind: "work_item_started", title: "Started work", item: links,
                  at: today(14 * 3600 + 30 * 60, calendar: calendar), product: docs),
        ]
        return (extra + Array(busy.prefix(6))).sorted { ($0.event.occurredAtEpochS ?? 0) > ($1.event.occurredAtEpochS ?? 0) }
    }

    /// `count` events, newest first, spread over many days.
    static func many(_ count: Int, calendar: Calendar = .current) -> [ActivityFeedEvent] {
        let kinds = [
            ("work_item_started", "Started work"), ("pr_opened", "Pull request opened: PR #5000"),
            ("review_completed", "Review completed: 2 findings"), ("pr_merged", "Pull request merged: PR #5000"),
        ]
        let start = today(0, calendar: calendar)
        return (0..<count).map { index in
            let kind = kinds[index % kinds.count]
            let item = Item(id: "task_\(index % 400)", shortID: Int64(1000 + index % 400), name: "Generated item \(index % 400)")
            return event(ledger: Int64(count - index), kind: kind.0, title: kind.1, item: item,
                         at: start - Int64(index) * 900, importance: index % 4 == 3 ? "key" : "normal")
        }
    }

    static func questionDecisions(calendar: Calendar = .current) -> [ActivityFeedEvent] {
        let card = Item(id: "task_scope", shortID: 5850, name: "Scope decision for PR #5850: Tidy the parser")
        let multiCard = Item(id: "task_scope_multi", shortID: 5861, name: "Scope decision for PR #5861: Split the loader")
        let withdrawnCard = Item(id: "task_merge_decision", shortID: 5870, name: "Merge decision for PR #5870: Retry the upload")
        let archivedTask = Item(id: "task_archived", shortID: 5607, name: "Remove the old import path")
        let owner = Item(id: "task_owner", shortID: 5848, name: "Tidy the parser")
        let hours: Int64 = 3600
        func at(_ hour: Int64, _ minute: Int64) -> Int64 { today(hour * hours + minute * 60, calendar: calendar) }
        func decision(
            ledger: Int64, kind: String, title: String, detail: String, card: Item,
            pr: Int, owner: Item? = nil, at epoch: Int64
        ) -> ActivityFeedEvent {
            var links = [WorkItemHistoryLink(kind: "work_item", label: card.name, target: card.id)]
            links.append(WorkItemHistoryLink(
                kind: "pull_request", label: "PR #\(pr)", target: pullRequestBase + String(pr)))
            if let owner {
                links.append(WorkItemHistoryLink(kind: "work_item", label: owner.name, target: owner.id))
            }
            var history = WorkItemHistoryEvent(id: "audit:\(ledger)", workItemId: card.id, kind: kind, title: title)
            history.links = links
            history.detail = detail
            history.occurredAtEpochS = epoch
            history.workItemShortId = card.shortID
            return ActivityFeedEvent(event: history, ledgerId: ledger, importance: "normal", product: boss)
        }
        var archivedHistory = WorkItemHistoryEvent(
            id: "audit:224", workItemId: archivedTask.id, kind: "work_item_archived", title: "You archived this work item")
        archivedHistory.links = [
            WorkItemHistoryLink(kind: "work_item", label: archivedTask.name, target: archivedTask.id)
        ]
        archivedHistory.actor = "human"
        archivedHistory.detail = "duplicate of the shipped change"
        archivedHistory.occurredAtEpochS = at(17, 5)
        archivedHistory.workItemShortId = archivedTask.shortID
        let archived = ActivityFeedEvent(
            event: archivedHistory, ledgerId: 224, importance: "normal", product: boss)
        return [
            decision(
                ledger: 228, kind: "decision_recorded",
                title: "You answered a question about PR #5850: Out of scope: drop",
                detail: "Question: A review finding goes beyond what PR #5850 set out to do. What should happen to it?\nAnswer: Out of scope: drop",
                card: card, pr: 5850, owner: owner, at: at(17, 40)),
            decision(
                ledger: 227, kind: "decision_recorded",
                title: "You answered a question about PR #5861: 2 added to a revision, 1 dropped",
                detail: "Question: 3 review findings go beyond what PR #5861 set out to do. What should happen to each?\nAnswer: 2 added to a revision, 1 dropped",
                card: multiCard, pr: 5861, at: at(17, 32)),
            decision(
                ledger: 226, kind: "attention_resolved",
                title: "Question withdrawn about PR #5870: superseded by newer pull request commit",
                detail: "Question: PR #5870 needs confirmation before merging. What should happen to the merge request?\nReason: superseded by newer pull request commit",
                card: withdrawnCard, pr: 5870, at: at(17, 18)),
            archived,
        ]
    }

    /// Two rows that stress the title line: a long merge cancellation whose
    /// reason must stay readable, and a review row whose link label repeats the
    /// task name shown underneath.
    static func reportedTitles(calendar: Calendar = .current) -> [ActivityFeedEvent] {
        let mergeItem = Item(id: "task_merge_cancelled", shortID: 5688, name: "Cache the file list between checks")
        let reviewItem = Item(id: "task_review_findings", shortID: 5689, name: "Refresh the landing page theme")
        let merge = event(
            ledger: 143, kind: "merge_cancelled",
            title: "Merge request cancelled (the pull request has merge conflicts): PR #5688",
            item: mergeItem, at: today(16 * 3600 + 12 * 60, calendar: calendar), importance: "key", pullRequest: 5688)
        let review = event(
            ledger: 142, kind: "review_completed",
            title: "Review completed: 4 findings, revision created",
            item: reviewItem, at: today(15 * 3600 + 44 * 60, calendar: calendar), importance: "key", pullRequest: 5689)
        var revisionHistory = review.event
        revisionHistory.links.append(WorkItemHistoryLink(
            kind: "work_item", label: "Revision", target: "task_review_findings_rev_2"))
        let reviewWithRevision = ActivityFeedEvent(
            event: revisionHistory, ledgerId: review.ledgerId, importance: review.importance, product: review.product)
        return [merge, reviewWithRevision]
    }

    /// A state that has loaded `events` for `filters` through the real request path.
    static func loaded(
        _ events: [ActivityFeedEvent], filters: ActivityFeedFilters = ActivityFeedFilters(),
        selectedProductID: String? = boss.id, more: Bool = false
    ) -> ActivityFeedState {
        var state = ActivityFeedState()
        state.filters = filters
        let key = filters.requestKey(selectedProductID: selectedProductID)
        state.begin(requestID: "fixture", purpose: .reload, key: key)
        let cursor = more ? ActivityFeedCursor(epochId: "task_status_audit_v1", seq: 1) : nil
        state.receive(ActivityFeedPage(events: events, nextCursor: cursor), requestID: "fixture")
        return state
    }
}

/// The Activity window across its states, without launching `Boss.app`.
@MainActor
enum ActivityFeedComponentScene {
    static let defaultSize = CGSize(width: 760, height: 640)

    static let scene = ComponentCaptureScene(
        name: "activity-feed",
        summary: "Activity window: significant events by day, with filters",
        defaultSize: defaultSize,
        states: [
            "busy-day", "reported-titles", "single", "empty", "error", "filtered", "all-products", "new-events",
            "disabled", "question-decisions", "expanded", "expanded-plain", "started-worker-only",
            "started-coordinator", "created-origins-before", "created-origins-after",
            "wording-before", "wording-after",
        ],
        makeView: { context in
            AnyView(makeView(state: context.state ?? "busy-day", size: context.size))
        }
    )

    static func makeView(state: String, size: CGSize) -> some View {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        let now = "2026-12-01T00:00:00Z"
        model.products = [
            WorkProduct(id: ActivityFeedFixtures.boss.id, name: "Boss", slug: "boss", description: "",
                        repoRemoteURL: nil, status: "active", createdAt: now, updatedAt: now),
            WorkProduct(id: ActivityFeedFixtures.docs.id, name: "Docs site", slug: "docs-site", description: "",
                        repoRemoteURL: nil, status: "active", createdAt: now, updatedAt: now),
        ]
        model.selectWorkProduct(ActivityFeedFixtures.boss.id)
        model.isConnected = true
        model.activityFeed = feedState(state)
        let expandedID = ["expanded", "expanded-plain"].contains(state) ? model.activityFeed.events.first?.id : nil
        return ActivityFeedWindow(loadsOnAppear: false, initiallyExpandedEventID: expandedID)
            .environmentObject(model)
            .frame(width: size.width, height: size.height)
            .background(Color(nsColor: .windowBackgroundColor))
    }

    static func feedState(_ state: String) -> ActivityFeedState {
        let busy = ActivityFeedFixtures.busyDay()
        switch state {
        case "wording-before", "wording-after":
            let after = state == "wording-after"
            let titles = after
                ? ["Someone archived an investigation", "Origin unavailable (legacy item)",
                   "You created an investigation in the app", "Agent on Source item created an investigation",
                   "Coordinator resumed work on an investigation"]
                : ["You archived this work item", "Work item created",
                   "You created a investigation in the app", "Agent on Source item created a investigation",
                   "Coordinator resumed work on a investigation"]
            let events = titles.enumerated().map { index, title in
                ActivityFeedFixtures.event(
                    ledger: Int64(300 + index),
                    kind: index == 0 ? "work_item_archived"
                        : (index == 4 ? "work_item_resumed" : "work_item_created"),
                    title: title,
                    item: .init(id: "wording_\(index)", shortID: Int64(6000 + index),
                                name: "Investigate connection failures"),
                    at: ActivityFeedFixtures.today(Int64(3600 * (12 + index))))
            }
            return ActivityFeedFixtures.loaded(events)
        case "reported-titles":
            return ActivityFeedFixtures.loaded(ActivityFeedFixtures.reportedTitles())
        case "single":
            return ActivityFeedFixtures.loaded([busy[0]])
        case "empty":
            return ActivityFeedFixtures.loaded([])
        case "error":
            var failed = ActivityFeedState()
            let key = failed.filters.requestKey(selectedProductID: ActivityFeedFixtures.boss.id)
            failed.begin(requestID: "fixture", purpose: .reload, key: key)
            failed.fail(message: "The engine did not answer in time.", requestID: "fixture")
            return failed
        case "filtered":
            var filters = ActivityFeedFilters()
            filters.keyOnly = true
            filters.types = [.merge, .pullRequest]
            let keyMerge = busy.filter { $0.importance == "key" && ["pr_merged", "merge_requested", "merge_ended", "pr_opened"].contains($0.event.kind) }
            return ActivityFeedFixtures.loaded(keyMerge, filters: filters)
        case "all-products":
            var filters = ActivityFeedFilters()
            filters.scope = .allProducts
            return ActivityFeedFixtures.loaded(ActivityFeedFixtures.allProducts(), filters: filters, selectedProductID: nil)
        case "new-events":
            var loaded = ActivityFeedFixtures.loaded(Array(busy.dropFirst(3)))
            loaded.pinVisibleRow = true
            let key = loaded.key ?? loaded.filters.requestKey(selectedProductID: ActivityFeedFixtures.boss.id)
            loaded.begin(requestID: "refresh", purpose: .refresh, key: key)
            loaded.receive(ActivityFeedPage(events: busy, nextCursor: nil), requestID: "refresh")
            return loaded
        case "question-decisions":
            return ActivityFeedFixtures.loaded(ActivityFeedFixtures.questionDecisions())
        case "expanded":
            return ActivityFeedFixtures.loaded([busy[3]])
        case "expanded-plain":
            var plain = busy[3]
            plain.actors = []
            return ActivityFeedFixtures.loaded([plain])
        case "started-worker-only":
            return ActivityFeedFixtures.loaded([
                ActivityFeedFixtures.startedWork(at: ActivityFeedFixtures.today(11 * 3600 + 5 * 60), coordinator: false)
            ])
        case "started-coordinator":
            return ActivityFeedFixtures.loaded([
                ActivityFeedFixtures.startedWork(at: ActivityFeedFixtures.today(11 * 3600 + 5 * 60), coordinator: true)
            ])
        case "created-origins-before":
            return ActivityFeedFixtures.loaded(ActivityFeedFixtures.createdOrigins(usingProvenance: false))
        case "created-origins-after":
            return ActivityFeedFixtures.loaded(ActivityFeedFixtures.createdOrigins(usingProvenance: true))
        case "disabled":
            var off = ActivityFeedState()
            let key = off.filters.requestKey(selectedProductID: ActivityFeedFixtures.boss.id)
            off.begin(requestID: "fixture", purpose: .reload, key: key)
            off.fail(message: "activity feed is disabled (`activity_feed` is off)", requestID: "fixture")
            return off
        default:
            return ActivityFeedFixtures.loaded(busy, more: true)
        }
    }
}
