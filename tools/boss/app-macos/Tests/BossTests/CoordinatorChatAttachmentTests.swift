import AppKit
import XCTest
@testable import Boss

final class CoordinatorChatAttachmentTests: XCTestCase {
    // MARK: - Path resolution

    func testStoreRootUsesStateRootInProductionAndSocketStemWhenIsolated() {
        let production = CoordinatorChatImagePaths.storeRoot(
            isolatedSocketPath: "/tmp/boss-test-abc.sock",
            isIsolated: false
        )
        XCTAssertEqual(production.lastPathComponent, "coordinator-chat")
        XCTAssertTrue(production.path.hasSuffix("Application Support/Boss/coordinator-chat"))

        let isolated = CoordinatorChatImagePaths.storeRoot(
            isolatedSocketPath: "/tmp/boss-test-abc.sock",
            isIsolated: true
        )
        XCTAssertEqual(isolated.path, "/tmp/boss-test-abc.coordinator-chat")
    }

    func testFileURLRejectsTraversalAndAcceptsStoredImagePaths() {
        let root = URL(fileURLWithPath: "/tmp/chat-store", isDirectory: true)
        XCTAssertEqual(
            CoordinatorChatImagePaths.fileURL(
                generation: "1795000000000-1-00000001",
                relativePath: "images/1-0.image",
                storeRoot: root
            )?.path,
            "/tmp/chat-store/1795000000000-1-00000001/images/1-0.image"
        )
        XCTAssertNil(CoordinatorChatImagePaths.fileURL(
            generation: "gen",
            relativePath: "images/../secret",
            storeRoot: root
        ))
        XCTAssertNil(CoordinatorChatImagePaths.fileURL(
            generation: "../escape",
            relativePath: "images/1-0.image",
            storeRoot: root
        ))
        XCTAssertNil(CoordinatorChatImagePaths.fileURL(
            generation: "gen",
            relativePath: "/images/1-0.image",
            storeRoot: root
        ))
        XCTAssertNil(CoordinatorChatImagePaths.fileURL(
            generation: "gen",
            relativePath: "wire.jsonl",
            storeRoot: root
        ))
    }

    // MARK: - Full-resolution previews

