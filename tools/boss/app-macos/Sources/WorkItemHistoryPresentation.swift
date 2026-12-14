import Foundation

enum WorkItemHistoryPresentation {
    struct Day: Identifiable {
        let date: Date?
        var events: [WorkItemHistoryEvent]
        var id: Date? { date }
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
        if calendar.isDate(date, inSameDayAs: now) { return "Today" }
        if let yesterday = calendar.date(byAdding: .day, value: -1, to: now),
           calendar.isDate(date, inSameDayAs: yesterday) { return "Yesterday" }
        let formatter = DateFormatter()
        formatter.calendar = calendar
        formatter.timeZone = calendar.timeZone
        formatter.dateStyle = .long
        return formatter.string(from: date)
    }

    static func time(_ event: WorkItemHistoryEvent) -> String {
        guard let timestamp = event.occurredAtEpochS else { return "Time not recorded" }
        let date = Date(timeIntervalSince1970: TimeInterval(timestamp))
        let time = date.formatted(date: .omitted, time: .shortened)
        return event.timestampIsLowerBound ? "On or after \(time)" : time
    }

    static func duration(_ seconds: Int64?) -> String {
        guard let seconds else { return "Duration unknown" }
        let formatter = DateComponentsFormatter()
        formatter.allowedUnits = seconds >= 86_400 ? [.day, .hour] : seconds >= 3600 ? [.hour, .minute] : [.minute, .second]
        formatter.unitsStyle = .abbreviated
        formatter.maximumUnitCount = 2
        return formatter.string(from: TimeInterval(max(0, seconds))) ?? "0 sec"
    }

    static func state(_ summary: WorkItemHistorySummary) -> String {
        if summary.deleted { return "Archived" }
        switch summary.currentStatus {
        case "todo": return "Not started"
        case "active": return "In progress"
        case "in_review": return "In review"
        case "done": return "Completed"
        case "blocked": return "Waiting"
        default: return readable(summary.currentStatus).capitalized
        }
    }

    /// Older producers can embed storage codes in otherwise readable text.
    /// Keep the original in disclosure details and omit opaque identifiers here.
    static func readable(_ text: String) -> String {
        text.replacingOccurrences(of: #"\b(?:exec|run|task|prgv|prgc|prgs|att|oq|auto)_[A-Za-z0-9_]+\b"#,
                                  with: "record", options: .regularExpression)
            .replacingOccurrences(of: #"\b[TP]\d{2,}\b"#, with: "work item", options: .regularExpression)
            .replacingOccurrences(of: "_", with: " ")
    }

    static func sentence(_ event: WorkItemHistoryEvent) -> String {
        var text = event.title
        if ["run_started", "run_finished"].contains(event.kind), let actor = event.actor,
           text.hasPrefix(actor + " ") { text = String(text.dropFirst(actor.count + 1)) }
        text = readable(text)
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
        case "ci_result": "checkmark.seal"
        case "review_completed": "text.bubble"
        case "review_guide_generated": "doc.text"
        case "review_guide_viewed": "eye"
        case "review_guide_failed": "doc.badge.ellipsis"
        case "revision_created", "revision_delivered": "arrow.triangle.2.circlepath"
        case "merge_requested": "arrow.triangle.merge"
        case "merge_deferred": "pause.circle"
        case "merge_ended": "xmark.circle"
        case "pr_merged": "checkmark.circle.fill"
        case "attention_raised": "exclamationmark.bubble"
        case "attention_resolved", "decision_recorded": "checkmark.bubble"
        case "work_item_archived": "archivebox"
        case "work_item_restored": "arrow.uturn.backward"
        default: "clock"
        }
    }
}
