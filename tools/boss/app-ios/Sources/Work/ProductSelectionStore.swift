import Foundation

@MainActor
protocol ProductSelectionStore {
    func load() -> String?
    func save(_ productID: String)
}

/// A phone-local preference, independent of pairing and the Mac's selection.
@MainActor
struct UserDefaultsProductSelectionStore: ProductSelectionStore {
    private let defaults: UserDefaults
    private let key = "work.selectedProductID"

    init(defaults: UserDefaults = .standard) {
        self.defaults = defaults
    }

    func load() -> String? {
        defaults.string(forKey: key)
    }

    func save(_ productID: String) {
        defaults.set(productID, forKey: key)
    }
}
