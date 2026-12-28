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

    enum StopState: Equatable {
        case stopping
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

    /// Ties a stop state to the generation it was issued against.
    private struct StopRecord: Equatable {
        let generationID: String
        var state: StopState
    }

    /// What one coordinator's composer holds.
    private struct Composer {
        var draft = ""
        var attachments: [ChatAttachment] = []
        var error: String?
        var refusedAttachments: [UUID: String] = [:]
    }

    /// Earlier sessions read back under one view revision. A clear or restore
    /// moves the revision on, and pages read before it no longer apply.
    private struct LoadedHistory {
        var revision: UInt64 = 0
        var pages = ChatHistory()
        var isLoading = false
        var error: String?
    }

    static let historyPageSize: UInt32 = 50
    /// Pages one "load earlier" reads while looking for something new to show.
    private static let historyPagesPerLoad = 5

    private(set) var selected: Instance = .mobile
    private(set) var availableInstances: [Instance] = [.mobile, .main]
    private(set) var store: CoordinatorStreamStore

    private var composers: [Instance: Composer] = [:]
    private(set) var outbox: [OutboxMessage] = []
    private var permissionAnswers: [String: PermissionAnswer] = [:]
    private var stopStates: [Instance: StopRecord] = [:]
    private var images: [ImageKey: ImageState] = [:]

    private var loadedHistory = LoadedHistory()
    private(set) var historyProductID: String?
    private(set) var supportsClearing = false
    private var clearErrors: [Instance: String] = [:]

    @ObservationIgnored private let deviceID: String
    @ObservationIgnored private let transport: any CoordinatorChatTransport
    @ObservationIgnored private var stores: [Instance: CoordinatorStreamStore] = [:]
    @ObservationIgnored private var streamTask: Task<Void, Never>?
    @ObservationIgnored private var instanceTask: Task<Void, Never>?
    /// Unfinished sends by message id. Each yields whether the engine took it.
    @ObservationIgnored private var deliveries: [String: Task<Bool, Never>] = [:]
    /// The message last handed to delivery, by instance id.
    @ObservationIgnored private var lastSubmitted: [String: String] = [:]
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
        // Otherwise a send could redial with the credentials just given up.
        for delivery in deliveries.values { delivery.cancel() }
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
            await refreshClearSupport()
            let hasMobile = instances.contains { $0.instanceID == instanceID(for: .mobile) }
            availableInstances = hasMobile ? [.mobile, .main] : [.main]
            if !hasMobile {
                moveMobileComposerToMain()
                select(.main)
            }
        }
        instanceTask = task
        return task
    }

    /// Read from the handshake, so it is only known once a call has connected.
    func refreshClearSupport() async {
        supportsClearing = await transport.supportsClearing()
    }

    func select(_ instance: Instance) {
        guard instance != selected, availableInstances.contains(instance) else { return }
        streamTask?.cancel()
        selected = instance
        let next = stores[instance] ?? transport.conversation(instanceID: instanceID)
        stores[instance] = next
        store = next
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

    var draft: String {
        get { composers[selected]?.draft ?? "" }
        set { composers[selected, default: Composer()].draft = newValue }
    }

    var attachments: [ChatAttachment] { composers[selected]?.attachments ?? [] }

    var composerError: String? { composers[selected]?.error }

    /// Inserts a contextual prompt into the active composer without dropping
    /// any text the user has already typed.
    func prefillDraft(_ text: String) {
        let addition = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !addition.isEmpty else { return }
        let existing = draft
        if existing.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            draft = text
        } else if existing.hasSuffix("\n") {
            draft = existing + text
        } else {
            draft = existing + "\n" + text
        }
    }

    private var trimmedDraft: String {
        draft.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    /// What is wrong with each attachment, shown on its chip.
    var attachmentProblems: [UUID: String] {
        ChatAttachmentPreparer.problems(attachments)
            .merging(composers[selected]?.refusedAttachments ?? [:]) { local, _ in local }
    }

    var canSend: Bool {
        (!trimmedDraft.isEmpty || !attachments.isEmpty) && attachmentProblems.isEmpty
    }

    /// `instance` while the engine still offers it, otherwise `main`, which
    /// answers for whatever is missing.
    private func offered(_ instance: Instance) -> Instance {
        availableInstances.contains(instance) ? instance : .main
    }

    func addAttachment(_ data: Data) async {
        let instance = selected
        composers[instance, default: Composer()].error = nil
        await attach(data, to: instance)
    }

    /// Adds one picker batch, reporting what could not be read once it is done.
    /// The photos stay with the coordinator selected when they were picked.
    func addAttachments(_ loads: [@MainActor () async -> Data?]) async {
        let instance = selected
        composers[instance, default: Composer()].error = nil
        var unreadable = 0
        for load in loads {
            if let data = await load() {
                await attach(data, to: instance)
            } else {
                unreadable += 1
            }
        }
        guard unreadable > 0 else { return }
        composers[offered(instance), default: Composer()].error =
            unreadable == 1 ? "Could not read that photo." : "Could not read \(unreadable) photos."
    }

    private func attach(_ data: Data, to instance: Instance) async {
        // Converting a large photo takes long enough to stall scrolling.
        let attachment = await Task.detached { ChatAttachmentPreparer.prepare(data) }.value
        composers[offered(instance), default: Composer()].attachments.append(attachment)
    }

    func removeAttachment(_ id: UUID) {
        composers[selected]?.attachments.removeAll { $0.id == id }
        // The engine checks again on the next send.
        composers[selected]?.refusedAttachments = [:]
    }

    private func moveMobileComposerToMain() {
        guard let mobile = composers.removeValue(forKey: .mobile) else { return }
        var main = composers[.main] ?? Composer()
        main.draft = [main.draft, mobile.draft].filter { !$0.isEmpty }.joined(separator: "\n")
        main.attachments += mobile.attachments
        main.refusedAttachments.merge(mobile.refusedAttachments) { current, _ in current }
        main.error = main.error ?? mobile.error
        composers[.main] = main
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
        composers[selected] = nil
        return submit(message)
    }

    @discardableResult
    func retry(_ id: String) -> Task<Void, Never>? {
        guard let index = outbox.firstIndex(where: { $0.id == id }), case .failed = outbox[index].state
        else { return nil }
        outbox[index].state = .sending
        return submit(outbox[index])
    }

    func discard(_ id: String) {
        outbox.removeAll { $0.id == id }
    }

    /// Delivers after the message submitted before it to the same instance, so
    /// a short follow-up cannot overtake one still uploading. If that one does
    /// not go through, this one is held for the person to retry in order.
    private func submit(_ message: OutboxMessage) -> Task<Void, Never> {
        let previous = lastSubmitted[message.instanceID].flatMap { deliveries[$0] }
        lastSubmitted[message.instanceID] = message.id
        let delivery = Task {
            defer { deliveries[message.id] = nil }
            if let previous, await !previous.value {
                setState(.failed("Not sent: the message before it did not go through."), of: message.id)
                return false
            }
            return await deliver(message)
        }
        deliveries[message.id] = delivery
        return Task { _ = await delivery.value }
    }

    private func deliver(_ message: OutboxMessage) async -> Bool {
        var request = Boss_Client_V1_SendMessageRequest()
        request.instanceID = message.instanceID
        request.clientMessageID = message.id
        request.text = message.text
        var uploading: Int?
        do {
            for (index, attachment) in message.attachments.enumerated() {
                var input = Boss_Client_V1_ChatImageInput()
                if let uploadedImageID = attachment.uploadedImageID {
                    input.uploadedImageID = uploadedImageID
                } else {
                    uploading = index
                    var upload = Boss_Client_V1_UploadChatImageRequest()
                    upload.instanceID = message.instanceID
                    upload.clientUploadID = "\(message.id)-\(index)"
                    upload.image.data = attachment.data
                    upload.image.mimeType = attachment.mimeType
                    upload.image.filename = attachment.filename
                    try Task.checkCancellation()
                    input.uploadedImageID = try await transport.uploadImage(upload).imageID
                }
                request.images.append(input)
            }
            uploading = nil
            try Task.checkCancellation()
            try await transport.sendMessage(request)
            setState(.sent, of: message.id)
            return true
        } catch let error as RPCError where error.code == .invalidArgument {
            restore(message, refused: error, uploading: uploading)
        } catch {
            setState(.failed(Self.describe(error)), of: message.id)
        }
        return false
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
        // Back to the composer it was sent from, whichever is showing now.
        let instance = offered(message.instanceID == instanceID(for: .main) ? .main : .mobile)
        var composer = composers[instance] ?? Composer()
        defer { composers[instance] = composer }
        composer.draft = [message.text, composer.draft].filter { !$0.isEmpty }.joined(separator: "\n")
        composer.attachments = message.attachments + composer.attachments
        guard let reasons = ChatAttachmentPreparer.rejections(in: error.message) else {
            composer.error = Self.describe(error)
            return
        }
        for (index, reason) in reasons {
            // An upload carries one image, so the engine always calls it 0.
            let position = uploading ?? index
            if message.attachments.indices.contains(position) {
                composer.refusedAttachments[message.attachments[position].id] = reason
            } else {
                composer.error = reason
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

    // MARK: - Stopping a turn

    private static func isStoppablePhase(_ phase: Boss_Client_V1_ConversationPhase) -> Bool {
        switch phase {
        case .working, .waitingForPermission: true
        default: false
        }
    }

    private func projection(for instance: Instance) -> ConversationProjection {
        (instance == selected ? store : (stores[instance] ?? store)).projection
    }

    private func clearStaleStopState(for instance: Instance, projection: ConversationProjection) {
        guard let record = stopStates[instance] else { return }
        guard let epochID = projection.epochID, !epochID.isEmpty, record.generationID == epochID else {
            stopStates[instance] = nil
            return
        }
        if case .failed = record.state, !Self.isStoppablePhase(projection.state.phase) {
            stopStates[instance] = nil
        }
    }

    private func watchStopState(for instance: Instance) {
        guard let store = stores[instance] else { return }
        withObservationTracking {
            _ = store.projection.epochID
            _ = store.projection.state.phase
        } onChange: { [weak self] in
            Task { @MainActor [weak self] in
                guard let self, let store = self.stores[instance] else { return }
                self.clearStaleStopState(for: instance, projection: store.projection)
                if self.stopStates[instance] != nil {
                    self.watchStopState(for: instance)
                }
            }
        }
    }

    var stopState: StopState? {
        guard let record = stopStates[selected],
            let generationID = store.projection.epochID,
            record.generationID == generationID,
            Self.isStoppablePhase(store.projection.state.phase)
        else { return nil }
        return record.state
    }

    var isStopping: Bool {
        stopState == .stopping || store.projection.state.cancelRequested
    }

    var canStopTurn: Bool {
        Self.isStoppablePhase(store.projection.state.phase)
            && !store.projection.state.cancelRequested
            && !(store.projection.epochID ?? "").isEmpty
    }

    @discardableResult
    func stopTurn() -> Task<Void, Never>? {
        let instance = selected
        guard canStopTurn,
            let generationID = store.projection.epochID,
            !generationID.isEmpty
        else { return nil }
        if let existing = stopStates[instance],
            existing.generationID == generationID,
            existing.state == .stopping
        {
            return nil
        }
        let targetInstanceID = instanceID(for: instance)
        stopStates[instance] = StopRecord(generationID: generationID, state: .stopping)
        watchStopState(for: instance)
        var request = Boss_Client_V1_StopTurnRequest()
        request.instanceID = targetInstanceID
        request.generationID = generationID
        return Task { [request] in
            do {
                let response = try await transport.stopTurn(request)
                if stopStates[instance]?.generationID == generationID {
                    stopStates[instance] = nil
                }
                await restoreReturnedDrafts(
                    response.returnedToComposer,
                    from: instance,
                    targetInstanceID: targetInstanceID,
                    generationID: generationID)
            } catch let error as RPCError where error.code == .failedPrecondition {
                let active = projection(for: instance)
                let stillActive =
                    active.epochID == generationID && Self.isStoppablePhase(active.state.phase)
                guard stopStates[instance]?.generationID == generationID else { return }
                // Suppress FAILED_PRECONDITION (e.g. stale generation_id) only when the stream
                // no longer shows this generation working or waiting; otherwise surface it
                // (e.g. "the chat backend is not running").
                stopStates[instance] =
                    stillActive
                    ? StopRecord(generationID: generationID, state: .failed(Self.describe(error)))
                    : nil
                if stillActive {
                    watchStopState(for: instance)
                }
            } catch {
                let active = projection(for: instance)
                guard stopStates[instance]?.generationID == generationID else { return }
                let stillActive =
                    active.epochID == generationID && Self.isStoppablePhase(active.state.phase)
                stopStates[instance] =
                    stillActive
                    ? StopRecord(generationID: generationID, state: .failed(Self.describe(error)))
                    : nil
                if stillActive {
                    watchStopState(for: instance)
                }
            }
        }
    }

    /// Removes outbox entries for withdrawn messages and puts their text and
    /// images (in queue order, ahead of any existing draft) back into the
    /// composer of the instance that was stopped.
    private func restoreReturnedDrafts(
        _ drafts: [Boss_Client_V1_ReturnedDraft],
        from instance: Instance,
        targetInstanceID: String,
        generationID: String
    ) async {
        guard !drafts.isEmpty else { return }
        let removedOutbox: [String: [ChatAttachment]] = drafts.reduce(into: [:]) { result, draft in
            guard draft.hasClientMessageID, !draft.clientMessageID.isEmpty,
                let index = outbox.firstIndex(where: { $0.id == draft.clientMessageID })
            else { return }
            result[draft.clientMessageID] = outbox.remove(at: index).attachments
        }

        let target = offered(instance)
        let texts = drafts.map(\.text).filter { !$0.isEmpty }
        if !texts.isEmpty {
            var composer = composers[target] ?? Composer()
            composer.draft = (texts + [composer.draft]).filter { !$0.isEmpty }.joined(separator: "\n")
            composers[target] = composer
        }

        var restoredAttachments: [ChatAttachment] = []
        var failedImageFetches = 0
        for draft in drafts where !draft.images.isEmpty {
            if draft.hasClientMessageID,
                let local = removedOutbox[draft.clientMessageID],
                local.count == draft.images.count
            {
                for (attachment, image) in zip(local, draft.images) {
                    var copy = attachment
                    copy.uploadedImageID = image.imageID
                    restoredAttachments.append(copy)
                }
                continue
            }
            for image in draft.images {
                let id = UUID()
                let ext = image.mimeType == "image/png" ? "png" : "jpg"
                let filename =
                    image.hasFilename && !image.filename.isEmpty
                    ? image.filename
                    : "image-\(id.uuidString.prefix(8).lowercased()).\(ext)"
                let data: Data
                do {
                    data = try await transport.imageData(
                        instanceID: targetInstanceID, generationID: generationID, imageID: image.imageID)
                } catch {
                    failedImageFetches += 1
                    data = Data()
                }
                restoredAttachments.append(
                    ChatAttachment(
                        id: id,
                        data: data,
                        mimeType: image.mimeType.isEmpty ? "image/png" : image.mimeType,
                        filename: filename,
                        uploadedImageID: image.imageID))
            }
        }

        guard !restoredAttachments.isEmpty || failedImageFetches > 0 else { return }
        let destination = offered(instance)
        var composer = composers[destination] ?? Composer()
        composer.attachments = restoredAttachments + composer.attachments
        if failedImageFetches > 0 && composer.error == nil {
            composer.error =
                failedImageFetches == 1
                ? "Could not load a returned image."
                : "Could not load \(failedImageFetches) returned images."
        }
        composers[destination] = composer
    }

    // MARK: - Clearing

    var canClearChat: Bool { supportsClearing && store.status == .live }

    var canShowEarlierMessages: Bool { canClearChat && store.projection.state.cleared }

    var clearError: String? { clearErrors[selected] }

    /// Hides what the chat shows now. The session and its memory carry on.
    @discardableResult
    func clearChat() -> Task<Void, Never>? { setCleared(true) }

    @discardableResult
    func showEarlierMessages() -> Task<Void, Never>? { setCleared(false) }

    /// The engine answers by sending the conversation again on the stream.
    private func setCleared(_ cleared: Bool) -> Task<Void, Never>? {
        guard canClearChat else { return nil }
        // A sent message the chat shows now must not come back as pending.
        pruneOutbox()
        let instance = selected
        let target = instanceID
        clearErrors[instance] = nil
        return Task {
            do {
                try await transport.setCleared(cleared, instanceID: target)
            } catch {
                let action = cleared ? "clear the chat" : "show earlier messages"
                clearErrors[instance] = "Could not \(action). \(Self.describe(error))"
            }
        }
    }

    // MARK: - History

    private var viewRevision: UInt64 { store.projection.state.viewRevision }

    private var currentHistory: LoadedHistory {
        loadedHistory.revision == viewRevision ? loadedHistory : LoadedHistory(revision: viewRevision)
    }

    var history: ChatHistory { currentHistory.pages }
    var historyLoading: Bool { currentHistory.isLoading }
    var historyError: String? { currentHistory.error }

    /// Whether to read a page unasked: after a clear or restore the chat may be
    /// empty, and only a read says whether anything belongs above it.
    var needsHistoryProbe: Bool {
        let state = store.projection.state
        return store.status == .live && !historyLoading && historyError == nil
            && !history.isExhausted && history.nextPageToken.isEmpty
            && (state.cleared || (state.viewRevision > 0 && store.projection.items.isEmpty))
    }

    /// Narrows the earlier sessions read back to one product.
    func selectHistoryProduct(_ productID: String?) {
        guard productID != historyProductID else { return }
        historyProductID = productID
        resetHistory()
        loadOlder()
    }

    private func resetHistory() {
        historyGeneration += 1
        loadedHistory = LoadedHistory(revision: viewRevision)
    }

    @discardableResult
    func loadOlder() -> Task<Void, Never>? {
        guard isActive, !historyLoading, !history.isExhausted else { return nil }
        if loadedHistory.revision != viewRevision { resetHistory() }
        loadedHistory.isLoading = true
        loadedHistory.error = nil
        let generation = historyGeneration
        return Task { await readHistory(generation: generation) }
    }

    /// Reads until a page adds a row: the newest page is mostly the
    /// conversation already on screen.
    private func readHistory(generation: Int) async {
        defer {
            if generation == historyGeneration { loadedHistory.isLoading = false }
        }
        let revision = loadedHistory.revision
        for _ in 0..<Self.historyPagesPerLoad {
            guard generation == historyGeneration, revision == viewRevision else { return }
            var request = Boss_Client_V1_ListHistoryRequest()
            request.instanceID = instanceID
            request.pageSize = Self.historyPageSize
            request.pageToken = history.nextPageToken
            if let historyProductID { request.productID = historyProductID }
            do {
                let response = try await transport.history(request)
                guard generation == historyGeneration, revision == viewRevision else { return }
                let before = history.rows(excluding: store.projection.items).count
                loadedHistory.pages.merge(response)
                if history.isExhausted { return }
                if history.rows(excluding: store.projection.items).count > before { return }
            } catch {
                guard generation == historyGeneration, revision == viewRevision else { return }
                // A page token the engine no longer takes: start over next time.
                if (error as? RPCError)?.code == .invalidArgument { loadedHistory.pages = ChatHistory() }
                loadedHistory.error = Self.describe(error)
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
