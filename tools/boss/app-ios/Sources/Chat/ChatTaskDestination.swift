import BossChatPresentation
import BossClientProtocol
import Foundation

/// Resolve only exact product slugs and short IDs; the phone API cannot
/// resolve a short ID to an internal ID for items outside its navigator.
enum ChatTaskDestination {
    case card(Boss_Client_V1_NavigatorCard)
    case unknownProduct
    case unavailable

    /// Returns the task reference (`slug/T<n>`) for a `boss-work-item://reveal/...`
    /// URL targeting a task, or `nil` when the URL should be left to the system.
    static func taskReference(from url: URL) -> String? {
        guard let id = CoordinatorChatLinks.workItemID(from: url), id.contains("/T") else {
            return nil
        }
        return id
    }

    /// Looks up the product matching the slug prefix of a `slug/T<n>` reference.
    static func product(
        for id: String, in products: [Boss_Client_V1_ProductSummary]
    ) -> Boss_Client_V1_ProductSummary? {
        let parts = id.split(separator: "/")
        guard parts.count == 2 else { return nil }
        return products.first(where: { !$0.slug.isEmpty && $0.slug == parts[0] })
    }

    /// User-facing message when no product in `products` matched a task link.
    static func missingProductMessage(in products: [Boss_Client_V1_ProductSummary]) -> String {
        if products.isEmpty {
            return "The product list isn't available yet. Try again in a moment."
        }
        if !products.contains(where: { !$0.slug.isEmpty }) {
            return "Update Boss on your Mac to open task links from chat."
        }
        return "Unknown product."
    }

    static func resolve(
        _ id: String, products: [Boss_Client_V1_ProductSummary], cards: [Boss_Client_V1_NavigatorCard]
    ) -> Self {
        let parts = id.split(separator: "/")
        guard let product = product(for: id, in: products) else { return .unknownProduct }
        guard parts[1].first == "T", let number = UInt64(parts[1].dropFirst()),
            let card = cards.first(where: {
                $0.productID == product.productID && $0.hasShortID && $0.shortID == number
            })
        else { return .unavailable }
        return .card(card)
    }
}
