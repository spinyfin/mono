import Foundation

enum WorkHistoryCaptureFixture {
    static func history(task: WorkTask, state: String) -> WorkItemHistory {
        let today = Calendar.current.startOfDay(for: Date())
        let morning = Int64(today.timeIntervalSince1970) + 9 * 3600
        let pr = WorkItemHistoryLink(kind: "pull_request", label: "Improve keyboard routing", target: task.prURL!)
        let guide = WorkItemHistoryLink(kind: "review_guide", label: "Read review guide", target: "guide-fixture")
        let origin = WorkItemHistoryLink(kind: "work_item", label: "Make navigation accessible", target: "origin-fixture")
        let transcript = WorkItemHistoryLink(kind: "transcript", label: "View transcript", target: "/fixture/transcript.jsonl")
        var events: [WorkItemHistoryEvent] = []
        func append(_ kind: String, _ title: String, at: Int64?, links: [WorkItemHistoryLink] = [],
                    actor: String? = nil, detail: String? = nil, execution: String? = nil) {
            var metadata: [String: HistoryDetailValue] = [:]
            if let execution {
                metadata = ["execution_id": .string(execution), "run_id": .string("run-" + execution),
                            "execution_kind": .string("chore_implementation"), "driver": .string("codex"),
                            "head_sha": .string("c7fcdb2ab3750cd94d5bd6e525f7fe87a86b7294"),
                            "model": .string("gpt-6.2-sol"), "effort": .string("high")]
            }
            events.append(WorkItemHistoryEvent(id: "event-\(events.count)", workItemId: task.id, kind: kind,
                                               title: title, links: links, metadata: metadata,
                                               actor: actor, detail: detail,
                                               durationSecs: kind == "run_finished" ? 1920 : nil,
                                               occurredAtEpochS: at,
                                               outcome: kind == "run_finished" ? "delivered" : nil))
        }
        append("work_item_created", "Created from Make navigation accessible", at: morning - 86400, links: [origin])
        if state != "history-single" {
            append("run_started", "codex implementation run started", at: morning - 3600,
                   links: [transcript], actor: "codex", execution: "execution-0")
            append("run_finished", "codex implementation run finished (delivered, 32 min)", at: morning - 1680,
                   links: [transcript], actor: "codex", execution: "execution-0")
            append("pr_opened", "Pull request opened", at: morning - 1600, links: [pr])
            append("ci_result", "CI passed", at: morning - 1200, links: [pr])
            for index in 1...3 {
                append("review_completed", "Review by Codex: approved (0 findings)", at: morning + Int64(index * 600),
                       links: [transcript], actor: "Codex", execution: "execution-\(index)")
            }
            append("review_guide_generated", "Review guide generated", at: morning + 2400, links: [guide])
            append("review_guide_viewed", "Review guide viewed", at: morning + 2700, links: [guide])
            append("merge_requested", "Merge requested", at: morning + 3000, links: [pr])
            append("merge_deferred", "Merge deferred: waiting for required checks", at: morning + 3300, links: [pr],
                   detail: "The merge request remains active while the final check finishes.")
            append("run_started", "codex review run started", at: morning + 3400,
                   links: [transcript], actor: "codex", execution: "running-review")
            append("revision_created", "Revision created for a related pull request", at: morning + 3500,
                   links: [WorkItemHistoryLink(kind: "pull_request", label: "Fix focus restoration",
                                               target: "https://github.com/spinyfin/mono/pull/4880")])
        }
        if state == "history-undated" {
            append("work_item_restored", "Work item restored", at: nil)
        }
        if state == "history-empty" { events = [] }
        if state == "history-details" {
            events = events.filter { ["event-1", "event-2", "event-3"].contains($0.id) }
        }
        if state == "history-single" {
            events = []
            append("run_finished", "codex implementation run finished (delivered, 32 min)", at: morning,
                   links: [transcript], actor: "codex", execution: "execution-0")
        }
        if state.hasPrefix("history-timestamps-") {
            events = []
            let after = state.hasSuffix("after")
            append("revision_delivered", "Revision delivered: Fix failing CI", at: after ? morning : nil)
            if !state.contains("single") {
                append("pr_head_updated", "PR head updated", at: after ? morning - 60 : nil)
                append("attention_resolved", "Question withdrawn", at: after ? morning + 600 : nil)
                append("attention_resolved", "Attention group dismissed", at: after ? morning + 700 : morning - 300)
                append("review_guide_failed", "Legacy review guide failure without a finish record", at: after ? nil : morning - 600)
                append("revision_delivered", "Revision delivered: Legacy revision without a delivery record", at: nil)
            }
        }
        if state.hasPrefix("history-delivery-") {
            events = []
            let after = state.hasSuffix("after")
            append("revision_created", "Revision created", at: morning - 3600)
            if state.contains("archive") {
                append("work_item_archived", "Revision archived", at: morning + 600)
                if state.contains("retained") {
                    append("revision_delivered", "Revision delivered before archival", at: morning)
                } else if !after {
                    append("revision_delivered", "Revision delivered", at: nil)
                }
            } else if state.contains("declaration") {
                append("run_finished", "Revision run failed after delivery declaration", at: morning + 600)
                if !after { append("revision_delivered", "Revision delivered", at: morning) }
            } else {
                append("pr_merged", "Parent pull request merged", at: morning + 600)
                append("revision_delivered", "Legacy revision delivered", at: after ? nil : morning + 600)
            }
        }
        if state.hasPrefix("history-routed-") {
            events = []
            append("work_item_created", "Work item created", at: morning - 3600)
            if !state.hasSuffix("before") {
                let count = state.contains("multiple") ? 2 : 1
                for index in 1...count {
                    append("decision_recorded", "Filed a follow-up in product `nativelink` because it owns repository `spinyfin/nativelink`",
                           at: morning + Int64(index * 60),
                           actor: "bg_coordinator",
                           detail: "Created routed-followup-\(index) from this item.")
                }
            }
        }
        let runs = state == "history-empty" ? 0 : state == "history-single" ? 1 : 5
        var cost = CostMeasurement.empty
        cost.totalTokens = runs == 0 ? 0 : 21_090_855
        cost.estimatedUsd = runs == 0 ? 0 : 8.42
        cost.runsTotal = UInt32(runs)
        cost.runsMeasured = UInt32(runs)
        let report = TaskCostReport(workItemId: task.id, shortId: nil, byExecution: [],
                                    generatedAtEpochS: morning + 3600, name: task.name, overall: cost,
                                    pricingGaps: [], revisionsIncluded: 0)
        return WorkItemHistory(workItemId: task.id, rootWorkItemId: task.id, events: events,
                               generatedAtEpochS: morning + 3600, name: task.name,
                               summary: WorkItemHistorySummary(cost: report, currentStatus: "in_review", deleted: false,
                                                               runCount: runs,
                                                               elapsedSecs: 90000), prUrl: task.prURL)
    }
}
