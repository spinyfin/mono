import SwiftUI

// Notifications window (design: tools/boss/docs/designs/attentions.md — "App
// UI"). Renders the selected product's attention groups as grouped cards:
// a kind chip, association jump links, a source summary, member count, an
// `extracted` badge, and the kind-appropriate inline member controls
// (yes_no / multiple_choice / prompt / followup accept-reject). The card
// footer actions the whole group via `ActionAttentionGroup`; an actioned
// group leaves the open list and lingers in a "Recently resolved" section
// with a link to the produced revision / tasks.

/// Root content of the singleton `attentions` window.
struct AttentionsView: View {
    @EnvironmentObject private var model: ChatViewModel

    var body: some View {
        WindowScopedContent(model: model) {
            AttentionsViewContent()
        }
        .equatable()
    }
}

private struct AttentionsViewContent: View {
    @EnvironmentObject private var windowModel: WindowScopedModel
    private var model: ChatViewModel { windowModel.model }

    var body: some View {
        VStack(spacing: 0) {
            header
            Divider()
            content
        }
        .frame(minWidth: 380, minHeight: 320)
        .background(Color(nsColor: .windowBackgroundColor))
    }

    private var header: some View {
        HStack(spacing: 8) {
            Image(systemName: "bell.badge")
                .foregroundStyle(.secondary)
            Text("Notifications")
                .font(.headline)
            if let product = model.selectedProduct {
                Text(product.name)
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
            }
            Spacer(minLength: 0)
            if model.openAttentionGroupCount > 0 {
                Text("\(model.openAttentionGroupCount) open")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
            }
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 12)
    }

    @ViewBuilder
    private var content: some View {
        if model.selectedProduct == nil {
            emptyState(
                icon: "tray",
                title: "No product selected",
                message: "Pick a product in the main window to see its notifications."
            )
        } else if openGroups.isEmpty && resolvedGroups.isEmpty {
            emptyState(
                icon: "checkmark.circle",
                title: "All caught up",
                message: "No questions or followups are waiting on you."
            )
        } else {
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 12) {
                    ForEach(openGroups) { group in
                        AttentionGroupCard(group: group)
                    }
                    if !resolvedGroups.isEmpty {
                        Text("Recently resolved")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.secondary)
                            .padding(.top, 4)
                        ForEach(resolvedGroups) { group in
                            AttentionResolvedCard(group: group)
                        }
                    }
                }
                .padding(16)
            }
        }
    }

    private var openGroups: [AttentionGroup] {
        model.selectedProductOpenAttentionGroups
    }

    /// Groups that flipped to `actioned` this session — shown transiently so
    /// the produced-artifact link is reachable until the next full reload.
    private var resolvedGroups: [AttentionGroup] {
        model.selectedProductAttentionGroups.filter { $0.isActioned && !$0.producedArtifacts.isEmpty }
    }

    private func emptyState(icon: String, title: String, message: String) -> some View {
        VStack(spacing: 8) {
            Image(systemName: icon)
                .font(.system(size: 32))
                .foregroundStyle(.tertiary)
            Text(title)
                .font(.headline)
            Text(message)
                .font(.subheadline)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .padding(32)
    }
}

/// One open / partially-answered group, expandable to its member controls.
struct AttentionGroupCard: View {
    @EnvironmentObject private var windowModel: WindowScopedModel
    private var model: ChatViewModel { windowModel.model }
    let group: AttentionGroup
    @State private var isExpanded = true
    /// Lifecycle probes expose the production control bindings to hosted tests.
    var onExpansionBinding: ((Binding<Bool>) -> Void)? = nil
    var onPromptBinding: ((String, Binding<String>) -> Void)? = nil
    @State private var showingAssociationPopover = false
    /// Prompt drafts live on the card so collapsing and expanding keeps
    /// typed-but-unsent answers. The body is rebuilt; this dictionary is not.
    @State private var promptDrafts: [String: AttentionPromptDraft] = [:]

