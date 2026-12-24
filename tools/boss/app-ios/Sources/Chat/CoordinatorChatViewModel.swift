import BossClientKit
import BossClientProtocol
import Foundation
import GRPCCore
import Observation

/// State and actions of the coordinator chat tab, for one paired engine.
@MainActor
@Observable
final class CoordinatorChatViewModel {
    /// This phone's own coordinator, or the one the Mac app talks to.
    enum Instance: Hashable {
        case mobile, main

        var title: String { self == .mobile ? "Mobile" : "Main" }
    }

    struct OutboxMessage: Identifiable, Equatable {
        enum State: Equatable {
            case sending
            case sent
            case failed(String)
        }

        /// The client message id, so a retry is the same message to the engine.
        let id: String
        let instanceID: String
        let text: String
        let attachments: [ChatAttachment]
        var state: State = .sending
    }

    enum PermissionAnswer: Equatable {
        case sending(optionID: String)
        case answered
        case failed(String)
    }

    struct ImageKey: Hashable {
        let instanceID: String
        let generationID: String
        let imageID: String
    }

    enum ImageState: Equatable {
        case loading
        case loaded(Data)
        case failed
    }

    static let historyPageSize: UInt32 = 50
    /// Pages one "load earlier" reads while looking for something new to show.
    private static let historyPagesPerLoad = 5

    private(set) var selected: Instance = .mobile
    private(set) var availableInstances: [Instance] = [.mobile, .main]
    private(set) var store: CoordinatorStreamStore

    var draft = ""
    private(set) var attachments: [ChatAttachment] = []
    private(set) var composerError: String?
    private(set) var outbox: [OutboxMessage] = []
    private var refusedAttachments: [UUID: String] = [:]
    private var permissionAnswers: [String: PermissionAnswer] = [:]
    private var images: [ImageKey: ImageState] = [:]

    private(set) var history = ChatHistory()
    private(set) var historyProductID: String?
    private(set) var historyLoading = false
    private(set) var historyError: String?

    @ObservationIgnored private let deviceID: String
    @ObservationIgnored private let transport: any CoordinatorChatTransport
    @ObservationIgnored private var stores: [Instance: CoordinatorStreamStore] = [:]
    @ObservationIgnored private var streamTask: Task<Void, Never>?
    @ObservationIgnored private var instanceTask: Task<Void, Never>?
    @ObservationIgnored private var isActive = false
    /// Bumped when the history being read changes, so late pages are dropped.
    @ObservationIgnored private var historyGeneration = 0

    init(deviceID: String, transport: any CoordinatorChatTransport) {
        self.deviceID = deviceID
        self.transport = transport
        let store = transport.conversation(instanceID: "device:\(deviceID)")
        self.store = store
        self.stores = [.mobile: store]
    }

    var instanceID: String { instanceID(for: selected) }

    private func instanceID(for instance: Instance) -> String {
        instance == .mobile ? "device:\(deviceID)" : "main"
    }

    // MARK: - Following the conversation

    /// Starts following the conversation. Nothing is dialed before this.
    func activate() {
        guard !isActive else { return }
        isActive = true
        run()
        refreshInstances()
    }

    /// Catches up from the cursor, after the app returns to the foreground or
    /// the network path changes.
    func resume() {
        guard isActive else { return }
        switch store.status {
        // `restart()` does nothing once a run has ended.
        case .idle, .failed, .upgradeRequired: run()
        case .connecting, .live, .unauthorized: store.restart()
        }
        refreshInstances()
    }

    func stop() {
        isActive = false
        streamTask?.cancel()
        instanceTask?.cancel()
    }

    private func run() {
        streamTask?.cancel()
        let store = store
        streamTask = Task { await store.run() }
    }

    /// The engine lists no instance for this phone while remote instances are
    /// switched off, and then answers for `main` whatever is asked.
    @discardableResult
    func refreshInstances() -> Task<Void, Never> {
        instanceTask?.cancel()
        let task = Task {
            // A failure keeps the choices as they were; the stream says why.
            guard let instances = try? await transport.listInstances(), !Task.isCancelled else { return }
            let hasMobile = instances.contains { $0.instanceID == instanceID(for: .mobile) }
            availableInstances = hasMobile ? [.mobile, .main] : [.main]
            if !hasMobile { select(.main) }
        }
        instanceTask = task
        return task
    }

