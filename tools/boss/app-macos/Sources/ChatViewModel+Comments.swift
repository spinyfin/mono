import AppKit
import Foundation

/// The narrow engine surface a [`CommentLayer`] needs, so the layer's logic can
/// be unit-tested against a fake. `ChatViewModel` owns the production
/// implementation ([`CommentEngineBridge`]); `CommentLayer` holds a reference to
/// it and calls it to persist mutations, while the bridge calls back into the
/// layer's `apply*` methods when engine replies land.
@MainActor
protocol CommentBackend: AnyObject {
    /// Author identity stamped on created comments (`user:<name>`).
    var author: String { get }
    var guideCommentDrafts: GuideCommentDrafts? { get }

    /// Begin backing `layer` with the engine's comments for the given artifact:
    /// subscribe to the comment topic and kick an initial list. Idempotent.
    func registerCommentLayer(_ layer: CommentLayer, artifactKind: String, artifactId: String)
    /// Stop backing `layer` and unsubscribe (when it's the last on its topic).
    func unregisterCommentLayer(_ layer: CommentLayer)

    func createComment(artifactKind: String, artifactId: String, anchor: CommentAnchor, body: String, docVersion: String, guideVersionId: String?)
    func listComments(artifactKind: String, artifactId: String, includeResolved: Bool)
    func resolveComments(artifactKind: String, artifactId: String, plainText: String, guideVersionId: String?)
    func dismissComment(commentId: String)
    func setStatus(commentId: String, status: String)
    func updateAnchor(commentId: String, anchor: CommentAnchor, newDocVersion: String)
    /// Manually reclassify a comment's intent (sidebar badge override).
    func setIntent(commentId: String, intent: String)
    /// Fetch the `[Revise]`-banner summary for an artifact.
    func fetchBannerState(artifactKind: String, artifactId: String)
    /// Post an operator follow-up reply in a bucket-2 comment's thread.
    func postFollowup(commentId: String, body: String)
    func approveEdit(entryID: String, instruction: String?)
    func dismissEdit(entryID: String)
    func revealRevision(_ id: String, productID: String?)
    /// The `[Revise]`-banner or per-comment Retry action: address unaddressed
    /// `revision` comments (or `commentIds` when supplied) on the artifact.
    func reviseDoc(artifactKind: String, artifactId: String, commentIds: [String]?)
    /// Whether a user-authored submission (`action` names it for the
    /// "not saved" notice) can be accepted now. Composers keep their draft
    /// when this returns false.
    func canAcceptUserSubmission(describing action: String) -> Bool
}

extension CommentBackend {
    func reviseDoc(artifactKind: String, artifactId: String) {
        reviseDoc(artifactKind: artifactKind, artifactId: artifactId, commentIds: nil)
    }
    func canAcceptUserSubmission(describing action: String) -> Bool { true }
    var guideCommentDrafts: GuideCommentDrafts? { nil }
}

/// Current comment author identity. Best-effort from the macOS login name until
/// the app carries a real account/email; the engine stores it verbatim for the
/// audit trail (`work_comments.author`).
enum CommentAuthor {
    static let current = "user:\(NSUserName())"
}

/// Routes the engine's comment RPC replies and `comments.artifact.*` topic
/// invalidations to the right open [`CommentLayer`], and forwards the layer's
/// mutations to [`EngineClient`]. Owned by `ChatViewModel`; one instance per
/// session. This is the multiplexer the single `EngineClient.onEvent` funnel
/// lacked — comment events fan out to per-artifact layers here.
@MainActor
final class CommentEngineBridge: CommentBackend {
    private let engine: EngineClient
    let author: String
    let draftStore: GuideCommentDrafts
    var guideCommentDrafts: GuideCommentDrafts? { draftStore }
    /// Told when the retry queue is full so the owner can surface the notice.
    var onSubmissionRejected: ((String) -> Void)?
    /// Told when a submission is accepted, so a stale "not saved" notice clears.
    var onSubmissionAccepted: (() -> Void)?
    var onRevealRevision: ((String, String?) -> Void)?

