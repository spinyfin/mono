import AppKit
import SwiftUI

/// Compares the production guide renderer with an unscaled capture of another
/// real reader, using exactly the same markdown supplied by the capture plan.
@MainActor
enum GuideTypographyComponentScene {
    static let scene = ComponentCaptureScene(
        name: "guide-typography",
        summary: "Production guide beside a real prototype reader capture",
        defaultSize: CGSize(width: 1440, height: 1000),
        states: ["comparison"],
        makeView: { context in
            let fixture = try JSONDecoder().decode(Fixture.self, from: Data(
                contentsOf: URL(fileURLWithPath: context.fixtureFile ?? "")))
            guard let image = NSImage(contentsOfFile: fixture.prototypeImage) else {
                throw NSError(domain: "GuideTypographyCapture", code: 1,
                              userInfo: [NSLocalizedDescriptionKey: "Missing prototype reader capture"])
            }
            return AnyView(HStack(alignment: .top, spacing: 0) {
                VStack(spacing: 0) {
                    Text("Boss · real guide renderer").font(.headline).padding(12)
                    MarkdownDocumentChrome(title: "", source: fixture.markdown,
                                           commentsEnabled: false, compact: true)
                }.frame(width: 720)
                VStack(spacing: 0) {
                    Text("Review Lab · real guide reader").font(.headline).padding(12)
                    Image(nsImage: image).resizable().frame(width: 720, height: 950)
                }.frame(width: 720)
            }.background(Color(nsColor: .textBackgroundColor)))
        }
    )

    private struct Fixture: Decodable {
        let markdown: String
        let prototypeImage: String
    }
}
