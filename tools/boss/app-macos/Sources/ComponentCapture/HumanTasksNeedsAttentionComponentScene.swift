import SwiftUI

/// Isolated component capture for the Mac board, card popover, and navigator
/// states touched by actionable human-driven tasks:
/// - `ready-and-waiting`: waiting task in Backlog + ready task in Review ▸ Needs Attention
/// - `mixed-header`: Review ▸ Needs Attention with both an open question and a human task
/// - `card-popover`: `WorkCardPopoverView` showing the `Mark Done` button
/// - `navigator-row-and-brief`: `WorkNavigatorRow` icon + `WorkNavigatorActivity` `Mark Done` button
@MainActor
enum HumanTasksNeedsAttentionComponentScene {
    static let scene = ComponentCaptureScene(
        name: "human-tasks-needs-attention",
        summary: "Mac board, mixed Needs Attention header, card popover, and navigator states for human tasks",
        defaultSize: CGSize(width: 720, height: 320),
        states: ["ready-and-waiting", "mixed-header", "card-popover", "navigator-row-and-brief"]
    ) { context in
        switch context.state {
        case "mixed-header":
            return AnyView(HumanTasksMixedHeaderCaptureHost(model: makeModel(includeQuestion: true)))
        case "card-popover":
            let fixture = makeModel(includeQuestion: false)
            let task = fixture.task(withID: "human-ready")!
            return AnyView(
                WorkCardPopoverView(model: fixture, task: task)
                    .frame(width: 380, alignment: .topLeading)
                    .background(Color(nsColor: .windowBackgroundColor))
            )
        case "navigator-row-and-brief":
            let fixture = makeModel(includeQuestion: false)
            let task = fixture.task(withID: "human-ready")!
            return AnyView(HumanTasksNavigatorCaptureHost(model: fixture, task: task))
        default:
            return AnyView(HumanTasksNeedsAttentionCaptureHost(model: makeModel(includeQuestion: false)))
        }
    }

    private static func makeModel(includeQuestion: Bool) -> ChatViewModel {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        let now = "2026-12-31T12:00:00Z"
        let product = WorkProduct(
            id: "prod-mono", name: "Mono", slug: "mono", description: "",
            repoRemoteURL: nil, status: "active", createdAt: now, updatedAt: now
        )
        let project = WorkProject(
            id: "proj-release", productID: product.id, name: "Release", slug: "release",
            description: "", goal: "", status: "active", priority: "medium",
            createdAt: now, updatedAt: now
        )

        let prereq = WorkTask(
            id: "prereq-pipeline", productID: product.id, projectID: project.id,
            kind: "chore", name: "Ship release pipeline",
            description: "Automated deployment change.",
            status: "active", priority: "medium", ordinal: nil, prURL: nil, deletedAt: nil,
            createdAt: "2026-12-28T10:00:00Z", updatedAt: now, autostart: false
        )

        var ready = WorkTask(
            id: "human-ready", productID: product.id, projectID: project.id,
            kind: "chore", name: "Rotate the staging API token",
            description: "1. Open the staging console.\n2. Issue a new token and update the keychain.",
            status: "todo", priority: "high", ordinal: nil, prURL: nil, deletedAt: nil,
            createdAt: "2026-12-30T10:00:00Z", updatedAt: now, autostart: false
        )
        ready.shortID = 4120
        ready.humanDriven = true
        ready.reviewSection = .needsAttention
        ready.reviewSectionReported = true
        ready.reviewCardSummary = "Ready to do"
        ready.reviewBlockedReason = "Your task to do — open for instructions, move to Done when finished."
        ready.navigator = NavigatorProjection.parse([
            "version": 1,
            "root_task_id": ready.id,
            "root": [
                "section": "needs_attention",
                "sort_key": "2|002|human-ready",
                "default_detail": "activity",
                "reason": ["type": "human", "action": "human_task"],
                "reason_label": "Your task",
                "revisions": ["open": 0, "total": 0],
                "actions": [["type": "attention", "attention_id": "human_task:human-ready", "kind": "human_task", "task_id": ready.id]],
            ] as [String: Any],
        ])

        var waiting = WorkTask(
            id: "human-waiting", productID: product.id, projectID: project.id,
            kind: "chore", name: "Verify the release checklist in prod",
            description: "Run the smoke check after the deployment PR lands.",
            status: "todo", priority: "medium", ordinal: nil, prURL: nil, deletedAt: nil,
            createdAt: "2026-12-29T10:00:00Z", updatedAt: now, autostart: false
        )
        waiting.shortID = 4121
        waiting.humanDriven = true
        waiting.reviewSection = nil
        waiting.reviewSectionReported = true
        waiting.navigator = NavigatorProjection.parse([
            "version": 1,
            "root_task_id": waiting.id,
            "root": [
                "section": "backlog",
                "sort_key": "3|001|human-waiting",
                "default_detail": "activity",
                "reason": ["type": "waiting", "wait": ["kind": "human_work"]],
                "reason_label": "Human work",
                "revisions": ["open": 0, "total": 0],
                "actions": [],
            ] as [String: Any],
        ])

        var tasks: [WorkTask] = [prereq, waiting, ready]
        if includeQuestion {
            var questionTask = WorkTask(
                id: "question-deploy", productID: product.id, projectID: project.id,
                kind: "task", name: "Approve staging rollback window",
                description: "Confirm whether to proceed during peak traffic.",
                status: "in_review", priority: "high", ordinal: nil, prURL: nil, deletedAt: nil,
                createdAt: "2026-12-30T09:00:00Z", updatedAt: now, autostart: false
            )
            questionTask.shortID = 4119
            questionTask.reviewSection = .needsAttention
            questionTask.reviewSectionReported = true
            questionTask.operatorQuestion = OperatorQuestion(
                id: "q-rollback",
                text: "Proceed with the staging rollback during peak traffic?",
                answerType: .yesNo,
                explanation: "Rollback pauses deploys for 10 minutes.",
                askedAt: "2026-12-30T11:00:00Z",
                executionID: "exec-rollback"
            )
            questionTask.navigator = NavigatorProjection.parse([
                "version": 1,
                "root_task_id": questionTask.id,
                "root": [
                    "section": "needs_attention",
                    "sort_key": "2|000|question-deploy",
                    "default_detail": "attention",
                    "reason": ["type": "human", "action": "question"],
                    "reason_label": "Question",
                    "revisions": ["open": 0, "total": 0],
                    "actions": [["type": "attention", "attention_id": "q-rollback", "kind": "question", "task_id": questionTask.id]],
                ] as [String: Any],
            ])
            tasks.append(questionTask)
        }

        let dep = WorkItemDependency(
            dependentID: waiting.id,
            prerequisiteID: prereq.id,
            relation: "blocks"
        )

        model.products = [product]
        model.selectWorkProduct(product.id)
        model.applyEventForTest(.workTree(
            product: product, projects: [project], tasks: tasks, chores: [],
            taskRuntimes: [], dependencies: [dep], ideas: []
        ))
        model.presentationUpdates.flush()
        return model
    }
}