    /// Active registrations keyed by the layer's identity. Weak layer refs so a
    /// closed viewer deallocates; stale entries are pruned lazily on routing.
    private struct Registration {
        weak var layer: CommentLayer?
        let artifactKind: String
        let artifactId: String
    }
    private var registrations: [ObjectIdentifier: Registration] = [:]
    var registeredLayersForTesting: [CommentLayer] { registrations.values.compactMap(\.layer) }

    /// In-flight `comments_revise_doc` calls, keyed by the envelope request id
    /// `EngineClient.sendLine` stamped on them, so every outcome (result,
    /// `work_error`/`error`, rejected send, reconnect, discard) settles only
    /// the issuing artifact and comment(s) without shifting subsequent replies
    /// onto the wrong layer.
    struct PendingReviseDocRequest {
        let kind: String
        let id: String
        let commentIds: [String]?
    }
    private(set) var pendingReviseDocRequests: [String: PendingReviseDocRequest] = [:]
    private var pendingReviseDocOrder: [String] = []

    /// In-flight `comments_set_intent` calls, keyed by the envelope request
    /// id `EngineClient.sendLine` stamped on them, so a `work_error` reply
    /// can be routed back to the comment whose picker sent it — rather than
    /// falling through to the kanban-oriented `workError` handling, which
    /// cannot tell a refused reclassification from a failed board move.
    /// Settled by the `comment_result` echo or the correlated error.
    private(set) var pendingIntentRequests: [String: String] = [:]
    private var latestIntentRequest: [String: String] = [:]

    init(engine: EngineClient, author: String = CommentAuthor.current, draftStore: GuideCommentDrafts = GuideCommentDrafts()) {
        self.draftStore = draftStore
        self.engine = engine
        self.author = author
    }

    /// The per-artifact comment topic (`wire.rs` `comment_topic`):
    /// `comments.artifact.<kind>:<id>`. The id itself may contain colons
    /// (`pr_doc:<repo>:<branch>:<path>`); they are not escaped.
    static func topic(artifactKind: String, artifactId: String) -> String {
        "comments.artifact.\(artifactKind):\(artifactId)"
    }

    // MARK: CommentBackend — registration

    func registerCommentLayer(_ layer: CommentLayer, artifactKind: String, artifactId: String) {
        let key = ObjectIdentifier(layer)
        let alreadyBackingArtifact = isArtifactSubscribed(kind: artifactKind, id: artifactId)
        registrations[key] = Registration(layer: layer, artifactKind: artifactKind, artifactId: artifactId)
        if !alreadyBackingArtifact {
            engine.sendSubscribe(topics: [Self.topic(artifactKind: artifactKind, artifactId: artifactId)])
        }
        // The layer drives the initial fetch (list + resolve) from `configure`,
        // once it has the source to compute the plain-text projection from.
    }

    func unregisterCommentLayer(_ layer: CommentLayer) {
        let key = ObjectIdentifier(layer)
        guard let reg = registrations.removeValue(forKey: key) else { return }
        if !isArtifactSubscribed(kind: reg.artifactKind, id: reg.artifactId) {
            engine.sendUnsubscribe(topics: [Self.topic(artifactKind: reg.artifactKind, artifactId: reg.artifactId)])
        }
    }

    private func isArtifactSubscribed(kind: String, id: String) -> Bool {
        registrations.values.contains { $0.layer != nil && $0.artifactKind == kind && $0.artifactId == id }
    }

    // MARK: CommentBackend — mutations / reads

    func createComment(artifactKind: String, artifactId: String, anchor: CommentAnchor, body: String, docVersion: String, guideVersionId: String?) {
        engine.sendCommentsCreate(
            artifactKind: artifactKind,
            artifactId: artifactId,
            anchor: anchor,
            body: body,
            author: author,
            docVersion: docVersion,
            plainTextProjectionVersion: CommentProjection.version,
            guideVersionId: guideVersionId
        )
    }

    func listComments(artifactKind: String, artifactId: String, includeResolved: Bool) {
        engine.sendCommentsList(artifactKind: artifactKind, artifactId: artifactId, includeResolved: includeResolved)
    }

