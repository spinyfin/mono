import BossClientKit
import BossClientProtocol
import Foundation
import GRPCCore

/// Handshake capabilities advertised by `BoardService`: review guides
/// (`GetReviewGuide` / `GetReviewGuideStream`, `WorkItem.review_guide`),
/// Merge When Ready, open owner questions (`NAVIGATOR_SECTION_NEEDS_ATTENTION`,
/// `NavigatorCard.owner_questions`, `WorkItem.owner_questions`), answering
/// those questions (`AnswerOwnerQuestion`), and work item documents
/// (`GetWorkItemDocumentStream`, `WorkItem.document`).
enum BoardCapabilities {
    static let reviewGuide = "review-guide/1"
    static let mergeWhenReady = "merge-when-ready/1"
    static let workItemScreenshots = "work-item-screenshots/1"
    static let ownerQuestions = "owner-questions/1"
    static let answerOwnerQuestions = "answer-owner-questions/1"
    static let workItemDocument = "work-item-document/1"
}

/// The screenshot stream ended early, skipped bytes, or did not add up.
struct IncompleteWorkItemScreenshot: Error {}

/// Joins a `GetWorkItemScreenshot` stream, refusing anything but the whole image.
struct WorkItemScreenshotAssembly {
    private var assembly = ImageStreamAssembly()

    mutating func append(_ chunk: Boss_Client_V1_WorkItemScreenshotChunk) throws {
        do {
            try assembly.append(
                offset: chunk.offset,
                data: chunk.data,
                declaredLength: chunk.hasScreenshot ? chunk.screenshot.byteLen : nil,
                eof: chunk.eof
            )
        } catch is IncompleteImageStream {
            throw IncompleteWorkItemScreenshot()
        }
    }

    func image() throws -> Data {
        do {
            return try assembly.image()
        } catch is IncompleteImageStream {
            throw IncompleteWorkItemScreenshot()
        }
    }
}

/// The review-guide stream ended early, skipped bytes, or did not add up.
struct IncompleteReviewGuide: Error {}

/// Joins a `GetReviewGuideStream`, refusing anything but the whole guide.
struct ReviewGuideAssembly {
    private var header: Boss_Client_V1_GetReviewGuideResponse?
    private var data = Data()
    private var byteLength: UInt64?
    private var reachedEnd = false

    mutating func append(_ chunk: Boss_Client_V1_ReviewGuideChunk) throws {
        guard chunk.offset == UInt64(data.count) else { throw IncompleteReviewGuide() }
        if header == nil {
            guard chunk.hasHeader else { throw IncompleteReviewGuide() }
            header = chunk.header
            byteLength = chunk.markdownByteLen
        }
        data.append(chunk.markdown)
        reachedEnd = chunk.eof
    }

    func response() throws -> Boss_Client_V1_GetReviewGuideResponse {
        guard reachedEnd, let header, let byteLength, byteLength == UInt64(data.count) else {
            throw IncompleteReviewGuide()
        }
        var assembled = header
        if assembled.hasGuide {
            guard let markdown = String(data: data, encoding: .utf8) else {
                throw IncompleteReviewGuide()
            }
            assembled.guide.markdown = markdown
        } else if !data.isEmpty {
            throw IncompleteReviewGuide()
        }
        return assembled
    }
}

/// The document stream ended early, skipped bytes, or did not add up.
struct IncompleteWorkItemDocument: Error {}

/// Joins a `GetWorkItemDocumentStream`, refusing anything but the whole document.
struct WorkItemDocumentAssembly {
    private var data = Data()
    private var byteLength: UInt64?
    private var reachedEnd = false

    mutating func append(_ chunk: Boss_Client_V1_WorkItemDocumentChunk) throws {
        guard chunk.offset == UInt64(data.count) else { throw IncompleteWorkItemDocument() }
        if byteLength == nil {
            byteLength = chunk.markdownByteLen
        }
        data.append(chunk.markdown)
        reachedEnd = chunk.eof
    }

    func markdown() throws -> String {
        guard reachedEnd, let byteLength, byteLength == UInt64(data.count),
            let markdown = String(data: data, encoding: .utf8)
        else {
            throw IncompleteWorkItemDocument()
        }
        return markdown
    }
}

/// Navigator sections the phone requests for its work lists and chat task lookup.
enum BoardNavigatorSections {
    static let workTabs: [Boss_Client_V1_NavigatorSection] = [.working, .ready, .needsAttention]
}

