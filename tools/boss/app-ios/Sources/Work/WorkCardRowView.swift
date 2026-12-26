import BossClientKit
import BossClientProtocol
import SwiftUI

/// Compact read-only card row shared by In Progress and Ready to Merge lists.
struct WorkCardRowView: View {
    let card: Boss_Client_V1_NavigatorCard

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            Text(card.title.isEmpty ? "Untitled" : card.title)
                .font(.body.weight(.medium))
                .foregroundStyle(.primary)
                .lineLimit(2)
                .frame(maxWidth: .infinity, alignment: .leading)

            if hasDetailsRow {
                FlowLayout(horizontalSpacing: 6, verticalSpacing: 4) {
                    if let lead = idAndReasonLabel {
                        Text(lead)
                            .font(.caption.monospacedDigit())
                            .foregroundStyle(.secondary)
                    }
                    if let activity = card.activities.first {
                        activityChip(activity, extraCount: max(0, card.activities.count - 1))
                    }
                    if let ciBadge = WorkPresentation.ciBadge(card.ciStatus) {
                        StatusBadgeView(badge: ciBadge)
                    }
                    if let mergeBadge = WorkPresentation.mergeBadge(
                        card.mergeReadiness,
                        tone: card.mergeReadinessTone
                    ) {
                        StatusBadgeView(badge: mergeBadge)
                    }
                    if WorkPresentation.safeWebURL(card.prURL) != nil {
                        Text(WorkPresentation.prLinkLabel(card.prURL))
                            .font(.caption.monospacedDigit())
                            .foregroundStyle(.secondary)
                    }
                }
            }
        }
        .padding(.vertical, 2)
        .frame(maxWidth: .infinity, minHeight: 44, alignment: .leading)
        .contentShape(Rectangle())
        .accessibilityElement(children: .combine)
    }

    private var idAndReasonLabel: String? {
        let parts = [
            WorkPresentation.shortIDLabel(card.shortID),
            card.reasonLabel.isEmpty ? nil : card.reasonLabel,
        ].compactMap { $0 }
        guard !parts.isEmpty else { return nil }
        return parts.joined(separator: " · ")
    }

    private var hasDetailsRow: Bool {
        idAndReasonLabel != nil
            || !card.activities.isEmpty
            || WorkPresentation.ciBadge(card.ciStatus) != nil
            || WorkPresentation.mergeBadge(card.mergeReadiness, tone: card.mergeReadinessTone) != nil
            || WorkPresentation.safeWebURL(card.prURL) != nil
    }

    private func activityChip(_ activity: Boss_Client_V1_NavigatorActivity, extraCount: Int) -> some View {
        ElapsedTimelineView(startedAtMs: activity.startedAtMs) { elapsed in
            activityBadge(activity, elapsed: elapsed, extraCount: extraCount)
        }
    }

    private func activityBadge(
        _ activity: Boss_Client_V1_NavigatorActivity,
        elapsed: String?,
        extraCount: Int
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
            )
        )
    }
}

