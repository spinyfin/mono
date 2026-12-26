import Foundation

extension WorkCardLiveStatus {
    /// What happens next on a PR delivered ahead of its CI. `nil` once the
    /// card is no longer held, including when it has moved to a blocked state
    /// with its own explanation.
    static func ciContinuationCaption(task: WorkTask, ciRepairStatus: String? = nil) -> String? {
        guard task.status == "active" else { return nil }
        switch task.ciContinuation {
        case "waiting":
            return "Worker finished, CI running"
        case "failed":
            if task.ciFailureClassifications.first?.isAutoRetry == true { return "CI failed, retrying the build" }
            if task.hasInProgressCiFixRevision { return "CI failed, fix in progress" }
            if ["failed", "abandoned"].contains(ciRepairStatus ?? "") { return "CI failed, automatic repair stopped" }
            return "CI failed, fix starting"
        case "failed_needs_attention":
            if task.ciFailureClassifications.first?.isAutoRetry == true { return "CI failed, retrying the build" }
            if task.hasInProgressCiFixRevision { return "CI failed, fix in progress" }
            if ["failed", "abandoned"].contains(ciRepairStatus ?? "") { return "CI failed, automatic repair stopped" }
            return "CI failed, needs attention"
        default:
            return nil
        }
    }

    static func declaredIncompleteCaption(task: WorkTask) -> String? {
        let marker = "Worker could not finish:\n"
        let summary: String?
        if let question = task.operatorQuestion, question.isDeclaredIncomplete {
            summary = question.recordedRunSummary
        } else if ["awaiting_gatekeeper", "awaiting_operator_answer", "awaiting_brief_edit"].contains(task.blockedReason ?? ""),
                  let detail = task.blockedDetail, detail.hasPrefix(marker) {
            summary = String(detail.dropFirst(marker.count))
        } else {
            return nil
        }
        let reason = summary?.split(whereSeparator: \.isNewline).first.map(String.init)
        let lead = task.blockedReason == "awaiting_brief_edit" ? "Add instructions to continue" : "Worker could not finish"
        return reason.map { "\(lead) — \($0)" } ?? lead
    }

    static func isPendingExecution(_ runtime: WorkTaskRuntime?) -> Bool {
        ["queued", "ready", "waiting_dependency", "claimed"].contains(runtime?.executionStatus ?? "")
    }

    static func isQueued(task: WorkTask, runtime: WorkTaskRuntime?) -> Bool {
        if task.humanDriven && task.status == "active" { return false }
        let hasWait = !(runtime?.dispatchWaitReason?.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ?? true)
        if ["running", "waiting_human"].contains(runtime?.executionStatus ?? "") {
            // A Review-lane card still names the current head's blockers
            // while a reviewer is attached; the engine owns that caption.
            return task.status == "in_review" && hasWait
        }
        return isPendingExecution(runtime) || (task.status == "todo" && task.autostart)
            || (["active", "in_review"].contains(task.status) && hasWait)
    }

    /// The grey status line of a queued card: why it is waiting, as the
    /// engine's wait classifier reports it. This view never decides a reason
    /// of its own; it formats the two deadlines the engine sends and renders
    /// the engine's phrase for everything else.
    static func queuedLabel(runtime: WorkTaskRuntime?, now: Date, lead: String = "Queued") -> String {
        queuedResult(runtime: runtime, now: now, lead: lead).text
    }

    static func queuedResult(runtime: WorkTaskRuntime?, now: Date, lead: String = "Queued") -> Resolved {
        if let display = runtime?.queuedDisplay {
            return Resolved(text: display.text, timestamp: nil)
        }
        let status = queuedStatus(runtime: runtime, now: now)
        let text = "\(status.lead == queuedLead ? lead : status.lead) — \(status.detail)"
        return Resolved(text: text, timestamp: status.timestamp)
    }

    /// The first runnable main-pool card. A hold it still carries (a full
    /// pool, say) stays visible after the marker; a card that is simply
    /// waiting for the dispatcher's next pass needs nothing after it.
    static func nextUpResult(runtime: WorkTaskRuntime?, now: Date) -> Resolved {
        if let display = runtime?.queuedDisplay {
            if let nextUpText = display.nextUpText { return Resolved(text: nextUpText, timestamp: nil) }
            if runtime?.dispatchWaitReason == awaitingDispatchReason,
               !display.text.hasPrefix("Restarting after ") { return Resolved(text: "Next up", timestamp: nil) }
            let queuedPrefix = "Queued — "
            if display.text.hasPrefix(queuedPrefix) {
                return Resolved(text: "Next up — \(display.text.dropFirst(queuedPrefix.count))", timestamp: nil)
            }
            return Resolved(text: "Next up — \(display.text)", timestamp: nil)
        }
        let status = queuedStatus(runtime: runtime, now: now)
        if status.isAwaitingDispatch { return Resolved(text: "Next up", timestamp: nil) }
        let text = status.lead == queuedLead
            ? "Next up — \(status.detail)"
            : "Next up — \(status.lead) — \(status.detail)"
        return Resolved(text: text, timestamp: status.timestamp)
    }

