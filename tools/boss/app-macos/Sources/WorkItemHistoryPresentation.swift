import Foundation

enum WorkItemHistoryPresentation {
    struct Day: Identifiable {
        let date: Date?
        var events: [WorkItemHistoryEvent]
        var id: Date? { date }
    }

    struct AttemptGroup: Identifiable {
        let key: String?
        let label: String?
        var rows: [WorkHistoryRowPresentation]
        var id: String { (key ?? "unattributed") + "-" + (rows.first?.id ?? "") }
    }

    /// Split a day's newest-first events into consecutive attempt groups.
    /// Unattributed events (no `execution_id`) stay in unlabeled groups.
    static func attemptGroups(
        _ events: [WorkItemHistoryEvent],
        rowsByID: [String: WorkHistoryRowPresentation]
    ) -> [AttemptGroup] {
        var groups: [AttemptGroup] = []
        for event in events {
            guard let row = rowsByID[event.id] else { continue }
            let key = row.event.metadata["execution_id"]?.string
            let label = row.event.metadata["attempt_label"]?.string
            if let last = groups.last, last.key == key {
                groups[groups.count - 1].rows.append(row)
            } else {
                groups.append(AttemptGroup(key: key, label: label, rows: [row]))
            }
        }
        return groups
    }

    /// Display header for an attempt group within a day. An unlabelled group
    /// immediately following a labelled one gets an explicit `"Other activity"`
    /// boundary so its rows do not read as part of the preceding attempt.
    static func groupHeader(at index: Int, in groups: [AttemptGroup]) -> String? {
        guard groups.indices.contains(index) else { return nil }
        if let label = groups[index].label, !label.isEmpty {
            return label
        }
        if index > 0, let previous = groups[index - 1].label, !previous.isEmpty {
            return "Other activity"
        }
        return nil
    }

    /// Reverse the server's stable chronological order, preserving ties.
    /// Unknown dates stay last rather than appearing newer than known events.
    static func days(_ events: [WorkItemHistoryEvent], calendar: Calendar = .current) -> [Day] {
        var days: [Day] = []
        var undated: [WorkItemHistoryEvent] = []
        for event in events.reversed() {
            guard let timestamp = event.occurredAtEpochS else {
                undated.append(event)
                continue
            }
            let date = calendar.startOfDay(for: Date(timeIntervalSince1970: TimeInterval(timestamp)))
            if days.last?.date == date { days[days.count - 1].events.append(event) }
            else { days.append(Day(date: date, events: [event])) }
        }
        if !undated.isEmpty { days.append(Day(date: nil, events: undated)) }
        return days
    }

    static func dayLabel(_ date: Date?, now: Date = Date(), calendar: Calendar = .current) -> String {
        guard let date else { return "Date unknown" }
        return FriendlyDate.dayHeader(date, now: now, calendar: calendar)
    }

    static func time(_ event: WorkItemHistoryEvent, calendar: Calendar = .current) -> String {
        guard let date = event.occurredAtEpochS.flatMap(FriendlyDate.parse(epochSeconds:)) else {
            return "Time not recorded"
        }
        let time = FriendlyDate.timeOnly(date, calendar: calendar)
        return event.timestampIsLowerBound ? "On or after \(time)" : time
    }

    static func timeTooltip(_ event: WorkItemHistoryEvent, calendar: Calendar = .current) -> String? {
        FriendlyDate.absolute(epochSeconds: event.occurredAtEpochS, calendar: calendar)
    }

    static func duration(_ seconds: Int64?) -> String {
        guard let seconds else { return "Duration unknown" }
        return TokenUsageFormatter.unsignedDurationSeconds(UInt64(max(0, seconds)))
    }

    static func state(_ summary: WorkItemHistorySummary) -> String {
        if summary.deleted { return "Archived" }
        switch summary.currentStatus {
        case "todo": return "Not started"
        case "active": return "In progress"
        case "in_review": return "In review"
        case "done": return "Completed"
        case "blocked": return "Waiting"
        default: return summary.currentStatus.replacingOccurrences(of: "_", with: " ").capitalized
        }
    }

    static func sentence(_ event: WorkItemHistoryEvent) -> String {
        var text = event.title
        if ["run_started", "run_finished"].contains(event.kind), let actor = event.actor,
           text.hasPrefix(actor + " ") { text = String(text.dropFirst(actor.count + 1)) }
        if let first = text.first { text = first.uppercased() + text.dropFirst() }
        return text.hasSuffix(".") || text.hasSuffix("?") || text.hasSuffix("!") ? text : text + "."
    }

    static func icon(_ kind: String) -> String {
        switch kind {
        case "work_item_created": "plus.circle.fill"
        case "run_started": "play.circle.fill"
        case "run_finished": "stop.circle.fill"
        case "execution_abandoned": "xmark.circle"
        case "pr_opened", "pr_head_updated": "arrow.triangle.branch"
        case "pr_drafted": "pencil.circle"
        case "pr_published": "paperplane.circle"
        case "pr_returned_to_draft": "arrow.uturn.backward.circle"
        case "ci_result": "checkmark.seal"
        case "review_completed": "text.bubble"
        case "review_guide_generated": "doc.text"
        case "review_guide_viewed": "eye"
        case "review_guide_failed": "doc.badge.ellipsis"
        case "revision_created", "revision_delivered": "arrow.triangle.2.circlepath"
        case "merge_requested": "arrow.triangle.merge"
        case "merge_queued": "text.badge.plus"
        case "merge_note": "info.circle"
        case "merge_deferred", "merge_dequeued": "pause.circle"
        case "merge_ended", "merge_cancelled": "xmark.circle"
        case "pr_merged": "checkmark.circle.fill"
        case "attention_raised": "exclamationmark.bubble"
        case "attention_resolved", "decision_recorded": "checkmark.bubble"
        case "work_item_archived": "archivebox"
        case "work_item_deleted": "trash"
        case "work_item_restored": "arrow.uturn.backward"
        case "park_schedule_changed": "alarm"
        default: "clock"
        }
    }
}
