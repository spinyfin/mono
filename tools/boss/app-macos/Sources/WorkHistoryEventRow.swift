import SwiftUI

struct WorkHistoryEventRow: View {
    let row: WorkHistoryRowPresentation
    let ownPR: String?
    let openLink: (WorkItemHistoryLink, WorkItemHistoryEvent) -> Void
    let origin: WorkOriginView?
    @State private var expanded: Bool

    init(row: WorkHistoryRowPresentation, ownPR: String?,
         openLink: @escaping (WorkItemHistoryLink, WorkItemHistoryEvent) -> Void,
         origin: WorkOriginView?, initiallyExpanded: Bool) {
        self.row = row
        self.ownPR = ownPR
        self.openLink = openLink
        self.origin = origin
        _expanded = State(initialValue: initiallyExpanded)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 8) {
                FullRowDisclosureHeader(isExpanded: $expanded) {
                    Image(systemName: WorkItemHistoryPresentation.icon(row.event.kind))
                        .foregroundStyle(.tint)
                        .frame(width: 18)
                    Text(row.title)
                        .lineLimit(1)
                        .help(row.title)
                }
                .accessibilityIdentifier("history-disclosure-" + row.id)
                ForEach(row.inlineLinks(ownPR: ownPR)) { item in
                    linkButton(item, compact: true)
                }
                Text(WorkItemHistoryPresentation.time(row.event))
                    .font(.caption).foregroundStyle(.secondary)
                    .monospacedDigit().fixedSize()
                    .help(WorkItemHistoryPresentation.timeTooltip(row.event) ?? "")
            }
            .frame(minHeight: 28)
            if expanded {
                details
                    .padding(.leading, 40)
                    .padding(.bottom, 8)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    private var details: some View {
        VStack(alignment: .leading, spacing: 8) {
            if let origin { origin }
            Grid(alignment: .topLeading, horizontalSpacing: 16, verticalSpacing: 5) {
                ForEach(row.records) { event in
                    field(event.kind == "run_started" ? "Started" : "Time",
                          FriendlyDate.format(epochSeconds: event.occurredAtEpochS, includeTodayLabel: true) ?? "Not recorded")
                        .help(WorkItemHistoryPresentation.timeTooltip(event) ?? "")
                    field("Title", event.title)
                    if event.timestampIsLowerBound { field("Time accuracy", "Exact time was not recorded; this is a lower bound.") }
                    if let detail = event.detail { field("Details", detail) }
                    if let actor = event.actor { field("Actor", actor) }
                    if let outcome = event.outcome { field("Outcome", outcome) }
                    if let duration = event.durationSecs {
                        field("Duration", WorkItemHistoryPresentation.duration(duration))
                    }
                    ForEach(Array(Self.metadataFields(for: event).enumerated()), id: \.offset) { _, item in
                        field(item.label, item.value)
                    }
                    field("Event", event.id)
                }
            }
            .textSelection(.enabled)
            ForEach(row.links) { item in linkButton(item, compact: false) }
        }
        .font(.caption)
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    static func metadataFields(
        for event: WorkItemHistoryEvent,
        calendar: Calendar = .current
    ) -> [(label: String, value: String)] {
        let hasLastActivityEpoch: Int64? = {
            if case .number(let raw) = event.metadata["last_activity_epoch_s"] {
                return Int64(raw)
            }
            return nil
        }()
        let lastActivityFallback: Int64? = {
            guard hasLastActivityEpoch == nil,
                  case .string(let rfc) = event.metadata["last_activity_rfc3339"],
                  let date = ISO8601DateFormatter().date(from: rfc) else { return nil }
            return Int64(date.timeIntervalSince1970)
        }()
        let lastActivityEpoch = hasLastActivityEpoch ?? lastActivityFallback
        let suppressRawLastActivity = lastActivityEpoch != nil

        var fields: [(label: String, value: String)] = []
        if let epoch = lastActivityEpoch,
           let formatted = FriendlyDate.format(epochSeconds: epoch, calendar: calendar, includeTodayLabel: true) {
            fields.append((label: "Last activity", value: formatted))
        }
        for key in event.metadata.keys.sorted() {
            if suppressRawLastActivity && (key == "last_activity_epoch_s" || key == "last_activity_rfc3339") {
                continue
            }
            fields.append((
                label: key.replacingOccurrences(of: "_", with: " ").capitalized,
                value: event.metadata[key]?.text ?? ""
            ))
        }
        return fields
    }

    private func field(_ key: String, _ value: String) -> some View {
        GridRow(alignment: .top) {
            Text(key).foregroundStyle(.secondary)
                .fixedSize().gridColumnAlignment(.leading)
            // Identifiers and SHAs remain intact; exceptionally long tokens can
            // be scrolled and copied instead of being split through the middle.
            if !value.contains(where: \.isWhitespace) {
                ScrollView(.horizontal) {
                    EngineText(value).fixedSize(horizontal: true, vertical: false)
                }
                .gridCellUnsizedAxes(.horizontal)
            } else {
                EngineText(value).fixedSize(horizontal: false, vertical: true)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
        }
    }

    private func linkButton(_ item: WorkHistoryRowPresentation.Link, compact: Bool) -> some View {
        let label = compact ? chipLabel(item.link) : item.link.label
        return Button { openLink(item.link, item.event) } label: {
            Text(label).font(.caption).lineLimit(1)
                .padding(.horizontal, compact ? 6 : 0)
                .padding(.vertical, compact ? 2 : 0)
                .background(Color.accentColor.opacity(compact ? 0.08 : 0), in: Capsule())
        }
        .buttonStyle(.link)
        .accessibilityIdentifier("history-link-" + item.link.kind + "-" + item.link.target)
        .help(item.link.label + "\n" + item.link.target)
    }

    private func chipLabel(_ link: WorkItemHistoryLink) -> String {
        switch link.kind {
        case "transcript": "Transcript"
        case "review_guide": "Review guide"
        default: link.label
        }
    }
}
