import XCTest
import SwiftUI
@testable import Boss

@MainActor
final class GuideCommentTests: XCTestCase {
    func testProposalWireMappingAndEachRenderedState() throws {
        try checkProposalStates(artifact: .reviewGuide(seriesID: "series", versionID: "new"))
    }

    func testDocumentProposalWireMappingAndEachRenderedState() throws {
        try checkProposalStates(artifact: .prDoc(repoRemoteURL: "repo", branch: "main", path: "design.md"))
    }

    private func checkProposalStates(artifact: CommentArtifactRef) throws {
        let layer = CommentLayer()
        let backend = GuideCommentBackend()
        layer.configure(source: "Same quote", baseURL: nil, artifact: artifact, backend: backend)
        for state in ["proposed", "approved", "dismissed", "superseded"] {
            let json = """
            {"id":"answer","comment_id":"question","entry_kind":"answer","author":"engine",
             "body":"Here is the answer","created_at":"2026-10-21T00:00:00Z",
             "proposed_edit":{"proposal":{"version":1,"title":"Clarify cost","instruction":"Update the explanation",
             "replacements":[{"path":"doc.md","old_text":"delta-only","new_text":"change-proportional"}]},
             "state":"\(state)","revision_id":"revision","revision_status":"in_progress","revision_product_id":"prod_other"}}
            """
            let wire = try JSONDecoder().decode(WireCommentThreadEntry.self, from: Data(json.utf8))
            let entry = CommentThreadEntry.from(wire)
            let edit = try XCTUnwrap(entry.proposedEdit)
            XCTAssertEqual(entry.body, "Here is the answer")
            XCTAssertEqual(edit.revisionProductID, "prod_other")
            XCTAssertEqual(edit.canAct, state == "proposed")
            XCTAssertEqual(edit.proposal.replacements.first?.oldText, "delta-only")
            if state == "approved" { XCTAssertEqual(edit.stateLabel, "Approved · In Progress") }
            let titles = ProposedEditCard.visibleActions(for: edit).map(\.rawValue)
            switch state {
            case "proposed":
                XCTAssertEqual(titles, ["Approve as revision", "Edit then approve", "Dismiss"])
            case "approved":
                XCTAssertEqual(titles, ["Open revision"])
            default:
                XCTAssertEqual(titles, [], "dismissed and superseded cards hide actions")
            }
            let view = NSHostingView(rootView: ProposedEditCard(entryID: entry.id, edit: edit, layer: layer))
            view.frame = NSRect(x: 0, y: 0, width: 640, height: 400)
            view.layoutSubtreeIfNeeded()
        }
        XCTAssertTrue(layer.approveEdit(entryID: "answer", instruction: "Reviewer tweak"))
        XCTAssertEqual(backend.approvedEntry, "answer")
        XCTAssertEqual(backend.approvedInstruction, "Reviewer tweak")
        layer.dismissEdit(entryID: "answer")
        XCTAssertEqual(backend.dismissedEntry, "answer")
        layer.revealRevision("revision", productID: "prod_other")
        XCTAssertEqual(backend.revealedRevision, "revision")
        XCTAssertEqual(backend.revealedProduct, "prod_other")
    }

