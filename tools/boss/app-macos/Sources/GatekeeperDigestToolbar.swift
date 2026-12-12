import AppKit
import SwiftUI

/// Coordinator-pane titlebar button for background-coordinator activity.
/// Highlighted in orange when degraded passthrough events occurred or
/// `bg_coordinator_unhealthy` is active. The badge counts only items still
/// waiting on the owner (engine `owner_pending_count`); it is omitted when
/// that count is zero. Clicking opens the read-only summary popover.
struct GatekeeperDigestToolbarButton: View {
    let model: ChatViewModel
    @StateObject private var presentation: WorkPresentationValue<GatekeeperToolbarPresentation>

    init(model: ChatViewModel, now: Date? = nil) {
        self.model = model
        self.now = now
        _presentation = StateObject(wrappedValue: WorkPresentationValue(updates: model.presentationUpdates) {
            GatekeeperToolbarPresentation(
                summary: model.gatekeeperDigest24hSummary(now: now ?? Date()),
                unhealthy: model.hasBgCoordinatorHealthIssue,
                ownerPendingCount: model.gatekeeperDigest.ownerPendingCount
            )
        })
    }
    @Environment(\.openWindow) private var openWindow
    @State private var isPopoverPresented = false
    /// Injectable clock for deterministic renders and capture fixtures.
    var now: Date? = nil

    private var summary24h: GatekeeperDigestSummary {
        presentation.value.summary
    }

    private var isUnhealthy: Bool {
        presentation.value.unhealthy
    }

    private var ownerPendingCount: Int {
        presentation.value.ownerPendingCount
    }

    private var isDegraded: Bool {
        GatekeeperDigestChrome.isDegraded(summary24h: summary24h, isUnhealthy: isUnhealthy)
    }

    var body: some View {
        Button {
            isPopoverPresented.toggle()
        } label: {
            let badge = GatekeeperDigestChrome.badgeText(
                ownerPendingCount: ownerPendingCount,
                isUnhealthy: isUnhealthy
            )
            Image(systemName: isDegraded ? "exclamationmark.shield.fill" : "shield.lefthalf.filled")
                .font(.system(size: 11, weight: .semibold))
                .foregroundStyle(isDegraded ? Color.orange : Color.primary)
                .frame(width: 22, height: 22)
                .contentShape(Rectangle())
                .toolbarCountBadge(badge, fill: isDegraded ? Color.orange : Color.accentColor)
        }
        .buttonStyle(.plain)
        .help(GatekeeperDigestChrome.accessibilityLabel(
            ownerPendingCount: ownerPendingCount,
            summary24h: summary24h,
            isUnhealthy: isUnhealthy
        ))
        .accessibilityLabel(
            GatekeeperDigestChrome.accessibilityLabel(
                ownerPendingCount: ownerPendingCount,
                summary24h: summary24h,
                isUnhealthy: isUnhealthy
            )
        )
        .accessibilityIdentifier("boss.gatekeeperDigestToolbar")
        .popover(isPresented: $isPopoverPresented, arrowEdge: .bottom) {
            GatekeeperDigestPopover(
                model: model,
                now: now,
                onOpenFullDigest: {
                    isPopoverPresented = false
                    openWindow(id: "gatekeeper-digest")
                },
                onRevealWorkItem: { workItemID, productID in
                    isPopoverPresented = false
                    _ = model.revealWorkCard(workItemID, productID: productID)
                }
            )
        }
    }
}

private struct GatekeeperToolbarPresentation: Equatable {
    let summary: GatekeeperDigestSummary
    let unhealthy: Bool
    let ownerPendingCount: Int
}

/// Read-only 24-hour Gatekeeper Digest popover anchored to the titlebar button.
struct GatekeeperDigestPopover: View {
    @ObservedObject var model: ChatViewModel
    var now: Date? = nil
    var initialFilter: GatekeeperDigestFilter = .all
    var onOpenFullDigest: () -> Void
    var onRevealWorkItem: (String, String) -> Void

    @State private var selectedFilter: GatekeeperDigestFilter

