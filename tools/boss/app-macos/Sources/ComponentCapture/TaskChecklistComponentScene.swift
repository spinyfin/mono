import SwiftUI

/// A checklist in a description: the description window while a person works
/// through it, once every box is ticked, after a refused tick, the same text
/// somewhere it cannot be changed, and the card's progress chip.
@MainActor
enum TaskChecklistComponentScene {
    static let scene = ComponentCaptureScene(
        name: "task-checklist",
        summary: "Checklist items in a task description, its progress, and the card chip",
        defaultSize: CGSize(width: 820, height: 640),
        states: ["ticking", "complete", "refused", "read-only", "card"],
        makeView: { context in
            let state = context.state ?? "ticking"
            let model = makeModel(description: state == "complete" ? allTicked : description)
            guard let task = model.task(withID: taskID) else {
                return AnyView(Text("Missing fixture task"))
            }
            switch state {
            case "card":
                return AnyView(card(task: task, model: model))
            case "read-only":
                // The same Markdown with no work item behind it.
                model.openLoadedMarkdown(title: "PR description", markdown: task.description)
            case "refused":
                model.openTaskDescription(task)
                model.checklistNoticeByTaskID[task.id] =
                    "The description changed since you opened it. Nothing was ticked; check it and try again."
            default:
                model.openTaskDescription(task)
            }
            return AnyView(AsyncMarkdownViewerView()
                .environmentObject(model)
                .environmentObject(model.asyncMarkdownViewerVM)
                .frame(width: context.size.width, height: context.size.height)
                .background(Color(nsColor: .windowBackgroundColor)))
        }
    )

    private static let taskID = "checklist-fixture"
    private static let productID = "fixture"

    private static let description = """
    Set up the release signing machine. Only you can do these.

    - [x] Create the certificate in the [developer portal](https://developer.apple.com)
    - [x] Store its password in the team vault
    - [ ] Install it on the build machine with `security import`
      - [x] Unlock the login keychain
      - [ ] Allow `codesign` to use the key
    - [ ] Run a signed build and confirm notarization passes

    A box inside a code block stays as text:

    ```sh
    grep -- "- [ ]" RELEASE.md
    ```
    """

    private static let allTicked = description.replacingOccurrences(of: "\n- [ ] ", with: "\n- [x] ")
        .replacingOccurrences(of: "\n  - [ ] ", with: "\n  - [x] ")

    private static func makeModel(description: String) -> ChatViewModel {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        model.engine.simulateConnectedForTesting = true
        model.isConnected = true
        model.asyncMarkdownViewerOpener = {}
        var task = WorkTask(
            id: taskID, productID: productID, projectID: nil, kind: "chore",
            name: "Set up release signing", description: description, status: "active",
            priority: "medium", ordinal: 0, prURL: nil, deletedAt: nil,
            createdAt: "2026-12-30T12:00:00Z", updatedAt: "2026-12-30T12:00:00Z"
        )
        task.humanDriven = true
        task.shortID = 42
        task.reviewSection = .needsAttention
        task.reviewSectionReported = true
        model.products = [
            WorkProduct(
                id: productID, name: "Boss", slug: "boss", description: "", repoRemoteURL: nil,
                status: "active", createdAt: "2026-12-30T12:00:00Z", updatedAt: "2026-12-30T12:00:00Z"
            )
        ]
        model.selectedWorkProductID = productID
        model.choresByProductID = [productID: [task]]
        return model
    }

    private static func card(task: WorkTask, model: ChatViewModel) -> some View {
        var context = WorkCardSnapshotContext(column: .review, projectName: "Boss")
        context.liveStatus = WorkCardLiveStatus.resolve(
            task: task, column: .review, runtime: nil, liveState: nil)
        return WorkBoardCardItem(
            task: task, column: .review, snapshot: WorkCardSnapshot.build(task: task, context: context),
            model: model,
            revisionHighlight: WorkBoardRevisionHighlightState(taskID: task.id, isHighlighted: false)
        )
        .padding(20)
        .frame(width: 360, alignment: .topLeading)
    }
}