    func testDocumentApprovalFailureStaysOnItsCommentAndRetryUsesEditedInstruction() throws {
        let engine = EngineClient(socketPath: "/tmp/document-proposal-\(UUID().uuidString).sock")
        engine.simulateConnectedForTesting = true
        let bridge = CommentEngineBridge(engine: engine, draftStore: GuideCommentDrafts(directory: nil))
        let artifact = CommentArtifactRef.prDoc(repoRemoteURL: "repo", branch: "main", path: "design.md")
        let layer = CommentLayer()
        layer.configure(source: "Gate cutover", baseURL: nil, artifact: artifact, backend: bridge)
        let rows = CommentPanelComponentScene.proposalComments(for: "proposal", artifactId: artifact.id)
        layer.applyList(rows)
        let entry = try XCTUnwrap(layer.comments.first?.threadEntries.first)
        var sent: [[String: Any]] = []
        engine.outboundRecorder = { sent.append($0) }

        layer.approveEdit(entryID: entry.id, instruction: "Update both sections and the migration example.")
        let first = try XCTUnwrap(bridge.pendingReviseDocRequests.keys.first)
        XCTAssertTrue(bridge.settleReviseDocError(message: "Cannot check the PR", requestId: first))
        XCTAssertEqual(layer.comments.first?.reviseError, "Cannot check the PR")
        XCTAssertEqual(ProposedEditCard.visibleActions(for: try XCTUnwrap(layer.comments.first?.threadEntries.first?.proposedEdit)),
                       [.approveAsRevision, .editThenApprove, .dismiss])
        XCTAssertFalse(bridge.settleReviseDocError(message: "Unrelated error", requestId: "other"))

        layer.approveEdit(entryID: entry.id, instruction: "Update both sections and the migration example.")
        XCTAssertEqual(sent.last?["instruction"] as? String, "Update both sections and the migration example.")
        let retry = try XCTUnwrap(bridge.pendingReviseDocRequests.keys.first)
        XCTAssertNotEqual(first, retry)
        let approved = CommentPanelComponentScene.proposalComments(for: "proposal-approved", artifactId: artifact.id)
        bridge.handleCommentResult(approved[0].comment, requestId: retry)
        bridge.handleCommentsList(artifactKind: artifact.kind, artifactId: artifact.id, comments: approved)
        XCTAssertTrue(bridge.pendingReviseDocRequests.isEmpty)
        XCTAssertNil(layer.comments.first?.reviseError)
        XCTAssertEqual(ProposedEditCard.visibleActions(for: try XCTUnwrap(layer.comments.first?.threadEntries.first?.proposedEdit)), [.openRevision])
    }

    func testDisconnectedApprovalWaitsForRetryAndSettles() throws {
        let engine = EngineClient(socketPath: "/tmp/document-proposal-disconnected-\(UUID().uuidString).sock")
        engine.simulateConnectedForTesting = false
        let bridge = CommentEngineBridge(engine: engine, draftStore: GuideCommentDrafts(directory: nil))
        let artifact = CommentArtifactRef.prDoc(repoRemoteURL: "repo", branch: "main", path: "design.md")
        let layer = CommentLayer()
        layer.configure(source: "Gate cutover", baseURL: nil, artifact: artifact, backend: bridge)
        let rows = CommentPanelComponentScene.proposalComments(for: "proposal", artifactId: artifact.id)
        layer.applyList(rows)
        let entry = try XCTUnwrap(layer.comments.first?.threadEntries.first)

        layer.approveEdit(entryID: entry.id, instruction: "Update both sections and the migration example.")
        let request = try XCTUnwrap(bridge.pendingReviseDocRequests.keys.first)
        XCTAssertTrue(engine.isAwaitingRetry(request))
        XCTAssertNil(layer.comments.first?.reviseError)
        XCTAssertFalse(layer.comments.first?.reviseNeedsAttention ?? true)
        XCTAssertEqual(layer.reviseDocMessage, "Will send on Retry.")

        let approved = CommentPanelComponentScene.proposalComments(for: "proposal-approved", artifactId: artifact.id)
        bridge.handleCommentResult(approved[0].comment, requestId: request)
        bridge.handleCommentsList(artifactKind: artifact.kind, artifactId: artifact.id, comments: approved)
        XCTAssertTrue(bridge.pendingReviseDocRequests.isEmpty)
        XCTAssertNil(layer.comments.first?.reviseError)
        XCTAssertNil(layer.reviseDocMessage)
        XCTAssertEqual(ProposedEditCard.visibleActions(for: try XCTUnwrap(layer.comments.first?.threadEntries.first?.proposedEdit)), [.openRevision])
    }

    func testAuthoringUsesVersionAndOriginalProjection() {
        let layer = CommentLayer()
        let backend = GuideCommentBackend()
        layer.configure(source: "Original quote", baseURL: nil,
                        artifact: .reviewGuide(seriesID: "series", versionID: "old"), backend: backend)
        layer.addComment(quoted: "Original quote", body: "Keep this behavior")
        XCTAssertEqual(backend.createdVersion, "old")
        XCTAssertEqual(backend.createdHash, CommentProjection.docVersion(forPlainText: "Original quote"))
        XCTAssertEqual(backend.resolvedVersion, "old")
        XCTAssertEqual(backend.resolveCount, 1)
        layer.updateSource("New guide prose", baseURL: nil)
        XCTAssertEqual(backend.resolveCount, 1, "guides must not re-resolve against mutated prose")
        XCTAssertEqual(layer.currentProjection(), CommentProjection.plainText(for: "New guide prose"))
        layer.reviseDoc()
        XCTAssertTrue(backend.didRevise)
    }

