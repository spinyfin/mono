import AppKit
import os.log
import SwiftUI
import UpdateCore

/// Detail popover for a selected work card.
///
/// **Lazy secondary UI (design entry 10):** this view must not sit in the
/// AttributeGraph of an idle card. `WorkBoardCardItem` attaches it only
/// while `snapshot.isSelected` is true via
/// `lazyWorkCardSelectionPopover`, so the ~700 lines of view code below
/// are evaluated for the one presented card — not for every visible card
/// on an idle board.
///
/// Nested sheets stay **always attached** on this popover content so the
/// sheet inherits the popover window context and SwiftUI sees a normal
/// false→true `isPresented` transition (conditional mount-with-true
/// fights macOS popover windowing and can dismiss/re-anchor the host).
struct WorkCardPopoverView: View {
    @ObservedObject var model: ChatViewModel
    let task: WorkTask

    @Environment(\.openWindow) private var openWindow

    /// Drives presentation of the Repo Change… picker sheet. Bound to
    /// the popover so the sheet inherits the popover's window context;
    /// closing the sheet returns focus to the popover the user came
    /// from rather than dropping back to the kanban underneath.
    @State private var presentingRepoPicker: Bool = false

    var body: some View {
        // Content is only in-graph while the parent card is selected
        // (see type docs). Keep the body as one presented surface.
        popoverContent
            .padding(20)
            .frame(width: 360, alignment: .leading)
            .onAppear {
                model.engine.sendLine(["type": "list_attention_items_for_work_item", "work_item_id": task.id])
            }
            // Always-attached sheet: idle cost is one unpresented sheet on
            // the single selected popover; conditional insert broke the
            // popover window-context contract and remounted with true.
            .sheet(isPresented: $presentingRepoPicker) {
                RepoOverridePicker(
                    presentation: model.repoOverridePresentation(for: task),
                    recentURLs: model.recentRepoURLs(forProduct: task.productID),
                    onCancel: { presentingRepoPicker = false },
                    onSelect: { url in
                        model.setRepoOverride(for: task.id, to: url)
                        presentingRepoPicker = false
                    },
                    onClear: {
                        model.setRepoOverride(for: task.id, to: nil)
                        presentingRepoPicker = false
                    }
                )
                .onAppear {
                    model.loadRepositoryHistoryIfNeeded(productID: task.productID)
                }
            }
    }

