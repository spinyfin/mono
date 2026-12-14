import SwiftUI

/// Review-card guide control: generate, open, progress, stale and retry.
struct ReviewGuideCardBadge: View {
    let presentation: ReviewGuideCardPresentation
    var onOpen: () -> Void
    var onRetry: () -> Void

    var body: some View {
        HStack(spacing: 4) {
            if presentation.showsDocumentButton {
                Button(action: onOpen) {
                    FooterActionSymbol(systemName: "doc.text.magnifyingglass")
                        .foregroundStyle(presentation.kind == .refreshFailed ? Color.orange : Color.secondary)
                        .accessibilityLabel(presentation.accessibilityLabel)
                }
                .buttonStyle(.plain)
                .help(presentation.tooltip)
            } else if presentation.kind == .failed {
                FooterActionSymbol(systemName: "exclamationmark.triangle")
                    .foregroundStyle(.orange)
                    .accessibilityLabel(presentation.accessibilityLabel)
                    .help(presentation.tooltip)
            }
            if presentation.staleSource && !presentation.showsProgress {
                Text("Stale").font(.caption2).foregroundStyle(.orange)
            }
            if presentation.showsProgress {
                ProgressView()
                    .controlSize(.mini)
                    .accessibilityLabel(presentation.accessibilityLabel)
                    .help(presentation.tooltip)
            }
            if presentation.showsGenerate {
                Button(presentation.generationTitle, action: onRetry)
                    .buttonStyle(.plain)
                    .font(.caption2)
                    .help(presentation.tooltip)
                    .accessibilityLabel(presentation.readableVersionId == nil ? "Generate review guide" : "Regenerate stale review guide")
            }
            if presentation.showsRetry {
                Button("Retry", action: onRetry)
                    .buttonStyle(.plain)
                    .font(.caption2)
                    .foregroundStyle(.orange)
                    .help(presentation.tooltip)
            }
        }
    }
}