    func testUpdateSourceAssignsEmptyGuideMarkdownWithoutReresolving() {
        let layer = CommentLayer()
        let backend = GuideCommentBackend()
        layer.configure(source: "", baseURL: nil,
                        artifact: .reviewGuide(seriesID: "series", versionID: "late"), backend: backend)
        XCTAssertEqual(backend.resolveCount, 0)
        layer.updateSource("Original quote", baseURL: nil)
        XCTAssertEqual(layer.currentProjection(), CommentProjection.plainText(for: "Original quote"))
        XCTAssertEqual(backend.resolveCount, 0)
    }

    func testOlderFeedbackKeepsThreadsAndOnlyCurrentVersionHighlights() {
        let layer = CommentLayer()
        let backend = GuideCommentBackend()
        layer.configure(source: "Same quote", baseURL: nil,
                        artifact: .reviewGuide(seriesID: "series", versionID: "new"), backend: backend)
        let old = wireComment(id: "old-comment", version: "old")
        let current = wireComment(id: "new-comment", version: "new")
        layer.applyList([old, current])
        XCTAssertEqual(layer.currentVersionComments.map(\.id), ["new-comment"])
        XCTAssertEqual(layer.otherVersionComments.map(\.id), ["old-comment"])
        XCTAssertEqual(layer.otherVersionComments.first?.threadEntries.count, 1)
        var opened: String?
        layer.openOriginalGuide = { opened = $0 }
        layer.jumpTo(layer.otherVersionComments[0])
        XCTAssertEqual(opened, "old")
        XCTAssertNil(layer.flashingAnchor)
        layer.applyResolved([ResolvedComment(comment: old.comment,
            resolution: CommentResolution(kind: "orphan", length: nil, score: nil, start: nil))])
        XCTAssertEqual(layer.otherVersionComments[0].status, .active, "late replies for other versions cannot orphan feedback")
        layer.applyResolved([ResolvedComment(comment: current.comment,
            resolution: CommentResolution(kind: "fuzzy", length: 5, score: 0.95, start: 5))])
        XCTAssertEqual(layer.currentVersionComments[0].displayAnchor.exact, "quote")
        XCTAssertEqual(layer.currentVersionComments[0].quotedText, "Same quote")
        layer.applyList([old, current])
        XCTAssertEqual(layer.currentVersionComments[0].displayAnchor.exact, "quote")
        layer.reload()
        XCTAssertEqual(layer.otherVersionComments[0].quotedText, "Same quote")
    }

    func testDraftSurvivesViewerReplacementAndRemainsBoundToVersion() {
        let backend = GuideCommentBackend()
        let old = CommentLayer()
        old.configure(source: "Original quote", baseURL: nil,
                      artifact: .reviewGuide(seriesID: "series", versionID: "draft-old"), backend: backend)
        old.pendingQuotedText = "Original quote"
        old.pendingOccurrenceIndex = 2
        old.saveGuideDraft(body: "Unsaved feedback")
        old.reload()
        old.unbindFromEngine()
        let replacement = CommentLayer()
        replacement.configure(source: "New prose", baseURL: nil,
                              artifact: .reviewGuide(seriesID: "series", versionID: "draft-new"), backend: backend)
        XCTAssertNil(replacement.guideDraft)
        let original = CommentLayer()
        original.configure(source: "Original quote", baseURL: nil,
                           artifact: .reviewGuide(seriesID: "series", versionID: "draft-old"), backend: backend)
        XCTAssertEqual(original.guideDraft?.body, "Unsaved feedback")
        XCTAssertEqual(original.guideDraft?.quote, "Original quote")
        XCTAssertEqual(original.guideDraft?.occurrenceIndex, 2)
        original.resumeGuideDraft()
        original.cancelNewComment()
        XCTAssertNil(original.guideDraft)
    }

