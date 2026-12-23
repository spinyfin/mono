import SwiftUI

struct WorkHistoryTimeline: View {
    let history: WorkItemHistory
    var initiallyExpandedEventID: String? = nil
    var creationOrigin: (WorkItemHistoryEvent) -> WorkOriginView? = { _ in nil }
    let openLink: (WorkItemHistoryLink, WorkItemHistoryEvent) -> Void

    var body: some View {
        let rows = WorkHistoryRowPresentation.rows(history.events)
        let byID = Dictionary(uniqueKeysWithValues: rows.map { ($0.id, $0) })
        VStack(alignment: .leading, spacing: 18) {
            summary
            Divider()
            if history.events.isEmpty {
                ContentUnavailableView("No history yet", systemImage: "clock",
                                       description: Text("Recorded events will appear here as work progresses."))
            } else {
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 20) {
                        ForEach(WorkItemHistoryPresentation.days(rows.map(\.event))) { day in
                            VStack(alignment: .leading, spacing: 0) {
                                Text(WorkItemHistoryPresentation.dayLabel(day.date))
                                    .font(.headline)
                                    .padding(.bottom, 6)
                                let groups = WorkItemHistoryPresentation.attemptGroups(day.events, rowsByID: byID)
                                ForEach(Array(groups.enumerated()), id: \.element.id) { index, group in
                                    let header = WorkItemHistoryPresentation.groupHeader(at: index, in: groups)
                                    let previousHadHeader = index > 0
                                        && WorkItemHistoryPresentation.groupHeader(at: index - 1, in: groups) != nil
                                    VStack(alignment: .leading, spacing: 0) {
                                        if let header {
                                            Text(header)
                                                .font(.subheadline.weight(.semibold))
                                                .foregroundStyle(.secondary)
                                                .padding(.bottom, 2)
                                        }
                                        ForEach(group.rows) { row in
                                            WorkHistoryEventRow(row: row, ownPR: history.prUrl, openLink: openLink,
                                                                origin: creationOrigin(row.event),
                                                                initiallyExpanded: row.records.contains { $0.id == initiallyExpandedEventID })
                                        }
                                    }
                                    .padding(.top, index == 0 ? 0 : (header != nil || previousHadHeader ? 10 : 0))
                                }
                            }
                        }
                    }
                    .padding(.trailing, 8)
                }
            }
        }
        .accessibilityIdentifier("work-history-timeline")
    }

    private var summary: some View {
        let summary = history.summary
        let figures = TokenUsageFormatter.workItemCostSummary(summary.cost, estimateUsd: true)
        return VStack(alignment: .leading, spacing: 10) {
            HStack {
                Text(WorkItemHistoryPresentation.state(summary)).font(.title3.weight(.semibold))
                Spacer()
                Text("Newest first").font(.caption).foregroundStyle(.secondary)
            }
            ViewThatFits(in: .horizontal) {
                HStack(spacing: 20) { metrics(summary, figures: figures) }
                VStack(alignment: .leading, spacing: 8) { metrics(summary, figures: figures) }
            }
        }
    }

    @ViewBuilder private func metrics(
        _ summary: WorkItemHistorySummary,
        figures: TokenUsageFormatter.WorkItemCostSummary
    ) -> some View {
        Label(summary.elapsedSecs.map { WorkItemHistoryPresentation.duration($0) + " elapsed" } ?? "Duration unknown",
              systemImage: "clock")
        Label("\(summary.runCount) \(summary.runCount == 1 ? "run" : "runs")", systemImage: "play.circle")
        Label(figures.usd?.display ?? "Cost unavailable", systemImage: "dollarsign.circle")
        .help((["Total tokens: \(figures.total.display)"] + figures.classes.map { "\($0.title): \($0.figure.display)" }
               + figures.notes + [figures.usdNote].compactMap { $0 }).joined(separator: "\n"))
    }
}
