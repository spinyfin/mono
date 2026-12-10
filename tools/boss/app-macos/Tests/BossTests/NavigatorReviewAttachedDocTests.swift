import XCTest
@testable import Boss

@MainActor
final class NavigatorReviewAttachedDocTests: XCTestCase {
    func testInvestigationWithDocAndNoGuideShowsTheDoc() {
        let task = investigation(doc: resolvedDoc(), guide: nil)
        let pane = NavigatorReviewPanePresentation(root: task)
        XCTAssertTrue(pane.showsAttachedDoc)
        XCTAssertFalse(pane.showsSurfacePicker)
        XCTAssertEqual(pane.defaultSurface, .attachedDoc)
        XCTAssertEqual(pane.attached?.ref.path, "docs/investigations/intelligent-merge-queue.md")
        XCTAssertEqual(pane.attached?.ref.gitRef, "boss/exec_1")
        XCTAssertEqual(
            NavigatorReviewDocBody.from(pane: pane, content: .loaded(markdown: "# Investigation")),
            .loaded(markdown: "# Investigation", staleReason: nil, retryable: false)
        )
    }

    func testInvestigationWithGuideKeepsTheGuideAndLinksTheDoc() {
        let task = investigation(doc: resolvedDoc(), guide: "guide-current")
        let pane = NavigatorReviewPanePresentation(root: task)
        XCTAssertFalse(pane.showsAttachedDoc)
        XCTAssertTrue(pane.showsSurfacePicker)
        XCTAssertEqual(pane.defaultSurface, .guide)
        XCTAssertEqual(pane.attached?.title, "intelligent-merge-queue.md")
    }

    func testDesignWithDocAndNoGuideUsesTheSamePane() {
        var task = NavigatorTestFixture.task("root", section: "needs_attention", detail: "review", kind: "design")
        task.status = "in_review"
        task.reviewGuideReadableVersionId = nil
        task.docLinkState = resolvedDoc()
        let pane = NavigatorReviewPanePresentation(root: task)
        XCTAssertTrue(pane.showsAttachedDoc)
        XCTAssertEqual(pane.defaultSurface, .attachedDoc)
        XCTAssertEqual(pane.attached?.ref.gitRef, "boss/exec_1")
    }

    func testRegularTaskWithoutDocKeepsTheEmptyGuideState() {
        var task = NavigatorTestFixture.task("root")
        task.reviewGuideReadableVersionId = nil
        task.docLinkState = nil
        let pane = NavigatorReviewPanePresentation(root: task)
        XCTAssertFalse(pane.showsAttachedDoc)
        XCTAssertFalse(pane.showsSurfacePicker)
        XCTAssertEqual(pane.defaultSurface, .guide)
        XCTAssertNil(NavigatorReviewDocBody.from(pane: pane, content: nil))
    }

    func testChoreWithoutDocIsUnchangedEvenWhenASiblingInvestigationHasADoc() {
        var chore = NavigatorTestFixture.task("chore", kind: "chore")
        chore.reviewGuideReadableVersionId = nil
        chore.docLinkState = nil
        XCTAssertFalse(NavigatorReviewPanePresentation(root: chore).showsAttachedDoc)
    }

    func testDocLoadFailureKeepsAGitHubLink() {
        let task = investigation(doc: resolvedDoc(), guide: nil)
        let pane = NavigatorReviewPanePresentation(root: task)
        XCTAssertEqual(
            NavigatorReviewDocBody.from(pane: pane, content: .failed(reason: "Not Found")),
            .failed(
                reason: "Not Found",
                retryable: true,
                webURL: "https://github.com/spinyfin/mono/blob/boss/exec_1/docs/investigations/intelligent-merge-queue.md"
            )
        )
    }

    func testBrokenPointerSurfacesTheEngineReason() {
        let task = investigation(doc: .broken(reason: "no repo to resolve against"), guide: nil)
        let pane = NavigatorReviewPanePresentation(root: task)
        XCTAssertTrue(pane.showsAttachedDoc)
        XCTAssertEqual(
            NavigatorReviewDocBody.from(pane: pane, content: nil),
            .broken(reason: "no repo to resolve against", webURL: nil)
        )
    }