    private var members: [Attention] { model.attentionMembers(forGroup: group.id) }
    private var hasExtracted: Bool { members.contains { $0.confidenceSource == "extracted" } }
    /// Provenance badge for a member staged from `boss propose
    /// followup-task` (design: worker-proposal-api §"UI visibility and
    /// provenance"). The id shown is the first member's — a group's
    /// followup members share the same originating proposal in practice.
    private var sourceProposalID: String? { members.compactMap(\.sourceProposalID).first }
    /// Highest member score — the card-level priority signal (design:
    /// notification-dedup-scoring.md §8). `1` when no item has been folded.
    private var maxScore: Int64 { members.map(\.score).max() ?? 1 }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            cardHeader
            if isExpanded {
                Divider()
                AttentionGroupBody(model: model, group: group, promptDrafts: $promptDrafts, onPromptBinding: onPromptBinding)
            }
        }
        .onAppear { onExpansionBinding?($isExpanded) }
        .padding(14)
        .background(
            RoundedRectangle(cornerRadius: 10)
                .fill(Color(nsColor: .controlBackgroundColor))
        )
        .overlay(
            RoundedRectangle(cornerRadius: 10)
                .strokeBorder(Color(nsColor: .separatorColor), lineWidth: 1)
        )
    }

    private var cardHeader: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 8) {
                FullRowDisclosureHeader(isExpanded: $isExpanded) {
                    AttentionChip(text: group.kindLabel, system: group.kind == "question" ? "questionmark.circle" : "arrow.up.forward.app")
                    if hasExtracted {
                        AttentionChip(text: "Extracted", system: "sparkle.magnifyingglass", tint: .orange)
                    }
                    if maxScore > 1 {
                        AttentionChip(text: "×\(maxScore)", system: "flame.fill", tint: .red)
                            .help("\(maxScore) independent reports converged on this card's top item")
                    }
                    Spacer(minLength: 0)
                    Text("\(members.count) \(members.count == 1 ? "item" : "items")")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                .help(isExpanded ? "Collapse" : "Expand")
                if let sourceProposalID {
                    proposalBadge(sourceProposalID)
                }
            }
            associationLinks
            if let summary = sourceSummary {
                Text(summary)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(2)
            }
        }
    }

    /// Proposal provenance badge: badge → proposal → execution → originating
    /// task (design: worker-proposal-api §"UI visibility and provenance").
    /// The full proposal ledger is CLI-inspectable via `bossctl work
    /// proposals list --execution-id …`, not surfaced in-app (deliberately —
    /// "an app-side proposal-history inspector is a future nicety, not
    /// v1"); tapping the badge jumps straight to the one hop the app can
    /// resolve on its own: the originating task, via the same association
    /// popover `associationLinks` uses (a followup group's
    /// `associationTaskID` already points at it).
    private func proposalBadge(_ proposalID: String) -> some View {
        Button {
            if group.associationTaskID != nil {
                showingAssociationPopover = true
            } else {
                model.revealAttentionAssociation(group)
            }
        } label: {
            AttentionChip(text: "Proposal", system: "shippingbox", tint: .purple)
        }
        .buttonStyle(.plain)
        .help("Staged from \(proposalID) — tap to jump to the originating task")
        .popover(isPresented: $showingAssociationPopover) {
            if let task = model.attentionAssociationTask(group) {
                WorkCardPopoverView(model: model, task: task)
            }
        }
    }

    @ViewBuilder
    private var associationLinks: some View {
        VStack(alignment: .leading, spacing: 3) {
            HStack(spacing: 10) {
                Button {
                    if group.associationTaskID != nil {
                        showingAssociationPopover = true
                    } else {
                        model.revealAttentionAssociation(group)
                    }
                } label: {
                    Label(
                        model.attentionAssociationLabel(group),
                        systemImage: group.associationTaskID != nil ? "square.stack.3d.up" : "folder"
                    )
                    .font(.caption)
                }
                .buttonStyle(.link)
                .popover(isPresented: $showingAssociationPopover) {
                    if let task = model.attentionAssociationTask(group) {
                        WorkCardPopoverView(model: model, task: task)
                    }
                }

                if group.kind == "question", group.associationProjectID != nil {
                    Button {
                        model.openAttentionDesignDoc(group)
                    } label: {
                        Label("Design doc", systemImage: "doc.richtext")
                            .font(.caption)
                    }
                    .buttonStyle(.link)
                }
            }
            if let taskName = model.attentionAssociationTask(group)?.name {
                Text(taskName)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(2)
            }
        }
    }

    private var sourceSummary: String? {
        switch group.sourceKind {
        case "design_doc":
            return group.sourceDocPath.map { "From design doc \($0)" }
        case "task_transcript":
            return "From a task transcript"
        case "manual":
            return "Raised manually"
        default:
            return nil
        }
    }

}

