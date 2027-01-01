import SwiftUI

struct WorkHistoryEventRow: View {
    let row: WorkHistoryRowPresentation
    let ownPR: String?
    let openLink: (WorkItemHistoryLink, WorkItemHistoryEvent) -> Void
    let origin: WorkOriginView?
    let actors: [ActivityActor]
    let openRun: ((ActivityActor.Run) -> Void)?
    @State private var expanded: Bool

    init(row: WorkHistoryRowPresentation, ownPR: String?,
         openLink: @escaping (WorkItemHistoryLink, WorkItemHistoryEvent) -> Void,
         origin: WorkOriginView?, initiallyExpanded: Bool, actors: [ActivityActor] = [],
         openRun: ((ActivityActor.Run) -> Void)? = nil) {
        self.row = row
        self.ownPR = ownPR
        self.openLink = openLink
        self.origin = origin
        self.actors = actors
        self.openRun = openRun
        _expanded = State(initialValue: initiallyExpanded)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 8) {
                header
                ForEach(row.inlineLinks(ownPR: ownPR)) { item in
                    linkButton(item, compact: true)
                }
                ActivityActorPortraits(actors: actors, openRun: openRun)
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

    /// A named pull request sits outside the disclosure button, as its own
    /// link; the empty rest of the row still toggles.
    @ViewBuilder private var header: some View {
        let named = row.namedPR
        HStack(spacing: 4) {
            FullRowDisclosureHeader(isExpanded: $expanded, fillsWidth: named == nil) {
                Image(systemName: WorkItemHistoryPresentation.icon(row.event.kind))
                    .foregroundStyle(.tint)
                    .frame(width: 18)
                Text(named?.prefix ?? row.title)
                    .lineLimit(1)
                    .help(row.title)
            }
            .accessibilityIdentifier("history-disclosure-" + row.id)
            if let named {
                Button(named.label) { openLink(named.link.link, named.link.event) }
                    .buttonStyle(.link)
                    .fixedSize()
                    .accessibilityIdentifier("history-link-pull_request-" + named.link.link.target)
                    .help(named.link.link.label + "\n" + named.link.link.target)
                Color.clear
                    .frame(maxWidth: .infinity, minHeight: 28, maxHeight: 28)
                    .contentShape(Rectangle())
                    .onTapGesture { expanded.toggle() }
                    .accessibilityHidden(true)
            }
        }
    }

    private var details: some View {
        VStack(alignment: .leading, spacing: 8) {
            if let origin { origin }
            Grid(alignment: .topLeading, horizontalSpacing: 16, verticalSpacing: 5) {
                if !actors.isEmpty {
                    field("Agents", actors.map(ActivityActorPortraits.describe).joined(separator: "\n"))
                }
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
                            .help(item.help ?? "")
                    }
                    field("Event", event.id)
                    ForEach(Array(Self.mergeRecords(for: event).enumerated()), id: \.offset) { index, record in
                        Divider().gridCellUnsizedAxes(.horizontal)
                        field("Record \(index + 1)", record.summary)
                        ForEach(Array(record.fields.enumerated()), id: \.offset) { _, item in
                            field(item.label, item.value)
                                .help(item.help ?? "")
                        }
                    }
                }
            }
            .textSelection(.enabled)
            ForEach(row.links) { item in linkButton(item, compact: false) }
        }
        .font(.caption)
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    /// The merge ledger rows folded into `event`, in recorded order.
    static func mergeRecords(
        for event: WorkItemHistoryEvent,
        calendar: Calendar = .current
    ) -> [(summary: String, fields: [(label: String, value: String, help: String?)])] {
        guard case let .array(records)? = event.metadata[mergeRecordsKey] else { return [] }
        return records.compactMap { value in
            guard case let .object(record) = value else { return nil }
            var fields: [(label: String, value: String, help: String?)] = []
            if let time = record["time"]?.int64.flatMap({ FriendlyDate.parse(epochSeconds: $0) }) {
                fields.append(("Time", FriendlyDate.format(time, calendar: calendar, includeTodayLabel: true),
                               FriendlyDate.absolute(time, calendar: calendar)))
            }
            for (label, key) in [
                ("Actor", "actor"), ("Reason", "reason"), ("Details", "detail"), ("Basis", "basis"),
                ("Audit id", "audit_id"), ("Intent id", "intent_id"), ("Head SHA", "head_sha"),
                ("Surface", "surface"), ("Origin", "origin"), ("Decision id", "decision_id"),
                ("Policy digest", "policy_digest"),
            ] {
                if let text = record[key]?.text, !text.isEmpty { fields.append((label, text, nil)) }
            }
            let name = record["event"]?.text ?? "unknown"
            return (name.replacingOccurrences(of: "_", with: " ").capitalized, fields)
        }
    }

    private static let mergeRecordsKey = "merge_records"

    static func metadataFields(
        for event: WorkItemHistoryEvent,
        calendar: Calendar = .current
    ) -> [(label: String, value: String, help: String?)] {
        let lastActivity = event.metadata["last_activity_epoch_s"]?.int64
            .flatMap { FriendlyDate.parse(epochSeconds: $0) }
            ?? event.metadata["last_activity_rfc3339"]?.string.flatMap { FriendlyDate.parse($0) }

        var fields: [(label: String, value: String, help: String?)] = []
        if let lastActivity {
            fields.append((
                label: "Last activity",
                value: FriendlyDate.format(lastActivity, calendar: calendar, includeTodayLabel: true),
                help: FriendlyDate.absolute(lastActivity, calendar: calendar)
            ))
        }
        for key in event.metadata.keys.sorted() where key != "folds_into_finish" && key != mergeRecordsKey {
            if lastActivity != nil && (key == "last_activity_epoch_s" || key == "last_activity_rfc3339") {
                continue
            }
            fields.append((
                label: key.replacingOccurrences(of: "_", with: " ").capitalized,
                value: event.metadata[key]?.text ?? "",
                help: nil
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