    func testRequestNewCommentPrefersLiveSelectionOverSavedDraft() {
        let backend = GuideCommentBackend()
        let layer = CommentLayer()
        layer.configure(source: "Original quote then Different quote", baseURL: nil,
                        artifact: .reviewGuide(seriesID: "series", versionID: "draft-sel"), backend: backend)
        layer.pendingQuotedText = "Original quote"
        layer.pendingOccurrenceIndex = 0
        layer.saveGuideDraft(body: "Unsaved feedback")
        layer.liveSelectionProvider = { "Different quote" }
        layer.requestNewComment()
        XCTAssertEqual(layer.pendingQuotedText, "Different quote")
        XCTAssertFalse(layer.pendingResumeDraft)
        XCTAssertEqual(layer.guideDraft?.quote, "Original quote")
        XCTAssertEqual(layer.guideDraft?.body, "Unsaved feedback")
        let composer = NSHostingController(rootView: CommentPopover(layer: layer))
        composer.loadView()
        layer.saveGuideDraft(body: "")
        layer.saveGuideDraft(body: "New feedback")
        layer.cancelNewComment()
        XCTAssertEqual(layer.guideDraft?.body, "Unsaved feedback")
        layer.requestNewComment(firstChar: "N")
        layer.saveGuideDraft(body: "New feedback")
        layer.addComment(quoted: "Different quote", body: "New feedback")
        XCTAssertEqual(layer.guideDraft?.quote, "Original quote")
        XCTAssertEqual(layer.guideDraft?.body, "Unsaved feedback")
    }

    func testResumeGuideDraftIgnoresLiveSelection() {
        let backend = GuideCommentBackend()
        let layer = CommentLayer()
        layer.configure(source: "Original quote then Different quote", baseURL: nil,
                        artifact: .reviewGuide(seriesID: "series", versionID: "draft-resume"), backend: backend)
        layer.pendingQuotedText = "Original quote"
        layer.pendingOccurrenceIndex = 2
        layer.saveGuideDraft(body: "Unsaved feedback")
        layer.liveSelectionProvider = { "Different quote" }
        layer.resumeGuideDraft()
        XCTAssertEqual(layer.pendingQuotedText, "Original quote")
        XCTAssertEqual(layer.pendingOccurrenceIndex, 2)
        XCTAssertEqual(layer.pendingTypeahead, "Unsaved feedback")
        XCTAssertTrue(layer.pendingResumeDraft)
    }

    func testEmptyQuoteDraftSurvivesViewerReplacementOnOriginalVersion() {
        let backend = GuideCommentBackend()
        let old = CommentLayer()
        old.configure(source: "Guide prose", baseURL: nil,
                      artifact: .reviewGuide(seriesID: "series", versionID: "empty-quote-old"), backend: backend)
        old.pendingQuotedText = ""
        old.pendingOccurrenceIndex = 0
        old.saveGuideDraft(body: "General feedback")
        old.reload()
        old.unbindFromEngine()
        let replacement = CommentLayer()
        replacement.configure(source: "New prose", baseURL: nil,
                              artifact: .reviewGuide(seriesID: "series", versionID: "empty-quote-new"), backend: backend)
        XCTAssertNil(replacement.guideDraft)
        let original = CommentLayer()
        original.configure(source: "Guide prose", baseURL: nil,
                           artifact: .reviewGuide(seriesID: "series", versionID: "empty-quote-old"), backend: backend)
        XCTAssertEqual(original.guideDraft?.body, "General feedback")
        XCTAssertEqual(original.guideDraft?.quote, "")
        XCTAssertEqual(original.guideDraft?.occurrenceIndex, 0)
        original.liveSelectionProvider = { "" }
        original.resumeGuideDraft()
        original.addComment(quoted: "", body: "General feedback")
        XCTAssertNil(backend.createdVersion)
        XCTAssertNotNil(original.guideDraft)
        original.liveSelectionProvider = { "Guide prose" }
        original.resumeGuideDraft()
        XCTAssertEqual(original.pendingQuotedText, "Guide prose")
        original.addComment(quoted: original.pendingQuotedText, body: "General feedback")
        XCTAssertEqual(backend.createdVersion, "empty-quote-old")
        XCTAssertNotNil(original.guideDraft, "keep draft until the engine confirms persistence")
        let persisted = WorkComment(
            id: "persisted", artifactId: "series", anchor: CommentAnchor(exact: "Guide prose"),
            artifactKind: WireArtifactKind.reviewGuide, author: "user:test", body: "General feedback",
            createdAt: "1", guideContext: GuideCommentContext(versionId: "empty-quote-old",
                comparisonId: "comparison", packetHash: "hash", baseSha: "base",
                mergeBaseSha: "merge", headSha: "head"))
        backend.guideCommentDrafts!.acknowledge(persisted)
        XCTAssertNil(original.guideDraft)
    }