/// Owns prompt drafts when the parent does not. Navigator and isolated
/// captures use this so the body is a plain `@Binding` (an optional
/// Binding stored on the view itself is not Equatable and can loop
/// layout). `AttentionGroupCard` passes its own store so collapse can
/// drop the body without losing typed text.
struct OwnedAttentionGroupBody: View {
    let model: ChatViewModel
    let group: AttentionGroup
    @State private var promptDrafts: [String: AttentionPromptDraft] = [:]

    var body: some View {
        AttentionGroupBody(
            model: model, group: group,
            promptDrafts: $promptDrafts
        )
    }
}

/// Member rows, prompt drafts and the group-action footer. Notifications,
/// the design-doc panel and Navigator Attention all use this so answering
/// here is the same `AnswerAttention` / `ActionAttentionGroup` path.
struct AttentionGroupBody: View {
    let model: ChatViewModel
    let group: AttentionGroup
    /// Parent-owned drafts, keyed by attention id. Seeded from the
    /// persisted answer; flushed to the engine on submit.
    @Binding var promptDrafts: [String: AttentionPromptDraft]
    var onPromptBinding: ((String, Binding<String>) -> Void)? = nil

    private var members: [Attention] { model.attentionMembers(forGroup: group.id) }
    private var answeredCount: Int { members.filter(\.isAnswered).count }

    var body: some View {
        WorkPresentationContent(model: model, read: {
            AttentionGroupValue(members: members, error: model.attentionAnswerError(forGroup: group.id))
        }) { _ in content }
        .id(group.id)
    }

    private var content: some View {
        VStack(alignment: .leading, spacing: 12) {
            ForEach(members) { member in
                AttentionMemberRow(
                    model: model, group: group,
                    member: member,
                    promptDraft: promptBinding(for: member)
                )
                .onAppear { onPromptBinding?(member.id, promptBinding(for: member)) }
            }
            if let error = model.attentionAnswerError(forGroup: group.id) {
                Text(error)
                    .font(.caption)
                    .foregroundStyle(.red)
                    .fixedSize(horizontal: false, vertical: true)
                    .accessibilityIdentifier("attention-group-error")
            }
            footer
        }
        .id("\(group.id)-\(group.generation)")
    }

    @ViewBuilder
    private var footer: some View {
        if group.kind != "followup" {
            HStack(spacing: 10) {
                Spacer(minLength: 0)
                Button {
                    submit()
                } label: {
                    Text("Submit answers")
                }
                .buttonStyle(.borderedProminent)
                .disabled(!canSubmit)
                .help(canSubmit
                      ? "Action this group — unanswered items are skipped"
                      : "Answer or accept at least one item first")
                .accessibilityIdentifier("attention-group-submit")
            }
        }
    }

    /// Enable the footer once at least one member is answered, or a `prompt`
    /// member has unsaved text (which `submit()` flushes before actioning).
    private var canSubmit: Bool {
        answeredCount > 0 || hasPendingPromptDraft
    }

    private var hasPendingPromptDraft: Bool {
        members.contains { member in
            member.questionType == "prompt"
                && AttentionPromptDraft.flushable(promptDrafts[member.id], member: member) != nil
        }
    }

    private func promptBinding(for member: Attention) -> Binding<String> {
        Binding(
            get: { AttentionPromptDraft.visibleText(promptDrafts[member.id], member: member) },
            set: {
                promptDrafts[member.id] = AttentionPromptDraft(
                    text: $0, base: member.answer, baseState: member.answerState
                )
            }
        )
    }

