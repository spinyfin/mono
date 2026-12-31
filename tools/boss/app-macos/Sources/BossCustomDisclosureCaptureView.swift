import SwiftUI

/// Real controls with bounded fixtures, shared by the before/after capture plan.
struct BossCustomDisclosureCaptureView: View {
    private let model: ChatViewModel
    @State private var stallExpanded = false

    init() {
        let model = ChatViewModel(paths: BossEnginePaths.production())
        model.engine.onEvent = nil
        model.executionsByTaskID["fixture"] = (0..<2).map { index in
            ExecutionVM(id: "abandoned-\(index)", workItemId: "fixture", kind: "pr_review",
                        status: "abandoned", driver: "codex", model: nil, effortLevel: nil,
                        runId: nil, startedAt: nil, endedAt: nil, startedDate: nil, endedDate: nil)
        }
        self.model = model
    }

    var body: some View {
        WindowScopedContent(model: model) {
            captureBody
        }
    }

    private var captureBody: some View {
        VStack(alignment: .leading, spacing: 18) {
            Text("Custom disclosures").font(.title2.bold())
            EngineHealthBanner(issues: [EngineHealthIssue(
                kind: "dispatch_paused", severity: "warning", title: "Dispatch paused",
                body: "New work is paused while existing workers finish."
            )], onUnpauseDispatch: {})
            DesignQuestionsPanel(groups: []).frame(height: 65)
            WorkExecutionsList(model: model, taskIDs: ["fixture"], transcriptTaskID: "fixture", isActive: false)
                .frame(height: 150)
            WorkCardRevisionsList(revisions: (1...3).map { (index: Int) in
                WorkCardRevisionRollup(id: "revision-\(index)", revisionSeq: index,
                                       name: "Resolve review finding \(index)", revisionParentPrUrl: nil)
            }, collapsedLimit: 1)
            Divider()
            PlannerResultSummaryView(headline: "Planner diagnostic", raw: (1...10).map {
                "Diagnostic line \($0): review the recorded planner result."
            }.joined(separator: "\n"))
            Divider()
            StallRow(record: StallRecord(
                id: UUID(), tsEpochMs: Int64(Date().timeIntervalSince1970 * 1000),
                durationMs: 240, heartbeatIntervalMs: 50, thresholdMs: 100,
                context: "History pane", frameAddresses: [], backtrace: nil
            ), isExpanded: stallExpanded, frames: ["HistoryView.render()", "MainRunLoop.run()"],
            onToggle: { stallExpanded.toggle() })
            Divider()
            CoordinatorChatTurnSourceView(source: CoordinatorChatTurnSource(boundary:
                CoordinatorChatTurnBoundaryItem(agentInitiated: true, error: nil, origin: .peer,
                                                stopReason: nil,
                                                originDetail: "{\"name\":\"Review assistant\",\"body\":\"Review complete. All recorded details remain available.\"}")))
            MarkdownDocumentChrome(title: "Recorded evidence", source: "## Evidence\n\nFull build and review evidence.",
                                   commentsEnabled: false, collapsedByDefaultHeadings: ["Evidence"])
                .frame(height: 180)
        }
        .padding(20)
        .frame(width: 900, height: 1150, alignment: .topLeading)
    }
}

struct BossAttentionDisclosureCaptureView: View {
    private let model: ChatViewModel
    private let group: AttentionGroup

    init() {
        let model = ChatViewModel(paths: BossEnginePaths.production())
        let group = AttentionGroup(
            id: "questions", productID: "fixture", shortID: nil, kind: "question",
            associationProjectID: nil, associationTaskID: nil, sourceKind: "task_transcript",
            sourceTaskID: nil, sourceRunID: nil, sourceDocPath: nil, sourceDocRepoRemoteURL: nil,
            sourceDocBranch: nil, groupingKey: "questions", generation: 1, state: "open",
            producedArtifactKind: nil, producedArtifactRef: nil,
            createdAt: "2026-12-15T12:00:00Z", actionedAt: nil, dismissedAt: nil
        )
        model.applyAttentionGroupSnapshot(group, members: (1...2).map { (index: Int) in
            Attention(id: "question-\(index)", groupID: group.id, ordinal: index, sourceAnchor: nil,
                      answerState: "open", createdAt: "2026-12-15T12:00:00Z", answeredAt: nil,
                      questionType: "prompt", promptText: "Which result should the review highlight?",
                      choiceOptions: nil, answer: nil, proposedName: nil, proposedDescription: nil,
                      proposedEffort: nil, proposedWorkKind: nil, rationale: nil,
                      confidenceSource: "structured", score: 1)
        })
        self.model = model
        self.group = group
    }

    var body: some View {
        WindowScopedContent(model: model) {
            VStack(alignment: .leading, spacing: 20) {
                Text("Question disclosures").font(.title2.bold())
                HStack(alignment: .top, spacing: 20) {
                    VStack(alignment: .leading) {
                        Text("Collapsed card").font(.headline)
                        AttentionGroupCard(group: group, onExpansionBinding: { $0.wrappedValue = false })
                    }
                    VStack(alignment: .leading) {
                        Text("Expanded card").font(.headline)
                        AttentionGroupCard(group: group)
                    }
                }
                Text("Document questions").font(.headline)
                DesignQuestionsPanel(groups: [group])
            }
            .padding(20)
            .frame(width: 900, height: 720, alignment: .topLeading)
        }
    }
}
