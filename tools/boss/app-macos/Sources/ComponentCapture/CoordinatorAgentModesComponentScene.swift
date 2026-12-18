import AppKit
import SwiftUI

/// Renders wire-shaped agent fixtures through the real parser, cards, footer and popover.
@MainActor
enum CoordinatorAgentModesComponentScene {
    static let scene = ComponentCaptureScene(
        name: "coordinator-agent-modes",
        summary: "Native child launch modes, tool activity and footer counts",
        defaultSize: CGSize(width: 900, height: 760),
        states: ["multiple-running", "single-expanded", "terminal-resumed", "mixed-signals", "empty"],
        makeView: { context in
            guard let path = context.fixtureFile else { throw CocoaError(.fileReadNoSuchFile) }
            let data = try Data(contentsOf: URL(fileURLWithPath: path))
            let payloads = try JSONSerialization.jsonObject(with: data) as? [[String: Any]] ?? []
            let client = EngineClient(socketPath: "/tmp/unused-agent-mode-capture.sock")
            let items = payloads.compactMap { client.parseCoordinatorChatItem($0) }
            // Anchor recency to fixture time so slow builds cannot age terminal rows out.
            let nowMs = items.map { $0.agent?.endedTsMs ?? $0.tsMs }.max() ?? 0
            let now = Date(timeIntervalSince1970: Double(nowMs) / 1000)
            let model = CoordinatorChatModel()
            model.loadFixture(items: items)
            return AnyView(VStack(alignment: .leading, spacing: 12) {
                HStack(alignment: .top, spacing: 16) {
                    VStack(spacing: 8) {
                        ForEach(model.transcriptItems) { item in
                            if let agent = item.agent {
                                CoordinatorChatAgentRow(
                                    item: item, agent: agent, items: model.agentDescendants(of: item)
                                )
                            } else if case let .toolCall(tool) = item.kind {
                                CoordinatorChatToolRow(tool: tool, isNested: false)
                            }
                        }
                    }
                    .frame(maxWidth: .infinity)
                    CoordinatorChatBackgroundAgentsList(snapshot: model.backgroundAgentsSnapshot(now: now), now: now)
                        .frame(width: 330)
                }
                Spacer(minLength: 0)
                CoordinatorChatStatusRow(model: model)
            }
            .environment(\.coordinatorChatDetailsStartExpanded, context.state == "single-expanded")
            .padding(16)
            .frame(width: context.size.width, height: context.size.height))
        }
    )
}
