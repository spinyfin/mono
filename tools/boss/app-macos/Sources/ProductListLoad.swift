import SwiftUI

/// Whether the app has heard the engine's answer to "which products exist".
/// An empty `products` array alone cannot say "there are no products": it is
/// also what the app holds before the engine has replied, and at launch the
/// engine can accept the connection several seconds before it answers its
/// first request.
enum ProductListLoad: Equatable {
    /// No `list_products` has been sent yet (engine not connected).
    case notRequested
    /// A `list_products` is in flight; `requestID` is the latest one sent.
    case loading(requestID: String?, since: Date)
    /// At least one product list has arrived, possibly empty.
    case loaded
    /// The first load failed with the engine's message.
    case failed(message: String)

    var isLoaded: Bool { self == .loaded }

    /// A newer request keeps the original wait clock so the elapsed time
    /// shown covers the whole wait, across reconnects.
    func requested(requestID: String?, at now: Date = Date()) -> ProductListLoad {
        switch self {
        case .loaded:
            return .loaded
        case .loading(_, let since):
            return .loading(requestID: requestID, since: since)
        case .notRequested, .failed:
            return .loading(requestID: requestID, since: now)
        }
    }

    /// Only the outstanding first load can fail; a failed refresh of an
    /// already-loaded list keeps the list it has.
    func failing(requestID: String?, message: String) -> ProductListLoad? {
        guard case .loading(let pending?, _) = self, pending == requestID else { return nil }
        return .failed(message: message)
    }
}

/// What `ContentView.workMainContent` shows.
enum WorkMainPresentation: Equatable {
    /// No product list yet; the view's connection state picks the wording.
    case loadingProducts(since: Date?)
    case productsFailed(message: String)
    /// The engine reported zero active products.
    case noProducts
    case selectProduct
    case board(productID: String)
}

/// Products already in hand are a definitive answer on their own (a later
/// refresh may still be in flight or have failed). The empty state needs a
/// loaded product list that is empty. `selectedProductID` is the selected
/// product that resolves to a known row, or `nil`.
func workMainPresentation(
    load: ProductListLoad,
    activeProductIDs: [String],
    selectedProductID: String?
) -> WorkMainPresentation {
    if !activeProductIDs.isEmpty {
        if let selectedProductID {
            return .board(productID: selectedProductID)
        }
        return .selectProduct
    }
    switch load {
    case .loaded:
        return .noProducts
    case .failed(let message):
        return .productsFailed(message: message)
    case .loading(_, let since):
        return .loadingProducts(since: since)
    case .notRequested:
        return .loadingProducts(since: nil)
    }
}

/// What the Work sidebar column shows in Navigator mode.
enum NavigatorSidebarPresentation: Equatable {
    case list
    case loading
    /// Nothing to list; the main area says why.
    case empty
}

/// The navigator list is mounted only for a selected product whose board has
/// loaded, so it never reports empty sections for work it has not heard about.
func navigatorSidebarPresentation(
    main: WorkMainPresentation,
    isBoardLoaded: (String) -> Bool
) -> NavigatorSidebarPresentation {
    switch main {
    case .board(let productID):
        return isBoardLoaded(productID) ? .list : .loading
    case .loadingProducts:
        return .loading
    case .productsFailed, .noProducts, .selectProduct:
        return .empty
    }
}

/// Stands in for the work board until the engine has said which products
/// exist.
struct ProductListLoadingView: View {
    let isConnected: Bool
    let since: Date?
    var supervisionState: EngineSupervisionState = .running
    var isRestarting: Bool = false
    var onRestart: (() -> Void)? = nil

