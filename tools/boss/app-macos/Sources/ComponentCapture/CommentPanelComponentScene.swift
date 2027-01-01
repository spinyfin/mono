import SwiftUI

/// Headless component-capture scene for the markdown viewer's comment panel
/// (`MarkdownDocumentChrome` + `CommentSidebar`).
@MainActor
enum CommentPanelComponentScene {
    static let defaultSize = CGSize(width: 960, height: 620)

    static let sampleMarkdown = """
    # Merge Manager: Land Changes Fast and Keep Main Green

    ## Staged Rollout

    1. Keep the existing merge poller authoritative while dark-launching queue shadows.
    2. Gate cutover per product behind an explicit merge mechanism setting.
    3. Stage daemon topology and placement carefully:
       1. Keep spoke workers stateless across queue handoffs.
       2. **Decision S2 (ship local Unix-socket daemon placement first, proven alongside remote spoke execution)** so local restarts stay sub-second.
    """

    static let supportedStates = [
        "in-revision",
        "anchor-lost-in-revision",
        "failed-retry",
        "stuck-attention",
        "waiting-for-revise",
        "unclaimed-auto-revise",
        "empty",
    ]

    static let scene = ComponentCaptureScene(
        name: "comment-panel",
        summary: "Markdown document viewer with expanded comment panel",
        defaultSize: defaultSize,
        states: supportedStates,
        makeView: { context in
            let state = context.state ?? "in-revision"
            return AnyView(makeView(state: state, size: context.size))
        }
    )

    static func makeView(state: String, size: CGSize) -> some View {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true

        let artifact = CommentArtifactRef.prDoc(
            repoRemoteURL: "git@github.com:spinyfin/mono.git",
            branch: "boss/exec_5683",
            path: "tools/boss/docs/designs/merge-manager-land-changes-fast-and-keep-main-green.md"
        )

        model.engine.outboundRecorder = { payload in
            switch payload["type"] as? String {
            case "comments_list":
                DispatchQueue.main.async {
                    let rows = fixtureComments(for: state, artifactId: artifact.id)
                    model.commentBridge.handleCommentsList(
                        artifactKind: artifact.kind,
                        artifactId: artifact.id,
                        comments: rows
                    )
                    for layer in model.commentBridge.registeredLayersForTesting {
                        layer.sidebarExpanded = true
                    }
                }
            case "comments_banner_state":
                DispatchQueue.main.async {
                    model.commentBridge.handleCommentsBannerState(
                        artifactKind: artifact.kind,
                        artifactId: artifact.id,
                        state: fixtureBanner(for: state)
                    )
                }
            case "comments_resolve":
                DispatchQueue.main.async {
                    let resolved = fixtureResolutions(for: state, artifactId: artifact.id)
                    if !resolved.isEmpty {
                        model.commentBridge.handleCommentsResolved(
                            artifactKind: artifact.kind,
                            artifactId: artifact.id,
                            comments: resolved
                        )
                    }
                    for layer in model.commentBridge.registeredLayersForTesting {
                        layer.sidebarExpanded = true
                    }
                }
            default:
                break
            }
        }

        return MarkdownDocumentChrome(
            title: "Merge Manager: Land Changes Fast and Keep Main Green",
            repoLabel: "spinyfin/mono",
            subtitle: "tools/boss/docs/designs/merge-manager-land-changes-fast-and-keep-main-green.md",
            source: sampleMarkdown,
            artifact: artifact,
            commentsEnabled: true
        )
        .environment(\.commentBackend, model.commentBridge)
        .frame(width: size.width, height: size.height)
        .background(Color(nsColor: .windowBackgroundColor))
    }

    private static func fixtureBanner(for state: String) -> CommentsBannerState {
        switch state {
        case "in-revision", "anchor-lost-in-revision":
            return CommentsBannerState(revisable: false, unresolvedCount: 0, inRevisionCount: 1)
        case "stuck-attention":
            return CommentsBannerState(revisable: true, unresolvedCount: 1, inRevisionCount: 0)
        case "waiting-for-revise":
            return CommentsBannerState(revisable: true, unresolvedCount: 1, inRevisionCount: 0, autoReviseEnabled: false)
        case "unclaimed-auto-revise":
            return CommentsBannerState(revisable: true, unresolvedCount: 1, inRevisionCount: 0, autoReviseEnabled: true)
        default:
            return CommentsBannerState(revisable: false, unresolvedCount: 0, inRevisionCount: 0)
        }
    }