    func testPreviewResolvesStoredBlobAndPreservesFullImageBytes() throws {
        let root = CoordinatorChatImageStaging.writableRoot().appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: root) }
        let stored = try XCTUnwrap(CoordinatorChatImagePaths.fileURL(
            generation: "test-generation", relativePath: "images/1-0.image", storeRoot: root
        ))
        try FileManager.default.createDirectory(at: stored.deletingLastPathComponent(), withIntermediateDirectories: true)
        let original = try pngData()
        try original.write(to: stored)
        var files: CoordinatorChatPreviewFiles? = try XCTUnwrap(CoordinatorChatPreviewFiles(urls: [stored], selected: stored))
        let preview = try XCTUnwrap(files?.urls.first)
        XCTAssertEqual(preview.pathExtension, "png")
        XCTAssertEqual(try Data(contentsOf: preview), original)
        files = nil
        XCTAssertFalse(FileManager.default.fileExists(atPath: preview.path))
        XCTAssertTrue(FileManager.default.fileExists(atPath: stored.path))
    }

    @MainActor
    func testClickMissingImageReportsUnavailable() {
        let missing = CoordinatorChatImageStaging.writableRoot().appendingPathComponent(UUID().uuidString)
        let preview = CoordinatorChatImagePreview()
        XCTAssertFalse(preview.open(urls: [missing], selected: missing))
    }

    func testPreviewSelectsClickedImageAndSkipsMissingNeighbors() throws {
        let first = try writePNG(named: "preview-first.png")
        let second = try writePNG(named: "preview-second.png")
        let missing = first.deletingLastPathComponent().appendingPathComponent(UUID().uuidString)
        let files = try XCTUnwrap(CoordinatorChatPreviewFiles(urls: [first, missing, second], selected: second))
        XCTAssertEqual(files.urls.count, 2)
        XCTAssertEqual(files.selectedIndex, 1)
        XCTAssertEqual(try Data(contentsOf: files.urls[1]), try Data(contentsOf: second))
        XCTAssertNil(CoordinatorChatPreviewFiles(urls: [first, missing, second], selected: missing))
        try FileManager.default.removeItem(at: second)
        XCTAssertNil(CoordinatorChatPreviewFiles(urls: [first, second], selected: second))
    }

    // MARK: - Image cache

    func testThumbnailLoadsFromFilePath() throws {
        let url = try writePNG(named: "cache.png")
        let image = AttachmentImageCache.thumbnail(at: url, maxPixelSize: 40)
        XCTAssertNotNil(image)
        XCTAssertLessThanOrEqual(image?.size.width ?? .greatestFiniteMagnitude, 40)
        XCTAssertLessThanOrEqual(image?.size.height ?? .greatestFiniteMagnitude, 40)
    }

    // MARK: - Staging

    func testPasteboardImageIsWrittenToAStagedFile() throws {
        let png = try pngData()
        let pasteboard = NSPasteboard.withUniqueName()
        pasteboard.clearContents()
        XCTAssertTrue(pasteboard.setData(png, forType: .png))
        XCTAssertTrue(CoordinatorChatImageStaging.containsImage(pasteboard))

        let attachments = CoordinatorChatImageStaging.ingest(from: pasteboard, remaining: 8)
        XCTAssertEqual(attachments.count, 1)
        guard let staged = attachments.first else { return }
        XCTAssertTrue(staged.isStaged)
        XCTAssertTrue(FileManager.default.fileExists(atPath: staged.fileURL.path))
        CoordinatorChatImageStaging.removeIfStaged(attachments)
        XCTAssertFalse(FileManager.default.fileExists(atPath: staged.fileURL.path))
    }

    func testStagingCopiesDroppedImageFilesAndIgnoresNonImages() throws {
        let pngURL = try writePNG(named: "drop.png")
        let textURL = CoordinatorChatImageStaging.writableRoot()
            .appendingPathComponent("notes-\(UUID().uuidString).txt")
        try Data("hello".utf8).write(to: textURL)
        XCTAssertNotNil(CoordinatorChatImageStaging.stageCopy(of: pngURL))
        XCTAssertNil(CoordinatorChatImageStaging.stageCopy(of: textURL))
    }

    func testRejectionMessagesAreInlineAndDoNotNamePaths() {
        let reasons: [CoordinatorChatAttachmentRejectionReason] = [
            .tooManyAttachments(maxAttachments: 8),
            .totalTooLarge(maxBytes: 15_000_000),
            .fileAccess,
            .notRegularFile,
            .unsupportedFormat,
            .tooLarge(maxBytes: 3_750_000),
            .invalidDimensions(maxDimension: 8000),
        ]
        for reason in reasons {
            XCTAssertFalse(reason.chipMessage.isEmpty, "\(reason)")
            XCTAssertFalse(reason.chipMessage.contains("/tmp"), "\(reason)")
            XCTAssertFalse(reason.chipMessage.contains("Library/Application Support"), "\(reason)")
        }
        XCTAssertTrue(CoordinatorChatAttachmentRejectionReason.unsupportedFormat.chipMessage.contains("format"))
        XCTAssertTrue(CoordinatorChatAttachmentRejectionReason.tooLarge(maxBytes: 100).chipMessage.contains("too large"))
    }

    // MARK: - Wire decode and send

    @MainActor
    func testDecodesMessageImagesTypedRejectionsAndReturnedDraftImages() async {
        let client = EngineClient(socketPath: "/tmp/unused-coordinator-chat-attachments.sock")
        var outcomes: [CoordinatorChatOutcome] = []
        var items: [CoordinatorChatItem] = []
        let expectation = XCTestExpectation(description: "decoded image send surfaces")
        client.onEvent = { event in
            switch event {
            case let .coordinatorChatResult(outcome, _):
                outcomes.append(outcome)
            case let .coordinatorChatTopicEvent(chatEvent):
                if case let .item(item) = chatEvent.update {
                    items.append(item)
                }
            default:
                break
            }
            if outcomes.count == 2, items.count == 1 {
                expectation.fulfill()
            }
        }

        client.consumeLineForTesting("""
        {"request_id":"req-reject","payload":{"type":"coordinator_chat_result","outcome":{"type":"attachments_rejected","client_message_id":"cm-1","rejections":[{"attachment_index":0,"reason":{"type":"unsupported_format"}},{"attachment_index":1,"reason":{"type":"too_large","max_bytes":3750000}}]}}}
        """)
        client.consumeLineForTesting("""
        {"request_id":"req-cancel","payload":{"type":"coordinator_chat_result","outcome":{"type":"cancelled","returned_to_composer":[{"client_message_id":"cm-2","text":"queued","images":[{"path":"images/1-0.image","mime_type":"image/png","filename":"shot.png","byte_len":1200,"pixel_width":80,"pixel_height":48}]}]}}}
        """)
        client.consumeLineForTesting("""
        {"request_id":null,"payload":{"type":"topic_event","topic":"coordinator.chat","revision":1,"origin_session_id":"","event":{"type":"coordinator_chat","generation":"gen_1","update":{"type":"item","item":{"id":"msg-1","seq":1,"updated_seq":1,"ts_ms":1,"kind":{"type":"message","role":"operator","text":"see this","client_message_id":"c1","images":[{"path":"images/1-0.image","mime_type":"image/png","byte_len":99}]}}}}}}
        """)

        await fulfillment(of: [expectation], timeout: 2.0)
        XCTAssertEqual(
            outcomes[0],
            .attachmentsRejected(
                clientMessageId: "cm-1",
                rejections: [
                    CoordinatorChatAttachmentRejection(attachmentIndex: 0, reason: .unsupportedFormat),
                    CoordinatorChatAttachmentRejection(attachmentIndex: 1, reason: .tooLarge(maxBytes: 3_750_000)),
                ]
            )
        )
        XCTAssertEqual(
            outcomes[1],
            .cancelled(returnedToComposer: [
                CoordinatorChatReturnedDraft(
                    clientMessageId: "cm-2",
                    text: "queued",
                    images: [
                        CoordinatorChatMessageImage(
                            path: "images/1-0.image",
                            mimeType: "image/png",
                            filename: "shot.png",
                            byteLen: 1200,
                            pixelWidth: 80,
                            pixelHeight: 48
                        ),
                    ]
                ),
            ])
        )
        if case let .message(message) = items.first?.kind {
            XCTAssertEqual(message.images.first?.path, "images/1-0.image")
            XCTAssertEqual(message.images.first?.mimeType, "image/png")
            XCTAssertEqual(message.images.first?.byteLen, 99)
        } else {
            XCTFail("expected operator message with images")
        }
    }

    @MainActor
    func testSendOmitsEmptyAttachmentsAndIncludesNamedPaths() {
        let client = EngineClient(socketPath: "/tmp/unused-coordinator-chat-send-attachments.sock")
        client.simulateConnectedForTesting = true
        var sent: [[String: Any]] = []
        client.outboundRecorder = { sent.append($0) }

        _ = client.sendCoordinatorChatSend(text: "hi", clientMessageId: "c1")
        _ = client.sendCoordinatorChatSend(
            text: "hi",
            clientMessageId: "c2",
            attachments: [CoordinatorChatSendAttachment(path: "/tmp/shot.png")]
        )

        XCTAssertEqual(sent.count, 2)
        XCTAssertNil(sent[0]["attachments"])
        let attachments = sent[1]["attachments"] as? [[String: Any]]
        XCTAssertEqual(attachments?.count, 1)
        XCTAssertEqual(attachments?.first?["path"] as? String, "/tmp/shot.png")
    }

    // MARK: - Model send / restore

    @MainActor
    func testImageOnlyDraftCanBeSubmittedAndNamesTheFile() throws {
        let (model, wire) = makeLiveModel()
        let url = try writePNG(named: "only.png")
        model.draftAttachments = [
            CoordinatorChatDraftAttachment(
                id: "a1",
                fileURL: url,
                filename: "only.png",
                isStaged: false
            ),
        ]
        XCTAssertTrue(model.canSubmitDraft)
        XCTAssertTrue(model.submitDraft())
        XCTAssertEqual(model.draft, "")
        XCTAssertTrue(model.draftAttachments.isEmpty)
        XCTAssertEqual(wire.sends.first?.text, "")
        XCTAssertEqual(wire.sends.first?.attachments.map(\.path), [url.path])
        XCTAssertEqual(model.outgoing.first?.attachments.count, 1)
    }

    @MainActor
    func testWhitespaceOnlyDraftWithNoImagesStillCannotBeSubmitted() {
        let (model, _) = makeLiveModel()
        model.draft = "  \n\t "
        XCTAssertFalse(model.canSubmitDraft)
    }

    @MainActor
    func testAttachmentRejectionRestoresChipsWithInlineReasons() throws {
        let (model, _) = makeLiveModel()
        let url = try writePNG(named: "reject.png")
        model.draft = "see this"
        model.draftAttachments = [
            CoordinatorChatDraftAttachment(id: "ok", fileURL: url, filename: "ok.png", isStaged: false),
            CoordinatorChatDraftAttachment(id: "bad", fileURL: url, filename: "bad.png", isStaged: false),
        ]
        XCTAssertTrue(model.submitDraft())
        XCTAssertTrue(model.draftAttachments.isEmpty)

        model.apply(
            .attachmentsRejected(
                clientMessageId: "client-1",
                rejections: [
                    CoordinatorChatAttachmentRejection(attachmentIndex: 1, reason: .unsupportedFormat),
                ]
            ),
            requestId: "send-1"
        )

        XCTAssertTrue(model.outgoing.isEmpty)
        XCTAssertEqual(model.draft, "see this")
        XCTAssertEqual(model.draftAttachments.map(\.filename), ["ok.png", "bad.png"])
        XCTAssertNil(model.draftAttachments[0].rejection)
        XCTAssertEqual(model.draftAttachments[1].rejection, .unsupportedFormat)
        XCTAssertEqual(model.draftAttachments[1].rejection?.chipMessage, "This image format isn't supported.")
    }

    @MainActor
    func testStopRestoresReturnedDraftImagesOntoComposerChips() throws {
        let (model, _) = makeLiveModel(phase: .working)
        let url = try writePNG(named: "queued.png")
        model.draftAttachments = [
            CoordinatorChatDraftAttachment(id: "a1", fileURL: url, filename: "queued.png", isStaged: false),
        ]
        XCTAssertTrue(model.submitDraft())
        model.apply(.sent(clientMessageId: "client-1"), requestId: "send-1")

        let stored = CoordinatorChatMessageImage(
            path: "images/1-0.image",
            mimeType: "image/png",
            filename: "queued.png",
            byteLen: 12,
            pixelWidth: 16,
            pixelHeight: 10
        )
        XCTAssertTrue(model.requestStop())
        model.apply(
            .cancelled(returnedToComposer: [
                CoordinatorChatReturnedDraft(clientMessageId: "client-1", text: "", images: [stored]),
            ]),
            requestId: "cancel-1"
        )
        XCTAssertTrue(model.outgoing.isEmpty)
        XCTAssertEqual(model.draftAttachments.count, 1)
        XCTAssertEqual(model.draftAttachments.first?.filename, "queued.png")
        XCTAssertFalse(model.draftAttachments.first?.isStaged ?? true)
        XCTAssertTrue(model.draftAttachments.first?.fileURL.path.contains("images/1-0.image") ?? false)
    }

    @MainActor
    func testEditRestoresFailedSendAttachments() throws {
        let (model, _) = makeLiveModel()
        let url = try writePNG(named: "edit.png")
        model.draftAttachments = [
            CoordinatorChatDraftAttachment(id: "a1", fileURL: url, filename: "edit.png", isStaged: false),
        ]
        model.draft = "first try"
        XCTAssertTrue(model.submitDraft())
        model.apply(.backendNotRunning(reason: "down"), requestId: "send-1")

        model.editFailedSend(clientMessageId: "client-1")
        XCTAssertTrue(model.outgoing.isEmpty)
        XCTAssertEqual(model.draft, "first try")
        XCTAssertEqual(model.draftAttachments.map(\.filename), ["edit.png"])
        XCTAssertNil(model.draftAttachments.first?.rejection)
    }

    @MainActor
    func testComposerCapsAttachmentsAtEight() throws {
        let (model, _) = makeLiveModel()
        let url = try writePNG(named: "cap.png")
        let extras = (0..<10).map { index in
            CoordinatorChatDraftAttachment(
                id: "a\(index)",
                fileURL: url,
                filename: "cap-\(index).png",
                isStaged: false
            )
        }
        model.addDraftAttachments(extras)
        XCTAssertEqual(model.draftAttachments.count, 8)
    }

    @MainActor
    func testPNGOnlyPasteValidatesAndReachesTextViewHandler() throws {
        let board = NSPasteboard.withUniqueName()
        defer { board.releaseGlobally() }
        board.setData(try pngData(), forType: .png)
        let view = CoordinatorChatComposerNSTextView()
        view.isRichText = false
        view.importsGraphics = false
        view.pasteboardProvider = { board }
        var staged: [CoordinatorChatDraftAttachment] = []
        view.imagePasteHandler = {
            staged = CoordinatorChatImageStaging.ingest(from: $0, remaining: 8)
        }
        let item = NSMenuItem(title: "Paste", action: #selector(NSTextView.paste(_:)), keyEquivalent: "v")
        XCTAssertTrue(view.validateUserInterfaceItem(item))
        view.paste(nil)
        XCTAssertEqual(staged.count, 1)
        XCTAssertEqual(view.string, "")
        CoordinatorChatImageStaging.removeIfStaged(staged)
        let drag = ImageDragInfo(pasteboard: board)
        XCTAssertEqual(view.draggingEntered(drag), .copy)
        XCTAssertEqual(view.draggingUpdated(drag), .copy)
        XCTAssertTrue(view.prepareForDragOperation(drag))
        XCTAssertTrue(view.performDragOperation(drag))
        XCTAssertEqual(staged.count, 1)
        CoordinatorChatImageStaging.removeIfStaged(staged)
    }

    @MainActor
    func testFinderFileClipboardDoesNotStageIconsOrInsertImageFilenames() throws {
        for isImage in [false, true] {
            let url = isImage ? try writePNG(named: "finder.png") :
                CoordinatorChatImageStaging.writableRoot().appendingPathComponent("notes.txt")
            if !isImage { try Data("notes".utf8).write(to: url) }
            let board = NSPasteboard.withUniqueName()
            defer { board.releaseGlobally() }
            board.writeObjects([url as NSURL])
            board.setString(url.lastPathComponent, forType: .string)
            let image = try XCTUnwrap(NSImage(data: pngData()))
            board.setData(image.tiffRepresentation, forType: .tiff)
            XCTAssertEqual(CoordinatorChatImageStaging.containsImage(board), isImage)
            let staged = CoordinatorChatImageStaging.ingest(from: board, remaining: 8)
            XCTAssertEqual(staged.count, isImage ? 1 : 0)
            XCTAssertEqual(staged.first?.fileURL.lastPathComponent, isImage ? url.lastPathComponent : nil)
            if isImage {
                let view = CoordinatorChatComposerNSTextView()
                view.pasteboardProvider = { board }
                var handled = false
                view.imagePasteHandler = { _ in handled = true }
                view.paste(nil)
                XCTAssertTrue(handled)
                XCTAssertEqual(view.string, "")
            }
            CoordinatorChatImageStaging.removeIfStaged(staged)
        }
    }

    @MainActor
    func testRejectionPreservesPopulatedDraftAndBlocksOversizedSend() throws {
        let (model, wire) = makeLiveModel()
        let image = try XCTUnwrap(NSImage(data: pngData()))
        let sent = try (0..<8).map { _ in
            try XCTUnwrap(CoordinatorChatImageStaging.stagePNG(image, filename: "sent.png"))
        }
        let pasted = try XCTUnwrap(CoordinatorChatImageStaging.stagePNG(image, filename: "new.png"))
        defer { CoordinatorChatImageStaging.removeIfStaged(sent + [pasted]) }
        model.draftAttachments = sent
        XCTAssertTrue(model.submitDraft())
        model.draftAttachments = [pasted]
        model.apply(.attachmentsRejected(clientMessageId: "client-1", rejections: [
            CoordinatorChatAttachmentRejection(attachmentIndex: 99, reason: .fileAccess),
        ]), requestId: "send-1")
        XCTAssertEqual(model.draftAttachments.map(\.id), (sent + [pasted]).map(\.id))
        XCTAssertTrue(FileManager.default.fileExists(atPath: pasted.fileURL.path))
        XCTAssertEqual(model.draftAttachments.prefix(8).map(\.rejection), Array(repeating: .unknown, count: 8))
        XCTAssertFalse(model.canSubmitDraft)
        XCTAssertNotNil(model.draftAttachmentLimitMessage)
        XCTAssertFalse(model.submitDraft())
        XCTAssertEqual(wire.sends.count, 1)
        model.removeDraftAttachment(id: pasted.id)
        XCTAssertTrue(model.canSubmitDraft)
        XCTAssertNil(model.draftAttachmentLimitMessage)
        XCTAssertTrue(model.submitDraft())
    }

    @MainActor
    func testStopRestoresMoreThanEightImagesAndPreservesOutgoingNames() throws {
        let (model, _) = makeLiveModel(phase: .working)
        let url = try writePNG(named: "queued.png")
        for batch in 1...2 {
            model.draftAttachments = (0..<5).map { index in
                CoordinatorChatDraftAttachment(
                    id: "\(batch)-\(index)", fileURL: url,
                    filename: "original-\(batch)-\(index).png", isStaged: false
                )
            }
            XCTAssertTrue(model.submitDraft())
            model.apply(.sent(clientMessageId: "client-\(batch)"), requestId: "send-\(batch)")
        }
        XCTAssertTrue(model.requestStop())
        model.apply(.cancelled(returnedToComposer: (1...2).map { batch in
            CoordinatorChatReturnedDraft(clientMessageId: "client-\(batch)", text: "", images: (0..<5).map { index in
                CoordinatorChatMessageImage(
                    path: "images/\(batch)-\(index).image", mimeType: "image/png",
                    filename: "engine-uuid.png", byteLen: 12, pixelWidth: 16, pixelHeight: 10
                )
            })
        }), requestId: "cancel-1")
        XCTAssertEqual(model.draftAttachments.count, 10)
        XCTAssertEqual(model.draftAttachments.map(\.filename), (1...2).flatMap { batch in
            (0..<5).map { "original-\(batch)-\($0).png" }
        })
        XCTAssertTrue(model.outgoing.isEmpty)
        XCTAssertFalse(model.canSubmitDraft)
    }

    @MainActor
    func testDroppedFileProviderPreservesOriginalFilename() async throws {
        let url = try writePNG(named: "provider.png")
        let attachments = await CoordinatorChatImageStaging.ingest(
            providers: [NSItemProvider(object: url as NSURL)], remaining: 8
        )
        defer { CoordinatorChatImageStaging.removeIfStaged(attachments) }
        XCTAssertEqual(attachments.count, 1)
        XCTAssertEqual(attachments.first?.filename, url.lastPathComponent)
        XCTAssertEqual(attachments.first?.fileURL.lastPathComponent, url.lastPathComponent)
    }

    @MainActor
    func testImageProviderWithWebURLUsesImageRepresentation() async throws {
        let image = try XCTUnwrap(NSImage(data: pngData()))
        let provider = NSItemProvider(object: image)
        provider.registerObject(NSURL(string: "https://example.com/image.png")!, visibility: .all)
        let attachments = await CoordinatorChatImageStaging.ingest(providers: [provider], remaining: 8)
        defer { CoordinatorChatImageStaging.removeIfStaged(attachments) }
        XCTAssertEqual(attachments.count, 1)
        XCTAssertEqual(attachments.first?.filename, "pasted.png")
    }

    @MainActor
    func testUnknownRejectionReasonIsRetained() {
        let client = EngineClient(socketPath: "/tmp/unused-chat-rejection.sock")
        XCTAssertEqual(client.parseCoordinatorChatAttachmentRejection([
            "attachment_index": 0, "reason": ["type": "future_reason"],
        ])?.reason, .unknown)
    }

    // MARK: - Helpers

    @MainActor
    private final class Wire {
        var sends: [(text: String, clientMessageId: String, attachments: [CoordinatorChatSendAttachment], requestId: String)] = []
        var cancels: [String] = []
        var fetches: [UInt64] = []
    }

    @MainActor
    private func makeLiveModel(phase: CoordinatorChatConnectionPhase = .idle) -> (CoordinatorChatModel, Wire) {
        let model = CoordinatorChatModel()
        let wire = Wire()
        var counter = 0
        model.fetch = { afterSeq in
            wire.fetches.append(afterSeq)
            return "fetch-\(wire.fetches.count)"
        }
        model.sendMessage = { text, id, attachments, _ in
            counter += 1
            let requestId = "send-\(counter)"
            wire.sends.append((text, id, attachments, requestId))
            return requestId
        }
        model.cancelTurn = {
            let requestId = "cancel-\(wire.cancels.count + 1)"
            wire.cancels.append(requestId)
            return requestId
        }
        var idCounter = 0
        model.makeClientMessageId = {
            idCounter += 1
            return "client-\(idCounter)"
        }
        model.appSessionRegistered()
        model.coordinatorAttached(backend: .chat)
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-1",
            update: .state(CoordinatorChatConnectionState(
                authState: .authenticated,
                cancelRequested: false,
                lastSeq: 1,
                phase: phase,
                supportsAsyncTasks: true,
                supportsBackgroundSubagents: true,
                agentName: nil,
                agentVersion: nil,
                mode: nil,
                model: nil,
                sessionId: nil,
                usage: nil
            ))
        ))
        return (model, wire)
    }

    private func pngData() throws -> Data {
        let width = 16
        let height = 10
        guard let rep = NSBitmapImageRep(
            bitmapDataPlanes: nil,
            pixelsWide: width,
            pixelsHigh: height,
            bitsPerSample: 8,
            samplesPerPixel: 4,
            hasAlpha: true,
            isPlanar: false,
            colorSpaceName: .deviceRGB,
            bytesPerRow: 0,
            bitsPerPixel: 0
        ) else {
            throw NSError(domain: "CoordinatorChatAttachmentTests", code: 1)
        }
        NSGraphicsContext.saveGraphicsState()
        NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
        NSColor.red.setFill()
        NSBezierPath(rect: NSRect(x: 0, y: 0, width: width, height: height)).fill()
        NSGraphicsContext.restoreGraphicsState()
        guard let data = rep.representation(using: .png, properties: [:]) else {
            throw NSError(domain: "CoordinatorChatAttachmentTests", code: 2)
        }
        return data
    }

    private func writePNG(named name: String) throws -> URL {
        let url = CoordinatorChatImageStaging.writableRoot()
            .appendingPathComponent("\(UUID().uuidString)-\(name)")
        try pngData().write(to: url)
        return url
    }

    @MainActor
    func testConfirmedDriverSwitchPreservesComposerAttachmentsAndRestoresQueuedAttachments() throws {
        let (model, _) = makeLiveModel(phase: .working)
        let queuedURL = try writePNG(named: "queued-shot.png")
        let draftURL = try writePNG(named: "draft-shot.png")
        let queuedAttachment = CoordinatorChatDraftAttachment(
            id: "att-queued", fileURL: queuedURL, filename: "queued-shot.png", isStaged: false
        )
        let draftAttachment = CoordinatorChatDraftAttachment(
            id: "att-draft", fileURL: draftURL, filename: "draft-shot.png", isStaged: false
        )

        XCTAssertTrue(model.send(text: "check queued screenshot", attachments: [queuedAttachment]))
        model.apply(.sent(clientMessageId: "client-1"), requestId: "send-1")
        model.draft = "still composing"
        model.addDraftAttachments([draftAttachment])

        model.beginConfirmedReplacement()
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-codex-2",
            update: .state(CoordinatorChatConnectionState(
                authState: .authenticated,
                cancelRequested: false,
                lastSeq: 1,
                phase: .idle,
                supportsAsyncTasks: true,
                supportsBackgroundSubagents: false,
                agentName: "@agentclientprotocol/codex-acp",
                agentVersion: "2.14.1-boss.1",
                mode: "read-only",
                model: "gpt-6.3-astra",
                sessionId: "codex-sess-2",
                usage: nil
            ))
        ))

        XCTAssertEqual(model.draft, "check queued screenshot\n\nstill composing")
        XCTAssertEqual(model.draftAttachments.map(\.filename), ["queued-shot.png", "draft-shot.png"])
        XCTAssertTrue(model.outgoing.isEmpty)
    }
}

