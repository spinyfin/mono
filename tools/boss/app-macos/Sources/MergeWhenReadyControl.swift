import SwiftUI

/// The consent every merge request asks for, wherever the request starts:
/// this control's dialog, or the merge status popover's inline confirmation.
enum MergeWhenReadyConsent {
    static let confirmTitle = "Confirm Merge When Ready"
    static let message = "This will queue the PR for merging once all required checks pass. This action cannot be undone."

    /// Confirmation copy for a merge request. When a design plan is awaiting
    /// merge approval, states what Merge approves, the plan size, every
    /// verbatim scope decision, and every human task so surfaces without an inline disclosure card
    /// (such as the board card footer) still show what the owner is approving.
    static func message(for designPlanSignoff: WorkDesignPlanSignoff?) -> String {
        guard let signoff = designPlanSignoff, signoff.state == .pendingMerge else {
            return message
        }
        var sections = [
            signoff.approvalStatement,
            "Plan size: \(signoff.sizeSummary)",
        ]
        if let sizeNote = signoff.sizeNote?.trimmingCharacters(in: .whitespacesAndNewlines),
           !sizeNote.isEmpty {
            sections.append(sizeNote)
        }
        if !signoff.scopeDecisions.isEmpty {
            let items = signoff.scopeDecisions.enumerated().map { "\($0.offset + 1). \($0.element)" }
            sections.append("Scope decisions:\n" + items.joined(separator: "\n"))
        }
        if !signoff.humanSteps.isEmpty {
            sections.append("Owner actions (human tasks — no worker will be started):")
            sections.append(contentsOf: signoff.humanSteps.map(describe))
        }
        sections.append(message)
        return sections.joined(separator: "\n\n")
    }

    private static func describe(_ step: WorkDesignPlanSignoff.HumanStep) -> String {
        var lines = ["• \(step.title)", step.action]
        let details = [
            ("Why required", step.whyRequired),
            ("Why human", step.whyHuman),
            ("Done when", step.doneWhen),
        ]
        lines += details.filter { !$0.1.isEmpty }.map { "\($0.0): \($0.1)" }
        return lines.joined(separator: "\n")
    }

    /// One line in the merge-request diagnostics log.
    static func record(_ event: String, workItemID: String?, surface: String, _ extra: [String: Any] = [:]) {
        var body: [String: Any] = ["work_item_id": workItemID ?? "", "surface": surface]
        body.merge(extra) { _, new in new }
        MergeRequestDiagnostics.record(event, body: body)
    }
}

/// Shared "Merge When Ready" button + confirmation dialog, used by both the
/// kanban card badge strip and the review-guide viewer header. This view
/// owns only the button/dialog presentation, never eligibility: the caller
/// decides whether to mount it at all (the card gates on its precomputed
/// `WorkCardSnapshot.showsMergeWhenReady`; the review-guide viewer
/// recomputes live from `WorkTask.isMergeWhenReadyEligible` on every
/// render, since a long-lived viewer must reflect the PR's current state,
/// not a snapshot captured when it opened — both call sites share that one
/// computed property so they cannot drift). `onConfirm` is the only action —
/// callers wire it to `ChatViewModel.mergeWhenReady(for:)`, the single
/// source of truth for the actual merge request and its eligibility/error
/// handling.
struct MergeWhenReadyControl: View {
    enum Style {
        case compact
        case regular
    }

    var isRequesting = false
    var style: Style = .compact
    /// Work item and surface named in the merge-request diagnostics log.
    /// A press swallowed by an enclosing `.disabled` never reaches the button
    /// action; `WorkItemMergeAction` records it as a blocked press instead.
    var workItemID: String? = nil
    var surface = "unknown"
    var designPlanSignoff: WorkDesignPlanSignoff? = nil
    var onPresentConfirmation: () -> Void = {}
    var onConfirmWithSignoff: ((WorkDesignPlanSignoff?) -> Void)? = nil
    var onConfirm: () -> Void = {}

    @State private var showConfirmation = false
    @State private var dialogAnswered = false
    @State private var clickID = ""
    @State private var capturedDesignPlanSignoff: WorkDesignPlanSignoff? = nil

    private func record(_ event: String, _ extra: [String: Any] = [:]) {
        var fields = extra
        fields["click_id"] = clickID
        MergeWhenReadyConsent.record(event, workItemID: workItemID, surface: surface, fields)
    }

    var body: some View {
        Group {
            switch style {
            case .compact:
                button
                    .buttonStyle(.plain)
            case .regular:
                button
                    .buttonStyle(.borderedProminent)
                    .controlSize(.regular)
            }
        }
        .onChange(of: showConfirmation) { _, presented in
            if presented {
                record("confirmation_shown", ["dialog": "merge_when_ready"])
            } else if !dialogAnswered {
                record("confirmation_dismissed", ["dialog": "merge_when_ready"])
            }
        }
        .help(isRequesting ? "Requesting merge…" : "Merge When Ready: enqueue this PR for merging once all required checks pass")
        // Always-attached: confirmationDialog needs false→true while
        // installed; mount-with-true is a known intermittent failure.
        .confirmationDialog(
            "Merge When Ready",
            isPresented: $showConfirmation,
            titleVisibility: .visible
        ) {
            Button(MergeWhenReadyConsent.confirmTitle) {
                dialogAnswered = true
                let captured = capturedDesignPlanSignoff
                record("confirmation_answer", ["dialog": "merge_when_ready", "answer": "confirm"])
                if let onConfirmWithSignoff {
                    onConfirmWithSignoff(captured)
                } else {
                    onConfirm()
                }
            }
            Button("Cancel", role: .cancel) {
                dialogAnswered = true
                record("confirmation_answer", ["dialog": "merge_when_ready", "answer": "cancel"])
            }
        } message: {
            Text(MergeWhenReadyConsent.message(for: capturedDesignPlanSignoff))
        }
    }

    private func activate(input: String? = nil) {
        clickID = UUID().uuidString
        dialogAnswered = false
        record("button_clicked", input.map { ["input": $0] } ?? [:])
        if isRequesting {
            if let onConfirmWithSignoff {
                onConfirmWithSignoff(designPlanSignoff)
            } else {
                onConfirm()
            }
        } else {
            capturedDesignPlanSignoff = designPlanSignoff
            showConfirmation = true
            onPresentConfirmation()
        }
    }

    private var accessibilityTitle: String {
        if style == .compact {
            return isRequesting ? "Requesting merge" : "Merge when ready"
        }
        return isRequesting ? "Requesting merge…" : "Merge When Ready"
    }

    private var button: some View {
        Button { activate() } label: {
            if style == .compact {
                ZStack {
                    FooterActionSymbol(systemName: "arrow.triangle.merge")
                        .foregroundStyle(Color.secondary)
                        .opacity(isRequesting ? 0 : 1)
                    if isRequesting {
                        ProgressView().controlSize(.mini)
                    }
                }
                .frame(width: 16, height: 16)
                .accessibilityLabel(isRequesting ? "Requesting merge" : "Merge when ready")
            } else if isRequesting {
                HStack(spacing: 4) {
                    ProgressView().controlSize(.small)
                    Text("Requesting merge…")
                        .font(.body)
                }
            } else {
                Label("Merge When Ready", systemImage: "arrow.triangle.merge")
            }
        }
        // The spinner is presentation within an actionable button; exposing
        // its busy-indicator role would hide the repeated-press action from AX.
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(accessibilityTitle)
        .accessibilityAddTraits(.isButton)
        .accessibilityAction { activate(input: "accessibility") }
    }
}
