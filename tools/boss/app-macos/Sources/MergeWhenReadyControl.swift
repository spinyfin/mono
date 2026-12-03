import SwiftUI

/// Shared "Merge When Ready" button + inline confirmation, used by both the
/// kanban card badge strip and the review-guide viewer header. This view
/// owns only the button/confirmation presentation, never eligibility: the caller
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
    var onConfirm: () -> Void

    @State var showConfirmation = false
    @State private var dialogAnswered = false

    private func record(_ event: String, _ extra: [String: Any] = [:]) {
        var body: [String: Any] = ["work_item_id": workItemID ?? "", "surface": surface]
        body.merge(extra) { _, new in new }
        MergeRequestDiagnostics.record(event, body: body)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            if showConfirmation {
                Text("Queue this PR to merge when required checks pass?")
                    .font(.caption)
                    .fixedSize(horizontal: false, vertical: true)
                HStack {
                    Button("Confirm Merge") {
                        showConfirmation = false
                        onConfirm()
                    }
                    Button("Cancel", role: .cancel) { showConfirmation = false }
                }
                .buttonStyle(.bordered)
            } else {
                styledButton
            }
        }
        .help("Merge When Ready: enqueue this PR for merging once all required checks pass")
    }

    private var styledButton: some View {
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
    }

    private var button: some View {
        Button {
            dialogAnswered = false
            record("button_clicked")
            if isRequesting { onConfirm() } else { showConfirmation = true }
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
