import BossChatPresentation
import BossClientProtocol
import XCTest
@testable import BossIOS

final class ChatTaskLinkTests: XCTestCase {
    @MainActor
    func testMarkdownLinks() {
        let id = "boss/T" + "42"
        let url = "boss-work-item://reveal/" + id
        for text in ["See \(id) now", "**\(id)**", "(\(id)),", "\(id) and \(id)"] {
            let result = CoordinatorChatLinks.linkify(text, qualifiedTasksOnly: true)
            XCTAssertTrue(result.contains("[\(id)](\(url))"))
            XCTAssertEqual(result.components(separatedBy: url).count - 1,
                           text.components(separatedBy: id).count - 1)
        }
        for text in ["`\(id)`", "```\n\(id)\n```", "~~~\n\(id)\n~~~",
                     "    \(id)", "[\(id)](https://example.com)", "https://example.com/\(id)",
                     "T" + "42", "boss/P" + "42"] {
            XCTAssertEqual(CoordinatorChatLinks.linkify(text, qualifiedTasksOnly: true), text)
        }
        let parsed = try? PhoneMarkdownParser(plainTextUnopenableLinks: false).attributedString(
            for: CoordinatorChatLinks.linkify("**\(id)** and [web](https://example.com)", qualifiedTasksOnly: true))
        XCTAssertEqual(parsed?.runs.compactMap { $0.link?.scheme }, ["boss-work-item", "https"])
        let web = "[Website](https://example.com)"
        XCTAssertEqual(CoordinatorChatLinks.linkify(web, qualifiedTasksOnly: true), web)
        XCTAssertNil(CoordinatorChatLinks.workItemID(from: URL(string: "https://example.com")!))
    }

    @MainActor
    func testLookupBeforeOpeningBoardDoesNotChangeSelection() async throws {
        let board = WorkBoardViewModel(
            selectionStore: MemoryProductSelectionStore(), transport: FixtureBoardTransport())
        var product = Boss_Client_V1_ProductSummary()
        product.productID = "another-product"
        product.slug = "another"
        let cards = try await board.chatNavigatorCards(productID: product.productID)
        let result = ChatTaskDestination.resolve("another/T" + "1609", products: [product], cards: cards)
        guard case .card(let card) = result else { return XCTFail("Expected a fetched card") }
        XCTAssertEqual(card.productID, product.productID)
        XCTAssertNil(board.selectedProductID)
        XCTAssertNil(board.store)
        XCTAssertTrue(board.hasOwnerQuestions)
    }

    @MainActor
    func testChatLookupResolvesNeedsAttentionTask() async throws {
        let board = WorkBoardViewModel(
            selectionStore: MemoryProductSelectionStore(),
            transport: FixtureBoardTransport(scene: .questionYesNo))
        var product = Boss_Client_V1_ProductSummary()
        product.productID = "prod-mono"
        product.slug = "mono"
        let cards = try await board.chatNavigatorCards(productID: product.productID)
        let id = "mono/T" + "1629"
        guard case .card(let card) = ChatTaskDestination.resolve(
            id, products: [product], cards: cards
        ) else { return XCTFail("Expected a Needs Attention card") }
        XCTAssertEqual(card.rootID, FixtureBoardTransport.questionYesNoRootID)
        XCTAssertEqual(card.section, .needsAttention)
    }

    func testDestinations() {
        var product = Boss_Client_V1_ProductSummary()
        product.productID = "prod-boss"
        product.slug = "boss"
        product.name = "Different display name"
        var card = Boss_Client_V1_NavigatorCard()
        card.rootID = "task-internal"
        card.productID = product.productID
        card.shortID = 42
        let id = "boss/T" + "42"
        switch ChatTaskDestination.resolve(id, products: [product], cards: [card]) {
        case .card(let found): XCTAssertEqual(found.rootID, card.rootID)
        default: XCTFail("Expected the existing detail card")
        }
        if case .unknownProduct = ChatTaskDestination.resolve("unknown/T" + "42", products: [product], cards: [card]) {
        } else { XCTFail("Unknown products must show a message") }
        if case .unavailable = ChatTaskDestination.resolve("boss/T" + "43", products: [product], cards: [card]) {
        } else { XCTFail("Unknown items must show a message") }
        if case .unavailable = ChatTaskDestination.resolve(id, products: [product], cards: []) {
        } else { XCTFail("Absent items must not open an empty sheet") }
    }

    func testTaskReferenceRouting() {
        let qualifiedTask = "boss/T" + "42"
        let qualifiedTaskURL = URL(string: "boss-work-item://reveal/" + qualifiedTask)!
        XCTAssertEqual(ChatTaskDestination.taskReference(from: qualifiedTaskURL), qualifiedTask)

        let webURL = URL(string: "https://example.com/" + qualifiedTask)!
        XCTAssertNil(ChatTaskDestination.taskReference(from: webURL))

        for nonTask in ["T" + "42", "boss/P" + "42", "P" + "42"] {
            let url = URL(string: "boss-work-item://reveal/" + nonTask)!
            XCTAssertNil(ChatTaskDestination.taskReference(from: url), "Expected nil for \(nonTask)")
        }
    }

    func testProductLookupAndMissingProductMessages() {
        var withoutSlug = Boss_Client_V1_ProductSummary()
        withoutSlug.productID = "prod-legacy"
        var withSlug = Boss_Client_V1_ProductSummary()
        withSlug.productID = "prod-boss"
        withSlug.slug = "boss"
        let id = "boss/T" + "42"

        XCTAssertNil(ChatTaskDestination.product(for: id, in: []))
        XCTAssertNil(ChatTaskDestination.product(for: id, in: [withoutSlug]))
        XCTAssertNil(ChatTaskDestination.product(for: "T" + "42", in: [withSlug]))
        XCTAssertEqual(
            ChatTaskDestination.product(for: id, in: [withoutSlug, withSlug])?.productID,
            "prod-boss"
        )

        let emptyMessage = ChatTaskDestination.missingProductMessage(in: [])
        XCTAssertTrue(emptyMessage.contains("product list"), "Unexpected empty message: \(emptyMessage)")

        let legacyMessage = ChatTaskDestination.missingProductMessage(in: [withoutSlug])
        XCTAssertTrue(legacyMessage.contains("Update Boss"), "Unexpected legacy message: \(legacyMessage)")

        XCTAssertEqual(
            ChatTaskDestination.missingProductMessage(in: [withSlug]),
            "Unknown product."
        )
    }
}
