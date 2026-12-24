import SwiftUI

struct NavigatorRowPresentation {
    let row: NavigatorRow
    let project: String?
    let width: CGFloat

    var isWorkerActive = false
    /// Red (`needsHumanAttention`) status icons derived from `WorkCardStatus.build`.
    var attentionStatuses: [WorkCardStatus] = []

    /// Suppress the legacy trailing health glyph when an interactive red status
    /// icon already surfaces that exact failure on the row.
    var showsHealthIcon: Bool {
        guard let health else { return false }
        let attentionKinds = Set(attentionStatuses.map(\.id))
        switch health.label {
        case "Merge conflict", "Review changes requested":
            return !attentionKinds.contains(.merge)
        case "CI failed":
            return !attentionKinds.contains(.ci)
        default:
            return true
        }
    }

    /// Live workers use the execution id as their run key. The projection's
    /// runId identifies a work_runs spawn attempt, not a live worker.
    static func isWorkerActive(row: NavigatorRow, liveStates: [String: WorkerLiveState]) -> Bool {
        row.projection.activities.contains { activity in
            liveStates[activity.executionId]?.activity == .working
        }
    }

    /// Minimum list width to show project name and revision count; fits the
    /// default 280pt sidebar while hiding them near the 220pt minimum width.
    static let secondaryIndicatorMinWidth: CGFloat = 260

    var showsSecondaryIndicators: Bool { width >= Self.secondaryIndicatorMinWidth }
    var health: NavigatorRowHealth? {
        if row.task.prMergeableState == "conflicting" {
            return NavigatorRowHealth(label: "Merge conflict", symbol: "arrow.triangle.branch", tint: .warning)
        }
        if row.task.ciRequiredState == "fail" {
            return NavigatorRowHealth(label: "CI failed", symbol: "xmark.circle", tint: .failure)
        }
        if row.task.reviewRequiredState == "changes_requested" {
            return NavigatorRowHealth(label: "Review changes requested", symbol: "text.bubble")
        }
        if row.task.ciRequiredState == "in_progress" {
            return NavigatorRowHealth(label: "CI pending", symbol: "clock")
        }
        if row.task.reviewRequiredState == "approved" {
            if row.section == .ready { return nil }
            return NavigatorRowHealth(label: "Review approved", symbol: "checkmark.circle")
        }
        if row.task.ciRequiredState == "success" {
            if row.section == .ready { return nil }
            return NavigatorRowHealth(label: "CI passed", symbol: "checkmark.circle")
        }
        return nil
    }
    var healthFacts: [String] {
        var facts: [String] = []
        if row.task.prMergeableState == "conflicting" {
            facts.append("Merge conflict")
            if row.task.conflictResolutionDeferred {
                facts.append("Conflict resolves on merge")
            }
        }
        if let ci = row.task.ciRequiredState {
            switch ci {
            case "fail": facts.append("CI failed")
            case "in_progress": facts.append("CI pending")
            case "success": facts.append("CI passed")
            default: facts.append("CI \(ci.replacingOccurrences(of: "_", with: " "))")
            }
        }
        if let review = row.task.reviewRequiredState {
            facts.append("Review \(review.replacingOccurrences(of: "_", with: " "))")
        }
        return facts
    }
    var symbol: String {
        switch row.task.kind {
        case "chore", "task", "project_task": "wrench.and.screwdriver"
        case "followup": "arrow.turn.down.right"
        case "investigation": "magnifyingglass"
        case "revision": "arrow.triangle.2.circlepath"
        case "design": "pencil.and.outline"
        default: "questionmark.circle"
        }
    }
    var accessibilityLabel: String {
        var parts: [String] = [
            row.section.title, row.task.kindLabel, row.task.name,
            row.projection.reasonLabel, project,
            row.task.shortID.map { "ID T\($0)" },
            (row.section == .working || isWorkerActive) ? (isWorkerActive ? "Worker active" : "Worker idle") : nil,
            "\(row.projection.questionCount) questions or input requests",
            "\(row.projection.revisions.open) open revisions",
            health?.label,
        ].compactMap { $0 }
        for fact in healthFacts where !parts.contains(fact) {
            parts.append(fact)
        }
        return parts.joined(separator: ", ")
    }
}

struct NavigatorRowHealth: Equatable {
    enum Tint: Equatable {
        case warning
        case failure
        case standard

        var color: Color {
            switch self {
            case .warning: Color(nsColor: .systemOrange)
            case .failure: Color(nsColor: .systemRed)
            case .standard: Color.primary
            }
        }
    }

    let label: String
    let symbol: String
    var tint: Tint = .standard
}

struct WorkNavigatorRow: View {
    let row: NavigatorRow
    let project: String?
    let width: CGFloat
    let isSelected: Bool
    let isWorkerActive: Bool
    /// Precomputed red (`needsHumanAttention`) statuses from per-row state.
    var attentionStatuses: [WorkCardStatus] = []
    /// Non-observing; popover action dispatch only.
    var model: ChatViewModel? = nil
    @Environment(\.dynamicTypeSize) private var textSize

    private var ciInfraClassifications: [WorkCiFailureClassification] {
        Self.activeInfrastructure(for: row.task)
    }

    static func activeInfrastructure(for task: WorkTask) -> [WorkCiFailureClassification] {
        task.activeCIInfraClassifications
    }