    func testFailedPresentationKeepsResumeIntent() {
        let layer = CommentLayer()
        let backend = GuideCommentBackend()
        layer.configure(source: "Quote", baseURL: nil,
                        artifact: .reviewGuide(seriesID: "series", versionID: "pending"), backend: backend)
        layer.pendingQuotedText = "Quote"
        layer.saveGuideDraft(body: "Feedback")
        backend.guideCommentDrafts!.pendingResumeVersionId = "pending"
        defer {
            layer.cancelNewComment()
        }
        XCTAssertTrue(backend.guideCommentDrafts!.hasPendingResume(for: "pending"))
        XCTAssertFalse(layer.resumeGuideDraft(), "a guide without its host window cannot present")
        XCTAssertTrue(backend.guideCommentDrafts!.hasPendingResume(for: "pending"))
        let host = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 200, height: 200),
            styleMask: [.borderless], backing: .buffered, defer: false)
        host.contentView = NSView(frame: NSRect(x: 0, y: 0, width: 200, height: 200))
        layer.setHostWindow(host)
        XCTAssertFalse(
            backend.guideCommentDrafts!.hasPendingResume(for: "pending"),
            "binding the host window must retry presentation and drain the intent")
    }

    func testAcknowledgeClearsDraftWhenPersistedExactIsNormalized() {
        let backend = GuideCommentBackend()
        let multilineLayer = CommentLayer()
        let multilineSource = "- Embedded (built-in) checks — compiled into the binary"
        multilineLayer.configure(source: multilineSource, baseURL: nil,
                                 artifact: .reviewGuide(seriesID: "series", versionID: "ack-list"), backend: backend)
        // Selection capture reads projection text directly (never drawn list
        // markers), while `captureAnchor` still normalizes interior whitespace
        // and line-break runs to the canonical projection span.
        let rawQuote = "compiled   into\nthe binary"
        multilineLayer.pendingQuotedText = rawQuote
        multilineLayer.saveGuideDraft(body: "Keep binary")
        multilineLayer.addComment(quoted: rawQuote, body: "Keep binary")
        XCTAssertEqual(multilineLayer.guideDrafts.count, 1)
        let normalizedAnchor = CommentLayer.captureAnchor(
            quoted: rawQuote, occurrenceIndex: 0, in: CommentProjection.plainText(for: multilineSource))
        XCTAssertEqual(normalizedAnchor.exact, "compiled into the binary")
        backend.guideCommentDrafts!.acknowledge(WorkComment(
            id: "list", artifactId: "series", anchor: CommentAnchor(exact: normalizedAnchor.exact),
            artifactKind: WireArtifactKind.reviewGuide, author: "user:test", body: "Keep binary",
            createdAt: "1", guideContext: GuideCommentContext(versionId: "ack-list",
                comparisonId: "comparison", packetHash: "hash", baseSha: "base",
                mergeBaseSha: "merge", headSha: "head")))
        XCTAssertNil(multilineLayer.guideDraft)

        let wsLayer = CommentLayer()
        wsLayer.configure(source: "trailing quote", baseURL: nil,
                          artifact: .reviewGuide(seriesID: "series", versionID: "ack-ws"), backend: backend)
        wsLayer.pendingQuotedText = "quote   "
        wsLayer.saveGuideDraft(body: "Trim me")
        wsLayer.addComment(quoted: "quote   ", body: "Trim me")
        let wsAnchor = CommentLayer.captureAnchor(
            quoted: "quote   ", occurrenceIndex: 0, in: CommentProjection.plainText(for: "trailing quote"))
        XCTAssertEqual(wsAnchor.exact, "quote")
        backend.guideCommentDrafts!.acknowledge(WorkComment(
            id: "ws", artifactId: "series", anchor: CommentAnchor(exact: wsAnchor.exact),
            artifactKind: WireArtifactKind.reviewGuide, author: "user:test", body: "Trim me",
            createdAt: "1", guideContext: GuideCommentContext(versionId: "ack-ws",
                comparisonId: "comparison", packetHash: "hash", baseSha: "base",
                mergeBaseSha: "merge", headSha: "head")))
        XCTAssertNil(wsLayer.guideDraft)
    }

    func testSecondComposerDraftSurvivesViewerReplacementAndFailedSave() {
        let backend = GuideCommentBackend()
        let original = CommentLayer()
        original.configure(source: "Original quote then Different quote", baseURL: nil,
                           artifact: .reviewGuide(seriesID: "series", versionID: "two-composers"), backend: backend)
        original.pendingQuotedText = "Original quote"
        original.saveGuideDraft(body: "Parked A")
        original.liveSelectionProvider = { "Different quote" }
        original.requestNewComment()
        original.saveGuideDraft(body: "Composer B")
        original.addComment(quoted: "Different quote", body: "Composer B")
        XCTAssertEqual(
            original.guideDrafts.map(\.body).sorted(),
            ["Composer B", "Parked A"],
            "a failed persist must keep composer B alongside the parked draft")
        XCTAssertEqual(original.guideDraft?.body, "Parked A")

        original.reload()
        original.unbindFromEngine()
        let replacement = CommentLayer()
        replacement.configure(source: "Original quote then Different quote", baseURL: nil,
                              artifact: .reviewGuide(seriesID: "series", versionID: "two-composers"), backend: backend)
        XCTAssertEqual(replacement.guideDrafts.map(\.body).sorted(), ["Composer B", "Parked A"])
        replacement.resumeGuideDraft()
        XCTAssertEqual(replacement.pendingTypeahead, "Parked A")
        replacement.cancelNewComment()
        XCTAssertEqual(replacement.guideDraft?.body, "Composer B")
        replacement.resumeGuideDraft()
        XCTAssertEqual(replacement.pendingTypeahead, "Composer B")
    }

    private func wireComment(id: String, version: String) -> CommentWithThread {
        CommentWithThread(comment: WorkComment(
            id: id, artifactId: "series", anchor: CommentAnchor(exact: "Same quote"),
            artifactKind: WireArtifactKind.reviewGuide, author: "user:test", body: "Feedback", createdAt: "1",
            guideContext: GuideCommentContext(versionId: version, comparisonId: "comparison",
                packetHash: "hash", baseSha: "base", mergeBaseSha: "merge", headSha: "head")),
            threadEntries: [WireCommentThreadEntry(id: "reply", commentId: id, entryKind: "operator_followup",
                author: "user:test", body: "Reply", reviseTaskId: nil, answerAgentRunId: nil, createdAt: "2")],
            answerAgentRunning: false, answerAgentFailed: false)
    }
}

