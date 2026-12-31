import BossClientKit
import BossClientProtocol
import BossFlowLayout
import SwiftUI

/// Spacing shared by In Progress and Ready to Merge list rows.
private enum WorkCardRowMetrics {
    static let titleToDetailsSpacing: CGFloat = 6
    static let detailsItemSpacing: CGFloat = 6
    static let detailsWrapSpacing: CGFloat = 4
    static let minHeight: CGFloat = 44
    static let rowInsets = EdgeInsets(top: 12, leading: 16, bottom: 12, trailing: 16)
}

/// One grouped section inside `WorkSectionListView`.
struct WorkListSection: Identifiable {
    let id: String
    let title: String?
    let cards: [Boss_Client_V1_NavigatorCard]
    var showsOwnerQuestions: Bool = false
}

/// Compact read-only card row shared by In Progress, Review, and Merging lists.
struct WorkCardRowView: View {
    let card: Boss_Client_V1_NavigatorCard
    var showsOwnerQuestions: Bool = false
    @Environment(\.dynamicTypeSize) private var dynamicTypeSize

    private var visibleQuestions: [Boss_Client_V1_OwnerQuestionSummary] {
        showsOwnerQuestions ? card.ownerQuestions : []
    }

    var body: some View {
        VStack(alignment: .leading, spacing: WorkCardRowMetrics.titleToDetailsSpacing) {
            Text(card.title.isEmpty ? "Untitled" : card.title)
                .font(.body.weight(.medium))
                .foregroundStyle(.primary)
                .lineLimit(2)
                .frame(maxWidth: .infinity, alignment: .leading)

            if let first = visibleQuestions.first {
                questionSummaryView(first, totalCount: visibleQuestions.count)
            } else if card.humanDriven && card.section == .needsAttention {
                StatusBadgeView(
                    badge: .init(
                        label: "Your task",
                        systemImage: "person.fill",
                        tone: .info
                    ),
                    allowsWrapping: detailsAllowWrapping
                )
            }

            if hasDetailsRow {
                detailsRow
            }
            if card.hasMerge, !card.merge.detail.isEmpty {
                Text(card.merge.detail)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
        .frame(maxWidth: .infinity, minHeight: WorkCardRowMetrics.minHeight, alignment: .leading)
        .contentShape(Rectangle())
        .accessibilityElement(children: .combine)
    }

    @ViewBuilder
    private func questionSummaryView(_ first: Boss_Client_V1_OwnerQuestionSummary, totalCount: Int) -> some View {
        VStack(alignment: .leading, spacing: 3) {
            HStack(spacing: 6) {
                StatusBadgeView(
                    badge: .init(
                        label: totalCount == 1 ? "Question" : "\(totalCount) questions",
                        systemImage: "questionmark.circle.fill",
                        tone: .warning
                    ),
                    allowsWrapping: detailsAllowWrapping
                )
                if visibleQuestions.contains(where: { $0.preparing }) {
                    Text("Preparing explanation…")
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .lineLimit(detailsAllowWrapping ? nil : 1)
                }
            }
            Text(OwnerQuestionFormatting.rowPreview(first))
                .font(.subheadline)
                .foregroundStyle(.secondary)
                .lineLimit(detailsAllowWrapping ? nil : 2)
                .fixedSize(horizontal: false, vertical: true)
        }
    }

    /// Accessibility sizes wrap; default sizes stay on one line and shorten chips.
    private var detailsAllowWrapping: Bool {
        dynamicTypeSize.isAccessibilitySize
    }

    @ViewBuilder private var detailsRow: some View {
        if detailsAllowWrapping {
            FlowLayout(
                horizontalSpacing: WorkCardRowMetrics.detailsItemSpacing,
                verticalSpacing: WorkCardRowMetrics.detailsWrapSpacing,
                rowAlignment: .center
            ) {
                detailsItems(wrapping: true)
            }
        } else {
            HStack(spacing: WorkCardRowMetrics.detailsItemSpacing) {
                detailsItems(wrapping: false)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    @ViewBuilder private func detailsItems(wrapping: Bool) -> some View {
        if let lead = idAndReasonLabel {
            Text(lead)
                .font(.caption.monospacedDigit())
                .foregroundStyle(.secondary)
                .lineLimit(wrapping ? 3 : 1)
                .layoutPriority(1)
        }
        if let activity = card.activities.first {
            activityChip(
                activity,
                extraCount: max(0, card.activities.count - 1),
                wrapping: wrapping
            )
            .layoutPriority(wrapping ? 0 : -1)
        }
        if let ciBadge = WorkPresentation.ciBadge(card.ciStatus) {
            StatusBadgeView(badge: ciBadge, allowsWrapping: wrapping)
                .layoutPriority(ciBadge.isIconOnly || wrapping ? 1 : -1)
        }
        if let mergeBadge = WorkPresentation.mergeBadge(
            card.mergeReadiness,
            tone: card.mergeReadinessTone
        ) {
            StatusBadgeView(badge: mergeBadge, allowsWrapping: wrapping)
                .layoutPriority(mergeBadge.isIconOnly || wrapping ? 1 : -1)
        }
        if WorkPresentation.safeWebURL(card.prURL) != nil {
            Text(WorkPresentation.prLinkLabel(card.prURL))
                .font(.caption.monospacedDigit())
                .foregroundStyle(.secondary)
                .lineLimit(1)
                .layoutPriority(1)
        }
    }

    private var idAndReasonLabel: String? {
        let hideReason = reasonRepeatsActivity
            || card.reasonLabel.isEmpty
            || (!visibleQuestions.isEmpty && card.reasonLabel.caseInsensitiveCompare("question") == .orderedSame)
            || (card.humanDriven && visibleQuestions.isEmpty
                && card.reasonLabel.caseInsensitiveCompare("Your task") == .orderedSame)
        let parts = [
            WorkPresentation.shortIDLabel(card.shortID),
            hideReason ? nil : card.reasonLabel,
        ].compactMap { $0 }
        guard !parts.isEmpty else { return nil }
        return parts.joined(separator: " · ")
    }

    /// The engine fills activity labels from the reason text, so the activity
    /// chip already says it; show the word once.
    private var reasonRepeatsActivity: Bool {
        guard let first = card.activities.first, !card.reasonLabel.isEmpty else { return false }
        return first.label == card.reasonLabel
    }

    private var hasDetailsRow: Bool {
        idAndReasonLabel != nil
            || !card.activities.isEmpty
            || WorkPresentation.ciBadge(card.ciStatus) != nil
            || WorkPresentation.mergeBadge(card.mergeReadiness, tone: card.mergeReadinessTone) != nil
            || WorkPresentation.safeWebURL(card.prURL) != nil
    }

    private func activityChip(
        _ activity: Boss_Client_V1_NavigatorActivity,
        extraCount: Int,
        wrapping: Bool
    ) -> some View {
        ElapsedTimelineView(startedAtMs: activity.startedAtMs) { elapsed in
            activityBadge(activity, elapsed: elapsed, extraCount: extraCount, wrapping: wrapping)
        }
    }

    private func activityBadge(
        _ activity: Boss_Client_V1_NavigatorActivity,
        elapsed: String?,
        extraCount: Int,
        wrapping: Bool
    ) -> some View {
        let suffix = extraCount > 0 ? " +\(extraCount)" : ""
        let label = [activity.label, elapsed].compactMap { value -> String? in
            guard let value, !value.isEmpty else { return nil }
            return value
        }.joined(separator: " · ") + suffix
        return StatusBadgeView(
            badge: .init(
                label: label.isEmpty ? "Active" : label,
                systemImage: "bolt.fill",
                tone: .info
            ),
            allowsWrapping: wrapping
        )
    }
}

/// Re-renders its content every second so an elapsed time keeps advancing
/// while the board itself is idle.
struct ElapsedTimelineView<Content: View>: View {
    let startedAtMs: UInt64
    @ViewBuilder let content: (String?) -> Content

    var body: some View {
        TimelineView(.periodic(from: Date(timeIntervalSince1970: Double(startedAtMs) / 1000), by: 1)) { context in
            content(WorkPresentation.elapsedLabel(startedAtMs: startedAtMs, now: context.date))
        }
    }
}

struct StatusBadgeView: View {
    let badge: WorkPresentation.StatusBadge
    var forceLabel: Bool = false
    /// When false, the label stays on one line and truncates instead of wrapping.
    var allowsWrapping: Bool = true

    var body: some View {
        if badge.isIconOnly && !forceLabel {
            Image(systemName: badge.systemImage)
                .font(.caption.weight(.semibold))
                .foregroundStyle(badge.tone.color)
                .accessibilityLabel(badge.label)
        } else {
            HStack(spacing: 3) {
                Image(systemName: badge.systemImage)
                    .font(.caption2)
                Text(badge.label)
                    .font(.caption2.weight(.medium))
                    .lineLimit(allowsWrapping ? nil : 1)
                    .truncationMode(.tail)
                    .fixedSize(horizontal: false, vertical: allowsWrapping)
            }
            .foregroundStyle(badge.tone.color)
            .padding(.horizontal, 6)
            .padding(.vertical, 2)
            .frame(minWidth: allowsWrapping ? nil : 0)
            .background(badge.tone.color.opacity(0.12), in: .rect(cornerRadius: 10))
        }
    }
}

/// Shared list shell for the read-only In Progress, Review, and Merging tabs.
struct WorkSectionListView: View {
    @Bindable var board: WorkBoardViewModel
    let title: String
    let sections: [WorkListSection]
    let emptyTitle: String
    let emptySystemImage: String
    let emptyDescription: String
    let products: [Boss_Client_V1_ProductSummary]
    let onAskCoordinator: (String) -> Void

    @State private var selectedCard: Boss_Client_V1_NavigatorCard?

    init(
        board: WorkBoardViewModel,
        title: String,
        cards: [Boss_Client_V1_NavigatorCard],
        emptyTitle: String,
        emptySystemImage: String,
        emptyDescription: String,
        products: [Boss_Client_V1_ProductSummary],
        onAskCoordinator: @escaping (String) -> Void
    ) {
        self.board = board
        self.title = title
        self.sections = cards.isEmpty ? [] : [WorkListSection(id: "default", title: nil, cards: cards)]
        self.emptyTitle = emptyTitle
        self.emptySystemImage = emptySystemImage
        self.emptyDescription = emptyDescription
        self.products = products
        self.onAskCoordinator = onAskCoordinator
    }

    init(
        board: WorkBoardViewModel,
        title: String,
        sections: [WorkListSection],
        emptyTitle: String,
        emptySystemImage: String,
        emptyDescription: String,
        products: [Boss_Client_V1_ProductSummary],
        onAskCoordinator: @escaping (String) -> Void
    ) {
        self.board = board
        self.title = title
        self.sections = sections
        self.emptyTitle = emptyTitle
        self.emptySystemImage = emptySystemImage
        self.emptyDescription = emptyDescription
        self.products = products
        self.onAskCoordinator = onAskCoordinator
    }

    private var hasCards: Bool {
        sections.contains { !$0.cards.isEmpty }
    }

    var body: some View {
        NavigationStack {
            Group {
                if products.isEmpty {
                    ContentUnavailableView(
                        "No products",
                        systemImage: "tray",
                        description: Text("Waiting for the engine to report a product.")
                    )
                } else {
                    content
                }
            }
            .navigationTitle(title)
            .toolbar {
                if products.count > 1 {
                    ToolbarItem(placement: .primaryAction) {
                        productPicker
                    }
                }
            }
        }
        .sheet(item: $selectedCard) { card in
            WorkItemDetailSheet(
                card: card,
                board: board,
                onAskCoordinator: { prompt in
                    selectedCard = nil
                    onAskCoordinator(prompt)
                }
            )
        }
        .onChange(of: products, initial: true) { _, next in
            board.syncProducts(next)
        }
        .task {
            board.syncProducts(products)
            board.activate()
        }
    }

    @ViewBuilder private var content: some View {
        switch board.status {
        case .idle where !hasCards, .connecting where !hasCards:
            ProgressView("Loading \(title.lowercased())…")
                .frame(maxWidth: .infinity, maxHeight: .infinity)
        case .failed(let message) where !hasCards:
            ContentUnavailableView {
                Label("Could not load \(title.lowercased())", systemImage: "exclamationmark.triangle")
            } description: {
                Text(message.isEmpty ? "The engine did not answer." : message)
            } actions: {
                Button("Retry") { board.resume() }
            }
        case .upgradeRequired(let message) where !hasCards:
            ContentUnavailableView(
                "Update required",
                systemImage: "arrow.down.app",
                description: Text(message.isEmpty ? "Update Boss iOS to view work items." : message)
            )
        case .unauthorized where !hasCards:
            ContentUnavailableView(
                "Device unpaired",
                systemImage: "lock.slash",
                description: Text("Pair this iPhone again to view work items.")
            )
        default:
            if !hasCards {
                ContentUnavailableView(
                    emptyTitle,
                    systemImage: emptySystemImage,
                    description: Text(emptyDescription)
                )
            } else {
                List {
                    ForEach(sections) { section in
                        if !section.cards.isEmpty {
                            Section {
                                ForEach(section.cards) { card in
                                    Button {
                                        selectedCard = card
                                    } label: {
                                        WorkCardRowView(
                                            card: card,
                                            showsOwnerQuestions: section.showsOwnerQuestions
                                        )
                                    }
                                    .buttonStyle(.plain)
                                    .listRowInsets(WorkCardRowMetrics.rowInsets)
                                }
                            } header: {
                                if let header = section.title {
                                    Text(header)
                                }
                            }
                        }
                    }
                }
#if os(iOS)
                .listStyle(.insetGrouped)
#endif
                .safeAreaInset(edge: .top, spacing: 0) {
                    if case .failed(let message) = board.status {
                        HStack(spacing: 8) {
                            Image(systemName: "exclamationmark.triangle.fill")
                                .foregroundStyle(.orange)
                            Text(message.isEmpty ? "Updates paused." : message)
                                .font(.caption)
                                .foregroundStyle(.secondary)
                            Spacer(minLength: 0)
                            Button("Retry") { board.resume() }
                                .font(.caption.weight(.semibold))
                        }
                        .padding(.horizontal, 16)
                        .padding(.vertical, 8)
                        .background(.regularMaterial)
                    }
                }
                .overlay(alignment: .bottom) {
                    if board.status == .connecting {
                        HStack(spacing: 6) {
                            ProgressView().controlSize(.mini)
                            Text("Reconnecting…")
                                .font(.caption.weight(.medium))
                                .foregroundStyle(.secondary)
                        }
                        .padding(.horizontal, 12)
                        .padding(.vertical, 6)
                        .background(.regularMaterial, in: .capsule)
                        .shadow(color: .black.opacity(0.08), radius: 4, y: 2)
                        .padding(.bottom, 12)
                        .allowsHitTesting(false)
                    }
                }
            }
        }
    }

    private var productPicker: some View {
        Menu {
            Picker(
                "Product",
                selection: Binding(
                    get: { board.selectedProductID ?? products.first?.productID ?? "" },
                    set: { board.selectProduct($0) }
                )
            ) {
                ForEach(products, id: \.productID) { product in
                    Text(product.name).tag(product.productID)
                }
            }
        } label: {
            HStack(spacing: 4) {
                Text(selectedProductName)
                    .lineLimit(1)
                Image(systemName: "chevron.down")
                    .font(.caption2)
            }
            .font(.subheadline.weight(.medium))
        }
        .accessibilityLabel("Product: \(selectedProductName)")
    }

    private var selectedProductName: String {
        guard let selected = board.selectedProductID else {
            return products.first?.name ?? "Product"
        }
        return products.first { $0.productID == selected }?.name ?? "Product"
    }
}

extension Boss_Client_V1_NavigatorCard: @retroactive Identifiable {
    public var id: String { rootID }
}