    @ViewBuilder
    private var popoverContent: some View {
        VStack(alignment: .leading, spacing: 16) {
            HStack(alignment: .top, spacing: 12) {
                VStack(alignment: .leading, spacing: 6) {
                    HStack(alignment: .firstTextBaseline, spacing: 8) {
                        Text(task.name)
                            .font(.title3.weight(.semibold))
                        if let id = task.shortID {
                            Text("T" + String(id))
                                .font(.system(.caption, design: .monospaced))
                                .foregroundStyle(.secondary)
                                .accessibilityLabel("T" + String(id))
                        }
                    }
                    Text(task.kindLabel)
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                }
                Spacer(minLength: 12)
                Button("Edit") {
                    model.selectWorkCard(task.id)
                    model.presentEditSelectedWorkItem()
                }
            }

            WorkOriginView(provenance: task.provenance, createdAt: task.createdAt,
                           productID: task.productID, model: model)

            if !task.description.isEmpty {
                descriptionSummary
            }

            if task.humanDriven, !["done", "archived"].contains(task.status) {
                Button {
                    model.selectWorkCard(task.id)
                    model.moveTask(task.id, to: .done)
                } label: {
                    Label("Mark Done", systemImage: "checkmark.circle")
                }
                .buttonStyle(.borderedProminent)
                .accessibilityIdentifier("work-card-mark-done")
            }

            VStack(alignment: .leading, spacing: 10) {
                if let projectName = model.projectName(for: task.projectID) {
                    metadataRow("Project", value: projectName)
                }
                metadataRow(
                    "Status",
                    value: task.status.replacingOccurrences(of: "_", with: " ").capitalized
                )
                blockedMetadataRows
                waitingMetadataRows
                revisionMetadataRows
                priorityRow
                repoRow
                if let ordinal = task.ordinal, !task.isChore {
                    metadataRow("Phase", value: "\(ordinal)")
                }
                metadataPRRow(prURL: task.prURL)
                metadataOriginPRRow
                if let mergeIntent = task.mergeIntent {
                    metadataRow("Merge request", value: mergeIntent.popoverText)
                }
                if let allowance = task.fileCountAllowance {
                    metadataRow("File count", value: allowance.summary)
                }
                if let signoff = task.designPlanSignoff {
                    DesignPlanSignoffView(
                        signoff: signoff,
                        compact: true,
                        actionsDisabled: !model.isConnected,
                        onOpenDesignDoc: model.workItemDocPresentation(for: task) != nil
                            ? { model.openWorkItemDoc(task) }
                            : nil,
                        onRequestRevision: !["done", "archived"].contains(task.status)
                            ? { model.revisionComposerTaskID = task.id }
                            : nil
                    )
                }
                docRow
                reviewGuideRow
                if task.sourceAutomationId != nil, task.provenance == nil {
                    automationRow
                }
            }

            // A stopped conflict remediation is shown here as well as in the
            // blocked detail: a higher-priority blocker (dependency, review
            // feedback) owns the blocked detail, so the attention is the only
            // card-visible place the stop reason reaches in that case.
            ForEach((model.attentionItemsByWorkItemID[task.id] ?? []).filter(\.isCardDisclosure)) { note in
                DisclosureGroup(note.title) {
                    EngineText(note.bodyMarkdown)
                        .font(.caption)
                        .textSelection(.enabled)
                }
                .disclosureGroupStyle(.fullRow)
            }

            WorkDeferredScopeSection(model: model, workItemID: task.id)
            DeferredCandidateNotices(model: model, workItemIDs: Array(model.chainMemberIDs(containing: task)))

            WorkDependenciesSection(model: model, taskID: task.id)

            executionsSection

            VStack(alignment: .leading, spacing: 8) {
                Text("Move")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                HStack {
                    ForEach(WorkBoardColumnKey.allCases) { column in
                        Button(column.title) {
                            model.selectWorkCard(task.id)
                            model.moveTask(task.id, to: column)
                        }
                        .disabled(task.boardColumn == column && task.status != "blocked")
                    }
                }
            }

            HStack {
                if task.status == "active" || task.status == "blocked" {
                    Button(task.status == "blocked" ? "Unblock" : "Mark Blocked") {
                        model.selectWorkCard(task.id)
                        model.toggleBlocked(for: task.id)
                    }
                }
                if !task.isChore {
                    Button("Move Up") {
                        model.selectWorkCard(task.id)
                        model.moveSelectedTask(offset: -1)
                    }
                    Button("Move Down") {
                        model.selectWorkCard(task.id)
                        model.moveSelectedTask(offset: 1)
                    }
                }
                Spacer()
                Button("Delete", role: .destructive) {
                    model.selectWorkCard(task.id)
                    model.deleteSelectedWorkItem()
                }
            }
        }
    }

