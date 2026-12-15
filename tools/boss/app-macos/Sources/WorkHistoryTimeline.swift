import SwiftUI

struct WorkHistoryTimeline: View {
    let history: WorkItemHistory
    var initiallyExpandedEventID: String? = nil
    var creationOrigin: (WorkItemHistoryEvent) -> WorkOriginView? = { _ in nil }
    let openLink: (WorkItemHistoryLink, WorkItemHistoryEvent) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 18) {
            summary
            Divider()
            if history.events.isEmpty {
                ContentUnavailableView("No history yet", systemImage: "clock",
                                       description: Text("Recorded events will appear here as work progresses."))
            } else {
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 20) {
                        ForEach(WorkItemHistoryPresentation.days(history.events)) { day in
                            VStack(alignment: .leading, spacing: 0) {
                                Text(WorkItemHistoryPresentation.dayLabel(day.date))
                                    .font(.headline)
                                    .padding(.bottom, 12)
                                ForEach(day.events) { event in
                                    WorkHistoryEventRow(event: event, openLink: openLink,
                                                        origin: creationOrigin(event),
                                                        initiallyExpanded: event.id == initiallyExpandedEventID)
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

private struct WorkHistoryEventRow: View {
    let event: WorkItemHistoryEvent
    let openLink: (WorkItemHistoryLink, WorkItemHistoryEvent) -> Void
    let origin: WorkOriginView?
    @State private var expanded = false

    init(event: WorkItemHistoryEvent, openLink: @escaping (WorkItemHistoryLink, WorkItemHistoryEvent) -> Void,
         origin: WorkOriginView?,
         initiallyExpanded: Bool) {
        self.event = event
        self.openLink = openLink
        self.origin = origin
        _expanded = State(initialValue: initiallyExpanded)
    }

    var body: some View {
        HStack(alignment: .top, spacing: 12) {
            VStack(spacing: 4) {
                Image(systemName: WorkItemHistoryPresentation.icon(event.kind))
                    .font(.system(size: 14, weight: .medium))
                    .foregroundStyle(.tint)
                    .frame(width: 28, height: 28)
                    .background(Color.accentColor.opacity(0.08), in: Circle())
                Rectangle().fill(.quaternary).frame(width: 1)
            }
            VStack(alignment: .leading, spacing: 7) {
                HStack(alignment: .firstTextBaseline, spacing: 12) {
                    if let origin {
                        origin
                    } else {
                        Text(WorkItemHistoryPresentation.sentence(event))
                            .font(.body)
                            .fixedSize(horizontal: false, vertical: true)
                        Spacer(minLength: 0)
                        Text(WorkItemHistoryPresentation.time(event))
                            .font(.callout).foregroundStyle(.secondary).fixedSize()
                            .help(WorkItemHistoryPresentation.timeTooltip(event) ?? "")
                    }
                }
                if event.timestampIsLowerBound {
                    Text("Exact time was not recorded.").font(.caption).foregroundStyle(.secondary)
                }
                if let detail = event.detail, !detail.isEmpty,
                   ["merge_requested", "merge_deferred", "merge_ended", "pr_merged"].contains(event.kind) {
                    Text(detail)
                        .font(.callout).foregroundStyle(.secondary)
                }
                if !supplementalLinks.isEmpty {
                    ViewThatFits(in: .horizontal) {
                        HStack(spacing: 12) { links }
                        VStack(alignment: .leading, spacing: 6) { links }
                    }
                }
                DisclosureGroup("Details", isExpanded: $expanded) {
                    VStack(alignment: .leading, spacing: 5) {
                        if let detail = event.detail { Text(detail) }
                        if let actor = event.actor { LabeledContent("Actor", value: actor) }
                        if let duration = event.durationSecs {
                            LabeledContent("Duration", value: WorkItemHistoryPresentation.duration(duration))
                        }
                        ForEach(event.metadata.keys.sorted(), id: \.self) { key in
                            LabeledContent(key.replacingOccurrences(of: "_", with: " ").capitalized,
                                           value: event.metadata[key]?.text ?? "")
                        }
                        LabeledContent("Event", value: event.id)
                    }
                    .textSelection(.enabled)
                    .padding(8)
                }
                .font(.caption)
                .foregroundStyle(.secondary)
            }
            .padding(.top, 4)
            .padding(.bottom, 16)
        }
        .fixedSize(horizontal: false, vertical: true)
    }

    private var supplementalLinks: [WorkItemHistoryLink] {
        origin?.presentation.supplementalLinks(event.links) ?? event.links
    }

    private var links: some View {
        ForEach(supplementalLinks, id: \.self) { link in
            Button(link.label) { openLink(link, event) }
                .buttonStyle(.link)
                .font(.callout)
        }
    }
}
