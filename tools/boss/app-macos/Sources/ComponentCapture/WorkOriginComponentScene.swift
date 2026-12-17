import SwiftUI

/// The card popover's Origin line for work items with and without a recorded creation trigger.
@MainActor
enum WorkOriginComponentScene {
    static let scene = ComponentCaptureScene(
        name: "work-origin",
        summary: "Origin line: generic engine creation, approved design plan, CI fix and project seed",
        defaultSize: CGSize(width: 520, height: 300),
        states: ["fixture"],
        stateAliases: [],
        makeView: { context in
            if let path = context.fixtureFile {
                let decoder = JSONDecoder()
                decoder.keyDecodingStrategy = .convertFromSnakeCase
                let provenance = try decoder.decode(WorkProvenance.self, from: Data(contentsOf: URL(fileURLWithPath: path)))
                return AnyView(
                    WorkOriginView(
                        provenance: provenance,
                        createdAt: provenance.createdAt,
                        productID: "fixture",
                        model: ComponentCaptureContext.makeDisconnectedModel()
                    )
                    .padding(20)
                    .frame(width: context.size.width, height: context.size.height, alignment: .topLeading)
                    .background(Color(nsColor: .windowBackgroundColor))
                )
            }
            return AnyView(makeView(size: context.size))
        }
    )

    private static let payloads = [
        #"{"creator_kind":"engine","creator_label":"Boss engine","created_at":"1765756800","summary":"Created automatically by Boss engine"}"#,
        #"{"creator_kind":"engine","creator_label":"Boss engine","created_at":"1765756800","summary":"","parts":[{"kind":"text","text":"Created from the approved plan in "},{"kind":"source","source_index":0,"label":"docs/design.md"}],"sources":[{"kind":"design_doc","path":"docs/design.md","web_url":"https://github.com/spinyfin/mono/blob/main/docs/design.md"}]}"#,
        #"{"creator_kind":"engine","creator_label":"Boss engine","created_at":"1765756800","summary":"","parts":[{"kind":"text","text":"Created to fix CI failure on PR #7 ("},{"kind":"source","source_index":0,"label":"build 42"},{"kind":"text","text":")"}],"sources":[{"kind":"ci_build","number":42,"url":"https://buildkite.com/example/builds/42"}]}"#,
        #"{"creator_kind":"engine","creator_label":"Boss engine","created_at":"1765756800","summary":"","parts":[{"kind":"text","text":"Created as the design task of project "},{"kind":"source","source_index":0,"label":"Search"}],"sources":[{"kind":"project","id":"proj_1","name":"Search"}]}"#,
    ]

    private static func makeView(size: CGSize) -> some View {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return VStack(alignment: .leading, spacing: 16) {
            ForEach(payloads.indices, id: \.self) { index in
                WorkOriginView(
                    provenance: try? decoder.decode(WorkProvenance.self, from: Data(payloads[index].utf8)),
                    createdAt: "1765756800",
                    productID: "fixture",
                    model: model
                )
            }
        }
        .padding(20)
        .frame(width: size.width, height: size.height, alignment: .topLeading)
        .background(Color(nsColor: .windowBackgroundColor))
    }
}