    /// Flush any edited prompt drafts, then action the group. Sends share one
    /// ordered socket, so the answers are processed before the action.
    private func submit() {
        Self.submit(model: model, group: group, members: members,
                    drafts: promptDrafts)
    }

    /// A draft is only sent while the recorded answer is still the one the
    /// user started editing from; one recorded elsewhere meanwhile is kept,
    /// not resubmitted over it.
    static func submit(
        model: ChatViewModel,
        group: AttentionGroup,
        members: [Attention],
        drafts: [String: AttentionPromptDraft]
    ) {
        for member in members where member.questionType == "prompt" {
            if let draft = AttentionPromptDraft.flushable(drafts[member.id], member: member) {
                model.answerAttention(member.id, answer: draft)
            }
        }
        model.actionAttentionGroup(group.id)
    }
}

/// A locally edited `prompt` answer plus the recorded answer and resolution
/// state it was edited from. If another client answers or skips the member,
/// the draft is stale: the field shows the recorded value and Submit does
/// not send the draft; typing again starts a fresh draft.
struct AttentionPromptDraft: Equatable {
    var text: String
    var base: String?
    var baseState: String

    static func isCurrent(_ draft: AttentionPromptDraft, member: Attention) -> Bool {
        draft.base == member.answer && draft.baseState == member.answerState
    }

    static func visibleText(_ draft: AttentionPromptDraft?, member: Attention) -> String {
        guard let draft, isCurrent(draft, member: member) else { return member.answer ?? "" }
        return draft.text
    }

    /// The trimmed text to send, or `nil` when empty, unchanged or stale.
    static func flushable(_ draft: AttentionPromptDraft?, member: Attention) -> String? {
        guard let draft, isCurrent(draft, member: member) else { return nil }
        let trimmed = draft.text.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty || trimmed == (member.answer ?? "") ? nil : trimmed
    }
}

