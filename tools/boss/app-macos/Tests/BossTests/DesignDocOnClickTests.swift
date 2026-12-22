import XCTest
@testable import Boss

@MainActor
final class DesignDocOnClickTests: XCTestCase {
    private func project(_ id: String = "project") -> WorkProject {
        WorkProject(
            id: id, productID: "product", name: "Design", slug: "design",
            description: "", goal: "", status: "active", priority: "medium",
            createdAt: "", updatedAt: "", lastStatusActor: "human",
            designDocPath: "docs/design.md"
        )
    }

    private func model() -> ChatViewModel {
        let model = ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        model.engine.simulateConnectedForTesting = true
        model.isConnected = true
        model.urlOpener = { _ in XCTFail("Unexpected OS opener") }
        return model
    }

    func testRepeatedWorkTreesAndPointerChangesNeverResolve() {
        let model = model()
        var requests: [String] = []
        model.engine.outboundRecorder = { requests.append($0["type"] as? String ?? "") }
        let product = WorkProduct(
            id: "product", name: "Product", slug: "product", description: "",
            repoRemoteURL: "https://github.com/test/repo", status: "active",
            createdAt: "", updatedAt: ""
        )
        var projects = (0..<61).map { project("project-\($0)") }
        for iteration in 0..<5 {
            projects[0].designDocPath = iteration.isMultiple(of: 2) ? nil : "docs/new.md"
            model.applyEventForTest(.workTree(
                product: product, projects: projects, tasks: [], chores: [],
                taskRuntimes: [], dependencies: [], ideas: []
            ))
        }
        XCTAssertFalse(requests.contains("resolve_project_design_doc"))
        XCTAssertTrue(model.designDocStateByProjectID.isEmpty)
        XCTAssertNil(ProjectDesignDocAffordancePresentation.from(project: projects[0]))
        XCTAssertEqual(ProjectDesignDocAffordancePresentation.from(project: projects[1])?.systemImage, "doc.text")
    }

    func testClickSendsOneResolveThenOpensThroughEngine() {
        let model = model()
        var requests: [[String: Any]] = []
        model.engine.outboundRecorder = { requests.append($0) }
        var opens = 0
        model.asyncMarkdownViewerOpener = { opens += 1 }
        model.openProjectDesignDoc(project())
        XCTAssertEqual(requests.count, 1)
        XCTAssertEqual(requests[0]["type"] as? String, "resolve_project_design_doc")
        XCTAssertEqual(requests[0]["project_id"] as? String, "project")
        XCTAssertEqual(opens, 0)
        let reply = ResolveProjectDesignDocOutput(
            projectID: "project",
            state: .resolved(
                resolved: ResolvedDesignDoc(
                    repoRemoteURL: "https://github.com/test/repo", branch: "main",
                    path: "docs/design.md", kind: .sameProduct(productID: "product")
                ), workspacePath: nil,
                webURL: "https://github.com/test/repo/blob/main/docs/design.md",
                rawContentURL: "https://raw.githubusercontent.com/test/repo/main/docs/design.md"
            )
        )
        model.applyEventForTest(.projectDesignDocResolved(output: reply))
        XCTAssertEqual(opens, 1)
        XCTAssertEqual(requests.count, 2)
        XCTAssertEqual(requests[1]["type"] as? String, "get_product_design_doc")
        model.applyEventForTest(.projectDesignDocResolved(output: reply))
        XCTAssertEqual(opens, 1, "A duplicate reply must not reopen the viewer")
    }

    func testBrokenAndUnsetRepliesAndLateSelection() {
        let model = model()
        model.openProjectDesignDoc(project("old"))
        model.openProjectDesignDoc(project())
        model.applyEventForTest(.projectDesignDocResolved(output: .init(
            projectID: "old", state: .broken(reason: "old reason")
        )))
        XCTAssertNil(model.workErrorMessage)
        model.applyEventForTest(.projectDesignDocResolved(output: .init(
            projectID: "project", state: .broken(reason: "file missing")
        )))
        XCTAssertEqual(model.workErrorMessage, "Design doc pointer is broken: file missing")
        model.workErrorMessage = nil
        model.openProjectDesignDoc(project())
        model.applyEventForTest(.projectDesignDocResolved(output: .init(projectID: "project", state: .notSet)))
        XCTAssertNil(model.workErrorMessage)
        XCTAssertNil(model.pendingProjectDesignDocOpen)
    }

