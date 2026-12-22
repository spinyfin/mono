import Foundation

/// Which document the Review tab shows in its detail pane.
enum NavigatorReviewSurface: String, Hashable {
    case guide
    case attachedDoc
}

/// Engine-resolved attached doc for a work item, keyed the same way the
/// design-doc viewer fetches: GitHub `(repo, path, ref)`. `gitRef` is the
/// resolved branch, which is the PR head while the PR is open.
struct NavigatorReviewAttachedDoc: Equatable {
    let ref: DesignDocRef
    let webURL: String
    let title: String
    let artifact: CommentArtifactRef?

    static func resolved(from root: WorkTask) -> Self? {
        guard case .resolved(let resolved, _, let webURL, _)? = root.docLinkState else {
            return nil
        }
        return Self(
            ref: DesignDocRef(
                repoRemoteURL: resolved.repoRemoteURL,
                path: resolved.path,
                gitRef: resolved.contentRef
            ),
            webURL: webURL,
            title: (resolved.path as NSString).lastPathComponent,
            artifact: resolved.commentArtifact
        )
    }
}

/// Inputs the Review tab needs to choose between the generated guide, the
/// attached doc, and the empty-guide message. Unrelated task fields are
/// omitted so a live model publish does not rebuild the markdown view.
struct NavigatorReviewPanePresentation: Equatable {
    let hasReadableGuide: Bool
    let attached: NavigatorReviewAttachedDoc?
    let brokenReason: String?

    init(root: WorkTask) {
        hasReadableGuide = root.reviewGuideReadableVersionId != nil
        attached = NavigatorReviewAttachedDoc.resolved(from: root)
        if case .broken(let reason)? = root.docLinkState {
            brokenReason = reason
        } else {
            brokenReason = nil
        }
    }

    /// Guide wins when one exists; otherwise the attached doc fills the pane.
    var defaultSurface: NavigatorReviewSurface {
        if hasReadableGuide { return .guide }
        if attached != nil || brokenReason != nil { return .attachedDoc }
        return .guide
    }

    var showsSurfacePicker: Bool {
        hasReadableGuide && (attached != nil || brokenReason != nil)
    }

    var showsAttachedDoc: Bool {
        !hasReadableGuide && (attached != nil || brokenReason != nil)
    }
}

/// Cached GitHub body for the attached doc, observed independently of the
/// rest of the model so unrelated publishes do not re-render the viewer.
struct NavigatorReviewDocValue: Equatable {
    var pane: NavigatorReviewPanePresentation
    var content: DesignDocContent?

    @MainActor
    init(model: ChatViewModel, rootID: String, fallback: WorkTask) {
        let root = model.task(withID: rootID) ?? fallback
        pane = NavigatorReviewPanePresentation(root: root)
        content = pane.attached.flatMap { model.designDocContent(for: $0.ref) }
    }
}

/// What the attached-doc pane should render for a given fetch result.
enum NavigatorReviewDocBody: Equatable {
    case loading(webURL: String)
    case loaded(markdown: String, staleReason: String?, retryable: Bool)
    case failed(reason: String, retryable: Bool, webURL: String)
    case broken(reason: String, webURL: String?)

    static func from(pane: NavigatorReviewPanePresentation, content: DesignDocContent?) -> Self? {
        if let reason = pane.brokenReason {
            return .broken(reason: reason, webURL: pane.attached?.webURL)
        }
        guard let attached = pane.attached else { return nil }
        switch content {
        case .loaded(let markdown, let staleReason, let retryable):
            return .loaded(markdown: markdown, staleReason: staleReason, retryable: retryable)
        case .failed(let reason, let retryable):
            return .failed(reason: reason, retryable: retryable, webURL: attached.webURL)
        case nil:
            return .loading(webURL: attached.webURL)
        }
    }
}