    private static func fixtureComments(for state: String, artifactId: String) -> [CommentWithThread] {
        switch state {
        case "empty":
            return []
        case "anchor-lost-in-revision":
            return [
                CommentWithThread(
                    comment: WorkComment(
                        id: "cmt_removed",
                        artifactId: artifactId,
                        anchor: CommentAnchor(
                            exact: "Earlier rollout clause removed after review",
                            prefix: "Stage daemon topology and placement carefully:",
                            suffix: "Keep spoke workers stateless"
                        ),
                        artifactKind: "pr_doc",
                        author: "user:reviewer",
                        body: "Restore the explicit socket-cleanup step for local restarts.",
                        createdAt: "1798500000",
                        status: "in_revision",
                        lastResolvedWith: "orphan",
                        intent: "revision",
                        intentConfidence: 0.90,
                        reviseTaskId: "rev_2"
                    ),
                    threadEntries: [],
                    answerAgentRunning: false,
                    answerAgentFailed: false
                ),
            ]
        case "failed-retry":
            return [
                CommentWithThread(
                    comment: WorkComment(
                        id: "cmt_failed",
                        artifactId: artifactId,
                        anchor: CommentAnchor(
                            exact: "Unix-socket daemon placement first",
                            prefix: "Keep spoke workers stateless across queue handoffs.Decision S2 (ship local ",
                            suffix: ", proven alongside remote spoke execution) so local restarts"
                        ),
                        artifactKind: "pr_doc",
                        author: "user:reviewer",
                        body: "Split local socket lifecycle from remote spoke transport in S2.",
                        createdAt: "1798500000",
                        status: "active",
                        lastResolvedWith: "exact",
                        intent: "revision",
                        intentConfidence: 0.88,
                        reviseTaskId: nil,
                        reviseFailedAt: "1798500002",
                        reviseError: "pr_doc:git@github.com:spinyfin/mono.git:boss/exec_5683:tools/boss/docs/designs/merge-manager.md is not a design/investigation-owned document"
                    ),
                    threadEntries: [],
                    answerAgentRunning: false,
                    answerAgentFailed: false
                ),
            ]
        case "stuck-attention":
            return [
                CommentWithThread(
                    comment: WorkComment(
                        id: "cmt_5683",
                        artifactId: artifactId,
                        anchor: CommentAnchor(
                            exact: "  3.   2. Unix-socket daemon placement first",
                            prefix: "",
                            suffix: ""
                        ),
                        artifactKind: "pr_doc",
                        author: "user:reviewer",
                        body: "Split local socket lifecycle from remote spoke transport in S2.",
                        createdAt: "1798500000",
                        status: "orphaned",
                        lastResolvedWith: "orphan",
                        intent: "revision",
                        intentConfidence: 0.80,
                        reviseTaskId: nil,
                        reviseFailedAt: "1798500002",
                        reviseError: "Anchor was lost before a revision was created. Retry to create a revision using the original quote.",
                        reviseNeedsAttention: true
                    ),
                    threadEntries: [],
                    answerAgentRunning: false,
                    answerAgentFailed: false
                ),
            ]
        case "waiting-for-revise", "unclaimed-auto-revise":
            return [
                CommentWithThread(
                    comment: WorkComment(
                        id: "cmt_waiting",
                        artifactId: artifactId,
                        anchor: CommentAnchor(
                            exact: "Unix-socket daemon placement first",
                            prefix: "Keep spoke workers stateless across queue handoffs.Decision S2 (ship local ",
                            suffix: ", proven alongside remote spoke execution) so local restarts"
                        ),
                        artifactKind: "pr_doc",
                        author: "user:reviewer",
                        body: "Split local socket lifecycle from remote spoke transport in S2.",
                        createdAt: "1798500000",
                        status: "active",
                        lastResolvedWith: "exact",
                        intent: "revision",
                        intentConfidence: 0.88
                    ),
                    threadEntries: [],
                    answerAgentRunning: false,
                    answerAgentFailed: false
                ),
            ]
        default: // "in-revision"
            return [
                CommentWithThread(
                    comment: WorkComment(
                        id: "cmt_1",
                        artifactId: artifactId,
                        anchor: CommentAnchor(
                            exact: "Unix-socket daemon placement first",
                            prefix: "Keep spoke workers stateless across queue handoffs.Decision S2 (ship local ",
                            suffix: ", proven alongside remote spoke execution) so local restarts"
                        ),
                        artifactKind: "pr_doc",
                        author: "user:reviewer",
                        body: "Split local socket lifecycle from remote spoke transport in S2.",
                        createdAt: "1798500000",
                        status: "in_revision",
                        lastResolvedWith: "exact",
                        intent: "revision",
                        intentConfidence: 0.88,
                        reviseTaskId: "rev_1"
                    ),
                    threadEntries: [],
                    answerAgentRunning: false,
                    answerAgentFailed: false
                ),
            ]
        }
    }

    private static func fixtureResolutions(for state: String, artifactId: String) -> [ResolvedComment] {
        let rows = fixtureComments(for: state, artifactId: artifactId)
        switch state {
        case "in-revision", "failed-retry", "waiting-for-revise", "unclaimed-auto-revise":
            guard let row = rows.first else { return [] }
            return [
                ResolvedComment(
                    comment: row.comment,
                    resolution: CommentResolution(kind: "exact", length: 34, score: nil, start: 260)
                ),
            ]
        case "anchor-lost-in-revision", "stuck-attention":
            guard let row = rows.first else { return [] }
            return [
                ResolvedComment(
                    comment: row.comment,
                    resolution: CommentResolution(kind: "orphan", length: nil, score: nil, start: nil)
                ),
            ]
        default:
            return []
        }
    }
}