    func resolveComments(artifactKind: String, artifactId: String, plainText: String, guideVersionId: String?) {
        engine.sendCommentsResolve(
            artifactKind: artifactKind,
            artifactId: artifactId,
            plainText: plainText,
            plainTextProjectionVersion: CommentProjection.version,
            guideVersionId: guideVersionId
        )
    }

    func dismissComment(commentId: String) {
        engine.sendCommentsDismiss(commentId: commentId, actor: author)
    }

    func setStatus(commentId: String, status: String) {
        engine.sendCommentsSetStatus(commentId: commentId, status: status, actor: author)
    }

    func updateAnchor(commentId: String, anchor: CommentAnchor, newDocVersion: String) {
        engine.sendCommentsUpdateAnchor(
            commentId: commentId,
            anchor: anchor,
            newDocVersion: newDocVersion,
            plainTextProjectionVersion: CommentProjection.version
        )
    }

    func setIntent(commentId: String, intent: String) {
        guard let requestId = engine.sendCommentsSetIntent(commentId: commentId, intent: intent) else {
            // Rejected sends have no reply to settle the picker.
            latestIntentRequest[commentId] = nil
            forEachLayer(containing: commentId) {
                $0.applyIntentRefusal(commentId: commentId, reason: "Kind change was not sent. Connect to the engine or clear the Retry queue, then try again.")
            }
            return
        }
        pendingIntentRequests[requestId] = commentId
        latestIntentRequest[commentId] = requestId
        if engine.isAwaitingRetry(requestId) {
            forEachLayer(containing: commentId) { $0.showIntentRetryNotice(commentId: commentId) }
        }
    }

    /// A `work_error` reply that answers an in-flight `comments_set_intent`:
    /// the engine refused the reclassification and `message` is its reason.
    /// Returns `false` when `requestId` is not one of ours, so the caller's
    /// generic handling still applies to every other error.
    func settleIntentRefusal(message: String, requestId: String?) -> Bool {
        guard let requestId, let commentId = pendingIntentRequests.removeValue(forKey: requestId) else { return false }
        if latestIntentRequest[commentId] == requestId {
            latestIntentRequest[commentId] = nil
            forEachLayer(containing: commentId) { $0.applyIntentRefusal(commentId: commentId, reason: message) }
        }
        return true
    }

    func fetchBannerState(artifactKind: String, artifactId: String) {
        engine.sendCommentsBannerState(artifactKind: artifactKind, artifactId: artifactId)
    }

    func canAcceptUserSubmission(describing action: String) -> Bool {
        guard engine.hasRoomForDisconnectedActions() else {
            onSubmissionRejected?(action)
            return false
        }
        onSubmissionAccepted?()
        return true
    }

    func approveEdit(entryID: String, instruction: String?) {
        let comment = registrations.values.compactMap({ $0.layer }).flatMap({ $0.comments })
            .first(where: { $0.threadEntries.contains(where: { $0.id == entryID }) })
        guard let requestId = engine.sendCommentsApproveEdit(entryID: entryID, instruction: instruction) else {
            if let comment {
                forEachLayer(containing: comment.id) {
                    $0.applyReviseDocFailure(commentIds: [comment.id], reason: "Approval was not sent. Connect to the engine or clear the Retry queue, then try again.")
                }
            }
            return
        }
        guard let comment, let registration = registrations.values.first(where: {
            $0.layer?.comments.contains(where: { $0.id == comment.id }) == true
        }) else { return }
        pendingReviseDocRequests[requestId] = PendingReviseDocRequest(
            kind: registration.artifactKind, id: registration.artifactId, commentIds: [comment.id]
        )
        pendingReviseDocOrder.append(requestId)
        if engine.isAwaitingRetry(requestId) {
            forEachLayer(containing: comment.id) { $0.showReviseRetryNotice() }
        }
    }

    func dismissEdit(entryID: String) {
        engine.sendCommentsDismissEdit(entryID: entryID)
    }

    func revealRevision(_ id: String, productID: String?) { onRevealRevision?(id, productID) }