    /// "Repo:" row inside the popover. Mirrors the CLI `boss <kind>
    /// show` Repo line — resolved URL on the first line, provenance
    /// label below — and trails the row with a `Change…` button that
    /// opens the override picker. Matches the CLI's three-state
    /// vocabulary: override / inherited from product / none-can't-
    /// dispatch.
    @ViewBuilder
    private var repoRow: some View {
        let presentation = model.repoOverridePresentation(for: task)
        VStack(alignment: .leading, spacing: 2) {
            Text("Repo")
                .font(.caption)
                .foregroundStyle(.secondary)
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                VStack(alignment: .leading, spacing: 1) {
                    if let url = presentation.resolvedURL {
                        Text(url)
                            .font(.body)
                            .lineLimit(1)
                            .truncationMode(.middle)
                            .help(url)
                        Text(presentation.provenanceLabel)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    } else {
                        Text(presentation.provenanceLabel)
                            .font(.body)
                            .foregroundStyle(.secondary)
                    }
                }
                Spacer(minLength: 8)
                Button("Change…") {
                    presentingRepoPicker = true
                }
                .accessibilityIdentifier("work-card-repo-change")
            }
        }
        .accessibilityIdentifier("work-card-repo-row")
    }

    /// Truncated rendering of the task description so a long body
    /// can't push the trailing metadata (Project, Status, …) off
    /// screen. Caps the visible text to roughly the first six lines
    /// and offers a "Read full description" affordance when the body
    /// has more content or markdown structure worth seeing rendered.
    @ViewBuilder
    private var descriptionSummary: some View {
        VStack(alignment: .leading, spacing: 6) {
            EngineText(MarkdownTaskItems.plainTextPreview(of: descriptionSummaryText))
                .font(.body)
                .lineLimit(6)
                .truncationMode(.tail)
                .fixedSize(horizontal: false, vertical: true)
                .frame(maxWidth: .infinity, alignment: .leading)

            if shouldOfferFullDescription {
                Button {
                    // Routes through the singleton design-doc viewer window
                    // (not a value-keyed WindowGroup) so this affordance gets
                    // the same NSWindow behaviour as the design-doc icon path
                    // under a fullscreen main window.
                    model.openTaskDescription(task)
                } label: {
                    Label("Read full description", systemImage: "doc.text.magnifyingglass")
                        .font(.callout)
                }
                .buttonStyle(.link)
                .accessibilityIdentifier("work-card-read-full-description")
            }
        }
    }

    /// Plain-text preview used in the popover body. We surface the
    /// first paragraph because longer descriptions are usually a
    /// markdown document (`# heading` lines, fenced code, bullet
    /// lists) — that content reads poorly as raw text and is better
    /// served by the full markdown viewer the affordance opens.
    private var descriptionSummaryText: String {
        let trimmed = task.description.trimmingCharacters(in: .whitespacesAndNewlines)
        let paragraphs = trimmed.components(separatedBy: "\n\n")
        let firstParagraph = paragraphs.first ?? trimmed
        return firstParagraph.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    /// True when the description has content the truncated preview
    /// can't show (additional paragraphs, more than ~6 lines, or
    /// markdown features like headings or fenced code that only
    /// render meaningfully in the viewer).
    private var shouldOfferFullDescription: Bool {
        let trimmed = task.description.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.isEmpty { return false }
        if trimmed != descriptionSummaryText { return true }
        if trimmed.components(separatedBy: "\n").count > 6 { return true }
        if trimmed.count > 280 { return true }
        if trimmed.contains("```") { return true }
        if trimmed.contains("\n#") || trimmed.hasPrefix("#") { return true }
        return false
    }

    private var executionsSection: some View {
        VStack(alignment: .leading, spacing: 12) {
            WorkItemCostSection(model: model, workItemId: task.id)
            WorkItemRouteSection(model: model, workItemId: task.id)
            WorkExecutionsList(model: model, taskIDs: [task.id], transcriptTaskID: task.id)
        }
    }

    @ViewBuilder
    private var blockedMetadataRows: some View {
        if task.status == "blocked" {
            if let summary = task.blockedStatusSummary {
                metadataRow("Blocked reason", value: summary.summary)
                if let nextStep = summary.nextStep, !nextStep.isEmpty {
                    metadataRow("Next step", value: nextStep)
                }
                if let detail = summary.detail, !detail.isEmpty, detail != summary.summary {
                    metadataRow("Blocked detail", value: detail)
                }
                if let url = summary.parsedLinkURL {
                    VStack(alignment: .leading, spacing: 2) {
                        Text("Failing main build")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                        Link(summary.linkLabel ?? url.absoluteString, destination: url)
                            .font(.body)
                    }
                }
                ForEach(summary.blockers, id: \.workItemID) { blocker in
                    metadataBlockerRows(blocker)
                }
            } else if let reason = task.blockedReason, !reason.isEmpty {
                metadataRow(
                    "Blocked reason",
                    value: reason.replacingOccurrences(of: "_", with: " ").capitalized
                )
                // Verbatim — no title-casing, no truncation — unlike the
                // pill's `.help()` tooltip, this row is plain readable
                // text: it's reachable by keyboard focus and read by
                // VoiceOver without depending on a hover gesture, which
                // `.help()` alone does not guarantee (see PR discussion).
                if let detail = task.blockedDetail, !detail.isEmpty {
                    metadataRow("Blocked detail", value: detail)
                }
            } else {
                metadataRow("Blocked reason", value: "Reason unknown")
                if let detail = task.blockedDetail, !detail.isEmpty {
                    metadataRow("Blocked detail", value: detail)
                }
            }
        }
    }

    @ViewBuilder
    private var waitingMetadataRows: some View {
        if task.status != "blocked",
           let runtime = model.taskRuntime(for: task.id),
           let waitLabel = runtime.dispatchWaitLabel?.trimmingCharacters(in: .whitespacesAndNewlines),
           !waitLabel.isEmpty {
            let value = runtime.dispatchWaitReason == "unclassified"
                ? "Reason unknown — \(waitLabel)"
                : waitLabel
            metadataRow("Waiting", value: value)
            if let blocker = runtime.dispatchWaitBlocker {
                if let titleLine = WorkCardWaitingMetadata.blockerTitleLine(blocker) {
                    metadataRow("Waiting on", value: titleLine)
                }
                if let prURL = blocker.prURL, !prURL.isEmpty {
                    VStack(alignment: .leading, spacing: 2) {
                        let suffix = blocker.stateLabel.map { " (\($0))" } ?? ""
                        Text("Waiting on PR\(suffix)")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                        PRURLLink(urlString: prURL, font: .body)
                    }
                }
            }
            if let chain = WorkCardWaitingMetadata.chainLine(runtime.waitChain) {
                metadataRow("Wait chain", value: chain)
            }
        }
    }

    @ViewBuilder
    private var revisionMetadataRows: some View {
        if task.hasInProgressRevision, let revStatus = task.inProgressRevisionStatus {
            metadataRow("Revision", value: revStatus.summary)
            if let detail = revStatus.detail, !detail.isEmpty, detail != revStatus.summary {
                metadataRow("Revision detail", value: detail)
            }
            if let chain = WorkCardWaitingMetadata.chainLine(revStatus.waitChain) {
                metadataRow("Wait chain", value: chain)
            }
            if let url = revStatus.parsedLinkURL {
                VStack(alignment: .leading, spacing: 2) {
                    Text("Failing main build")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    Link(revStatus.linkLabel ?? url.absoluteString, destination: url)
                        .font(.body)
                }
            }
            ForEach(revStatus.blockers, id: \.workItemID) { blocker in
                metadataBlockerRows(blocker)
            }
        }
    }

    /// Names one blocker and its state; the state sits on the PR row when
    /// there is a PR.
    @ViewBuilder
    private func metadataBlockerRows(_ blocker: WaitBlockerRef) -> some View {
        if let prURL = blocker.prURL, !prURL.isEmpty {
            metadataRow("Waiting on", value: blocker.title)
            metadataBlockerPRRow(blocker: blocker, prURL: prURL)
        } else {
            metadataRow("Waiting on", value: blocker.titleWithState)
        }
    }

    @ViewBuilder
    private func metadataBlockerPRRow(blocker: WaitBlockerRef, prURL: String) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            let suffix = blocker.stateLabel.map { " (\($0))" } ?? ""
            Text("Waiting on PR\(suffix)")
                .font(.caption)
                .foregroundStyle(.secondary)
            PRURLLink(urlString: prURL, font: .body)
        }
    }

    @ViewBuilder
    private func metadataRow(_ label: String, value: String) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(label)
                .font(.caption)
                .foregroundStyle(.secondary)
            EngineText(value)
                .font(.body)
        }
    }

    /// Priority row with an inline picker. Editing here fires a
    /// targeted update so authors can re-prioritise a card without
    /// going through the full edit sheet.
    @ViewBuilder
    private var priorityRow: some View {
        VStack(alignment: .leading, spacing: 2) {
            Text("Priority")
                .font(.caption)
                .foregroundStyle(.secondary)
            Picker(
                "",
                selection: Binding(
                    get: { WorkPriority.parse(task.priority) },
                    set: { newValue in
                        if newValue.rawValue != task.priority {
                            model.setPriority(for: task.id, to: newValue)
                        }
                    }
                )
            ) {
                ForEach(WorkPriority.allCases) { priority in
                    Text(priority.label).tag(priority)
                }
            }
            .labelsHidden()
            .pickerStyle(.menu)
            .fixedSize()
        }
    }

    private var automationRow: some View {
        VStack(alignment: .leading, spacing: 2) {
            Text("Automation")
                .font(.caption)
                .foregroundStyle(.secondary)
            HStack(spacing: 4) {
                Image(systemName: "wand.and.stars")
                    .font(.caption)
                    .foregroundStyle(.purple)
                Text("Created by automation")
                    .font(.caption)
            }
        }
    }

    @ViewBuilder
    private func metadataPRRow(prURL: String?) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Text("PR")
                .font(.caption)
                .foregroundStyle(.secondary)
            if let prURL, !prURL.isEmpty {
                PRURLLink(urlString: prURL, font: .body)
            } else {
                Text("Not set")
                    .font(.body)
            }
        }
    }

    @ViewBuilder
    private var metadataOriginPRRow: some View {
        if let origin = originPRURL {
            VStack(alignment: .leading, spacing: 2) {
                Text("From")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                PRURLLink(urlString: origin, font: .body)
            }
        }
    }

    private var originPRURL: String? {
        let origin = model.originTask(for: task)
        return resolveOriginPRURL(
            for: task,
            originRepoRemoteURL: origin?.repoRemoteURL,
            originPRURL: origin?.prURL,
            productRepoURL: model.product(withID: task.productID)?.repoRemoteURL
        )
    }

    /// Doc affordance on the selected-card detail popover. Independent of
    /// `kind` — any work item with a presentable pointer (project-level
    /// for design cards, per-task otherwise) shows the same row.
    @ViewBuilder
    private var docRow: some View {
        if let presentation = model.workItemDocPresentation(for: task) {
            VStack(alignment: .leading, spacing: 2) {
                Text("Doc")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Button {
                    model.openWorkItemDoc(task)
                } label: {
                    HStack(spacing: 6) {
                        Image(systemName: presentation.systemImage)
                            .foregroundStyle(presentation.tint)
                        Text(presentation.tooltip)
                            .font(.body)
                            .lineLimit(1)
                            .truncationMode(.middle)
                    }
                }
                .buttonStyle(.plain)
                .help(presentation.tooltip)
                .accessibilityLabel(presentation.accessibilityLabel)
            }
        }
    }

    /// Review-guide row, independent of board column — unlike the card's
    /// badge-strip affordance (Review-column only), the popover is where
    /// the design's "keep history access in task detail/popover" access
    /// lives once the card leaves Review. Reads `task.reviewGuideLifecycle`
    /// / `reviewGuideReadableVersionId` directly rather than through a
    /// `WorkCardSnapshot`, since the popover already takes the live task.
    @ViewBuilder
    private var reviewGuideRow: some View {
        let requestError = model.reviewGuideRequestErrors[task.id]
        let taskGuideActive = task.reviewGuideLifecycle == "queued" || task.reviewGuideLifecycle == "generating"
        let effectiveRequestError = taskGuideActive ? nil : requestError
        if let presentation = ReviewGuideCardPresentation.from(
            lifecycle: model.retryingReviewGuideRootTaskIDs.contains(task.id) ? "generating" : (effectiveRequestError != nil ? "failed" : task.reviewGuideLifecycle),
            readableVersionId: task.reviewGuideReadableVersionId,
            staleSource: task.reviewGuideStaleSource ?? false,
            error: effectiveRequestError ?? task.reviewGuideError
        ) {
            VStack(alignment: .leading, spacing: 2) {
                Text("Review guide")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                HStack(spacing: 8) {
                    if presentation.showsDocumentButton {
                        Button {
                            model.openReviewGuide(for: task)
                        } label: {
                            HStack(spacing: 6) {
                                Image(systemName: "doc.text.magnifyingglass")
                                    .foregroundStyle(presentation.kind == .refreshFailed ? Color.orange : Color.accentColor)
                                Text(presentation.kind == .ready ? "Open guide" : "Open older guide")
                                    .font(.body)
                            }
                        }
                        .buttonStyle(.plain)
                    }
                    if presentation.showsProgress {
                        ProgressView().controlSize(.small)
                        Text(presentation.kind == .refreshing ? "Updating\u{2026}" : "Generating\u{2026}")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                    if presentation.showsRetry {
                        Button("Retry") {
                            model.retryOrGenerateReviewGuide(for: task)
                        }
                        .buttonStyle(.plain)
                        .foregroundStyle(.orange)
                    }
                }
                .help(presentation.tooltip)
                if presentation.showsRetry, let summary = presentation.errorSummary {
                    Text(summary)
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .lineLimit(2)
                        .help(presentation.tooltip)
                }
            }
        } else if task.reviewGuideReadableVersionId == nil, let skipReason = task.reviewGuideSkipReason {
            VStack(alignment: .leading, spacing: 2) {
                Text("Review guide")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Text(skipReason)
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
    }
}

/// Picker sheet for the work-item detail Repo: row's `Change…`
/// affordance (per Follow-up chore #12 of
/// `multi-repo-work-modeling.md`). Reuses the create form's
/// recent-repos source — the same per-product distinct-URL set the
/// view model exposes — and adds two row types the create form
/// doesn't need:
///
/// - **Custom URL…** lets the user pin an override the recent set
///   doesn't yet contain (the empirical set bootstraps from the
///   first explicit `--repo`, so brand-new URLs always start
///   custom).
/// - **Clear (inherit from product)** drops the override and falls
///   back to product inheritance. Hidden when there's nothing to
///   clear (current state is already inherited / unresolved).

struct RepoOverridePicker: View {
    let presentation: RepoOverridePresentation
    let recentURLs: [String]
    let onCancel: () -> Void
    let onSelect: (String) -> Void
    let onClear: () -> Void

    @State private var customURL: String = ""

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            Text("Change repo")
                .font(.title3.weight(.semibold))

            VStack(alignment: .leading, spacing: 4) {
                Text("Current")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Text(presentation.cliLine)
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .textSelection(.enabled)
            }

            if !recentURLs.isEmpty {
                VStack(alignment: .leading, spacing: 6) {
                    Text("Recent repos")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    VStack(alignment: .leading, spacing: 4) {
                        ForEach(recentURLs, id: \.self) { url in
                            Button(action: { onSelect(url) }) {
                                HStack(spacing: 6) {
                                    Image(systemName: "folder")
                                        .foregroundStyle(.secondary)
                                    Text(shortRepoName(for: url))
                                        .font(.body)
                                    Text(url)
                                        .font(.caption)
                                        .foregroundStyle(.secondary)
                                        .lineLimit(1)
                                        .truncationMode(.middle)
                                    Spacer(minLength: 4)
                                }
                                .contentShape(Rectangle())
                            }
                            .buttonStyle(.plain)
                            .accessibilityIdentifier("repo-picker-recent-\(url)")
                        }
                    }
                }
            }

            VStack(alignment: .leading, spacing: 6) {
                Text("Custom URL")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                HStack(spacing: 8) {
                    TextField(
                        "https://github.com/owner/repo.git",
                        text: $customURL
                    )
                    .textFieldStyle(.roundedBorder)
                    .accessibilityIdentifier("repo-picker-custom-url")
                    Button("Use") {
                        onSelect(customURL)
                    }
                    .disabled(
                        customURL.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                    )
                    .accessibilityIdentifier("repo-picker-custom-use")
                }
            }

            if canClear {
                Button(action: onClear) {
                    Label("Clear (inherit from product)", systemImage: "arrow.uturn.backward")
                }
                .buttonStyle(.link)
                .accessibilityIdentifier("repo-picker-clear")
            }

            HStack {
                Spacer()
                Button("Cancel", action: onCancel)
                    .keyboardShortcut(.cancelAction)
            }
        }
        .padding(20)
        .frame(width: 480, alignment: .leading)
        .accessibilityIdentifier("repo-override-picker")
    }

    /// Whether the "Clear (inherit from product)" affordance has any
    /// effect. The override only exists in the `.taskOverride` state;
    /// `.productDefault` and `.none` are already inheriting (or have
    /// nothing to inherit), so clearing would be a no-op and the
    /// button stays hidden to avoid implying an action.
    private var canClear: Bool {
        presentation.provenance == .taskOverride
    }
}