    func testBlockedCardClickReadsReviewedRevisionInViewerWithoutWorkspaceOrBrowser() {
        let model = DesignReaderComponentScene.makeModel()
        var requests: [[String: Any]] = []
        var opens = 0
        model.engine.outboundRecorder = { requests.append($0) }
        model.asyncMarkdownViewerOpener = { opens += 1 }
        model.urlOpener = { _ in XCTFail("The card must use the built-in viewer") }
        model.designRendererOpener = { _ in XCTFail("A leased workspace must not supply the document") }
        let task = DesignReaderComponentScene.task()
        XCTAssertEqual(task.status, "blocked")
        XCTAssertNil(task.docLinkState)
        XCTAssertNotNil(model.workItemDocPresentation(for: task))
        model.openWorkItemDoc(task)
        XCTAssertEqual(requests.last?["type"] as? String, "resolve_project_design_doc")
        model.applyResolvedProjectDesignDoc(DesignReaderComponentScene.reply(ref: DesignReaderComponentScene.reviewed))
        XCTAssertEqual(opens, 1)
        XCTAssertEqual(requests.last?["type"] as? String, "get_product_design_doc")
        XCTAssertEqual(requests.last?["repo_remote_url"] as? String, DesignReaderComponentScene.repo)
        XCTAssertEqual(requests.last?["path"] as? String, DesignReaderComponentScene.path)
        XCTAssertEqual(requests.last?["git_ref"] as? String, DesignReaderComponentScene.reviewed)
        let reviewedRef = model.pendingAsyncViewerRef!
        model.applyProductDesignDocContent(ref: reviewedRef, content: .loaded(markdown: "# Reviewed", staleReason: nil, retryable: false))
        guard case .loaded(_, let markdown, let artifact) = model.asyncMarkdownViewerVM.state else { return XCTFail("Expected loaded viewer") }
        XCTAssertEqual(markdown, "# Reviewed")
        XCTAssertEqual(
            artifact,
            CommentArtifactRef.prDoc(
                repoRemoteURL: DesignReaderComponentScene.repo,
                branch: "main",
                path: DesignReaderComponentScene.path
            )
        )

        model.openWorkItemDoc(task)
        model.applyResolvedProjectDesignDoc(DesignReaderComponentScene.reply(ref: DesignReaderComponentScene.revised))
        let revisedRef = model.pendingAsyncViewerRef!
        XCTAssertNotEqual(revisedRef, reviewedRef)
        model.applyProductDesignDocContent(ref: reviewedRef, content: .loaded(markdown: "# Late old reply", staleReason: nil, retryable: false))
        guard case .loading = model.asyncMarkdownViewerVM.state else { return XCTFail("Old revision must not replace the new one") }
        model.applyProductDesignDocContent(ref: revisedRef, content: .failed(reason: "GitHub could not read this revision", retryable: false))
        guard case .failed(_, let message) = model.asyncMarkdownViewerVM.state else { return XCTFail("Fetch errors must stay visible") }
        XCTAssertEqual(message, "GitHub could not read this revision")
    }

    func testApprovedCardClickFetchesPRBranchAndKeysCommentsOnThatBranch() {
        let model = DesignReaderComponentScene.makeModel()
        var requests: [[String: Any]] = []
        model.engine.outboundRecorder = { requests.append($0) }
        model.asyncMarkdownViewerOpener = {}
        model.openWorkItemDoc(DesignReaderComponentScene.task())
        model.applyResolvedProjectDesignDoc(
            DesignReaderComponentScene.reply(ref: "design-pr-5366", branch: "design-pr-5366")
        )
        XCTAssertEqual(requests.last?["git_ref"] as? String, "design-pr-5366")
        model.applyProductDesignDocContent(
            ref: model.pendingAsyncViewerRef!,
            content: .loaded(markdown: "# Post-approval design on the PR branch", staleReason: nil, retryable: false)
        )
        guard case .loaded(_, _, let artifact) = model.asyncMarkdownViewerVM.state else {
            return XCTFail("Expected loaded viewer")
        }
        XCTAssertEqual(
            artifact,
            CommentArtifactRef.prDoc(
                repoRemoteURL: DesignReaderComponentScene.repo,
                branch: "design-pr-5366",
                path: DesignReaderComponentScene.path
            )
        )
    }
}
