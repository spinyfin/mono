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
        if state == "history-lifecycle" {
            events = []
            append("work_item_archived", "Work item archived", at: morning)
            append("work_item_deleted", "Work item deleted", at: morning + 300)
            append("work_item_restored", "Work item restored", at: morning + 600)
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
        if state.hasPrefix("history-attempts") {
            events = []
            // 11:55 start, 12:03 last activity, 14:04 reap, 14:20 retry, 18:49 PR.
            let start1 = morning + 2 * 3600 + 55 * 60
            let lastActivity = morning + 3 * 3600 + 3 * 60
            let reap = morning + 5 * 3600 + 4 * 60
            let start2 = morning + 5 * 3600 + 20 * 60
            let prAt = morning + 9 * 3600 + 49 * 60
            append("work_item_created", "Work item created", at: morning - 3600)
            // Parallel reviews carry no attempt label, so each is its own unlabelled group.
            for index in 1...2 {
                events.append(WorkItemHistoryEvent(id: "event-\(events.count)", workItemId: task.id, kind: "run_finished",
                                                   title: "codex review run finished (completed, 5m 0s)",
                                                   metadata: ["execution_id": .string("review-\(index)")],
                                                   actor: "codex", durationSecs: 300,
                                                   occurredAtEpochS: morning + Int64(index * 600), outcome: "completed"))
            }
            let startMeta: [String: HistoryDetailValue] = [
                "execution_id": .string("exec-1"), "run_id": .string("run-1"),
                "execution_kind": .string("chore_implementation"), "driver": .string("codex"),
                "attempt_number": .number(1), "attempt_label": .string("Attempt 1")
            ]
            events.append(WorkItemHistoryEvent(id: "event-\(events.count)", workItemId: task.id, kind: "run_started",
                                               title: "codex implementation run started", links: [transcript],
                                               metadata: startMeta, actor: "codex", occurredAtEpochS: start1))
            var finish1 = startMeta
            finish1["outcome_cause"] = .string("orphaned (idle >2h, reaped as stale)")
            finish1["last_activity_epoch_s"] = .number(Double(lastActivity))
            events.append(WorkItemHistoryEvent(id: "event-\(events.count)", workItemId: task.id, kind: "run_finished",
                                               title: "codex implementation run finished (orphaned (idle >2h, reaped as stale), 2h 9m)",
                                               links: [transcript], metadata: finish1, actor: "codex",
                                               durationSecs: 7740, occurredAtEpochS: reap, outcome: "orphaned"))
            events.append(WorkItemHistoryEvent(id: "event-\(events.count)", workItemId: task.id, kind: "attention_raised",
                                               title: "Attention raised: Worker hung", metadata: startMeta,
                                               occurredAtEpochS: reap))
            let start2Meta: [String: HistoryDetailValue] = [
                "execution_id": .string("exec-2"), "run_id": .string("run-2"),
                "execution_kind": .string("chore_implementation"), "driver": .string("codex"),
                "attempt_number": .number(2),
                "attempt_label": .string("Attempt 2 — retry after attempt 1 was reaped"),
                "predecessor_attempt": .number(1), "predecessor_outcome": .string("orphaned")
            ]
            events.append(WorkItemHistoryEvent(id: "event-\(events.count)", workItemId: task.id, kind: "run_started",
                                               title: "codex implementation run started", links: [transcript],
                                               metadata: start2Meta, actor: "codex", occurredAtEpochS: start2))
            var finish2 = start2Meta
            finish2["outcome_cause"] = .string("completed")
            events.append(WorkItemHistoryEvent(id: "event-\(events.count)", workItemId: task.id, kind: "run_finished",
                                               title: "codex implementation run finished (completed, 4h 29m)",
                                               links: [transcript], metadata: finish2, actor: "codex",
                                               durationSecs: 16140, occurredAtEpochS: prAt, outcome: "completed"))
            events.append(WorkItemHistoryEvent(id: "event-\(events.count)", workItemId: task.id, kind: "pr_opened",
                                               title: "Pull request linked", links: [pr],
                                               metadata: [
                                                "execution_id": .string("exec-2"), "pr_url": .string(task.prURL!),
                                                "attempt_number": .number(2),
                                                "attempt_label": .string("Attempt 2 — retry after attempt 1 was reaped"),
                                                "execution_attributed_via": .string("pr_url")
                                               ],
                                               occurredAtEpochS: prAt))
            if state == "history-attempts-details" {
                events = events.filter { ["event-3", "event-4"].contains($0.id) }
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
        if state.hasPrefix("history-drafts") {
            events = []
            append("work_item_created", "Work item created", at: morning - 3600)
            if state.hasSuffix("before") {
                append("pr_opened", "Pull request opened: PR #4879", at: morning, links: [pr])
            } else {
                append("pr_drafted", "Pull request drafted: PR #4879", at: morning, links: [pr])
                append("pr_published", "Pull request published: PR #4879", at: morning + 900, links: [pr])
                append("pr_returned_to_draft", "Pull request returned to draft on GitHub: PR #4879",
                       at: morning + 1800, links: [pr])
                append("pr_published", "Pull request published on GitHub: PR #4879",
                       at: morning + 2400, links: [pr])
            }
            append("pr_merged", "Pull request merged: PR #4879", at: morning + 3000, links: [pr])
        }
        if state.hasPrefix("history-merge") {
            if state == "history-merge-kinds" {
                events = []
                append("merge_requested", "You asked to merge when ready: PR #4879", at: morning + 3000, links: [pr])
                append("merge_dequeued", "Removed from the merge queue (required checks failed): PR #4879",
                       at: morning + 3300, links: [pr])
                append("merge_cancelled", "Merge request cancelled (the task was deleted): PR #4879",
                       at: morning + 3600, links: [pr])
            } else {
                events = mergeEvents(task: task, morning: morning, links: (pr, transcript),
                                     before: state.hasSuffix("before"))
                if state == "history-merge-details" { events = events.filter { $0.id == "event-8" } }
            }
        }
        let runs = state == "history-empty" ? 0
            : state == "history-single" ? 1
            : state.hasPrefix("history-attempts") ? 2
            : 5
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

    /// One Merge press and its landing: the records as the engine listed them
    /// before (`before`) and as it lists them now.
    private static func mergeEvents(
        task: WorkTask, morning: Int64,
        links: (pr: WorkItemHistoryLink, transcript: WorkItemHistoryLink), before: Bool
    ) -> [WorkItemHistoryEvent] {
        var events: [WorkItemHistoryEvent] = []
        var recorded = 0
        func append(_ kind: String, _ title: String, at minute: Int64, detail: String? = nil,
                    run: (id: String, kind: String)? = nil, rows: [(event: String, reason: String)] = []) {
            var metadata: [String: HistoryDetailValue] = [:]
            if let run {
                metadata = ["execution_id": .string(run.id), "run_id": .string("run-" + run.id),
                            "execution_kind": .string(run.kind)]
                if run.kind == "pr_review" && kind == "run_started" && !before {
                    metadata["folds_into_finish"] = .bool(true)
                }
            }
            if !rows.isEmpty {
                metadata["merge_records"] = .array(rows.map { row in
                    recorded += 1
                    let pressed = row.event == "requested"
                    return .object([
                        "audit_id": .number(Double(recorded)), "event": .string(row.event),
                        "reason": .string(row.reason), "time": .number(Double(morning + minute * 60)),
                        "actor": .string(pressed ? "human" : "engine"),
                        "basis": .string(pressed ? "handle_merge_when_ready" : "merge_intent_audit"),
                        "intent_id": .string("intent-fixture"), "head_sha": .string("85b42b5aaaa111"),
                    ])
                })
            }
            events.append(WorkItemHistoryEvent(
                id: "event-\(events.count)", workItemId: task.id, kind: kind, title: title,
                links: run == nil ? [links.pr] : [links.transcript], metadata: metadata,
                actor: run == nil ? nil : "codex", detail: detail,
                durationSecs: kind == "run_finished" ? (run?.kind == "pr_review" ? 240 : 1500) : nil,
                occurredAtEpochS: morning + minute * 60,
                outcome: kind == "run_finished" ? "completed" : nil))
        }
        let work = (id: "implementation", kind: "chore_implementation")
        let review = (id: "review", kind: "pr_review")
        append("run_started", "codex implementation run started", at: 125, run: work)
        append("run_finished", "codex implementation run finished (completed, 25 min)", at: 150, run: work)
        append("pr_opened", "Pull request opened: PR #4879", at: 150)
        if before {
            append("pr_head_updated", "PR head updated to 85b42b5", at: 164)
        } else {
            append("pr_head_updated", "PR head updated to 85b42b5: PR #4879", at: 149)
        }
        append("run_started", "codex review run started", at: 165, run: review)
        append("run_finished", "codex review run finished (completed, 4 min)", at: 169, run: review)
        if before {
            append("merge_ended", "Merge lifecycle updated: merge when ready", at: 173)
            append("merge_ended", "Merge lifecycle updated: direct merge", at: 173)
            append("merge_requested", "Submitted to merge queue: github accepted", at: 173)
            append("merge_requested", "Merge requested", at: 173)
            append("merge_deferred", "Merge deferred: waiting for queue", at: 173)
            append("pr_merged", "Pull request merged", at: 194)
            append("pr_merged", "Pull request merged", at: 194)
        } else {
            append("merge_requested", "You asked to merge when ready: PR #4879", at: 173,
                   rows: [("requested", "merge_when_ready"), ("merge_attempted", "direct_merge"),
                          ("accepted", "active")])
            append("merge_queued", "Added to the merge queue: PR #4879", at: 173,
                   rows: [("enqueued", "github_accepted"), ("deferred", "waiting_for_queue")])
            append("pr_merged", "Pull request merged: PR #4879", at: 194,
                   rows: [("merged", "merged"), ("merged", "merged")])
        }
        return events
    }
}
