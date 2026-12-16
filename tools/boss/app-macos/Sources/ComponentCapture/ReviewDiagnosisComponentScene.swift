import SwiftUI

/// Real Review cards driven by engine summary/reason fixtures.
@MainActor
enum ReviewDiagnosisComponentScene {
    static let scene = ComponentCaptureScene(
        name: "review-diagnosis",
        summary: "Review card diagnosis summaries and expanded reasons",
        defaultSize: CGSize(width: 740, height: 480),
        states: ["populated"],
        makeView: { context in
            guard let path = context.fixtureFile,
                  let rows = try JSONSerialization.jsonObject(
                    with: Data(contentsOf: URL(fileURLWithPath: path))
                  ) as? [[String: String]] else {
                throw CocoaError(.fileReadCorruptFile)
            }
            return AnyView(VStack(alignment: .leading, spacing: 20) {
                ForEach(Array(rows.enumerated()), id: \.offset) { index, row in
                    let task = makeTask(row, index: index)
                    let snapshot = WorkCardSnapshot.build(
                        task: task,
                        context: WorkCardSnapshotContext(column: .review, projectName: "Boss")
                    )
                    WorkBoardCardView(snapshot: snapshot).frame(width: 340)
                    if let reason = task.reviewBlockedReason {
                        WorkCardReasonDetails(text: reason)
                    }
                }
                Spacer(minLength: 0)
            }
            .padding(24)
            .frame(width: context.size.width, height: context.size.height, alignment: .topLeading)
            .background(Color(nsColor: .windowBackgroundColor)))
        }
    )

    private static func makeTask(_ row: [String: String], index: Int) -> WorkTask {
        var task = WorkTask(
            id: "diagnosis-\(index)", productID: "fixture", projectID: nil, kind: "chore",
            name: row["name"] ?? "Repair CI", description: "", status: "in_review",
            priority: "medium", ordinal: index,
            prURL: "https://github.com/spinyfin/mono/pull/3242", deletedAt: nil,
            createdAt: "2026-12-16T12:00:00Z", updatedAt: "2026-12-16T12:00:00Z"
        )
        task.reviewCardSummary = row["summary"]
        task.reviewBlockedReason = row["reason"]
        task.reviewBlockedCategory = row["category"]
        return task
    }
}
