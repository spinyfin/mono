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
                        .layoutValue(key: WorkHistoryRowItemRole.self, value: .pullRequest)
                }
                // The empty part of the row still toggles the disclosure.
                Color.clear
                    .frame(height: 28)
                    .contentShape(Rectangle())
                    .onTapGesture { expanded.toggle() }
                    .accessibilityHidden(true)
                    .layoutValue(key: WorkHistoryRowItemRole.self, value: .filler)
                ForEach(row.inlineLinks(ownPR: ownPR, itemName: itemName)) { item in
                    chip(item)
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

    /// A pull request number stays whole like the named link. Any other chip
    /// truncates, then disappears, as the row narrows. An unplaced layout
    /// subview is still drawn, so the chip removes itself when offered no width.
    @ViewBuilder private func chip(_ item: WorkHistoryRowPresentation.Link) -> some View {
        if item.shortLabel != nil {
            linkButton(item, compact: true)
                .fixedSize()
                .layoutValue(key: WorkHistoryRowItemRole.self, value: .fixed)
        } else {
            ViewThatFits(in: .horizontal) {
                linkButton(item, compact: true).fixedSize()
                linkButton(item, compact: true)
                    .frame(idealWidth: WorkHistoryRowLineLayout.minimumLabelWidth,
                           maxWidth: .infinity, alignment: .leading)
                Color.clear.frame(width: 0, height: 0)
            }
            .layoutValue(key: WorkHistoryRowItemRole.self, value: .label)
        }
    }

    /// The disclosure header hugs its title so a named PR link reads as the end
    /// of the sentence.
    private var header: some View {
        let named = row.namedPR
        return FullRowDisclosureHeader(isExpanded: $expanded, fillsWidth: false) {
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
        let label = compact ? item.shortLabel ?? chipLabel(item.link) : item.link.label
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
    case title, pullRequest, filler, fixed, label
}

private struct WorkHistoryRowItemRole: LayoutValueKey {
    static var defaultValue: WorkHistoryRowRole { .fixed }
}

/// The row's single line: title and named PR link, then empty space, then
/// labels and time at the trailing edge. Labels give way before the title is cut.
private struct WorkHistoryRowLineLayout: Layout {
    static let minimumLabelWidth: CGFloat = 28
    private static let spacing: CGFloat = 8
    /// The PR link continues the title's sentence.
    private static let pullRequestSpacing: CGFloat = 4

    private static func spacing(before role: WorkHistoryRowRole) -> CGFloat {
        role == .pullRequest ? pullRequestSpacing : spacing
    }

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        let ideals = subviews.map { $0.sizeThatFits(.unspecified) }
        let height = ideals.map(\.height).max() ?? 0
        if let width = proposal.width { return CGSize(width: width, height: height) }
        var natural: CGFloat = 0
        for (index, subview) in subviews.enumerated() {
            let role = subview[WorkHistoryRowItemRole.self]
            guard role != .filler else { continue }
            natural += ideals[index].width + (index == 0 ? 0 : Self.spacing(before: role))
        }
        return CGSize(width: natural, height: height)
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        let ideals = subviews.map { $0.sizeThatFits(.unspecified) }
        let roles = subviews.map { $0[WorkHistoryRowItemRole.self] }
        let widths = allocate(width: bounds.width, roles: roles, ideals: ideals.map(\.width))
        var x = bounds.minX
        for (index, subview) in subviews.enumerated() {
            let width = widths[index]
            // The filler is the gap itself, so it adds no spacing of its own.
            if roles[index] != .filler, width != nil, index > 0 { x += Self.spacing(before: roles[index]) }
            subview.place(
                at: CGPoint(x: x, y: bounds.midY),
                anchor: .leading,
                proposal: ProposedViewSize(width: width ?? 0, height: ideals[index].height))
            x += width ?? 0
        }
    }

    /// A width per subview; nil drops a label.
    private func allocate(width: CGFloat, roles: [WorkHistoryRowRole], ideals: [CGFloat]) -> [CGFloat?] {
        var result = [CGFloat?](repeating: nil, count: ideals.count)
        var titleIndex: Int?
        var fillerIndex: Int?
        var reserved: CGFloat = 0
        for (index, role) in roles.enumerated() {
            switch role {
            case .title: titleIndex = index
            case .filler: fillerIndex = index
            case .pullRequest, .fixed:
                result[index] = ideals[index]
                reserved += ideals[index] + Self.spacing(before: role)
            case .label: break
            }
        }
        var remaining = width - reserved
        if let titleIndex {
            let title = min(ideals[titleIndex], max(0, remaining))
            result[titleIndex] = title
            remaining -= title
        }
        for index in roles.indices where roles[index] == .label {
            let available = remaining - Self.spacing
            guard available >= min(ideals[index], Self.minimumLabelWidth) else { break }
            let label = min(ideals[index], available)
            result[index] = label
            remaining = available - label
        }
        if let fillerIndex { result[fillerIndex] = max(0, remaining) }
        return result
    }
}
