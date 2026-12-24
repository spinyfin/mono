import BossClientKit
import BossClientProtocol
import SwiftUI

/// Compact read-only card row shared by In Progress and Ready to Merge lists.
struct WorkCardRowView: View {
    let card: Boss_Client_V1_NavigatorCard

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                if let shortID = WorkPresentation.shortIDLabel(card.shortID) {
                    Text(shortID)
                        .font(.caption.monospacedDigit().weight(.semibold))
                        .foregroundStyle(.secondary)
                }
                Text(card.title.isEmpty ? "Untitled" : card.title)
                    .font(.body.weight(.medium))
                    .foregroundStyle(.primary)
                    .lineLimit(2)
                Spacer(minLength: 0)
            }

            if !card.reasonLabel.isEmpty {
                Text(card.reasonLabel)
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
                    .lineLimit(2)
            }

            if hasMetadataRow {
                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: 6) {
                        if let activity = card.activities.first {
                            activityChip(activity, extraCount: max(0, card.activities.count - 1))
                        }
                        if let ciBadge = WorkPresentation.ciBadge(card.ciStatus) {
                            StatusBadgeView(badge: ciBadge)
                        }
                        if let mergeBadge = WorkPresentation.mergeBadge(card.mergeReadiness, tone: card.mergeReadinessTone) {
                            StatusBadgeView(badge: mergeBadge)
                        }
                        if WorkPresentation.safeWebURL(card.prURL) != nil {
                            StatusBadgeView(
                                badge: .init(
                                    label: WorkPresentation.prLinkLabel(card.prURL),
                                    systemImage: "arrow.up.right.square",
                                    tone: .info
                                )
                            )
                        }
                    }
                }
            }
        }
        .padding(.vertical, 4)
        .accessibilityElement(children: .combine)
    }

    private var hasMetadataRow: Bool {
        !card.activities.isEmpty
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

    var body: some View {
        HStack(spacing: 4) {
            Image(systemName: badge.systemImage)
                .font(.caption2)
            Text(badge.label)
                .font(.caption2.weight(.medium))
                .lineLimit(1)
        }
        .foregroundStyle(badge.tone.color)
        .padding(.horizontal, 8)
        .padding(.vertical, 3)
        .background(badge.tone.color.opacity(0.12), in: .capsule)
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
                    if case .failed(let message) = board.status {
                        Section {
                            HStack(spacing: 8) {
                                Image(systemName: "exclamationmark.triangle.fill")
                                    .foregroundStyle(.orange)
                                Text(message.isEmpty ? "Updates paused." : message)
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                                Spacer(minLength: 0)
                                Button("Retry") { board.resume() }
                                    .font(.caption)
                            }
                        }
                    } else if board.status == .connecting {
                        Section {
                            HStack(spacing: 8) {
                                ProgressView().controlSize(.small)
                                Text("Reconnecting…")
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                            }
                        }
                    }
                    Section {
                        ForEach(cards) { card in
                            Button {
                                selectedCard = card
                            } label: {
                                WorkCardRowView(card: card)
                            }
                            .buttonStyle(.plain)
                        }
                    }
                }
#if os(iOS)
                .listStyle(.insetGrouped)
#endif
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