private struct HumanTasksNeedsAttentionCaptureHost: View {
    let model: ChatViewModel

    var body: some View {
        let backlogTasks = model.workItems(in: .backlog).filter(\.humanDriven)
        let reviewSections = model.workSections(in: .review)
        HStack(alignment: .top, spacing: 14) {
            VStack(alignment: .leading, spacing: 10) {
                Text("Backlog")
                    .font(.headline)
                WorkBoardSectionItemsView(
                    items: backlogTasks,
                    column: .backlog,
                    boardStyle: .classic,
                    model: model
                )
            }
            .frame(maxWidth: .infinity, alignment: .topLeading)
            .padding(12)
            .background(Color(nsColor: .quaternaryLabelColor).opacity(0.06), in: RoundedRectangle(cornerRadius: 10))
            .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(Color(nsColor: .separatorColor), lineWidth: 1))

            VStack(alignment: .leading, spacing: 10) {
                Text("Review")
                    .font(.headline)
                ForEach(reviewSections) { section in
                    CollapsibleWorkBoardSection(
                        sectionID: section.id,
                        title: section.title,
                        count: section.count,
                        defaultExpanded: true,
                        countLabel: section.countLabel,
                        onDrop: { _, _ in false }
                    ) {
                        EmptyView()
                    } content: {
                        WorkBoardSectionItemsView(
                            items: section.items,
                            column: .review,
                            boardStyle: .classic,
                            model: model
                        )
                    }
                }
            }
            .frame(maxWidth: .infinity, alignment: .topLeading)
            .padding(12)
            .background(Color(nsColor: .quaternaryLabelColor).opacity(0.06), in: RoundedRectangle(cornerRadius: 10))
            .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(Color(nsColor: .separatorColor), lineWidth: 1))
        }
        .padding(14)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .background(Color(nsColor: .windowBackgroundColor))
    }
}

private struct HumanTasksMixedHeaderCaptureHost: View {
    let model: ChatViewModel

    var body: some View {
        let reviewSections = model.workSections(in: .review)
        VStack(alignment: .leading, spacing: 10) {
            Text("Review")
                .font(.headline)
            ForEach(reviewSections) { section in
                CollapsibleWorkBoardSection(
                    sectionID: section.id,
                    title: section.title,
                    count: section.count,
                    defaultExpanded: true,
                    countLabel: section.countLabel,
                    onDrop: { _, _ in false }
                ) {
                    EmptyView()
                } content: {
                    WorkBoardSectionItemsView(
                        items: section.items,
                        column: .review,
                        boardStyle: .classic,
                        model: model
                    )
                }
            }
        }
        .padding(14)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .background(Color(nsColor: .windowBackgroundColor))
    }
}

private struct HumanTasksNavigatorCaptureHost: View {
    let model: ChatViewModel
    let task: WorkTask

    var body: some View {
        let row = NavigatorRow(task: task, projection: task.navigator!.root!, matchingAskID: nil, section: .needsAttention)
        let context = NavigatorDetailContext(model: model, root: task, ask: nil, isReadOnly: false)
        HStack(alignment: .top, spacing: 16) {
            VStack(alignment: .leading, spacing: 8) {
                Text("Navigator")
                    .font(.headline)
                WorkNavigatorRow(
                    row: row,
                    project: "Release",
                    width: 280,
                    isSelected: true,
                    isWorkerActive: false,
                    model: model
                )
                .padding(6)
                .background(Color.accentColor.opacity(0.14), in: RoundedRectangle(cornerRadius: 6))
            }
            .frame(width: 290, alignment: .topLeading)
            .padding(12)
            .background(Color(nsColor: .quaternaryLabelColor).opacity(0.06), in: RoundedRectangle(cornerRadius: 10))
            .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(Color(nsColor: .separatorColor), lineWidth: 1))

            VStack(alignment: .leading, spacing: 8) {
                Text("Brief / Activity")
                    .font(.headline)
                WorkNavigatorActivity(context: context)
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
            .padding(12)
            .background(Color(nsColor: .quaternaryLabelColor).opacity(0.06), in: RoundedRectangle(cornerRadius: 10))
            .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(Color(nsColor: .separatorColor), lineWidth: 1))
        }
        .padding(14)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .background(Color(nsColor: .windowBackgroundColor))
    }
}