    func postFollowup(commentId: String, body: String) {
        engine.sendCommentsPostFollowup(commentId: commentId, body: body, author: author)
    }

    func reviseDoc(artifactKind: String, artifactId: String, commentIds: [String]? = nil) {
        guard let requestId = engine.sendCommentsReviseDoc(
            artifactKind: artifactKind,
            artifactId: artifactId,
            commentIds: commentIds
        ) else {
            forEachLayer(kind: artifactKind, id: artifactId) {
                $0.applyReviseDocFailure(
                    commentIds: commentIds,
                    reason: "Revision request was not sent. Connect to the engine or clear the Retry queue, then try again."
                )
            }
            return
        }
        pendingReviseDocRequests[requestId] = PendingReviseDocRequest(
            kind: artifactKind,
            id: artifactId,
            commentIds: commentIds
        )
        pendingReviseDocOrder.append(requestId)
    }

    /// A `work_error` or `error` reply that answers an in-flight
    /// `comments_revise_doc`: clears both the pending artifact entry and the
    /// per-comment retrying state, and surfaces the failure reason.
    func settleReviseDocError(message: String, requestId: String?) -> Bool {
        guard let requestId, let pending = removePendingReviseDocRequest(requestId: requestId) else {
            return false
        }
        forEachLayer(kind: pending.kind, id: pending.id) {
            $0.applyReviseDocFailure(commentIds: pending.commentIds, reason: message)
        }
        return true
    }

    private func removePendingReviseDocRequest(requestId: String) -> PendingReviseDocRequest? {
        guard let pending = pendingReviseDocRequests.removeValue(forKey: requestId) else { return nil }
        pendingReviseDocOrder.removeAll { $0 == requestId }
        return pending
    }

    // MARK: Event routing (called from ChatViewModel.handle)

    func handleCommentsList(artifactKind: String, artifactId: String, comments: [CommentWithThread]) {
        for comment in comments { draftStore.acknowledge(comment.comment) }
        forEachLayer(kind: artifactKind, id: artifactId) { $0.applyList(comments) }
    }

    func handleCommentsResolved(artifactKind: String, artifactId: String, comments: [ResolvedComment]) {
        forEachLayer(kind: artifactKind, id: artifactId) { $0.applyResolved(comments) }
    }

    /// A single-comment mutation echo. The origin session may not receive its
    /// own topic invalidation, so reload the owning artifact's layer(s) here to
    /// stay fresh after a self-initiated create/dismiss.
    func handleCommentResult(_ comment: WorkComment, requestId: String? = nil) {
        draftStore.acknowledge(comment)
        let settledApproval = requestId.flatMap { removePendingReviseDocRequest(requestId: $0) }
        let matchesIntent = requestId.flatMap { pendingIntentRequests.removeValue(forKey: $0) } == comment.id
        let settlesSelection = matchesIntent && latestIntentRequest[comment.id] == requestId
        if settlesSelection { latestIntentRequest[comment.id] = nil }
        forEachLayer(kind: comment.artifactKind, id: comment.artifactId) {
            if settledApproval != nil { $0.clearReviseRetryNotice() }
            $0.applyCommentResult(comment, settlesIntent: settlesSelection)
            $0.reload()
        }
    }

    func handleCommentsBannerState(artifactKind: String, artifactId: String, state: CommentsBannerState) {
        forEachLayer(kind: artifactKind, id: artifactId) { $0.applyBannerState(state) }
    }

    func handleCommentsReviseDocResult(_ outcome: ReviseDocOutcome, requestId: String? = nil) {
        let pending: PendingReviseDocRequest?
        if let requestId {
            pending = removePendingReviseDocRequest(requestId: requestId)
        } else if let oldest = pendingReviseDocOrder.first {
            pending = removePendingReviseDocRequest(requestId: oldest)
        } else {
            pending = nil
        }
        guard let pending else { return }
        forEachLayer(kind: pending.kind, id: pending.id) {
            $0.applyReviseDocOutcome(outcome, commentIds: pending.commentIds)
        }
    }

