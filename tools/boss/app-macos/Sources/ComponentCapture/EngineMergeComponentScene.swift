import SwiftUI

/// Render the real card and merge popover from engine regression-test output.
@MainActor
enum EngineMergeComponentScene {
    static let scene = ComponentCaptureScene(
        name: "engine-merge",
        summary: "Card and merge popover from an engine-produced task fixture",
        defaultSize: CGSize(width: 840, height: 620),
        states: ["snapshot"],
        stateAliases: [],
        makeView: { context in
            guard let fixture = context.fixtureFile else { throw CocoaError(.fileNoSuchFile) }
            return AnyView(try BossEngineCardCapture.makeView(fixture: fixture, size: context.size))
        }
    )
}
