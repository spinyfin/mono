import BossClientProtocol
import SwiftUI

/// The header pill that switches between the phone's coordinator and `main`.
struct InstancePickerMenu: View {
    let chat: CoordinatorChatViewModel

    var body: some View {
        Menu {
            Picker(
                "Coordinator",
                selection: Binding(get: { chat.selected }, set: { chat.select($0) })
            ) {
                ForEach(chat.availableInstances, id: \.self) { instance in
                    Text(instance.title).tag(instance)
                }
            }
        } label: {
            ChatHeaderPill(title: chat.selected.title, systemImage: "bubble.left.and.text.bubble.right")
        }
        .accessibilityLabel("Coordinator: \(chat.selected.title)")
    }
}

/// Chooses which product's earlier sessions scrolling back reads. The engine
/// filters history by product; the live conversation is never filtered.
struct HistoryProductMenu: View {
    let chat: CoordinatorChatViewModel
    let products: [Boss_Client_V1_ProductSummary]

    var body: some View {
        Menu {
            Picker(
                "History",
                selection: Binding(get: { chat.historyProductID }, set: { chat.selectHistoryProduct($0) })
            ) {
                Text("All products").tag(String?.none)
                ForEach(products, id: \.productID) { product in
                    Text(product.name).tag(String?.some(product.productID))
                }
            }
        } label: {
            ChatHeaderPill(title: "History: \(selectedName)", systemImage: "clock.arrow.circlepath")
        }
    }

    private var selectedName: String {
        guard let productID = chat.historyProductID else { return "All products" }
        return products.first { $0.productID == productID }?.name ?? "One product"
    }
}

private struct ChatHeaderPill: View {
    let title: String
    let systemImage: String

    var body: some View {
        HStack(spacing: 4) {
            Image(systemName: systemImage)
            Text(title).lineLimit(1)
            Image(systemName: "chevron.down")
                .font(.caption2)
        }
        .font(.footnote.weight(.medium))
        .padding(.horizontal, 10)
        .padding(.vertical, 6)
        .background(.quaternary.opacity(0.6), in: .capsule)
    }
}
