import XCTest
@testable import Boss

/// The "No work items yet" empty state claims the engine has no products, so
/// it may only render once a product list has actually arrived empty. Before
/// that the board area shows a loading state, and a failed first load shows
/// the failure.
@MainActor
final class ProductListLoadTests: XCTestCase {
    private let product = WorkProduct(
        id: "prod_1", name: "Fixture", slug: "fixture", description: "",
        repoRemoteURL: nil, status: "active", createdAt: "1", updatedAt: "1")

    private func makeConnectedModel() -> ChatViewModel {
        let model = ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        model.engine.simulateConnectedForTesting = true
        return model
    }

    private func presentation(_ model: ChatViewModel) -> WorkMainPresentation {
        workMainPresentation(
            load: model.productListLoad,
            activeProductIDs: model.activeProducts.map(\.id),
            selectedProductID: model.selectedProduct?.id)
    }

    private func pendingRequestID(_ model: ChatViewModel) throws -> String {
        var requestID: String?
        if case .loading(let id, _) = model.productListLoad { requestID = id }
        return try XCTUnwrap(requestID, "expected an outstanding product-list request, got \(model.productListLoad)")
    }

    // MARK: presentation

    func testEmptyStateNeedsALoadedEmptyList() {
        let since = Date(timeIntervalSince1970: 100)
        XCTAssertEqual(
            workMainPresentation(load: .notRequested, activeProductIDs: [], selectedProductID: nil),
            .loadingProducts(since: nil))
        XCTAssertEqual(
            workMainPresentation(load: .loading(requestID: "r1", since: since), activeProductIDs: [], selectedProductID: nil),
            .loadingProducts(since: since))
        XCTAssertEqual(
            workMainPresentation(load: .failed(message: "db locked"), activeProductIDs: [], selectedProductID: nil),
            .productsFailed(message: "db locked"))
        XCTAssertEqual(
            workMainPresentation(load: .loaded, activeProductIDs: [], selectedProductID: nil),
            .noProducts)
    }

    func testProductsInHandShowTheBoardWhateverTheLoadState() {
        for load in [ProductListLoad.notRequested, .loading(requestID: nil, since: Date()), .failed(message: "x"), .loaded] {
            XCTAssertEqual(
                workMainPresentation(load: load, activeProductIDs: ["prod_1"], selectedProductID: "prod_1"),
                .board(productID: "prod_1"))
            XCTAssertEqual(
                workMainPresentation(load: load, activeProductIDs: ["prod_1"], selectedProductID: nil),
                .selectProduct)
        }
    }

    func testDesignsShowsFailureAndRetryUntilAnEmptyListArrives() throws {
        let model = makeConnectedModel()
        func designs() -> DesignsProductPresentation {
            DesignsProductPresentation(load: model.productListLoad, hasProducts: !model.activeProducts.isEmpty)
        }
        model.applyEventForTest(.connected)
        XCTAssertEqual(designs(), .loading)
        let requestID = try pendingRequestID(model)
        model.applyEventForTest(.workError(message: "database is locked", requestId: requestID))
        XCTAssertEqual(designs(), .failed(message: "database is locked"))
        XCTAssertEqual(designs().header, "Couldn’t load products")
        model.requestProductList()
        XCTAssertEqual(designs(), .loading)
        XCTAssertEqual(designs().header, "Loading products…")
        model.applyEventForTest(.productsList(products: []))
        XCTAssertEqual(designs(), .noProducts)
        XCTAssertEqual(designs().header, "No products")
    }

    // MARK: view model

    func testBeforeTheEngineConnectsTheBoardAreaIsLoading() {
        let model = ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        XCTAssertEqual(model.productListLoad, .notRequested)
        XCTAssertEqual(presentation(model), .loadingProducts(since: nil))
    }

    func testDelayedEngineReplyKeepsTheLoadingStateUntilTheListArrives() throws {
        let model = makeConnectedModel()
        model.applyEventForTest(.connected)
        _ = try pendingRequestID(model)
        guard case .loadingProducts(let since?) = presentation(model) else {
            return XCTFail("connected with no reply yet must show loading, got \(presentation(model))")
        }

        // Another read before the reply (e.g. a resync) keeps the wait clock.
        model.requestProductList()
        guard case .loading(_, let laterSince) = model.productListLoad else {
            return XCTFail("still loading")
        }
        XCTAssertEqual(laterSince, since)

        model.applyEventForTest(.productsList(products: []))
        XCTAssertEqual(model.productListLoad, .loaded)
        XCTAssertEqual(presentation(model), .noProducts)
    }

    func testDisconnectBeforeTheReplyStaysLoading() throws {
        let model = makeConnectedModel()
        model.applyEventForTest(.connected)
        _ = try pendingRequestID(model)
        model.applyEventForTest(.disconnected)
        guard case .loadingProducts = presentation(model) else {
            return XCTFail("a dropped connection is not an empty product list")
        }
    }

    func testListWithProductsSelectsAndShowsTheBoard() throws {
        let model = makeConnectedModel()
        model.applyEventForTest(.connected)
        model.applyEventForTest(.productsList(products: [product]))
        XCTAssertEqual(presentation(model), .board(productID: product.id))
    }

    func testFailedFirstLoadShowsTheFailureAndRetryReturnsToLoading() throws {
        let model = makeConnectedModel()
        model.applyEventForTest(.connected)
        let requestID = try pendingRequestID(model)

        model.applyEventForTest(.workError(message: "database is locked", requestId: requestID))
        XCTAssertEqual(presentation(model), .productsFailed(message: "database is locked"))
        XCTAssertNil(model.workErrorMessage, "the failure is shown in place, not as a banner as well")

        model.requestProductList()
        guard case .loadingProducts = presentation(model) else {
            return XCTFail("retry must show loading, got \(presentation(model))")
        }
        let retryID = try pendingRequestID(model)
        model.applyEventForTest(.error(message: "engine error", requestId: retryID))
        XCTAssertEqual(presentation(model), .productsFailed(message: "engine error"))
    }

    func testUnrelatedErrorDoesNotFailTheProductLoad() throws {
        let model = makeConnectedModel()
        model.applyEventForTest(.connected)
        _ = try pendingRequestID(model)
        model.applyEventForTest(.workError(message: "something else", requestId: "other"))
        guard case .loadingProducts = presentation(model) else {
            return XCTFail("an error for another request must not end the product load")
        }
    }

    func testFailedRefreshKeepsTheLoadedList() throws {
        let model = makeConnectedModel()
        model.applyEventForTest(.connected)
        model.applyEventForTest(.productsList(products: []))
        model.requestProductList()
        XCTAssertEqual(model.productListLoad, .loaded)
        model.applyEventForTest(.workError(message: "refresh failed", requestId: nil))
        XCTAssertEqual(model.productListLoad, .loaded)
        XCTAssertEqual(presentation(model), .noProducts)
    }
}
