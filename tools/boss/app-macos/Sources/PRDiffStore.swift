import Combine
import Foundation

@MainActor
final class PRDiffReader: ObservableObject {
    enum State: Equatable {
        case idle, loading
        case loaded(PRDiffSnapshot)
        case failed(String)
    }

    let url: String
    @Published private(set) var state: State = .idle
    private(set) var requestID: String?
    private var deadline: Task<Void, Never>?

    init(url: String) { self.url = url }

    func load(refresh: Bool, send: (String, Bool) -> String?) {
        guard requestID == nil else { return }
        state = .loading
        guard let id = send(url, refresh) else {
            state = .failed("Diff request could not be sent. Reconnect and refresh.")
            return
        }
        requestID = id
        deadline = Task { [weak self] in
            do { try await Task.sleep(for: .seconds(90)) } catch { return }
            self?.fail("Diff request timed out. Refresh to try again.", requestID: id)
        }
    }

    func receive(_ diff: PRDiffSnapshot, requestID: String) {
        guard self.requestID == requestID else { return }
        guard PRDiffIdentity.canonicalURL(diff.prUrl) == url else {
            fail("The engine returned a diff for another pull request. Refresh to try again.", requestID: requestID)
            return
        }
        finish(.loaded(diff))
    }

    @discardableResult
    func fail(_ message: String, requestID: String?) -> Bool {
        guard let requestID, self.requestID == requestID else { return false }
        finish(.failed(message))
        return true
    }

    private func finish(_ state: State) {
        deadline?.cancel()
        deadline = nil
        requestID = nil
        self.state = state
    }
}

/// Views retain their readers; closing the last surface releases its content.
/// Only the engine caches patches across openings, keyed by GitHub revisions.
@MainActor
final class PRDiffStore {
    private struct WeakReader { weak var value: PRDiffReader? }
    private var readers: [String: WeakReader] = [:]
    #if canImport(DiffModel)
    let contents = PRFileContentsProvider()
    #endif

    func reader(for url: String) -> PRDiffReader {
        let key = PRDiffIdentity.canonicalURL(url)
        readers = readers.filter { $0.value.value != nil }
        if let reader = readers[key]?.value { return reader }
        let reader = PRDiffReader(url: key)
        readers[key] = WeakReader(value: reader)
        return reader
    }

    func receive(_ diff: PRDiffSnapshot, requestID: String?) {
        guard let requestID else { return }
        for reader in readers.values.compactMap(\.value) {
            reader.receive(diff, requestID: requestID)
        }
    }

    @discardableResult
    func fail(message: String, requestID: String?) -> Bool {
        for reader in readers.values.compactMap(\.value) {
            if reader.fail(message, requestID: requestID) { return true }
        }
        return false
    }

    func disconnect() {
        for reader in readers.values.compactMap(\.value) {
            reader.fail("Connection lost while loading the diff. Reconnect and refresh.", requestID: reader.requestID)
        }
        #if canImport(DiffModel)
        contents.pause()
        #endif
    }

    func resumeContents() {
        #if canImport(DiffModel)
        contents.resume()
        #endif
    }
}

extension EngineClient {
    func sendGetPRDiff(url: String, refresh: Bool) -> String? {
        sendLine(["type": "get_pr_diff", "pr_url": url, "refresh": refresh])
    }

    func sendGetPRFileContents(_ query: PRFileContentsQuery, requestID: String) -> String? {
        sendLine(query.payload, envelopeRequestId: requestID)
    }
}