/// Dependencies subsection rendered inside the card detail popover.
/// Mirrors the CLI `boss <kind> show` output: incoming edges
/// (prerequisites) and outgoing edges (dependents) as two short
/// lists, each row hyperlinked to the corresponding card. Collapses
/// to nothing when both lists are empty so the popover doesn't grow
/// taller for cards with no dependencies (design item 12).

struct WorkDependenciesSection: View {
    let model: ChatViewModel
    let taskID: String
    var onNavigate: ((WorkDependencyRow) -> Void)? = nil

    var body: some View {
        WorkPresentationContent(model: model, read: {
            [
                model.dependencyPrereqsByTaskID[taskID] ?? [],
                model.dependencyDependents(for: taskID),
                model.deferredScopeOrigins(for: taskID),
                model.deferredScopeFollowups(for: taskID),
            ]
        }) { rows in
            content(prereqs: rows[0], dependents: rows[1], deferredFrom: rows[2], deferredTo: rows[3])
        }
        .id(taskID)
    }

    @ViewBuilder private func content(
        prereqs: [WorkDependencyRow],
        dependents: [WorkDependencyRow],
        deferredFrom: [WorkDependencyRow],
        deferredTo: [WorkDependencyRow]
    ) -> some View {
        if prereqs.isEmpty && dependents.isEmpty && deferredFrom.isEmpty && deferredTo.isEmpty {
            EmptyView()
        } else {
            VStack(alignment: .leading, spacing: 10) {
                Text("Dependencies")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                    .textCase(.uppercase)

                if !prereqs.isEmpty {
                    dependencyList(title: "Prerequisites", rows: prereqs)
                }
                if !dependents.isEmpty {
                    dependencyList(title: "Dependents", rows: dependents)
                }
                if !deferredFrom.isEmpty {
                    dependencyList(title: "Deferred from", rows: deferredFrom)
                }
                if !deferredTo.isEmpty {
                    dependencyList(title: "Deferred scope follow-ups", rows: deferredTo)
                }
            }
            .accessibilityIdentifier("work-dependencies-section")
        }
    }

