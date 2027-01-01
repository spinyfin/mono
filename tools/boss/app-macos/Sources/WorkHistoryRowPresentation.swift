import Foundation

/// A display row retains its original records so folding never loses evidence.
struct WorkHistoryRowPresentation: Identifiable {
    let event: WorkItemHistoryEvent
    var started: WorkItemHistoryEvent?
    var id: String { event.id }
    var records: [WorkItemHistoryEvent] { [started, event].compactMap { $0 } }

    struct Link: Identifiable {
        let link: WorkItemHistoryLink
        let event: WorkItemHistoryEvent
        /// Set when the link's own label only repeats the item name, so its
        /// inline chip shows the pull request number instead.
        var shortLabel: String?
        var id: WorkItemHistoryLink { link }
    }

    var links: [Link] {
        var seen = Set<WorkItemHistoryLink>()
        return ([event] + [started].compactMap { $0 }).flatMap { record in
            record.links.compactMap { link in
                seen.insert(link).inserted ? Link(link: link, event: record) : nil
            }
        }
    }

    /// A link whose label only repeats `itemName`, such as the task's own name
    /// already shown under an Activity row, adds nothing as text. A pull
    /// request link keeps its chip, labelled by number, so the collapsed row
    /// can still open it. A link to another work item (a revision the event
    /// happened on) still adds that provenance even when the names match.
    func inlineLinks(ownPR: String?, itemName: String? = nil) -> [Link] {
        let named = namedPR?.link.link
        return links.compactMap { item in
            let link = item.link
            if link == named { return nil }
            if link.kind == "pull_request" && link.target == ownPR { return nil }
            guard let itemName, link.label == itemName else { return item }
            switch link.kind {
            case "pull_request":
                if link.target == named?.target { return nil }
                var short = item
                short.shortLabel = Self.pullRequestLabel(link.target)
                return short
            case "work_item":
                return link.target != event.workItemId ? item : nil
            default:
                return nil
            }
        }
    }

    /// "PR #12" for a pull request URL.
    private static func pullRequestLabel(_ target: String) -> String? {
        let parts = target.components(separatedBy: "/pull/")
        guard parts.count == 2 else { return nil }
        let number = parts[1].prefix(while: \.isNumber)
        return number.isEmpty ? nil : "PR #" + number
    }

    var title: String { title(calendar: .current) }

    /// A title that ends by naming a pull request the row links to, split so
    /// the name itself can be the link: "Pull request merged: " + "PR #12".
    var namedPR: (prefix: String, label: String, link: Link)? {
        let sentence = title.hasSuffix(".") ? String(title.dropLast()) : title
        for item in links where item.link.kind == "pull_request" {
            guard let label = Self.pullRequestLabel(item.link.target) else { continue }
            if sentence.hasSuffix(" " + label) {
                return (String(sentence.dropLast(label.count + 1)), label, item)
            }
        }
        return nil
    }

    func title(calendar: Calendar) -> String {
        let sentence = WorkItemHistoryPresentation.sentence(event)
        if event.kind == "run_started", Self.foldsIntoFinish(event), let range = sentence.range(of: " run started") {
            return String(sentence[..<range.lowerBound]) + " run running"
        }
        guard event.kind == "run_finished",
              let range = sentence.range(of: " run finished") else { return sentence }
        let status: String
        if let cause = event.metadata["outcome_cause"]?.string, !cause.isEmpty {
            status = cause
        } else if let outcome = event.outcome {
            status = ["delivered", "completed", "succeeded"].contains(outcome)
                ? "completed" : outcome.replacingOccurrences(of: "_", with: " ")
        } else {
            return sentence
        }
        let duration = event.durationSecs.map { ", " + WorkItemHistoryPresentation.duration($0) } ?? ""
        var text = String(sentence[..<range.lowerBound]) + " run " + status + duration
        if let activity = lastActivitySuffix(calendar: calendar) {
            text += activity
        }
        return text
    }

    /// Local last-activity vs end when the engine recorded a material lag.
    func lastActivitySuffix(calendar: Calendar) -> String? {
        guard let lastEpoch = event.metadata["last_activity_epoch_s"]?.int64,
              let endEpoch = event.occurredAtEpochS,
              endEpoch - lastEpoch >= 60,
              let lastDate = FriendlyDate.parse(epochSeconds: lastEpoch),
              let endDate = FriendlyDate.parse(epochSeconds: endEpoch) else { return nil }
        let lastTime = FriendlyDate.timeOnly(lastDate, calendar: calendar)
        let last = calendar.isDate(lastDate, inSameDayAs: endDate)
            ? lastTime
            : "\(FriendlyDate.dateOnly(lastDate, now: endDate, calendar: calendar)), \(lastTime)"
        let ended = FriendlyDate.timeOnly(endDate, calendar: calendar)
        let orphaned = event.outcome == "orphaned"
            || (event.metadata["outcome_cause"]?.string?.contains("orphaned") ?? false)
        let verb = orphaned ? "reaped" : "ended"
        return "; last activity \(last), \(verb) \(ended)"
    }

    /// The engine decides which starts are shown inside their finish entry.
    private static func foldsIntoFinish(_ event: WorkItemHistoryEvent) -> Bool {
        event.metadata["folds_into_finish"] == .bool(true)
    }

    /// Run IDs, not execution IDs, distinguish retries. Ambiguous or missing IDs
    /// stay separate rather than folding unrelated evidence together.
    static func rows(_ events: [WorkItemHistoryEvent]) -> [Self] {
        func key(_ event: WorkItemHistoryEvent) -> [String]? {
            guard case .string(let runID) = event.metadata["run_id"], !runID.isEmpty else { return nil }
            return [event.workItemId, runID]
        }
        let starts = Dictionary(grouping: events.filter { $0.kind == "run_started" && foldsIntoFinish($0) && key($0) != nil }) { key($0)! }
        let finishes = Dictionary(grouping: events.filter { $0.kind == "run_finished" && key($0) != nil }) { key($0)! }
        var paired: [String: WorkItemHistoryEvent] = [:]
        var folded = Set<String>()
        for (key, records) in starts where records.count == 1 {
            guard let ends = finishes[key], ends.count == 1 else { continue }
            paired[ends[0].id] = records[0]
            folded.insert(records[0].id)
        }
        return events.filter { !folded.contains($0.id) }.map { Self(event: $0, started: paired[$0.id]) }
    }
}