    func testPaneIgnoresUnrelatedTaskFields() {
        var first = investigation(doc: resolvedDoc(), guide: nil)
        first.name = "First title"
        first.updatedAt = "2026-12-09T00:00:00Z"
        var second = first
        second.name = "Updated title"
        second.updatedAt = "2026-12-09T01:00:00Z"
        second.status = "blocked"
        XCTAssertEqual(
            NavigatorReviewPanePresentation(root: first),
            NavigatorReviewPanePresentation(root: second),
            "Name, status and timestamps must not rebuild the attached-doc pane"
        )
    }

    func testLoadUsesTheResolvedPRHeadRefAndSkipsACachedBody() {
        let model = NavigatorTestFixture.model([])
        var sent: [[String: Any]] = []
        model.engine.outboundRecorder = { sent.append($0) }
        let task = investigation(doc: resolvedDoc(), guide: nil)
        model.loadNavigatorAttachedDoc(for: task)
        XCTAssertEqual(sent.map { $0["type"] as? String }, ["get_product_design_doc"])
        XCTAssertEqual(sent[0]["repo_remote_url"] as? String, "git@github.com:spinyfin/mono.git")
        XCTAssertEqual(sent[0]["path"] as? String, "docs/investigations/intelligent-merge-queue.md")
        XCTAssertEqual(sent[0]["git_ref"] as? String, "boss/exec_1")

        let ref = NavigatorReviewAttachedDoc.resolved(from: task)!.ref
        model.applyProductDesignDocContent(ref: ref, content: .loaded(markdown: "# Investigation"))
        sent.removeAll()
        model.loadNavigatorAttachedDoc(for: task)
        XCTAssertTrue(sent.isEmpty, "A cached body must not refetch on tab revisit")
        model.loadNavigatorAttachedDoc(for: task, refresh: true)
        XCTAssertEqual(sent.map { $0["type"] as? String }, ["get_product_design_doc"])
    }

    func testLoadFailureThenRetryRefetches() {
        let model = NavigatorTestFixture.model([])
        var sent: [[String: Any]] = []
        model.engine.outboundRecorder = { sent.append($0) }
        let task = investigation(doc: resolvedDoc(), guide: nil)
        let ref = NavigatorReviewAttachedDoc.resolved(from: task)!.ref
        model.applyProductDesignDocContent(ref: ref, content: .failed(reason: "Not Found"))
        model.loadNavigatorAttachedDoc(for: task)
        XCTAssertEqual(sent.map { $0["type"] as? String }, ["get_product_design_doc"])
        let pane = NavigatorReviewPanePresentation(root: task)
        let value = NavigatorReviewDocValue(model: model, rootID: task.id, fallback: task)
        XCTAssertEqual(value.pane, pane)
        XCTAssertEqual(
            NavigatorReviewDocBody.from(pane: value.pane, content: value.content),
            .failed(
                reason: "Not Found",
                retryable: true,
                webURL: "https://github.com/spinyfin/mono/blob/boss/exec_1/docs/investigations/intelligent-merge-queue.md"
            )
        )
    }

    private func investigation(doc: ProjectDesignDocState?, guide: String?) -> WorkTask {
        var task = NavigatorTestFixture.task("root", section: "needs_attention", detail: "review", kind: "investigation")
        task.status = "in_review"
        task.reviewGuideReadableVersionId = guide
        task.reviewGuideLifecycle = guide == nil ? nil : "ready"
        task.docLinkState = doc
        return task
    }

    private func resolvedDoc() -> ProjectDesignDocState {
        .resolved(
            resolved: ResolvedDesignDoc(
                repoRemoteURL: "git@github.com:spinyfin/mono.git",
                branch: "boss/exec_1",
                path: "docs/investigations/intelligent-merge-queue.md",
                kind: .sameProduct(productID: NavigatorTestFixture.product.id)
            ),
            workspacePath: nil,
            webURL: "https://github.com/spinyfin/mono/blob/boss/exec_1/docs/investigations/intelligent-merge-queue.md",
            rawContentURL: "https://raw.githubusercontent.com/spinyfin/mono/docs/investigations/intelligent-merge-queue.md?ref=boss%2Fexec_1"
        )
    }
}