    @ViewBuilder
    private func dependencyList(title: String, rows: [WorkDependencyRow]) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(title)
                .font(.caption)
                .foregroundStyle(.secondary)
            VStack(alignment: .leading, spacing: 2) {
                ForEach(rows) { row in
                    WorkDependencyRowView(row: row) {
                        if let onNavigate {
                            onNavigate(row)
                        } else {
                            model.selectWorkCard(row.id)
                        }
                    }
                }
            }
        }
    }
}

enum WorkCardWaitingMetadata {
    static func blockerTitleLine(_ blocker: DispatchWaitBlocker) -> String? {
        let title = blocker.title?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        guard !title.isEmpty else { return nil }
        if let state = blocker.stateLabel?.trimmingCharacters(in: .whitespacesAndNewlines), !state.isEmpty {
            return "\(title) (\(state))"
        }
        return title
    }

    static func chainLine(_ hops: [WaitBlockerRef]) -> String? {
        guard hops.count >= 2 else { return nil }
        return hops.map(hopLabel).joined(separator: " waits on ")
    }

    static func hopLabel(_ hop: WaitBlockerRef) -> String {
        let title = hop.title.trimmingCharacters(in: .whitespacesAndNewlines)
        if let pr = hop.prLabel?.trimmingCharacters(in: .whitespacesAndNewlines), !pr.isEmpty {
            return "\(pr) '\(title)'"
        }
        return "'\(title)'"
    }
}

