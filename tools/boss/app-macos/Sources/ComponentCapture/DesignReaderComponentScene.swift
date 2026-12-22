import SwiftUI

/// Drives the real card-click dispatcher and singleton document viewer with
/// isolated resolve/content replies. The engine tests verify these same refs.
@MainActor
enum DesignReaderComponentScene {
    static let reviewed = "0720827462db0bccbcd08e85eda443fce60f5921"
    static let revised = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    static let repo = "https://github.com/spinyfin/mono"
    static let path = "tools/boss/docs/designs/engine-as-a-service-networked-engine-api-with-a-remote-coordinator-chat.md"
    static let title = "Engine as a Service: networked engine API with a remote coordinator chat"

    static let scene = ComponentCaptureScene(
        name: "design-reader",
        summary: "Design card click while awaiting plan approval, revision, merge, and fetch failure",
        defaultSize: CGSize(width: 1000, height: 800),
        states: ["blocked", "revised", "merged", "failure"],
        makeView: { context in
            let fixture = try JSONDecoder().decode(Fixture.self, from: Data(contentsOf: URL(fileURLWithPath: context.fixtureFile ?? "")))
            let model = makeModel()
            model.engine.outboundRecorder = { payload in
                switch payload["type"] as? String {
                case "resolve_project_design_doc":
                    model.applyResolvedProjectDesignDoc(reply(ref: fixture.ref))
                case "get_product_design_doc":
                    let ref = DesignDocRef(repoRemoteURL: repo, path: path, gitRef: payload["git_ref"] as? String ?? "")
                    let content: DesignDocContent = if let error = fixture.error {
                        .failed(reason: error, retryable: false)
                    } else {
                        .loaded(markdown: fixture.markdown ?? "", staleReason: nil, retryable: false)
                    }
                    model.applyProductDesignDocContent(ref: ref, content: content)
                default: break
                }
            }
            model.openWorkItemDoc(task())
            return AnyView(AsyncMarkdownViewerView()
                .environmentObject(model)
                .environmentObject(model.asyncMarkdownViewerVM)
                .frame(width: context.size.width, height: context.size.height)
                .background(Color(nsColor: .windowBackgroundColor)))
        }
    )

    private struct Fixture: Decodable {
        let ref: String
        let markdown: String?
        let error: String?
    }

    static func makeModel() -> ChatViewModel {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        model.engine.simulateConnectedForTesting = true
        model.isConnected = true
        model.projectsByProductID["product"] = [WorkProject(
            id: "project", productID: "product", name: title, slug: "networked-engine",
            description: "", goal: "", status: "active", priority: "medium",
            createdAt: "", updatedAt: "", lastStatusActor: "human",
            designDocBranch: "main", designDocPath: path
        )]
        model.asyncMarkdownViewerOpener = {}
        return model
    }

    static func task() -> WorkTask {
        WorkTask(id: "design", productID: "product", projectID: "project", kind: "design",
                 name: title, description: "", status: "blocked", priority: "medium", ordinal: 0,
                 prURL: "https://github.com/spinyfin/mono/pull/5366", deletedAt: nil, createdAt: "", updatedAt: "")
    }

    static func reply(ref: String, branch: String = "main") -> ResolveProjectDesignDocOutput {
        let fetchRef = ref == branch ? nil : ref
        return ResolveProjectDesignDocOutput(projectID: "project", state: .resolved(
            resolved: ResolvedDesignDoc(
                repoRemoteURL: repo, branch: branch, fetchRef: fetchRef, path: path,
                kind: .sameProduct(productID: "product")
            ),
            workspacePath: fetchRef == nil ? "/tmp/unrelated-design-reader-workspace" : nil,
            webURL: "\(repo)/blob/\(ref)/\(path)",
            rawContentURL: "https://raw.githubusercontent.com/spinyfin/mono/\(ref)/\(path)"
        ))
    }
}