    init(
        model: ChatViewModel,
        now: Date? = nil,
        initialFilter: GatekeeperDigestFilter = .all,
        onOpenFullDigest: @escaping () -> Void,
        onRevealWorkItem: @escaping (String, String) -> Void
    ) {
        self.model = model
        self.now = now
        self.initialFilter = initialFilter
        self.onOpenFullDigest = onOpenFullDigest
        self.onRevealWorkItem = onRevealWorkItem
        _selectedFilter = State(initialValue: initialFilter)
    }

    private var currentDate: Date { now ?? Date() }

    private var summary24h: GatekeeperDigestSummary {
        model.gatekeeperDigest24hSummary(now: currentDate)
    }

    private var isDegraded: Bool {
        GatekeeperDigestChrome.isDegraded(summary24h: summary24h, isUnhealthy: model.hasBgCoordinatorHealthIssue)
    }

    private var filteredRows: [GatekeeperEventDetail] {
        let matching = GatekeeperDigestChrome.filteredEvents(
            from: model.gatekeeperDigest.events,
            window: .hours24,
            productID: nil,
            filter: selectedFilter,
            now: currentDate
        )
        return Array(matching.prefix(GatekeeperDigestChrome.popoverRowLimit))
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            VStack(alignment: .leading, spacing: 8) {
                HStack(alignment: .firstTextBaseline, spacing: 8) {
                    Text(summary24h.headline)
                        .font(.headline)
                        .fixedSize(horizontal: false, vertical: true)
                    Spacer(minLength: 4)
                    if model.isGatekeeperDigestLoading {
                        ProgressView()
                            .controlSize(.small)
                    } else if model.isConnected {
                        Button {
                            model.refreshGatekeeperDigest()
                        } label: {
                            Image(systemName: "arrow.clockwise")
                                .font(.caption)
                        }
                        .buttonStyle(.borderless)
                        .help("Refresh gatekeeper digest")
                    }
                }

                if isDegraded {
                    GatekeeperDegradedBanner(
                        bypassedCount: summary24h.bypassed,
                        isUnhealthy: model.hasBgCoordinatorHealthIssue,
                        compact: true
                    )
                }

                if let error = model.gatekeeperDigestError {
                    Label(error, systemImage: "exclamationmark.triangle")
                        .font(.caption)
                        .foregroundStyle(.orange)
                        .fixedSize(horizontal: false, vertical: true)
                }

                if let caption = summary24h.truncationCaption {
                    Text(caption).font(.caption).foregroundStyle(.secondary)
                }

                GatekeeperFilterPillBar(
                    selection: $selectedFilter,
                    summary: summary24h
                )
            }
            .padding(12)

            Divider()

            if filteredRows.isEmpty {
                VStack(spacing: 6) {
                    Text(selectedFilter == .all
                         ? "No gatekeeper events in the last 24 hours."
                         : "No \(selectedFilter.label.lowercased()) events in the last 24 hours.")
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                }
                .frame(maxWidth: .infinity)
                .padding(.vertical, 24)
                .padding(.horizontal, 12)
            } else {
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 0) {
                        ForEach(Array(filteredRows.enumerated()), id: \.element.id) { index, detail in
                            if index > 0 {
                                Divider()
                            }
                            GatekeeperPopoverRow(
                                detail: detail,
                                workItemLabel: model.gatekeeperSubjectLabel(for: detail.event),
                                now: currentDate,
                                onReveal: {
                                    onRevealWorkItem(detail.event.workItemID, detail.event.productID)
                                }
                            )
                        }
                    }
                }
                .frame(maxHeight: 340)
            }

            Divider()

            HStack {
                if summary24h.total > filteredRows.count && selectedFilter == .all {
                    Text("Showing \(filteredRows.count) of \(summary24h.total)")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                Spacer(minLength: 8)
                Button("Open full digest…") {
                    onOpenFullDigest()
                }
                .buttonStyle(.link)
                .font(.subheadline.weight(.medium))
                .accessibilityIdentifier("boss.gatekeeperDigestOpenWindow")
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 8)
        }
        .frame(width: 440)
        .onAppear {
            if model.isConnected && !model.isGatekeeperDigestLoading {
                model.refreshGatekeeperDigest()
            }
        }
    }
}