    private static let queuedLead = "Queued"

    /// Replaces "Queued" when the engine could not name the wait. The card
    /// says so outright instead of looking like an ordinary queue entry.
    private static let unexpectedLead = "Unexpected state"

    /// `TaskRuntime.dispatch_wait_reason` for a wait the engine could not
    /// name. Mirrors `boss_protocol::DISPATCH_WAIT_REASON_UNCLASSIFIED`.
    private static let unclassifiedReason = "unclassified"

    /// `TaskRuntime.dispatch_wait_reason` for a ready execution the
    /// dispatcher has not reached yet.
    private static let awaitingDispatchReason = "awaiting_dispatch"

    /// `TaskRuntime.dispatch_wait_reason` for a retry after a pre-start or
    /// transient failure. The engine names the attempt; the app only formats
    /// the deadline.
    private static let failureBackoffReason = "failure_backoff"

    /// `TaskRuntime.dispatch_wait_reason` for a spoke-lease park. Not a
    /// failure: the engine's phrase names the host wait.
    private static let hostLeaseParkReason = "host_lease_park"

    /// A queued card's status as a leading word plus the reason behind it.
    private struct QueuedStatus {
        let lead: String
        let detail: String
        var timestamp: ResolvedTimestamp? = nil
        var isAwaitingDispatch = false
    }

    private static func notBeforeDetail(_ date: Date, now: Date) -> String {
        "not before \(FriendlyDate.format(date, now: now))"
    }

    private static func queuedStatus(runtime: WorkTaskRuntime?, now: Date) -> QueuedStatus {
        // The two deadlines are engine facts; only their formatting is local,
        // because a relative or local-time rendering cannot be done engine-side.
        // Why the deadline was stamped is the engine's wait code: this view
        // never classifies the source itself.
        if isPendingExecution(runtime) {
            if runtime?.dispatchWaitReason == failureBackoffReason,
               let label = runtime?.dispatchWaitLabel, !label.isEmpty,
               let raw = runtime?.dispatchNotBefore, let date = AutomationTime.parse(raw), date > now {
                return QueuedStatus(
                    lead: label,
                    detail: notBeforeDetail(date, now: now),
                    timestamp: ResolvedTimestamp(label: "Not before", raw: raw))
            }
            if let raw = runtime?.dispatchNotBefore, let date = AutomationTime.parse(raw), date > now {
                let timestamp = ResolvedTimestamp(label: "Not before", raw: raw)
                if runtime?.dispatchWaitReason == hostLeaseParkReason,
                   let label = runtime?.dispatchWaitLabel, !label.isEmpty {
                    return QueuedStatus(
                        lead: queuedLead,
                        detail: "\(label) — \(notBeforeDetail(date, now: now))",
                        timestamp: timestamp)
                }
                return QueuedStatus(lead: queuedLead, detail: notBeforeDetail(date, now: now), timestamp: timestamp)
            }
        }
        // The engine sends a phrase for every wait. A queued card without one
        // has no explanation, and says that rather than guessing at a reason.
        guard let label = runtime?.dispatchWaitLabel, !label.isEmpty else {
            return QueuedStatus(lead: unexpectedLead, detail: "the engine sent no reason for this wait")
        }
        if runtime?.dispatchWaitReason == "run_ended" {
            return QueuedStatus(lead: "Needs manual start", detail: label)
        }
        if runtime?.dispatchWaitReason == "waiting_dependency" {
            return QueuedStatus(lead: "Waiting on prerequisites", detail: label)
        }
        if runtime?.dispatchWaitReason == unclassifiedReason {
            return QueuedStatus(lead: unexpectedLead, detail: label)
        }
        let waitSince = runtime?.dispatchWaitSince
        let detail = waitSince.map { "\(label) (\(AutomationTime.relative($0, now: now)))" } ?? label
        let timestamp = waitSince.map { ResolvedTimestamp(label: "Waiting since", raw: $0) }
        return QueuedStatus(
            lead: queuedLead, detail: detail,
            timestamp: timestamp,
            isAwaitingDispatch: runtime?.dispatchWaitReason == awaitingDispatchReason)
    }
}
