import SwiftUI

/// A Boss card gated by a chore in another product, with the card face and
/// the popover's dependency list side by side.
@MainActor
enum CrossProductDependencyComponentScene {
    static let scene = ComponentCaptureScene(
        name: "cross-product-dependency",
        summary: "A card whose prerequisite lives in another product: blocked and satisfied",
        defaultSize: CGSize(width: 700, height: 260),
        states: ["blocked", "satisfied"],
        makeView: { context in
            let satisfied = context.state == "satisfied"
            let model = ComponentCaptureContext.makeDisconnectedModel()
            var card = WorkTask(
                id: "task_cutover", productID: "prod_boss", projectID: nil, kind: "chore",
                name: "Cut CI over to the shared cache", description: "",
                status: satisfied ? "todo" : "blocked", priority: "medium", ordinal: nil, prURL: nil,
                deletedAt: nil, createdAt: "1800000000", updatedAt: "1800000000",
                lastStatusActor: "engine", blockedReason: satisfied ? nil : "dependency"
            )
            card.shortID = 12
            if !satisfied {
                // The caption the engine composes for this card.
                card.blockedStatusSummary = StatusReasonSummary(
                    tone: "pending",
                    summary: "Waiting on 'nativelink/T5 Publish the cache image': queued (Boss)"
                )
            }
            model.choresByProductID["prod_boss"] = [card]
            let peer = ExternalDependencyPeer(
                id: "task_peer", shortID: 5, kind: .chore, name: "Publish the cache image",
                productID: "prod_nativelink", productSlug: "nativelink",
                status: satisfied ? "done" : "todo"
            )
            model.dependenciesByProductID["prod_boss"] = [
                WorkItemDependency(
                    dependentID: card.id, prerequisiteID: peer.id, relation: "blocks", externalPeer: peer
                )
            ]
            let snapshot = model.workCardSnapshot(
                for: card, column: card.boardColumn, isSelected: false,
                isFrontierHighlighted: false, boardStyle: .productDefault, liveState: nil
            )
            return AnyView(HStack(alignment: .top, spacing: 24) {
                WorkBoardCardView(snapshot: snapshot)
                    .frame(width: 300)
                WorkDependenciesSection(model: model, taskID: card.id)
                    .frame(width: 320, alignment: .leading)
            }
            .padding(24)
            .frame(width: context.size.width, height: context.size.height, alignment: .topLeading)
            .background(Color(nsColor: .windowBackgroundColor)))
        }
    )
}