    func select(_ instance: Instance) {
        guard instance != selected, availableInstances.contains(instance) else { return }
        streamTask?.cancel()
        selected = instance
        let next = stores[instance] ?? transport.conversation(instanceID: instanceID)
        stores[instance] = next
        store = next
        composerError = nil
        resetHistory()
        if isActive { run() }
    }

    // MARK: - Timeline

    var rows: [ChatRow] {
        history.rows(excluding: store.projection.items) + ChatTimeline.liveRows(store.projection)
    }

    /// Messages sent from here that the conversation does not show yet.
    var pendingMessages: [OutboxMessage] {
        let echoed = echoedMessageIDs
        return outbox.filter { $0.instanceID == instanceID && !echoed.contains($0.id) }
    }

    var echoedMessageIDs: Set<String> {
        Set(
            store.projection.items.compactMap { item in
                guard case .message(let message) = item.body, message.hasClientMessageID else { return nil }
                return message.clientMessageID
            })
    }

    /// Forgets sent messages once the conversation has them.
    func pruneOutbox() {
        let echoed = echoedMessageIDs
        outbox.removeAll { echoed.contains($0.id) }
    }

    // MARK: - Composer

    private var trimmedDraft: String {
        draft.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    /// What is wrong with each attachment, shown on its chip.
    var attachmentProblems: [UUID: String] {
        ChatAttachmentPreparer.problems(attachments).merging(refusedAttachments) { local, _ in local }
    }

    var canSend: Bool {
        (!trimmedDraft.isEmpty || !attachments.isEmpty) && attachmentProblems.isEmpty
    }

    func addAttachment(_ data: Data) async {
        // Converting a large photo takes long enough to stall scrolling.
        let attachment = await Task.detached { ChatAttachmentPreparer.prepare(data) }.value
        composerError = nil
        attachments.append(attachment)
    }

    func removeAttachment(_ id: UUID) {
        attachments.removeAll { $0.id == id }
        // The engine checks again on the next send.
        refusedAttachments = [:]
    }

    func reportUnreadablePhoto() {
        composerError = "Could not read that photo."
    }

    @discardableResult
    func send() -> Task<Void, Never>? {
        guard canSend else { return nil }
        let message = OutboxMessage(
            id: UUID().uuidString.lowercased(),
            instanceID: instanceID,
            text: trimmedDraft,
            attachments: attachments)
        pruneOutbox()
        outbox.append(message)
        draft = ""
        attachments = []
        refusedAttachments = [:]
        composerError = nil
        return Task { await deliver(message) }
    }

    @discardableResult
    func retry(_ id: String) -> Task<Void, Never>? {
        guard let index = outbox.firstIndex(where: { $0.id == id }), case .failed = outbox[index].state
        else { return nil }
        outbox[index].state = .sending
        let message = outbox[index]
        return Task { await deliver(message) }
    }

    func discard(_ id: String) {
        outbox.removeAll { $0.id == id }
    }

    private func deliver(_ message: OutboxMessage) async {
        var request = Boss_Client_V1_SendMessageRequest()
        request.instanceID = message.instanceID
        request.clientMessageID = message.id
        request.text = message.text
        var uploading: Int?
        do {
            for (index, attachment) in message.attachments.enumerated() {
                uploading = index
                var upload = Boss_Client_V1_UploadChatImageRequest()
                upload.instanceID = message.instanceID
                upload.clientUploadID = "\(message.id)-\(index)"
                upload.image.data = attachment.data
                upload.image.mimeType = attachment.mimeType
                upload.image.filename = attachment.filename
                var input = Boss_Client_V1_ChatImageInput()
                input.uploadedImageID = try await transport.uploadImage(upload).imageID
                request.images.append(input)
            }
            uploading = nil
            try await transport.sendMessage(request)
            setState(.sent, of: message.id)
        } catch let error as RPCError where error.code == .invalidArgument {
            restore(message, refused: error, uploading: uploading)
        } catch {
            setState(.failed(Self.describe(error)), of: message.id)
        }
    }

    private func setState(_ state: OutboxMessage.State, of id: String) {
        guard let index = outbox.firstIndex(where: { $0.id == id }) else { return }
        outbox[index].state = state
    }

    /// The engine refused the content itself, so it goes back to the composer
    /// to be changed.
    private func restore(_ message: OutboxMessage, refused error: RPCError, uploading: Int?) {
        guard outbox.contains(where: { $0.id == message.id }) else { return }
        discard(message.id)
        draft = [message.text, draft].filter { !$0.isEmpty }.joined(separator: "\n")
        attachments = message.attachments + attachments
        guard let reasons = ChatAttachmentPreparer.rejections(in: error.message) else {
            composerError = Self.describe(error)
            return
        }
        for (index, reason) in reasons {
            // An upload carries one image, so the engine always calls it 0.
            let position = uploading ?? index
            if message.attachments.indices.contains(position) {
                refusedAttachments[message.attachments[position].id] = reason
            } else {
                composerError = reason
            }
        }
    }

    // MARK: - Permissions

    private func permissionKey(_ requestID: String, generationID: String) -> String {
        "\(instanceID)/\(generationID)/\(requestID)"
    }

    func permissionAnswer(_ requestID: String, generationID: String) -> PermissionAnswer? {
        permissionAnswers[permissionKey(requestID, generationID: generationID)]
    }

    @discardableResult
    func answerPermission(_ requestID: String, optionID: String, generationID: String) -> Task<Void, Never>? {
        let key = permissionKey(requestID, generationID: generationID)
        switch permissionAnswers[key] {
        case .sending, .answered: return nil
        case .failed, nil: break
        }
        permissionAnswers[key] = .sending(optionID: optionID)
        var request = Boss_Client_V1_AnswerPermissionRequest()
        request.instanceID = instanceID
        request.generationID = generationID
        request.requestID = requestID
        request.optionID = optionID
        return Task { [request] in
            do {
                try await transport.answerPermission(request)
                permissionAnswers[key] = .answered
            } catch let error as RPCError where error.code == .alreadyExists {
                // Answered from somewhere else; the stream will say how.
                permissionAnswers[key] = .answered
            } catch let error as RPCError where error.code == .failedPrecondition {
                permissionAnswers[key] = .failed("This request is no longer open.")
            } catch {
                permissionAnswers[key] = .failed(Self.describe(error))
            }
        }
    }

    // MARK: - History

    /// Narrows the earlier sessions read back to one product.
    func selectHistoryProduct(_ productID: String?) {
        guard productID != historyProductID else { return }
        historyProductID = productID
        resetHistory()
        loadOlder()
    }

    private func resetHistory() {
        historyGeneration += 1
        history = ChatHistory()
        historyError = nil
        historyLoading = false
    }

    @discardableResult
    func loadOlder() -> Task<Void, Never>? {
        guard isActive, !historyLoading, !history.isExhausted else { return nil }
        historyLoading = true
        historyError = nil
        let generation = historyGeneration
        return Task { await readHistory(generation: generation) }
    }

    /// Reads until a page adds a row: the newest page is mostly the
    /// conversation already on screen.
    private func readHistory(generation: Int) async {
        defer {
            if generation == historyGeneration { historyLoading = false }
        }
        for _ in 0..<Self.historyPagesPerLoad {
            guard generation == historyGeneration else { return }
            var request = Boss_Client_V1_ListHistoryRequest()
            request.instanceID = instanceID
            request.pageSize = Self.historyPageSize
            request.pageToken = history.nextPageToken
            if let historyProductID { request.productID = historyProductID }
            do {
                let response = try await transport.history(request)
                guard generation == historyGeneration else { return }
                let before = history.rows(excluding: store.projection.items).count
                history.merge(response)
                if history.isExhausted { return }
                if history.rows(excluding: store.projection.items).count > before { return }
            } catch {
                guard generation == historyGeneration else { return }
                // A page token the engine no longer takes: start over next time.
                if (error as? RPCError)?.code == .invalidArgument { history = ChatHistory() }
                historyError = Self.describe(error)
                return
            }
        }
    }

    // MARK: - Images

    func imageState(_ key: ImageKey) -> ImageState? { images[key] }

    @discardableResult
    func loadImage(_ key: ImageKey) -> Task<Void, Never>? {
        switch images[key] {
        case .loading, .loaded: return nil
        case .failed, nil: break
        }
        // Sessions without a chat generation have no image store to ask.
        guard !key.generationID.isEmpty else {
            images[key] = .failed
            return nil
        }
        images[key] = .loading
        return Task {
            do {
                images[key] = .loaded(
                    try await transport.imageData(
                        instanceID: key.instanceID, generationID: key.generationID, imageID: key.imageID))
            } catch {
                images[key] = .failed
            }
        }
    }

    static func describe(_ error: any Error) -> String {
        guard let rpc = error as? RPCError else { return "Could not reach the engine." }
        switch rpc.code {
        case .unavailable, .resourceExhausted, .deadlineExceeded:
            return "Could not reach the engine."
        default:
            return rpc.message.isEmpty ? "The engine refused the request." : rpc.message
        }
    }
}