    /// A `comments.artifact.*` topic invalidation (fired by another session's
    /// mutation). Reload every layer bound to that artifact.
    func handleCommentInvalidation(topic: String) {
        for reg in registrations.values {
            guard let layer = reg.layer else { continue }
            if Self.topic(artifactKind: reg.artifactKind, artifactId: reg.artifactId) == topic {
                layer.reload()
            }
        }
    }

    /// Revision lifecycle changes refresh the status shown on approved cards.
    func handleProposalRevisionInvalidation(itemIDs: [String]) {
        let changed = Set(itemIDs)
        guard !changed.isEmpty else { return }
        for reg in registrations.values {
            guard let layer = reg.layer else { continue }
            let referencesChangedRevision = layer.comments.contains { comment in
                comment.threadEntries.contains { entry in
                    guard let id = entry.proposedEdit?.revisionID else { return false }
                    return changed.contains(id)
                }
            }
            if referencesChangedRevision { layer.reload() }
        }
    }

    /// Returns true when `topic` is a comment-artifact topic (so `ChatViewModel`
    /// can route it here without owning the grammar).
    static func isCommentTopic(_ topic: String) -> Bool {
        topic.hasPrefix("comments.artifact.")
    }

    /// On reconnect the engine dropped every subscription; re-subscribe each
    /// active artifact and reload its layers.
    func handleReconnected() {
        // Replies to requests sent before the drop are gone with the old
        // session; the reload below re-reads the engine's state instead.
        abandonIntentRequests(pendingIntentRequests.keys.filter { !engine.isAwaitingRetry($0) },
                              reason: "Request interrupted by reconnect. Pick a kind to try again.")
        abandonReviseDocRequests(pendingReviseDocRequests.keys.filter { !engine.isAwaitingRetry($0) },
                                 reason: "Revision request interrupted by reconnect. Try again.")
        var resubscribed = Set<String>()
        for reg in registrations.values {
            guard let layer = reg.layer else { continue }
            let topic = Self.topic(artifactKind: reg.artifactKind, artifactId: reg.artifactId)
            if resubscribed.insert(topic).inserted {
                engine.sendSubscribe(topics: [topic])
            }
            layer.reload()
        }
    }

    func handleDiscardedRequests(_ requestIds: [String]) {
        abandonIntentRequests(requestIds, reason: "Kind change discarded.")
        abandonReviseDocRequests(requestIds, reason: "Revision request discarded.")
    }

    private func abandonReviseDocRequests(_ requestIds: [String], reason: String) {
        for requestId in requestIds {
            guard let pending = removePendingReviseDocRequest(requestId: requestId) else { continue }
            forEachLayer(kind: pending.kind, id: pending.id) {
                $0.applyReviseDocFailure(commentIds: pending.commentIds, reason: reason)
            }
        }
    }

    private func abandonIntentRequests(_ requestIds: [String], reason: String) {
        for requestId in requestIds {
            guard let commentId = pendingIntentRequests.removeValue(forKey: requestId),
                  latestIntentRequest[commentId] == requestId else { continue }
            latestIntentRequest[commentId] = nil
            forEachLayer(containing: commentId) {
                $0.applyIntentRefusal(commentId: commentId, reason: reason)
            }
        }
    }

    /// The socket never went down (see `EngineEvent.resyncRequired`), so
    /// subscriptions are still live — just reload every open layer to
    /// recover any comment invalidation the engine dropped during the burst.
    func reloadOpenLayers() {
        for reg in registrations.values {
            reg.layer?.reload()
        }
    }

    private func forEachLayer(kind: String, id: String, _ body: (CommentLayer) -> Void) {
        for reg in registrations.values where reg.artifactKind == kind && reg.artifactId == id {
            if let layer = reg.layer { body(layer) }
        }
    }

    /// Every registered layer currently showing `commentId` — for replies
    /// that identify a comment but not its artifact (a `work_error`).
    private func forEachLayer(containing commentId: String, _ body: (CommentLayer) -> Void) {
        for reg in registrations.values {
            guard let layer = reg.layer, layer.comments.contains(where: { $0.id == commentId }) else { continue }
            body(layer)
        }
    }
}
