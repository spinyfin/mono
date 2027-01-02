import PaneLayout
import SwiftUI

/// The sole owner of attached surface views. Neither page nor cell is an
/// ancestor identity; off-page and unplaced runs stay in this collection so
/// their sessions can keep surfaces across quick flips or release them lazily
/// after the off-screen idle delay.
struct AgentSurfaceCollection<Content: View>: View {
    let runIds: [String]
    // Value inputs expose page and geometry changes to SwiftUI diffing.
    let layout: PaneLayoutModel
    let area: CGSize
    /// Receives the run id and whether its cell is on the selected page, so
    /// the surface can stop rendering while it is mounted but not shown.
    @ViewBuilder let content: (String, Bool) -> Content

    var body: some View {
        let placements = AgentsGridModel.placements(area: area, layout: layout)
        ZStack(alignment: .topLeading) {
            ForEach(runIds, id: \.self) { runId in
                let location = placements[runId] ?? AgentsGridModel.unplacedFrame(area: area)
                content(runId, location.visible)
                    .frame(width: location.frame.width, height: location.frame.height)
                    .position(x: location.frame.midX, y: location.frame.midY)
                    .compositorSurface(visible: location.visible)
                    .opacity(location.visible ? 1 : 0)
                    .allowsHitTesting(location.visible)
                    .accessibilityHidden(!location.visible)
            }
        }
    }

}