/// The read-only board calls the In Progress and Ready to Merge tabs make.
/// A protocol so tests and Simulator fixtures can stand in for a paired engine.
protocol BoardTransport: Sendable {
    func chatNavigatorCards(
        productID: String,
        sections: [Boss_Client_V1_NavigatorSection]
    ) async throws -> [Boss_Client_V1_NavigatorCard]
    @MainActor func navigator(
        productID: String,
        sections: [Boss_Client_V1_NavigatorSection]
    ) -> NavigatorStreamStore
    func getWorkItem(workItemID: String) async throws -> Boss_Client_V1_WorkItem
    func hasCapability(_ name: String) async -> Bool
    /// Whether the engine advertised `name` in Handshake, or `nil` when the
    /// handshake could not be completed so callers keep their last known state.
    func capabilityState(_ name: String) async -> Bool?
    func capabilityUpdates() -> AsyncStream<Set<String>>?
    func getReviewGuide(workItemID: String, onOpen: Bool) async throws -> Boss_Client_V1_GetReviewGuideResponse
    func listWorkItemScreenshots(workItemID: String) async throws -> Boss_Client_V1_ListWorkItemScreenshotsResponse
    func workItemScreenshotData(workItemID: String, screenshotID: String) async throws -> Data
    func getWorkItemDocument(workItemID: String) async throws -> String
    func mergeWhenReady(
        workItemID: String,
        clientRequestID: String,
        expectedHeadSHA: String,
        designPlanConsent: Boss_Client_V1_DesignPlanMergeConsent?
    ) async throws -> Boss_Client_V1_MergeWhenReadyResponse
    func answerOwnerQuestion(
        questionID: String,
        answer: Boss_Client_V1_OwnerQuestionAnswer
    ) async throws -> Boss_Client_V1_AnswerOwnerQuestionResponse
}

extension BoardTransport {
    func chatNavigatorCards(
        productID: String,
        sections: [Boss_Client_V1_NavigatorSection]
    ) async throws -> [Boss_Client_V1_NavigatorCard] {
        let _ = (productID, sections)
        throw RPCError(code: .unimplemented, message: "Navigator lookup is unavailable")
    }

    func hasCapability(_ name: String) async -> Bool {
        let _ = name
        return false
    }

    func capabilityState(_ name: String) async -> Bool? {
        await hasCapability(name)
    }

    func capabilityUpdates() -> AsyncStream<Set<String>>? {
        nil
    }

    func getReviewGuide(workItemID: String, onOpen: Bool) async throws -> Boss_Client_V1_GetReviewGuideResponse {
        let _ = (workItemID, onOpen)
        throw RPCError(code: .unimplemented, message: "review-guide/1 is not available")
    }

    func listWorkItemScreenshots(workItemID: String) async throws -> Boss_Client_V1_ListWorkItemScreenshotsResponse {
        let _ = workItemID
        throw RPCError(code: .unimplemented, message: "work-item-screenshots/1 is not available")
    }

    func workItemScreenshotData(workItemID: String, screenshotID: String) async throws -> Data {
        let _ = (workItemID, screenshotID)
        throw RPCError(code: .unimplemented, message: "work-item-screenshots/1 is not available")
    }

    func getWorkItemDocument(workItemID: String) async throws -> String {
        let _ = workItemID
        throw RPCError(code: .unimplemented, message: "work-item-document/1 is not available")
    }

    func mergeWhenReady(
        workItemID: String,
        clientRequestID: String,
        expectedHeadSHA: String,
        designPlanConsent: Boss_Client_V1_DesignPlanMergeConsent?
    ) async throws -> Boss_Client_V1_MergeWhenReadyResponse {
        let _ = (workItemID, clientRequestID, expectedHeadSHA, designPlanConsent)
        throw RPCError(code: .unimplemented, message: "merge-when-ready/1 is not available")
    }

    func answerOwnerQuestion(
        questionID: String,
        answer: Boss_Client_V1_OwnerQuestionAnswer
    ) async throws -> Boss_Client_V1_AnswerOwnerQuestionResponse {
        let _ = (questionID, answer)
        throw RPCError(code: .unimplemented, message: "answer-owner-questions/1 is not available")
    }
}

struct LiveBoardTransport: BoardTransport {
    let channel: BossChannelManager

    @MainActor func navigator(
        productID: String,
        sections: [Boss_Client_V1_NavigatorSection]
    ) -> NavigatorStreamStore {
        NavigatorStreamStore(productID: productID, sections: sections, channel: channel)
    }

    func chatNavigatorCards(
        productID: String,
        sections: [Boss_Client_V1_NavigatorSection]
    ) async throws -> [Boss_Client_V1_NavigatorCard] {
        var request = Boss_Client_V1_WatchNavigatorRequest()
        request.productID = productID
        request.sections = sections
        var options = CallOptions.defaults
        options.timeout = .seconds(10)
        return try await channel.call(retry: .interactive) { [request, options] client in
            try await Boss_Client_V1_BoardService.Client(wrapping: client)
                .watchNavigator(request, options: options) { response in
                    for try await frame in response.messages {
                        if case .snapshot(let snapshot) = frame.body { return snapshot.cards }
                    }
                    throw RPCError(code: .unavailable, message: "Navigator snapshot unavailable")
                }
        }
    }

