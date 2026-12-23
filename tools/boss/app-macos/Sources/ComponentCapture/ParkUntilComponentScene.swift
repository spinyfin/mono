import SwiftUI

/// A board card parked until a date, and the "Park until" sheet.
@MainActor
enum ParkUntilComponentScene {
    static let scene = ComponentCaptureScene(
        name: "park-until",
        summary: "Work card parked until a date, and the Park until / Change date sheets",
        defaultSize: CGSize(width: 440, height: 400),
        states: ["card", "sheet", "sheet-expired", "sheet-change-date"],
        makeView: { context in
            switch context.state {
            case "sheet": AnyView(makeSheet(now: Date(), mode: .parkUntil))
            // A sheet left open for two days: the offered time has passed.
            case "sheet-expired": AnyView(makeSheet(now: Date().addingTimeInterval(-2 * 86400), mode: .parkUntil))
            case "sheet-change-date":
                AnyView(makeSheet(now: Date(), mode: .changeDate(current: Date().addingTimeInterval(7 * 86400))))
            default: AnyView(makeCard())
            }
        }
    )

    private static func makeSheet(now: Date, mode: ParkRequest.Mode) -> some View {
        ParkWorkItemSheet(
            request: ParkRequest(
                id: "park-fixture", name: "Measure CI speed after the cache change", isProject: false, mode: mode
            ),
            onCancel: {}, onPark: { _ in }, now: now
        )
        .background(Color(nsColor: .windowBackgroundColor))
    }

    private static func makeCard() -> some View {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        let now = Date()
        var task = WorkTask(
            id: "park-fixture", productID: "fixture", projectID: nil, kind: "chore",
            name: "Measure CI speed after the cache change", description: "",
            status: "todo", priority: "medium", ordinal: 0, prURL: nil, deletedAt: nil,
            createdAt: "2026-12-23T09:00:00Z", updatedAt: "2026-12-23T09:00:00Z"
        )
        task.shortID = 42
        var context = WorkCardSnapshotContext(column: .backlog, projectName: "Boss")
        context.parked = ParkedChipPresentation.make(
            parkedAt: String(Int(now.addingTimeInterval(-7200).timeIntervalSince1970)),
            reason: "Needs seven days of builds", viaProject: false,
            finishingCurrentRun: false, now: now,
            parkedUntil: String(Int(now.addingTimeInterval(7 * 86400).timeIntervalSince1970))
        )
        let snapshot = WorkCardSnapshot.build(task: task, context: context)
        return WorkBoardCardItem(
            task: task, column: .backlog, snapshot: snapshot, model: model,
            revisionHighlight: WorkBoardRevisionHighlightState(taskID: task.id, isHighlighted: false)
        )
        .padding(20)
    }
}