@MainActor
private final class GuideCommentBackend: CommentBackend {
    let author = "user:test"
    let guideCommentDrafts: GuideCommentDrafts? = GuideCommentDrafts(directory: nil)
    var createdVersion: String?
    var resolvedVersion: String?
    var createdHash: String?
    var didRevise = false
    var resolveCount = 0
    func registerCommentLayer(_ layer: CommentLayer, artifactKind: String, artifactId: String) {}
    func unregisterCommentLayer(_ layer: CommentLayer) {}
    func createComment(artifactKind: String, artifactId: String, anchor: CommentAnchor, body: String,
                       docVersion: String, guideVersionId: String?) {
        createdVersion = guideVersionId
        createdHash = docVersion
    }
    func listComments(artifactKind: String, artifactId: String, includeResolved: Bool) {}
    func resolveComments(artifactKind: String, artifactId: String, plainText: String, guideVersionId: String?) {
        resolvedVersion = guideVersionId
        resolveCount += 1
    }
    func dismissComment(commentId: String) {}
    func setStatus(commentId: String, status: String) {}
    func updateAnchor(commentId: String, anchor: CommentAnchor, newDocVersion: String) {}
    func setIntent(commentId: String, intent: String) {}
    func fetchBannerState(artifactKind: String, artifactId: String) {}
    var approvedEntry: String?
    var approvedInstruction: String?
    var dismissedEntry: String?
    var revealedRevision: String?
    func approveEdit(entryID: String, instruction: String?) {
        approvedEntry = entryID
        approvedInstruction = instruction
    }
    func dismissEdit(entryID: String) { dismissedEntry = entryID }
    var revealedProduct: String?
    func revealRevision(_ id: String, productID: String?) {
        revealedRevision = id
        revealedProduct = productID
    }
    func postFollowup(commentId: String, body: String) {}
    func reviseDoc(artifactKind: String, artifactId: String, commentIds: [String]?) { didRevise = true }
}
