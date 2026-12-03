import SwiftUI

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
    var onConfirm: () -> Void

    @State private var showConfirmation = false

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
        .disabled(isRequesting)
        .help(isRequesting ? "Requesting merge…" : "Merge When Ready: enqueue this PR for merging once all required checks pass")
        // Always-attached: confirmationDialog needs false→true while
        // installed; mount-with-true is a known intermittent failure.
        .confirmationDialog(
            "Merge When Ready",
            isPresented: $showConfirmation,
            titleVisibility: .visible
        ) {
            Button("Confirm Merge When Ready") {
                onConfirm()
            }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("This will queue the PR for merging once all required checks pass. This action cannot be undone.")
        }
    }

    private var button: some View {
        Button {
            showConfirmation = true
        } label: {
            if style == .compact {
                ZStack {
                    Image(systemName: "arrow.triangle.merge")
                        .font(.caption)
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