    var body: some View {
        let resolvedAttention = attentionStatuses
        let presentation = NavigatorRowPresentation(
            row: row, project: project, width: width,
            isWorkerActive: isWorkerActive, attentionStatuses: resolvedAttention
        )
        HStack(spacing: 6) {
            // The status-dot column is always reserved so kind icons and titles
            // share one left edge across every section.
            ZStack {
                if isWorkerActive {
                    ProgressSymbol(name: "circle.fill", size: 5, weight: .regular, color: .green)
                }
            }
            .frame(width: 8)
            .accessibilityHidden(true)
            SidebarRowIcon(systemName: presentation.symbol, isSelected: isSelected)
            VStack(alignment: .leading, spacing: 2) {
                Text(row.task.name)
                    .font(SidebarRowStyle.titleFont(
                        isSelected: isSelected,
                        isAccessibilitySize: textSize.isAccessibilitySize
                    ))
                    .lineLimit(1)
                if textSize.isAccessibilitySize {
                    Text(row.projection.reasonLabel).font(.system(size: 13)).foregroundStyle(.secondary).lineLimit(1)
                }
                if !ciInfraClassifications.isEmpty {
                    WorkBoardCardCIInfraRow(classifications: ciInfraClassifications)
                        .equatable()
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .layoutPriority(1)
            if presentation.showsSecondaryIndicators, let project {
                Text(project).font(.caption).foregroundStyle(.secondary).lineLimit(1)
                    .frame(maxWidth: width < 320 ? 56 : 80, alignment: .trailing)
            }
            if presentation.showsSecondaryIndicators, row.projection.revisions.open > 0 {
                Text("↻ \(row.projection.revisions.open)").font(.caption).fixedSize()
            }
            if !resolvedAttention.isEmpty {
                attentionIconsRow(resolvedAttention)
                    .fixedSize()
                    .accessibilityIdentifier("navigator-row-attention-statuses")
            }
            if let shortID = row.task.shortID {
                Text("T" + String(shortID))
                    .font(.system(.caption2, design: .monospaced))
                    .foregroundStyle(.tertiary)
                    .lineLimit(1)
                    .fixedSize()
            }
            if presentation.showsHealthIcon, let health = presentation.health {
                Image(systemName: health.symbol)
                    .foregroundStyle(health.tint.color)
                    .help(presentation.healthFacts.joined(separator: ", "))
                    .accessibilityLabel(health.label)
            }
            if row.projection.questionCount > 0 {
                Label("\(row.projection.questionCount)", systemImage: "questionmark.bubble")
                    .font(.caption).fixedSize()
            }
        }
        .sidebarRowFrame(isAccessibilitySize: textSize.isAccessibilitySize)
        .contentShape(Rectangle())
        .accessibilityElement(children: resolvedAttention.isEmpty ? .ignore : .contain)
        .accessibilityLabel(presentation.accessibilityLabel)
        .accessibilityAddTraits(isSelected ? [.isSelected] : [])
        .help(presentation.accessibilityLabel)
    }

    @ViewBuilder
    private func attentionIconsRow(_ statuses: [WorkCardStatus]) -> some View {
        if let model {
            WorkBoardCardStatusRow.forNavigator(
                statuses: statuses,
                task: row.task,
                model: model,
                style: .compact,
                trailingSpacer: false
            )
            .equatable()
        } else {
            WorkBoardCardStatusRow(
                statuses: statuses,
                style: .compact,
                trailingSpacer: false
            )
            .equatable()
        }
    }
}

/// Mounts a row with its own live-state value; the surrounding list never
/// observes live worker traffic. Action closures stay outside `==` so
/// `.equatable()` avoids extra `NavigatorRow` comparisons during list updates.
struct WorkNavigatorObservedRow: View, @MainActor Equatable {
    let row: NavigatorRow
    let project: String?
    let width: CGFloat
    let isSelected: Bool
    var focus: FocusState<NavigatorFocus?>.Binding? = nil
    var onSelect: (() -> Void)? = nil
    @StateObject private var live: NavigatorRowLiveState

    init(
        row: NavigatorRow,
        project: String?,
        width: CGFloat,
        isSelected: Bool,
        model: ChatViewModel,
        focus: FocusState<NavigatorFocus?>.Binding? = nil,
        onSelect: (() -> Void)? = nil
    ) {
        self.row = row
        self.project = project
        self.width = width
        self.isSelected = isSelected
        self.focus = focus
        self.onSelect = onSelect
        _live = StateObject(wrappedValue: NavigatorRowLiveState(model: model, row: row))
    }

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.isSelected == rhs.isSelected
            && lhs.width == rhs.width
            && lhs.project == rhs.project
            && lhs.row == rhs.row
    }

    var body: some View {
        NavigatorWorkCounters.shared.record(.rowBody)
        let base = WorkNavigatorRow(
            row: row,
            project: project,
            width: width,
            isSelected: isSelected,
            isWorkerActive: live.isWorkerActive,
            attentionStatuses: live.attentionStatuses,
            model: live.actionModel
        )
        .contentShape(Rectangle())
        .onTapGesture { onSelect?() }
        .accessibilityAddTraits(.isButton)
        .accessibilityAction { onSelect?() }
        .onChange(of: row.projection) { _, _ in live.setRow(row) }
        return Group {
            if let focus {
                base
                    .focusable()
                    .focused(focus, equals: .row(row.id))
                    .onKeyPress(.space) {
                        guard let onSelect else { return .ignored }
                        onSelect()
                        return .handled
                    }
                    .onKeyPress(.return) { focus.wrappedValue = .detail; return .handled }
            } else {
                base
            }
        }
    }
}
