import AppKit
import SwiftUI

/// Isolated-instance capture scenes rendering the real disclosure-hosting views
/// with representative data in bounded windows.
@MainActor
enum BossDisclosureCapture {
    /// Exercise the actual disclosure controls before rendering their open state.
    static func expandIfRequested(_ window: NSWindow) {
        guard CommandLine.arguments.contains("--capture-expand-disclosures")
                || CommandLine.arguments.contains(where: { $0.hasPrefix("--capture-press-label=") }),
              BossEnginePaths.isIsolatedInstance,
              let root = window.contentView else { return }
        let enhanced = NSSelectorFromString("accessibilitySetValue:forAttribute:")
        _ = NSApp.perform(enhanced, with: NSNumber(value: true), with: "AXEnhancedUserInterface")
        defer {
            _ = NSApp.perform(enhanced, with: NSNumber(value: false), with: "AXEnhancedUserInterface")
        }
        for argument in CommandLine.arguments where argument.hasPrefix("--capture-press-label=") {
            let label = String(argument.dropFirst("--capture-press-label=".count))
            guard let button = labeledButton(label, in: root), press(button) else {
                fputs("capture could not press disclosure label: \(label)\n", stderr)
                exit(1)
            }
            RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.2))
        }
        guard CommandLine.arguments.contains("--capture-expand-disclosures") else { return }
        expandAllCollapsedDisclosures(in: window)
    }

    /// Expand every collapsed disclosure control in `window` via AX press.
    /// Shared by full-app capture (`--capture-expand-disclosures`) and the
    /// headless component harness (`expandDisclosures: true`).
    static func expandAllCollapsedDisclosures(in window: NSWindow) {
        guard let root = window.contentView else { return }
        let enhanced = NSSelectorFromString("accessibilitySetValue:forAttribute:")
        _ = NSApp.perform(enhanced, with: NSNumber(value: true), with: "AXEnhancedUserInterface")
        defer {
            _ = NSApp.perform(enhanced, with: NSNumber(value: false), with: "AXEnhancedUserInterface")
        }
        // A newly expanded row can expose further nested disclosures.
        for _ in 0..<12 {
            root.layoutSubtreeIfNeeded()
            guard let row = collapsedDisclosure(in: root) else { return }
            guard press(row) else { return }
            RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.2))
        }
    }

    private static func press(_ node: NSObject) -> Bool {
        let selector = NSSelectorFromString("accessibilityPerformPress")
        guard node.responds(to: selector) else { return false }
        typealias Press = @convention(c) (AnyObject, Selector) -> Bool
        return unsafeBitCast(node.method(for: selector), to: Press.self)(node, selector)
    }

    private static func labeledButton(_ label: String, in node: NSObject) -> NSObject? {
        func property(_ name: String) -> Any? {
            let selector = NSSelectorFromString(name)
            guard node.responds(to: selector) else { return nil }
            return node.perform(selector)?.takeUnretainedValue()
        }
        let role = property("accessibilityRole") as? String
        let title = property("accessibilityLabel") as? String ?? property("accessibilityTitle") as? String
        if ["AXButton", "AXLink"].contains(role ?? ""), title == label { return node }
        for child in property("accessibilityChildren") as? [NSObject] ?? [] {
            if let result = labeledButton(label, in: child) { return result }
        }
        return nil
    }

    private static func collapsedDisclosure(in node: NSObject) -> NSObject? {
        func property(_ name: String) -> Any? {
            let selector = NSSelectorFromString(name)
            guard node.responds(to: selector) else { return nil }
            return node.perform(selector)?.takeUnretainedValue()
        }
        let role = property("accessibilityRole") as? String
        let value = property("accessibilityValue")
        if (role == "AXDisclosureTriangle" && (value as? NSNumber)?.intValue == 0)
            || (role == "AXButton" && (value as? String) == "collapsed") {
            return node
        }
        for child in property("accessibilityChildren") as? [NSObject] ?? [] {
            if let found = collapsedDisclosure(in: child) { return found }
        }
        return nil
    }

    static func start(path: String, state: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        let (size, view) = scene(state)
        let captureWindow = NSWindow(
            contentRect: NSRect(origin: .zero, size: size),
            styleMask: [.titled], backing: .buffered, defer: false
        )
        captureWindow.title = "Boss disclosure [agent capture]"
        captureWindow.appearance = NSAppearance(named: .aqua)
        captureWindow.backgroundColor = NSColor(red: 0.86, green: 0.90, blue: 0.95, alpha: 1)
        let backdrop = Color(red: 0.86, green: 0.90, blue: 0.95)
        captureWindow.contentView = NSHostingView(
            rootView: ZStack(alignment: .topLeading) {
                backdrop
                view
            }
        )
        captureWindow.contentView?.layoutSubtreeIfNeeded()
        DispatchQueue.main.asyncAfter(
            deadline: .now() + max(0.5, BossCaptureArgs.shared.captureAfter)
        ) { @MainActor in
            do {
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("disclosure capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }

    private static func scene(_ state: String) -> (CGSize, AnyView) {
        switch state {
        case "disclosure-custom":
            return (CGSize(width: 900, height: 1150), AnyView(BossCustomDisclosureCaptureView()))
        case "disclosure-attention":
            return (CGSize(width: 900, height: 720), AnyView(BossAttentionDisclosureCaptureView()))
        case "disclosure-work-form":
            let view = WorkCreateSheet(
                request: WorkCreateRequest(kind: .chore(productID: "fixture")),
                productDefaultRepoURL: "git@github.com:spinyfin/mono.git",
                knownRepos: ["git@github.com:spinyfin/mono.git"],
                onCancel: {},
                onCreate: { _, _, _, _, _ in }
            )
            return (CGSize(width: 520, height: 520), AnyView(view))
        case "disclosure-designs-collapsed":
            return (
                CGSize(width: 480, height: 560),
                AnyView(BossDesignsDisclosureCaptureView(expanded: false).padding(20))
            )
        case "disclosure-designs-expanded":
            return (
                CGSize(width: 480, height: 560),
                AnyView(BossDesignsDisclosureCaptureView(expanded: true).padding(20))
            )
        case "disclosure-planner":
            let model = ChatViewModel(paths: BossEnginePaths.production())
            let product = WorkProduct(
                id: "prod_1", name: "Planner", slug: "planner", description: "",
                repoRemoteURL: nil, status: "active", createdAt: "", updatedAt: ""
            )
            let project = WorkProject(
                id: "proj_1", productID: product.id, name: "Design doc rollout",
                slug: "design-doc-rollout", description: "", goal: "",
                status: "active", priority: "medium", createdAt: "", updatedAt: ""
            )
            model.products = [product]
            model.plannerRunsByProjectID[project.id] = [
                plannerRun(
                    id: "run_staged", outcome: "staged",
                    resultSummary: "Create the shared disclosure header and migrate native controls.",
                    notes: "The staged plan keeps the migration in one reviewable change.",
                    effortAudit: "[effort-classification] medium\n[effort-classification] 23 files",
                    rawOutput: "{\"tasks\": [{\"name\": \"Shared header\"}]}"
                ),
                plannerRun(
                    id: "run_applied", outcome: "applied",
                    resultSummary: "Earlier release.", notes: nil, effortAudit: nil, rawOutput: nil
                ),
            ]
            return (
                CGSize(width: 720, height: 820),
                AnyView(PlannerRunInspectorView(model: model, project: project))
            )
        case "disclosure-work-card":
            let model = ChatViewModel(paths: BossEnginePaths.production())
            var task = WorkTask(
                id: "task_capture", productID: "prod_1", projectID: nil, kind: "task",
                name: "Unify native disclosure controls", description: "",
                status: "in_review", priority: "medium", ordinal: 2,
                prURL: "https://github.com/spinyfin/mono/pull/4925", deletedAt: nil,
                createdAt: "2026-12-14T12:00:00Z", updatedAt: "2026-12-15T12:00:00Z"
            )
            task.shortID = 4925
            task.provenance = provenance()
            model.attentionItemsByWorkItemID[task.id] = [
                WorkAttentionItem(
                    id: "attention_capture", executionID: nil, workItemID: task.id,
                    kind: "conflict_remediation_stopped", status: "open",
                    title: "Custom-control follow-up",
                    bodyMarkdown: "Migrate the remaining button-based controls onto the shared header.",
                    createdAt: "2026-12-15T12:00:00Z", resolvedAt: nil, convertedTaskID: nil
                ),
            ]
            return (
                CGSize(width: 420, height: 1000),
                AnyView(WorkCardPopoverView(model: model, task: task))
            )
        case "disclosure-unmeasured":
            let rows = [
                CostUnmeasuredCoordinatorRow(
                    executionId: "bg_coord_sess_spawn:fixture-0",
                    label: "Background coordinator session 00000000",
                    status: "completed",
                    reason: "Coordinator transcript not found in /example/.claude/projects/background-coordinator"
                ),
                CostUnmeasuredCoordinatorRow(
                    executionId: "bg_coord_sess_spawn:fixture-1",
                    label: "Background coordinator session 00000001",
                    status: "completed",
                    reason: "Coordinator transcript not found in /example/.claude/projects/background-coordinator"
                ),
            ]
            let group = UnmeasuredCoordinatorGroup(
                id: TokenUsageTree.bgCoordinatorKind, rows: rows
            )
            let view = VStack(alignment: .leading, spacing: 28) {
                VStack(alignment: .leading, spacing: 8) {
                    Text("Collapsed").font(.headline)
                    TokenUsageUnmeasuredWarning(group: group)
                }
                VStack(alignment: .leading, spacing: 8) {
                    Text("Expanded").font(.headline)
                    TokenUsageUnmeasuredWarning(group: group, initiallyExpanded: true)
                }
            }
            .padding(20)
            .frame(width: 760, height: 520, alignment: .topLeading)
            return (CGSize(width: 800, height: 560), AnyView(view))
        case "disclosure-token-review":
            let scope = scopeReport()
            let rejection = rejectionReport()
            let view = VStack(alignment: .leading, spacing: 24) {
                ReviewScopeView(
                    report: scope, product: nil, reveal: { _, _ in }, showingFindings: true
                )
                Divider()
                ReviewRejectionsView(
                    state: UsageRequestState(report: rejection),
                    reveal: { _, _ in }, showingFindings: true
                )
            }
            .padding(20)
            .frame(width: 1000, height: 1300, alignment: .topLeading)
            return (CGSize(width: 1040, height: 1340), AnyView(view))
        case "disclosure-transcript":
            let segments = [
                TranscriptSegmentVM(
                    seq: 1, role: .assistant, label: "Assistant", timestamp: nil,
                    model: "claude-opus-4-8",
                    markdown: "I will update the shared disclosure component first.",
                    collapsible: true, defaultCollapsed: false, truncated: nil
                ),
                TranscriptSegmentVM(
                    seq: 2, role: .tool, label: "Bash", timestamp: nil,
                    model: nil, markdown: "bazel test //tools/boss/app-macos:BossTestsShard6",
                    collapsible: true, defaultCollapsed: true, truncated: nil
                ),
                TranscriptSegmentVM(
                    seq: 3, role: .assistant, label: "Assistant", timestamp: nil,
                    model: "claude-opus-4-8",
                    markdown: "The label and chevron now share one hit target.",
                    collapsible: false, defaultCollapsed: false, truncated: nil
                ),
            ]
            let doc = TranscriptDoc(
                executionId: "exec_capture", segments: segments, isLive: false, complete: true
            )
            return (
                CGSize(width: 760, height: 700),
                AnyView(TranscriptView(doc: doc).frame(width: 760, height: 700))
            )
        case "disclosure-status-collapsed":
            return (
                CGSize(width: 520, height: 460),
                AnyView(statusDetail(expanded: false))
            )
        case "disclosure-status-expanded":
            return (
                CGSize(width: 520, height: 560),
                AnyView(statusDetail(expanded: true))
            )
        default:
            let view = Text("Unknown disclosure capture: \(state)")
                .frame(width: 500, height: 160)
            return (CGSize(width: 500, height: 160), AnyView(view))
        }
    }

    private static func plannerRun(
        id: String, outcome: String, resultSummary: String?, notes: String?,
        effortAudit: String?, rawOutput: String?
    ) -> PlannerRun {
        PlannerRun(
            id: id, projectID: "proj_1", productID: "prod_1", designTaskID: nil,
            caller: "merge_trigger", docRef: nil, model: "claude-opus-4-8",
            inputSummary: nil, rawOutput: rawOutput, effortAudit: effortAudit,
            notes: notes, outcome: outcome, resultSummary: resultSummary,
            createdAt: "2026-12-14T12:00:00Z", updatedAt: "2026-12-15T12:00:00Z"
        )
    }

    private static func provenance() -> WorkProvenance? {
        UsageWireDecoder.decode(WorkProvenance.self, from: [
            "creator_kind": "human",
            "creator_label": "Repo owner",
            "created_at": "2026-12-14T12:00:00Z",
            "summary": "Created from a review finding",
            "reason": "The shared header must preserve every existing disclosure action.",
        ])
    }

    private static func scopeReport() -> ReviewScopeStatsReport? {
        let answers = ["in_scope": 1, "dropped": 0, "follow_up": 0, "unanswered": 1]
        let bucket: [String: Any] = [
            "decisions_raised": 1, "findings_held": 2,
            "median_time_to_answer_secs": 60,
            "by_trigger": ["a": 2, "b": 0, "c": 2, "d": 0],
            "by_answer": answers,
            "by_trigger_answer": ["a": answers, "c": answers],
            "trigger_rates": ["a": 1.0, "b": 0.0, "c": 1.0, "d": 0.0],
            "answer_rates": ["in_scope": 0.5, "dropped": 0.0, "follow_up": 0.0, "unanswered": 0.5],
        ]
        var product = bucket
        product["product_id"] = "product"
        product["product_name"] = "Example product"
        product["product_slug"] = "example"
        let row: [String: Any] = [
            "id": "held", "product_id": "product", "work_item_id": "work",
            "work_item_name": "Repair synchronization",
            "pr_url": "https://github.com/example/repo/pull/1",
            "finding_id": "C1", "finding_title": "Reconcile existing stored rows",
            "scope_reason": "A+C", "answer": "unanswered", "raised_at": 100,
        ]
        return UsageWireDecoder.decode(ReviewScopeStatsReport.self, from: [
            "products": [product], "totals": bucket, "rows": [row],
        ])
    }

    private static func rejectionReport() -> FindingDispositionReport? {
        FindingDispositionReport.parse([
            "rows": [],
            "stats": [
                "findings_total": 0, "rejected_total": 0,
                "by_product": [], "by_disposition": [], "by_severity": [], "by_source": [],
                "confirmations": [
                    "raised": 0, "confirmed": 0, "overturned": 0, "pending": 0,
                ],
            ],
        ])
    }

    private static func statusDetail(expanded: Bool) -> some View {
        var status = WorkCardStatus(
            id: .ci, tone: .attention, symbol: "xmark.circle.fill",
            summary: "2 checks failed"
        )
        status.popoverTitle = "CI failed"
        status.detail = "Two required checks failed on the revision."
        status.findingSummary = "The failure is in the disclosure behavior test."
        status.findingDetails = [
            "Label click did not toggle expansion",
            "Chevron click did not toggle expansion",
        ]
        return WorkCardStatusDetail(status: status, detailsExpanded: expanded)
            .padding(20)
            .frame(width: 480, height: expanded ? 520 : 420, alignment: .topLeading)
    }
}

/// Hosts the real design document outline with representative data for isolated captures.
/// Direct hosting avoids NavigationSplitView sidebar text loss under cacheDisplay.
private struct BossDesignsDisclosureCaptureView: View {
    private let nodes: [DesignDocNode]
    @StateObject private var model: DesignsViewModel

    init(expanded: Bool) {
        let tree = DesignDocTree(
            repoRemoteURL: "git@github.com:spinyfin/mono.git",
            ownerRepo: "spinyfin/mono",
            branch: "main",
            gitRef: "664f2f1f36b63ab4b40c6d7d316c5a244b97cfd6",
            entries: [
                DesignDocEntry(path: "docs/design-docs/disclosure-controls.md", size: 4096),
                DesignDocEntry(path: "docs/design-docs/disclosure-accessibility.md", size: 2048),
                DesignDocEntry(path: "docs/README.md", size: 1024),
            ],
            fetchedAt: "2026-12-15T12:00:00Z"
        )
        let nodes = DesignDocTreeBuilder.build(from: tree)
        let model = DesignsViewModel()
        if expanded {
            model.seedExpansion(productID: "fixture", tree: tree, nodes: nodes)
        }
        _model = StateObject(wrappedValue: model)
        self.nodes = nodes
    }

    var body: some View {
        List {
            DesignDocOutline(nodes: nodes, model: model, selectedRef: nil, onSelect: { _ in })
        }
        .listStyle(.inset)
    }
}
