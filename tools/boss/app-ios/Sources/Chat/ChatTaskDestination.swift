import BossClientProtocol

/// Resolve only exact product slugs and short IDs; the phone API cannot
/// resolve a short ID to an internal ID for items outside its navigator.
enum ChatTaskDestination {
    case card(Boss_Client_V1_NavigatorCard)
    case unknownProduct
    case unavailable

    static func resolve(
        _ id: String, products: [Boss_Client_V1_ProductSummary], cards: [Boss_Client_V1_NavigatorCard]
    ) -> Self {
        let parts = id.split(separator: "/")
        guard parts.count == 2, let product = products.first(where: { !$0.slug.isEmpty && $0.slug == parts[0] })
        else { return .unknownProduct }
        guard parts[1].first == "T", let number = UInt64(parts[1].dropFirst()),
            let card = cards.first(where: {
                $0.productID == product.productID && $0.hasShortID && $0.shortID == number
            })
        else { return .unavailable }
        return .card(card)
    }
}
