import SwiftUI

struct WorkHistoryEventRow: View {
    let row: WorkHistoryRowPresentation
    let ownPR: String?
    let openLink: (WorkItemHistoryLink, WorkItemHistoryEvent) -> Void
    let origin: WorkOriginView?
    let actors: [ActivityActor]
    let openRun: ((ActivityActor.Run) -> Void)?
    /// The item name shown on a line below this row; a link repeating it is
    /// omitted from the inline chips.
    let itemName: String?
    @State private var expanded: Bool

    init(row: WorkHistoryRowPresentation, ownPR: String?,
         openLink: @escaping (WorkItemHistoryLink, WorkItemHistoryEvent) -> Void,
         origin: WorkOriginView?, initiallyExpanded: Bool, itemName: String? = nil,
         actors: [ActivityActor] = [], openRun: ((ActivityActor.Run) -> Void)? = nil) {
        self.row = row
        self.ownPR = ownPR
        self.openLink = openLink
        self.origin = origin
        self.actors = actors
        self.openRun = openRun
        self.itemName = itemName
        _expanded = State(initialValue: initiallyExpanded)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            WorkHistoryRowLineLayout {
                header
                    .layoutValue(key: WorkHistoryRowItemRole.self, value: .title)
                if let named = row.namedPR {
                    Button(named.label) { openLink(named.link.link, named.link.event) }
                        .buttonStyle(.link)
                        .fixedSize()
                        .accessibilityIdentifier("history-link-pull_request-" + named.link.link.target)
                        .help(named.link.link.label + "\n" + named.link.link.target)
                        .layoutValue(key: WorkHistoryRowItemRole.self, value: .fixed)
                }
                ForEach(row.inlineLinks(ownPR: ownPR, itemName: itemName)) { item in
                    linkButton(item, compact: true)
                        .layoutValue(key: WorkHistoryRowItemRole.self, value: .label)
                }
                ActivityActorPortraits(actors: actors, openRun: openRun)
                Text(WorkItemHistoryPresentation.time(row.event))
                    .font(.caption).foregroundStyle(.secondary)
                    .monospacedDigit().fixedSize()
                    .accessibilityIdentifier("history-time-" + row.id)
                    .help(WorkItemHistoryPresentation.timeTooltip(row.event) ?? "")
                    .layoutValue(key: WorkHistoryRowItemRole.self, value: .fixed)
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

    /// The disclosure header takes the row's free width so the title is cut
    /// only after the time, PR link and labels have taken what they need.
    private var header: some View {
        let named = row.namedPR
        return FullRowDisclosureHeader(isExpanded: $expanded) {
            Image(systemName: WorkItemHistoryPresentation.icon(row.event.kind))
                .foregroundStyle(.tint)
                .frame(width: 18)
            Text(named?.prefix ?? row.title)
                .lineLimit(1)
                .help(row.title)
        }
        .accessibilityIdentifier("history-disclosure-" + row.id)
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


private enum WorkHistoryRowRole {
    case title, fixed, label
}

private struct WorkHistoryRowItemRole: LayoutValueKey {
    static var defaultValue: WorkHistoryRowRole { .fixed }
}

/// The row's single line: the title takes the width left after the time and PR
/// number, labels give way before the title is cut, and any spare width grows
/// the title region so the trailing controls stay at the right edge.
private struct WorkHistoryRowLineLayout: Layout {
    static let spacing: CGFloat = 8
    private static let minimumLabelWidth: CGFloat = 28

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        let ideals = subviews.map { $0.sizeThatFits(.unspecified) }
        let height = ideals.map(\.height).max() ?? 0
        guard let width = proposal.width else {
            let natural = ideals.map(\.width).reduce(0, +)
                + Self.spacing * CGFloat(max(0, subviews.count - 1))
            return CGSize(width: natural, height: height)
        }
        return CGSize(width: width, height: height)
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        let ideals = subviews.map { $0.sizeThatFits(.unspecified) }
        let widths = allocate(
            width: bounds.width,
            roles: subviews.map { $0[WorkHistoryRowItemRole.self] },
            ideals: ideals.map(\.width))
        var x = bounds.minX
        var placed = false
        for (index, subview) in subviews.enumerated() {
            guard let width = widths[index] else { continue }
            if placed { x += Self.spacing }
            subview.place(
                at: CGPoint(x: x, y: bounds.midY),
                anchor: .leading,
                proposal: ProposedViewSize(width: width, height: ideals[index].height))
            x += width
            placed = true
        }
    }

    private func allocate(width: CGFloat, roles: [WorkHistoryRowRole], ideals: [CGFloat]) -> [CGFloat?] {
        let titleIndex = roles.firstIndex(of: .title)
        let titleIdeal = titleIndex.map { ideals[$0] } ?? 0
        let fixedIndices = roles.indices.filter { roles[$0] == .fixed }
        let fixedWidth = fixedIndices.reduce(CGFloat(0)) { $0 + ideals[$1] }
        let fixedCount = fixedIndices.count + (titleIndex == nil ? 0 : 1)
        let baseSpacing = Self.spacing * CGFloat(max(0, fixedCount - 1))
        let baseWidth = fixedWidth + titleIdeal + baseSpacing

        var result = [CGFloat?](repeating: nil, count: ideals.count)
        for index in fixedIndices { result[index] = ideals[index] }

        if width <= baseWidth {
            if let titleIndex { result[titleIndex] = max(0, width - fixedWidth - baseSpacing) }
            return result
        }

        if let titleIndex { result[titleIndex] = titleIdeal }
        var remaining = width - baseWidth
        for index in roles.indices where roles[index] == .label {
            let available = remaining - Self.spacing
            guard available > 0 else { break }
            if available >= ideals[index] {
                result[index] = ideals[index]
                remaining = available - ideals[index]
            } else if available >= Self.minimumLabelWidth {
                result[index] = available
                remaining = 0
                break
            } else {
                break
            }
        }
        if let titleIndex {
            result[titleIndex] = (result[titleIndex] ?? 0) + remaining
        }
        return result
    }
}
