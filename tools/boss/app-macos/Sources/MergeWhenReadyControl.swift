import SwiftUI

/// The consent every merge request asks for, wherever the request starts:
/// this control's dialog, or the merge status popover's inline confirmation.
enum MergeWhenReadyConsent {
    static let confirmTitle = "Confirm Merge When Ready"
    static let message = "This will queue the PR for merging once all required checks pass. This action cannot be undone."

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
    /// A press swallowed by `.disabled` while a request is in flight never
    /// reaches the button action and so cannot be logged here.
    var workItemID: String? = nil
    var surface = "unknown"
    var onPresentConfirmation: () -> Void = {}
    var onConfirm: () -> Void

    @State private var showConfirmation = false
    @State private var dialogAnswered = false

    private func record(_ event: String, _ extra: [String: Any] = [:]) {
        MergeWhenReadyConsent.record(event, workItemID: workItemID, surface: surface, extra)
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
                record("confirmation_answer", ["dialog": "merge_when_ready", "answer": "confirm"])
                onConfirm()
            }
            Button("Cancel", role: .cancel) {
                dialogAnswered = true
                record("confirmation_answer", ["dialog": "merge_when_ready", "answer": "cancel"])
            }
        } message: {
            Text(MergeWhenReadyConsent.message)
        }
    }

    private var button: some View {
        Button {
            dialogAnswered = false
            record("button_clicked")
            if isRequesting {
                onConfirm()
            } else {
                showConfirmation = true
                onPresentConfirmation()
            }
        } label: {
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
    }
}