private struct GatekeeperPopoverRow: View {
    let detail: GatekeeperEventDetail
    let workItemLabel: String
    let now: Date
    let onReveal: () -> Void

    private var summaryLine: String {
        if let summary = detail.event.decisionSummary,
           !summary.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            return summary
        }
        return GatekeeperWorkerInputPresentation.parse(
            payloadJSON: detail.event.originalPayloadJSON,
            triggerKind: detail.event.triggerKind
        ).headline
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 5) {
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                GatekeeperDispositionBadge(event: detail.event)
                Button(action: onReveal) {
                    Text(workItemLabel)
                        .font(.subheadline.weight(.medium))
                        .lineLimit(1)
                        .truncationMode(.tail)
                }
                .buttonStyle(.link)
                Spacer(minLength: 4)
                Text(AutomationTime.relative(detail.event.createdAt, now: now))
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .monospacedDigit()
            }

            Text(summaryLine)
                .font(.caption)
                .foregroundStyle(.secondary)
                .lineLimit(2)
                .fixedSize(horizontal: false, vertical: true)

            if !detail.headlineActionChips.isEmpty {
                GatekeeperActionChipsWrap(kinds: detail.headlineActionChips)
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 9)
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

// MARK: - Shared Gatekeeper Digest chrome primitives

struct GatekeeperDegradedBanner: View {
    let bypassedCount: Int
    let isUnhealthy: Bool
    var compact: Bool = false

    private var message: String {
        if isUnhealthy && bypassedCount > 0 {
            let noun = bypassedCount == 1 ? "question was" : "questions were"
            return "Background coordinator degraded: \(bypassedCount) \(noun) forwarded directly to you."
        }
        if isUnhealthy {
            return "Background coordinator unavailable — new worker questions will fail open directly to you."
        }
        let noun = bypassedCount == 1 ? "question bypassed" : "questions bypassed"
        return "Degraded passthrough: \(bypassedCount) \(noun) the coordinator and went directly to you."
    }

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 6) {
            Image(systemName: "exclamationmark.triangle.fill")
                .font(compact ? .caption : .subheadline)
                .foregroundStyle(.orange)
            Text(message)
                .font(compact ? .caption : .subheadline)
                .foregroundStyle(.primary)
                .fixedSize(horizontal: false, vertical: true)
            Spacer(minLength: 0)
        }
        .padding(.horizontal, compact ? 8 : 10)
        .padding(.vertical, compact ? 6 : 8)
        .background(
            RoundedRectangle(cornerRadius: 6)
                .fill(Color.orange.opacity(0.14))
        )
        .overlay(
            RoundedRectangle(cornerRadius: 6)
                .strokeBorder(Color.orange.opacity(0.45), lineWidth: 1)
        )
    }
}

struct GatekeeperFilterPillBar: View {
    @Binding var selection: GatekeeperDigestFilter
    let summary: GatekeeperDigestSummary

    var body: some View {
        HStack(spacing: 6) {
            ForEach(GatekeeperDigestFilter.allCases) { filter in
                let count = summary.count(for: filter)
                let isSelected = selection == filter
                let isDegradedPill = filter == .bypassed && count > 0
                Button {
                    selection = filter
                } label: {
                    HStack(spacing: 4) {
                        Text(filter.label)
                        if count > 0 || filter == .all {
                            Text("\(count)")
                                .monospacedDigit()
                                .opacity(isSelected ? 0.9 : 0.7)
                        }
                    }
                    .font(.caption.weight(isSelected ? .semibold : .medium))
                    .padding(.horizontal, 8)
                    .padding(.vertical, 4)
                    .background(
                        Capsule().fill(pillFill(isSelected: isSelected, isDegraded: isDegradedPill))
                    )
                    .foregroundStyle(pillForeground(isSelected: isSelected, isDegraded: isDegradedPill))
                }
                .buttonStyle(.plain)
            }
        }
    }