    var body: some View {
        VStack(spacing: 12) {
            if !isConnected, isRestarting || supervisionState != .running {
                disconnectedStatusContent
            } else {
                ProgressView()
                    .controlSize(.large)
                Text(isConnected ? "Loading products…" : "Connecting…")
                    .font(.title3.weight(.semibold))
                if let since {
                    TimelineView(.periodic(from: .now, by: 1)) { context in
                        Text(BoardLoadingView.detailText(
                            elapsed: context.date.timeIntervalSince(since), progress: nil))
                            .font(.callout)
                            .foregroundStyle(.secondary)
                            .monospacedDigit()
                    }
                }
            }
        }
        .padding(24)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .center)
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("products-loading")
    }

    @ViewBuilder
    private var disconnectedStatusContent: some View {
        if isRestarting {
            ProgressView()
                .controlSize(.large)
            Text("Restarting Boss engine…")
                .font(.title3.weight(.semibold))
            Text("Terminating any unresponsive engine process and starting a fresh instance.")
                .font(.callout)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
                .frame(maxWidth: 460)
        } else {
            switch supervisionState {
            case .restarting(let attempt, let retryAfter):
                ProgressView()
                    .controlSize(.large)
                Text("Retrying Boss engine connection…")
                    .font(.title3.weight(.semibold))
                Text("Retry attempt \(attempt) in \(Int(retryAfter))s. Waiting for the engine socket to become reachable.")
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .multilineTextAlignment(.center)
                    .frame(maxWidth: 460)
                if let onRestart {
                    Button("Restart engine", action: onRestart)
                        .buttonStyle(.bordered)
                }
            case .restartFailed(let attempt, let message, let willRetry):
                Image(systemName: "exclamationmark.triangle.fill")
                    .font(.system(size: 32))
                    .foregroundStyle(.orange)
                Text(attempt.map { "Engine launch attempt \($0) failed" } ?? "Boss engine failed to start")
                    .font(.title3.weight(.semibold))
                Text(message)
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .multilineTextAlignment(.center)
                    .textSelection(.enabled)
                    .frame(maxWidth: 520)
                Text(
                    willRetry
                        ? "Retrying automatically with backoff. You can also restart the engine now."
                        : "Click Restart engine to try again."
                )
                    .font(.caption)
                    .foregroundStyle(.tertiary)
                    .multilineTextAlignment(.center)
                if let onRestart {
                    Button("Restart engine", action: onRestart)
                        .buttonStyle(.borderedProminent)
                }
            case .gaveUp(let attempts, let lastError):
                Image(systemName: "exclamationmark.octagon.fill")
                    .font(.system(size: 32))
                    .foregroundStyle(.red)
                Text("Could not connect to Boss engine")
                    .font(.title3.weight(.semibold))
                if let lastError, !lastError.isEmpty {
                    Text(lastError)
                        .font(.callout)
                        .foregroundStyle(.secondary)
                        .multilineTextAlignment(.center)
                        .textSelection(.enabled)
                        .frame(maxWidth: 520)
                }
                Text("Automatic retries stopped after \(attempts) attempts. Click Restart engine to try again.")
                    .font(.caption)
                    .foregroundStyle(.tertiary)
                    .multilineTextAlignment(.center)
                if let onRestart {
                    Button("Restart engine", action: onRestart)
                        .buttonStyle(.borderedProminent)
                }
            case .running:
                EmptyView()
            }
        }
    }
}

struct ProductListFailedView: View {
    let message: String
    let isConnected: Bool
    let retry: () -> Void

    var body: some View {
        VStack(spacing: 10) {
            Text("Couldn’t load products")
                .font(.title3.weight(.semibold))
            Text(message)
                .font(.callout)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
                .textSelection(.enabled)
            Button("Retry", action: retry)
                .disabled(!isConnected)
        }
        .padding(24)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .center)
        .accessibilityIdentifier("products-failed")
    }
}

/// Product-list status shared by the Designs sidebar header and body.
enum DesignsProductPresentation: Equatable {
    case loading
    case failed(message: String)
    case noProducts
    case products

    init(load: ProductListLoad, hasProducts: Bool) {
        if hasProducts {
            self = .products
            return
        }
        switch load {
        case .notRequested, .loading:
            self = .loading
        case .failed(let message):
            self = .failed(message: message)
        case .loaded:
            self = .noProducts
        }
    }

    var header: String {
        switch self {
        case .loading: "Loading products…"
        case .failed: "Couldn’t load products"
        case .noProducts: "No products"
        case .products: "Products"
        }
    }
}