/// Supplies an image-only drag to the actual AppKit destination overrides.
@MainActor
private final class ImageDragInfo: NSObject, NSDraggingInfo {
    let draggingPasteboard: NSPasteboard
    var draggingDestinationWindow: NSWindow? { nil }
    var draggingSourceOperationMask: NSDragOperation { .copy }
    var draggingLocation: NSPoint { .zero }
    var draggedImageLocation: NSPoint { .zero }
    nonisolated var draggedImage: NSImage? { nil }
    var draggingSource: Any? { nil }
    var draggingSequenceNumber: Int { 1 }
    var draggingFormation: NSDraggingFormation = .default
    var animatesToDestination = false
    var numberOfValidItemsForDrop = 1
    var springLoadingHighlight: NSSpringLoadingHighlight { .none }

    init(pasteboard: NSPasteboard) {
        draggingPasteboard = pasteboard
    }

    func slideDraggedImage(to screenPoint: NSPoint) {}
    nonisolated override func namesOfPromisedFilesDropped(atDestination dropDestination: URL) -> [String]? { nil }
    func resetSpringLoading() {}
    func enumerateDraggingItems(
        options enumOpts: NSDraggingItemEnumerationOptions,
        for view: NSView?,
        classes classArray: [AnyClass],
        searchOptions: [NSPasteboard.ReadingOptionKey: Any],
        using block: (NSDraggingItem, Int, UnsafeMutablePointer<ObjCBool>) -> Void
    ) {}
}