    private func pillFill(isSelected: Bool, isDegraded: Bool) -> Color {
        if isSelected {
            return isDegraded ? Color.orange : Color.accentColor
        }
        if isDegraded {
            return Color.orange.opacity(0.16)
        }
        return Color.primary.opacity(0.07)
    }

    private func pillForeground(isSelected: Bool, isDegraded: Bool) -> Color {
        if isSelected {
            return .white
        }
        if isDegraded {
            return .orange
        }
        return .primary
    }
}

struct GatekeeperDispositionBadge: View {
    let event: GatekeeperEvent

    private var tint: Color {
        if event.isPassthrough {
            return .orange
        }
        switch event.disposition {
        case .answered, .reBriefed:
            return .green
        case .pushedBack:
            return .blue
        case .forwarded, .raisedCard:
            return .purple
        case .supersededByOperator:
            return .secondary
        default:
            return event.state.isActive ? .teal : .secondary
        }
    }

    var body: some View {
        Text(event.statusBadgeLabel)
            .font(.caption2.weight(.semibold))
            .padding(.horizontal, 6)
            .padding(.vertical, 2)
            .background(Capsule().fill(tint.opacity(0.16)))
            .foregroundStyle(tint)
            .fixedSize()
    }
}

struct GatekeeperActionChip: View {
    let kind: GatekeeperActionKind

    var body: some View {
        Label(kind.chipLabel, systemImage: kind.systemImage)
            .font(.caption2.weight(.medium))
            .padding(.horizontal, 6)
            .padding(.vertical, 2)
            .background(RoundedRectangle(cornerRadius: 4).fill(Color.primary.opacity(0.06)))
            .foregroundStyle(.secondary)
            .fixedSize()
    }
}

struct GatekeeperActionChipsWrap: View {
    let kinds: [GatekeeperActionKind]

    var body: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 5) {
                ForEach(kinds, id: \.rawValue) { kind in
                    GatekeeperActionChip(kind: kind)
                }
            }
        }
    }
}

/// Coordinator pane titlebar: Picard portrait, name, background-coordinator
/// activity button, and the collapse control. Extracted so capture fixtures
/// render the same chrome as the live pane.
struct CoordinatorPaneTitlebar: View {
    let model: ChatViewModel
    let isCollapsed: Bool
    var now: Date? = nil
    let onToggleCollapsed: () -> Void

    var body: some View {
        HStack(alignment: .center, spacing: 10) {
            if let portrait = TrekIconAssets.coordinatorPortrait() {
                Image(nsImage: portrait)
                    .resizable()
                    .interpolation(.none)
                    .aspectRatio(contentMode: .fit)
                    .frame(width: 28, height: 28)
                    .clipShape(RoundedRectangle(cornerRadius: 3, style: .continuous))
            } else {
                Image(systemName: "person.crop.circle.badge.checkmark")
                    .foregroundStyle(Color.accentColor)
                    .font(.system(size: 13, weight: .semibold))
                    .frame(width: 22, height: 28)
            }

            if !isCollapsed {
                Text("Picard")
                    .font(.subheadline.weight(.semibold))
                    .foregroundStyle(.primary)
                    .lineLimit(1)

                Spacer(minLength: 8)

                GatekeeperDigestToolbarButton(model: model, now: now)
            } else {
                Spacer(minLength: 0)
            }

            Button {
                onToggleCollapsed()
            } label: {
                Image(systemName: "sidebar.right")
                    .font(.system(size: 11, weight: .semibold))
                    .foregroundStyle(.secondary)
                    .frame(width: 22, height: 22)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .help(isCollapsed ? "Expand Boss panel" : "Collapse Boss panel")
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 9)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(.regularMaterial)
        .overlay(alignment: .bottom) {
            Rectangle()
                .fill(Color(nsColor: .separatorColor).opacity(0.6))
                .frame(height: 0.5)
        }
    }
}