/// Wraps child views onto subsequent lines from the same leading edge without clipping or scrolling.
struct FlowLayout: Layout {
    var horizontalSpacing: CGFloat = 6
    var verticalSpacing: CGFloat = 4

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        let maxWidth = proposal.width ?? .infinity
        let rows = layoutRows(subviews: subviews, maxWidth: maxWidth)
        guard !rows.isEmpty else { return .zero }
        let width = rows.map(\.width).max() ?? 0
        let height = rows.reduce(CGFloat(0)) { $0 + $1.height }
            + CGFloat(max(0, rows.count - 1)) * verticalSpacing
        return CGSize(width: min(width, maxWidth), height: height)
    }

    func placeSubviews(
        in bounds: CGRect,
        proposal: ProposedViewSize,
        subviews: Subviews,
        cache: inout ()
    ) {
        let rows = layoutRows(subviews: subviews, maxWidth: bounds.width)
        var y = bounds.minY
        for row in rows {
            var x = bounds.minX
            for item in row.items {
                let itemY = y + (row.height - item.size.height) / 2
                item.subview.place(
                    at: CGPoint(x: x, y: itemY),
                    anchor: .topLeading,
                    proposal: ProposedViewSize(width: bounds.width, height: item.size.height)
                )
                x += item.size.width + horizontalSpacing
            }
            y += row.height + verticalSpacing
        }
    }

    private struct RowItem {
        let subview: LayoutSubview
        let size: CGSize
    }

    private struct Row {
        var items: [RowItem] = []
        var width: CGFloat = 0
        var height: CGFloat = 0
    }

    private func layoutRows(subviews: Subviews, maxWidth: CGFloat) -> [Row] {
        var rows: [Row] = []
        var current = Row()
        let itemProposal = ProposedViewSize(width: maxWidth.isFinite ? maxWidth : nil, height: nil)

        for subview in subviews {
            let measured = subview.sizeThatFits(itemProposal)
            let itemWidth = maxWidth.isFinite ? min(measured.width, maxWidth) : measured.width
            let size = CGSize(width: itemWidth, height: measured.height)
            let nextWidth = current.items.isEmpty ? size.width : current.width + horizontalSpacing + size.width
            if !current.items.isEmpty && nextWidth > maxWidth {
                rows.append(current)
                current = Row(items: [RowItem(subview: subview, size: size)], width: size.width, height: size.height)
            } else {
                current.items.append(RowItem(subview: subview, size: size))
                current.width = nextWidth
                current.height = max(current.height, size.height)
            }
        }
        if !current.items.isEmpty {
            rows.append(current)
        }
        return rows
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
                    .lineLimit(1)
            }
            .foregroundStyle(badge.tone.color)
            .padding(.horizontal, 6)
            .padding(.vertical, 2)
            .background(badge.tone.color.opacity(0.12), in: .capsule)
        }
    }
}

/// Shared list shell for the read-only In Progress and Ready to Merge tabs.
struct WorkSectionListView: View {
    @Bindable var board: WorkBoardViewModel
    let title: String
    let cards: [Boss_Client_V1_NavigatorCard]
    let emptyTitle: String
    let emptySystemImage: String
    let emptyDescription: String
    let products: [Boss_Client_V1_ProductSummary]
    let onAskCoordinator: (String) -> Void

    @State private var selectedCard: Boss_Client_V1_NavigatorCard?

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
        case .idle where cards.isEmpty, .connecting where cards.isEmpty:
            ProgressView("Loading \(title.lowercased())…")
                .frame(maxWidth: .infinity, maxHeight: .infinity)
        case .failed(let message) where cards.isEmpty:
            ContentUnavailableView {
                Label("Could not load \(title.lowercased())", systemImage: "exclamationmark.triangle")
            } description: {
                Text(message.isEmpty ? "The engine did not answer." : message)
            } actions: {
                Button("Retry") { board.resume() }
            }
        case .upgradeRequired(let message) where cards.isEmpty:
            ContentUnavailableView(
                "Update required",
                systemImage: "arrow.down.app",
                description: Text(message.isEmpty ? "Update Boss iOS to view work items." : message)
            )
        case .unauthorized where cards.isEmpty:
            ContentUnavailableView(
                "Device unpaired",
                systemImage: "lock.slash",
                description: Text("Pair this iPhone again to view work items.")
            )
        default:
            if cards.isEmpty {
                ContentUnavailableView(
                    emptyTitle,
                    systemImage: emptySystemImage,
                    description: Text(emptyDescription)
                )
            } else {
                List {
                    Section {
                        ForEach(cards) { card in
                            Button {
                                selectedCard = card
                            } label: {
                                WorkCardRowView(card: card)
                            }
                            .buttonStyle(.plain)
                            .listRowInsets(EdgeInsets(top: 4, leading: 16, bottom: 4, trailing: 16))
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
