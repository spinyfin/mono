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

    func inlineLinks(ownPR: String?) -> [Link] {
        links.filter { $0.link.kind != "pull_request" || $0.link.target != ownPR }
    }

    var title: String {
        let sentence = WorkItemHistoryPresentation.sentence(event)
        if event.kind == "run_started", let range = sentence.range(of: " run started") {
            return String(sentence[..<range.lowerBound]) + " run running"
        }
        guard event.kind == "run_finished",
              let range = sentence.range(of: " run finished"),
              let outcome = event.outcome else { return sentence }
        let status = ["delivered", "completed", "succeeded"].contains(outcome)
            ? "completed" : outcome.replacingOccurrences(of: "_", with: " ")
        let duration = event.durationSecs.map { ", " + WorkItemHistoryPresentation.duration($0) } ?? ""
        return String(sentence[..<range.lowerBound]) + " run " + status + duration
    }

    /// Run IDs, not execution IDs, distinguish retries. Ambiguous or missing IDs
    /// stay separate rather than folding unrelated evidence together.
    static func rows(_ events: [WorkItemHistoryEvent]) -> [Self] {
        func key(_ event: WorkItemHistoryEvent) -> [String]? {
            guard case .string(let runID) = event.metadata["run_id"], !runID.isEmpty else { return nil }
            return [event.workItemId, runID]
        }
        let starts = Dictionary(grouping: events.filter { $0.kind == "run_started" && key($0) != nil }) { key($0)! }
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
