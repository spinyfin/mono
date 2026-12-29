import Foundation
import XCTest

@testable import BossIOS

@MainActor
final class MemoryProductSelectionStore: ProductSelectionStore {
    var productID: String?
    private(set) var writes: [String] = []

    init(_ productID: String? = nil) {
        self.productID = productID
    }

    func load() -> String? { productID }

    func save(_ productID: String) {
        self.productID = productID
        writes.append(productID)
    }
}

@MainActor
final class ProductSelectionStoreTests: XCTestCase {
    func testUserDefaultsChoiceSurvivesStoreRecreation() throws {
        let suiteName = "ProductSelectionStoreTests.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suiteName))
        defer { defaults.removePersistentDomain(forName: suiteName) }
        let store = UserDefaultsProductSelectionStore(defaults: defaults)
        XCTAssertNil(store.load())
        store.save("prod-b")

        let reopenedDefaults = try XCTUnwrap(UserDefaults(suiteName: suiteName))
        let restored = UserDefaultsProductSelectionStore(defaults: reopenedDefaults)
        XCTAssertEqual(restored.load(), "prod-b")
    }
}