    func getWorkItem(workItemID: String) async throws -> Boss_Client_V1_WorkItem {
        var request = Boss_Client_V1_GetWorkItemRequest()
        request.workItemID = workItemID
        return try await channel.call(retry: .interactive) { [request] client in
            try await Boss_Client_V1_BoardService.Client(wrapping: client).getWorkItem(request)
        }
    }

    func capabilityState(_ name: String) async -> Bool? {
        if let info = await channel.serverInfo {
            return info.capabilities.contains(name)
        }
        guard let info = try? await channel.ensureServerInfo() else {
            return nil
        }
        return info.capabilities.contains(name)
    }

    func hasCapability(_ name: String) async -> Bool {
        await capabilityState(name) ?? false
    }

    func capabilityUpdates() -> AsyncStream<Set<String>>? {
        let channel = self.channel
        return AsyncStream { continuation in
            let task = Task {
                for await info in await channel.serverInfoUpdates() {
                    continuation.yield(Set(info.capabilities))
                }
                continuation.finish()
            }
            continuation.onTermination = { _ in task.cancel() }
        }
    }

    func getReviewGuide(workItemID: String, onOpen: Bool) async throws -> Boss_Client_V1_GetReviewGuideResponse {
        var request = Boss_Client_V1_GetReviewGuideRequest()
        request.workItemID = workItemID
        request.onOpen = onOpen
        return try await channel.call(retry: WorkPresentation.reviewGuideRetryPolicy(onOpen: onOpen)) { [request] client in
            let board = Boss_Client_V1_BoardService.Client(wrapping: client)
            do {
                return try await board.getReviewGuideStream(request) { response in
                    var assembly = ReviewGuideAssembly()
                    for try await chunk in response.messages {
                        try assembly.append(chunk)
                    }
                    return try assembly.response()
                }
            } catch let error as RPCError where error.code == .unimplemented {
                return try await board.getReviewGuide(request)
            }
        }
    }

    func listWorkItemScreenshots(workItemID: String) async throws -> Boss_Client_V1_ListWorkItemScreenshotsResponse {
        var request = Boss_Client_V1_ListWorkItemScreenshotsRequest()
        request.workItemID = workItemID
        return try await channel.call(retry: .interactive) { [request] client in
            try await Boss_Client_V1_BoardService.Client(wrapping: client)
                .listWorkItemScreenshots(request)
        }
    }

    func workItemScreenshotData(workItemID: String, screenshotID: String) async throws -> Data {
        var request = Boss_Client_V1_GetWorkItemScreenshotRequest()
        request.workItemID = workItemID
        request.screenshotID = screenshotID
        return try await channel.call(retry: .interactive) { [request] client in
            try await Boss_Client_V1_BoardService.Client(wrapping: client)
                .getWorkItemScreenshot(request) { response in
                    var assembly = WorkItemScreenshotAssembly()
                    for try await chunk in response.messages {
                        try assembly.append(chunk)
                    }
                    return try assembly.image()
                }
        }
    }

    func getWorkItemDocument(workItemID: String) async throws -> String {
        var request = Boss_Client_V1_GetWorkItemDocumentRequest()
        request.workItemID = workItemID
        return try await channel.call(retry: .interactive) { [request] client in
            try await Boss_Client_V1_BoardService.Client(wrapping: client)
                .getWorkItemDocumentStream(request) { response in
                    var assembly = WorkItemDocumentAssembly()
                    for try await chunk in response.messages {
                        try assembly.append(chunk)
                    }
                    return try assembly.markdown()
                }
        }
    }

    func mergeWhenReady(
        workItemID: String,
        clientRequestID: String,
        expectedHeadSHA: String,
        designPlanConsent: Boss_Client_V1_DesignPlanMergeConsent?
    ) async throws -> Boss_Client_V1_MergeWhenReadyResponse {
        var request = Boss_Client_V1_MergeWhenReadyRequest()
        request.workItemID = workItemID
        request.clientRequestID = clientRequestID
        request.expectedHeadSha = expectedHeadSHA
        if let designPlanConsent {
            request.designPlanConsent = designPlanConsent
        }
        return try await channel.call(retry: .never) { [request] client in
            try await Boss_Client_V1_BoardService.Client(wrapping: client).mergeWhenReady(request)
        }
    }

    func answerOwnerQuestion(
        questionID: String,
        answer: Boss_Client_V1_OwnerQuestionAnswer
    ) async throws -> Boss_Client_V1_AnswerOwnerQuestionResponse {
        var request = Boss_Client_V1_AnswerOwnerQuestionRequest()
        request.questionID = questionID
        request.answer = answer
        return try await channel.call(retry: .never) { [request] client in
            try await Boss_Client_V1_BoardService.Client(wrapping: client).answerOwnerQuestion(request)
        }
    }
}
