import BossClientProtocol
import SwiftUI

/// The design plan disclosures shown before Merge When Ready. Scope decisions
/// stay inline in the sheet's scrolling list so long paragraphs are never
/// truncated by a system alert.
struct DesignPlanSignoffView: View {
    let signoff: WorkDesignPlanSignoff

    private var iconName: String {
        switch signoff.state {
        case .pendingMerge: "doc.text.magnifyingglass"
        case .mergeRequested: "checkmark.seal.fill"
        case .staleHead: "exclamationmark.triangle.fill"
        case .approved: "checkmark.circle.fill"
        }
    }

    private var tint: Color {
        switch signoff.state {
        case .pendingMerge: .accentColor
        case .mergeRequested: .blue
        case .staleHead: .orange
        case .approved: .green
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                Image(systemName: iconName)
                    .foregroundStyle(tint)
                Text(signoff.headline)
                    .font(.subheadline.weight(.semibold))
                    .fixedSize(horizontal: false, vertical: true)
                if !signoff.reviewedShortSHA.isEmpty {
                    Text("commit \(signoff.reviewedShortSHA)")
                        .font(.system(.caption2, design: .monospaced))
                        .foregroundStyle(.secondary)
                        .padding(.horizontal, 6)
                        .padding(.vertical, 1)
                        .background(Capsule().fill(Color.secondary.opacity(0.14)))
                }
                Spacer(minLength: 0)
            }

            HStack(alignment: .firstTextBaseline, spacing: 6) {
                Text("Plan size:")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                Text(signoff.sizeSummary)
                    .font(.caption)
                    .textSelection(.enabled)
                    .fixedSize(horizontal: false, vertical: true)
            }
            if let sizeNote = signoff.sizeNote {
                Text(sizeNote)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .textSelection(.enabled)
                    .fixedSize(horizontal: false, vertical: true)
            }

            if !signoff.scopeDecisions.isEmpty {
                Text("Scope decisions (verbatim from Scope vs. the ask):")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                    .padding(.top, 2)
                VStack(alignment: .leading, spacing: 8) {
                    ForEach(Array(signoff.scopeDecisions.enumerated()), id: \.offset) { index, decision in
                        HStack(alignment: .firstTextBaseline, spacing: 6) {
                            Text("\(index + 1).")
                                .font(.caption.monospacedDigit())
                                .foregroundStyle(.secondary)
                            Text(decision)
                                .font(.caption)
                                .textSelection(.enabled)
                                .fixedSize(horizontal: false, vertical: true)
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                    }
                }
                .padding(10)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(
                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                        .fill(Color.secondary.opacity(0.08))
                )
            }

            Text(signoff.approvalStatement)
                .font(.caption)
                .foregroundStyle(signoff.state == .staleHead ? Color.orange : Color.secondary)
                .textSelection(.enabled)
                .fixedSize(horizontal: false, vertical: true)
        }
        .padding(.vertical, 4)
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("design-plan-signoff-card")
    }
}
