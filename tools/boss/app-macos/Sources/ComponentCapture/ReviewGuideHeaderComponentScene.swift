import SwiftUI

/// Review-guide viewer header states for the component capture harness.
///
/// Renders the real `ReviewGuideViewerHeader` around a disconnected
/// `ChatViewModel`, including the failed-guide banner that prints the
/// engine-stored `review_guide_error` string. Passing `--fixture <path>`
/// replaces that text with the file's contents, so a before/after pair can
/// use the exact old and new engine wording without changing the scene.
@MainActor
enum ReviewGuideHeaderComponentScene {
    static let defaultSize = CGSize(width: 900, height: 170)

    static let supportedStates = ["failed", "refresh-failed"]

    /// Current engine wording for a root task with no repository.
    static let defaultError = "This task has no repository, so the review guide cannot be generated"

    static let scene = ComponentCaptureScene(
        name: "review-guide-header",
        summary: "Review-guide viewer header, including the failed-guide banner",
        defaultSize: defaultSize,
        states: supportedStates,
        makeView: { context in
            AnyView(makeView(state: context.state ?? "failed", fixtureFile: context.fixtureFile))
        }
    )

    static func makeView(state: String, fixtureFile: String?) -> some View {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        let seriesID = "prgs_fixture"
        let versionID = "prgv_fixture"
        var task = WorkTask(
            id: "review-guide-header-fixture",
            productID: "fixture",
            projectID: nil,
            kind: "task",
            name: "Review guide header fixture",
            description: "",
            status: "in_review",
            priority: "medium",
            ordinal: 0,
            prURL: "https://github.com/spinyfin/mono/pull/5095",
            deletedAt: nil,
            createdAt: "2026-12-16T12:00:00Z",
            updatedAt: "2026-12-16T12:00:00Z"
        )
        task.reviewGuideLifecycle = "failed"
        task.reviewGuideError = errorText(from: fixtureFile)
        let inlineGuide: InlineReviewGuideHeader?
        if state == "refresh-failed" {
            task.reviewGuideReadableVersionId = versionID
            task.reviewGuideSelectedComparisonId = "prgc_new"
            inlineGuide = InlineReviewGuideHeader(
                versionID: versionID,
                comparisonID: "prgc_old",
                artifact: .reviewGuide(seriesID: seriesID, versionID: versionID),
                openVersion: { _ in }
            )
        } else {
            inlineGuide = nil
        }
        model.taskIndexByID = [task.id: task]
        model.attachmentsByTaskID[task.id] = []
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true

        return ReviewGuideViewerHeader(
            chatModel: model,
            rootTaskId: task.id,
            generatedAt: "2026-12-16T12:00:00Z",
            metadataInitiallyExpanded: true,
            inlineGuide: inlineGuide,
            isActive: false
        )
        .padding(16)
        .frame(width: defaultSize.width, height: defaultSize.height, alignment: .topLeading)
        .background(Color(nsColor: .windowBackgroundColor))
    }

    static func errorText(from fixtureFile: String?) -> String {
        guard let fixtureFile,
              let text = try? String(contentsOf: URL(fileURLWithPath: fixtureFile), encoding: .utf8)
        else {
            return defaultError
        }
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? defaultError : trimmed
    }
}