/// One member row: the kind-appropriate inline control plus a skip affordance.
struct AttentionMemberRow: View {
    let model: ChatViewModel
    let group: AttentionGroup
    let member: Attention
    @Binding var promptDraft: String
    @State private var showingMergeProvenance = false

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(alignment: .top, spacing: 6) {
                if group.kind != "followup" {
                    stateGlyph
                        .padding(.top, member.sourceAnchor != nil ? 14 : 0)
                }
                VStack(alignment: .leading, spacing: 2) {
                    if let anchor = member.sourceAnchor {
                        Text("§ \(anchor)")
                            .font(.caption2.monospaced())
                            .foregroundStyle(.tertiary)
                    }
                    HStack(spacing: 6) {
                        Text(title)
                            .font(.subheadline.weight(.medium))
                            .fixedSize(horizontal: false, vertical: true)
                        if member.score > 1 {
                            scoreBadge
                        }
                    }
                }
            }
            control
            // yes_no / multiple_choice need a discrete skip; prompt has its
            // own Skip button and followup has a Reject segment.
            if group.kind != "followup" && member.questionType != "prompt" {
                skipRow
            }
        }
        .opacity(member.isResolved && !member.isAnswered ? 0.55 : 1)
    }

    private var title: String {
        if group.kind == "followup" {
            return member.proposedName ?? "Proposed work"
        }
        return member.promptText ?? "Question"
    }

    /// Priority badge for an item that folded near-duplicate reports (design:
    /// notification-dedup-scoring.md §8). Tapping fetches and shows the
    /// `attention_merges` provenance — how many reports folded in, and
    /// whether any of them edited this item's content.
    private var scoreBadge: some View {
        Button {
            model.loadAttentionMergesIfNeeded(forAttention: member.id)
            showingMergeProvenance = true
        } label: {
            AttentionChip(text: "×\(member.score)", system: "flame.fill", tint: .red)
        }
        .buttonStyle(.plain)
        .help("Reported \(member.score) times — tap for merge provenance")
        .popover(isPresented: $showingMergeProvenance) {
            MergeProvenancePopoverView(attentionID: member.id)
        }
    }

    @ViewBuilder
    private var stateGlyph: some View {
        switch member.answerState {
        case "answered":
            Image(systemName: "checkmark.circle.fill").foregroundStyle(.green)
        case "skipped":
            Image(systemName: "minus.circle").foregroundStyle(.secondary)
        case "dismissed":
            Image(systemName: "xmark.circle").foregroundStyle(.secondary)
        default:
            Image(systemName: "circle").foregroundStyle(.tertiary)
        }
    }

    @ViewBuilder
    private var control: some View {
        if group.kind == "followup" {
            followupControl
        } else {
            switch member.questionType {
            case "yes_no":
                yesNoControl
            case "multiple_choice":
                multipleChoiceControl
            default:
                promptControl
            }
        }
    }

    // MARK: question controls

    private var yesNoControl: some View {
        Picker("", selection: yesNoBinding) {
            Text("—").tag("")
            Text(member.optionLabels?.yes ?? "Yes").tag("yes")
            Text(member.optionLabels?.no ?? "No").tag("no")
        }
        .labelsHidden()
        .pickerStyle(.segmented)
        .frame(maxWidth: 220, alignment: .leading)
    }

    private var yesNoBinding: Binding<String> {
        Binding(
            get: { member.answer ?? "" },
            set: { value in
                guard value == "yes" || value == "no" else { return }
                model.answerAttention(member.id, answer: value)
            }
        )
    }

    private var multipleChoiceControl: some View {
        VStack(alignment: .leading, spacing: 4) {
            ForEach(member.choices, id: \.self) { choice in
                Button {
                    model.answerAttention(member.id, answer: choice)
                } label: {
                    HStack(spacing: 6) {
                        Image(systemName: member.answer == choice ? "largecircle.fill.circle" : "circle")
                            .foregroundStyle(member.answer == choice ? Color.accentColor : .secondary)
                        Text(choice)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                    .font(.callout)
                }
                .buttonStyle(.plain)
            }
            if member.choices.isEmpty {
                Text("No choices provided.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
    }

    private var promptControl: some View {
        VStack(alignment: .leading, spacing: 4) {
            TextField("Type your answer…", text: $promptDraft, axis: .vertical)
                .textFieldStyle(.roundedBorder)
                .lineLimit(2...6)
            HStack(spacing: 8) {
                Button("Save") {
                    let trimmed = promptDraft.trimmingCharacters(in: .whitespacesAndNewlines)
                    guard !trimmed.isEmpty else { return }
                    model.answerAttention(member.id, answer: trimmed)
                }
                .controlSize(.small)
                .disabled(promptDraft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                Button("Skip") {
                    model.skipAttention(member.id)
                }
                .controlSize(.small)
                .buttonStyle(.plain)
                .foregroundStyle(.secondary)
            }
        }
    }

    // MARK: followup control

    private var followupControl: some View {
        VStack(alignment: .leading, spacing: 6) {
            if let description = member.proposedDescription, !description.isEmpty {
                Text(description)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            HStack(spacing: 8) {
                if let effort = member.proposedEffort {
                    AttentionChip(text: effort.capitalized, system: "gauge.medium", tint: .secondary)
                }
                if let kind = member.proposedWorkKind {
                    AttentionChip(text: kind.capitalized, system: "square.dashed", tint: .secondary)
                }
            }
            Picker("", selection: followupBinding) {
                Text("Accept").tag("accept")
                Text("Reject").tag("reject")
            }
            .labelsHidden()
            .pickerStyle(.segmented)
            .frame(maxWidth: 160, alignment: .leading)
        }
    }

    private var followupBinding: Binding<String> {
        Binding(
            get: {
                switch member.answerState {
                case "answered": return "accept"
                case "skipped", "dismissed": return "reject"
                default: return ""
                }
            },
            set: { value in
                switch value {
                case "accept":
                    model.acceptFollowup(member.id)
                case "reject":
                    model.skipAttention(member.id)
                default: break
                }
            }
        )
    }

    private var skipRow: some View {
        Button("Skip") {
            model.skipAttention(member.id)
        }
        .controlSize(.small)
        .buttonStyle(.plain)
        .font(.caption)
        .foregroundStyle(.secondary)
    }
}

/// A group that has been actioned this session — shows the produced artifact
/// with a jump link, no controls.
struct AttentionResolvedCard: View {
    @EnvironmentObject private var windowModel: WindowScopedModel
    private var model: ChatViewModel { windowModel.model }
    let group: AttentionGroup

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 8) {
                Image(systemName: "checkmark.seal.fill")
                    .foregroundStyle(.green)
                Text(producedTitle)
                    .font(.subheadline.weight(.medium))
                Spacer(minLength: 0)
            }
            ForEach(group.producedArtifacts, id: \.taskID) { ref in
                Button {
                    model.revealProducedArtifact(ref)
                } label: {
                    Label(producedLabel(ref), systemImage: "arrow.right.circle")
                        .font(.caption)
                }
                .buttonStyle(.link)
            }
        }
        .padding(12)
        .background(
            RoundedRectangle(cornerRadius: 10)
                .fill(Color(nsColor: .controlBackgroundColor).opacity(0.6))
        )
    }

    private var producedTitle: String {
        switch group.producedArtifactKind {
        case "revision": return "Created a doc revision"
        case "design_task": return "Created a design task"
        case "tasks": return "Created tasks"
        default: return "Actioned"
        }
    }

    private func producedLabel(_ ref: ProducedArtifactRef) -> String {
        let prefix = ref.kind == "chore" ? "Chore" : "Task"
        if let shortID = ref.shortID {
            return "\(prefix) \(ref.kind == "chore" ? "C" : "T")\(shortID)"
        }
        return prefix
    }
}

/// Small capsule chip used for kind / extracted / effort labels.
struct AttentionChip: View {
    let text: String
    var system: String?
    var tint: Color = .accentColor

    var body: some View {
        HStack(spacing: 4) {
            if let system {
                Image(systemName: system)
            }
            Text(text)
        }
        .font(.caption2.weight(.semibold))
        .padding(.horizontal, 7)
        .padding(.vertical, 3)
        .background(Capsule().fill(tint.opacity(0.15)))
        .foregroundStyle(tint == .secondary ? Color.secondary : tint)
    }
}

/// Popover content for the score badge's merge-provenance affordance: how
/// many near-duplicate reports folded into this item, and whether any fold
/// edited its content (design: notification-dedup-scoring.md §5, §8). Reads
/// `attention_merges` rows fetched on demand — empty until the dedup
/// creation/sweep paths exist to write them.
struct MergeProvenancePopoverView: View {
    @EnvironmentObject private var windowModel: WindowScopedModel
    private var model: ChatViewModel { windowModel.model }
    let attentionID: String

    private var merges: [AttentionMerge]? { model.attentionMerges(forAttention: attentionID) }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text("Merge provenance")
                .font(.headline)
            content
        }
        .padding(14)
        .frame(width: 280)
    }

    @ViewBuilder
    private var content: some View {
        if let merges {
            if merges.isEmpty {
                Text("No fold history recorded yet.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            } else {
                Text("Folded \(merges.count) duplicate \(merges.count == 1 ? "report" : "reports")")
                    .font(.subheadline.weight(.medium))
                if merges.contains(where: \.editedCanonical) {
                    Label("Edited by merge", systemImage: "pencil")
                        .font(.caption)
                        .foregroundStyle(.orange)
                }
                ScrollView {
                    VStack(alignment: .leading, spacing: 6) {
                        ForEach(merges) { merge in
                            VStack(alignment: .leading, spacing: 2) {
                                Text(merge.candidateSummary)
                                    .font(.caption)
                                    .lineLimit(3)
                                if let rationale = merge.decisionRationale, !rationale.isEmpty {
                                    Text(rationale)
                                        .font(.caption2)
                                        .foregroundStyle(.secondary)
                                        .lineLimit(2)
                                }
                            }
                            if merge.id != merges.last?.id {
                                Divider()
                            }
                        }
                    }
                }
                .frame(maxHeight: 160)
            }
        } else {
            ProgressView()
                .controlSize(.small)
        }
    }
}