private struct WorkDependencyRowView: View {
    let row: WorkDependencyRow
    let onSelect: () -> Void

    var body: some View {
        Button(action: onSelect) {
            HStack(spacing: 6) {
                Image(systemName: kindSymbol)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .frame(width: 14)
                Text(row.title)
                    .font(.body)
                    .foregroundStyle(linkColor)
                    .underline(isLinkable)
                    .lineLimit(1)
                    .truncationMode(.tail)
                Spacer(minLength: 6)
                Text(statusLabel)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .padding(.horizontal, 6)
                    .padding(.vertical, 2)
                    .background(
                        Capsule(style: .continuous)
                            .fill(Color(nsColor: .quaternaryLabelColor).opacity(0.18))
                    )
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(!isLinkable)
        .help(row.title)
    }

    private var isLinkable: Bool {
        row.kind != .unknown
    }

    private var linkColor: Color {
        isLinkable ? Color.accentColor : .primary
    }

    private var kindSymbol: String {
        switch row.kind {
        case .task:
            return "checkmark.circle"
        case .chore:
            return "wrench.and.screwdriver"
        case .project:
            return "folder"
        case .unknown:
            return "questionmark.circle"
        }
    }

    private var statusLabel: String {
        row.status.replacingOccurrences(of: "_", with: " ").capitalized
    }
}

/// Shared in-app PR navigation for card and review-guide links.
struct PRDiffLink: View {
    let urlString: String
    let font: Font
    var ambiguousRepoNames: Set<String>? = nil
    var title: String? = nil
    @Environment(\.openWindow) private var openWindow

    func open(using open: (String, String) -> Void) {
        open("pr-diff", PRDiffIdentity.canonicalURL(urlString))
    }

    var body: some View {
        PRURLLink(
            urlString: urlString, font: font, ambiguousRepoNames: ambiguousRepoNames,
            openDiff: { open { id, url in openWindow(id: id, value: url) } },
            title: title
        )
    }
}

struct PRURLLink: View {
    let urlString: String
    let font: Font
    /// Board-local disambiguation key from
    /// [[ChatViewModel.ambiguousVisibleRepoNames]]. When set, the label
    /// shortens to `repo#n` for repos not in the set and falls back to
    /// `org/repo#n` for repos that *are*. Pass `nil` to force the full
    /// `org/repo#n` form unconditionally — that's what the detail
    /// popover does, since the popover is the "tooltip-like" surface
    /// the design calls out as always-full.
    var ambiguousRepoNames: Set<String>? = nil
    var openDiff: (() -> Void)? = nil
    var title: String? = nil

    var body: some View {
        let label = title ?? pullRequestLinkLabel(
            for: urlString,
            ambiguousRepoNames: ambiguousRepoNames
        ) ?? urlString
        if let url = URL(string: urlString), url.scheme != nil {
            Group {
                if let openDiff {
                    Button(action: openDiff) { linkLabel(label) }
                        .contextMenu { Link("Open on GitHub", destination: url) }
                        .help("View diff — right-click to open on GitHub\n\(tooltip)")
                } else {
                    Link(destination: url) { linkLabel(label) }.help(tooltip)
                }
            }
            .buttonStyle(.plain)
            .pointerStyle(.link)
        } else {
            Text(label)
                .font(font)
                .foregroundStyle(.secondary)
                .lineLimit(1)
        }
    }

    private func linkLabel(_ label: String) -> some View {
        Text(label).font(font).foregroundStyle(Color.accentColor).underline()
            .lineLimit(1).truncationMode(.middle)
    }

    /// Tooltip surfaces the unambiguous `org/repo#n` form (or, if the
    /// URL isn't a recognisable GitHub PR, the raw URL) so a user who
    /// hovered to verify gets the disambiguating context the shortened
    /// label may have dropped.
    private var tooltip: String {
        if let full = pullRequestLinkLabel(for: urlString, ambiguousRepoNames: nil) {
            return "\(full)\n\(urlString)"
        }
        return urlString
    }
}

extension WorkAttentionItem {
    /// Attention kinds whose body is shown on the work card itself. These are
    /// the backend kind strings (`storage-values/src/attention_kinds.rs`),
    /// including the `conflict_`-prefixed lockfile kind.
    static let cardDisclosureKinds: Set<String> = [
        "execution_bookmark_recovery_retired",
        "conflict_remediation_stopped",
        "conflict_lockfile_regeneration_failed",
        "comment_revision_uncreated",
    ]

    /// Whether this open item belongs in the card's attention disclosure.
    var isCardDisclosure: Bool {
        Self.cardDisclosureKinds.contains(kind) && resolvedAt == nil
    }
}
