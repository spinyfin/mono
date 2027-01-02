import SwiftUI

/// Presents engine-authored plan size, verbatim `## Scope vs. the ask`
/// decisions, and what Merge approves directly inside the design review
/// surfaces, alongside built-in design document access and the normal revision
/// composer path.
struct DesignPlanSignoffView: View {
    let signoff: WorkDesignPlanSignoff
    var compact: Bool = false
    var actionsDisabled: Bool = false
    var onReadInlineDesignDoc: (() -> Void)? = nil
    var onOpenDesignDoc: (() -> Void)? = nil
    var onRequestRevision: (() -> Void)? = nil

    private var iconName: String {
        switch signoff.state {
        case .pendingMerge: return "doc.text.magnifyingglass"
        case .mergeRequested: return "checkmark.seal.fill"
        case .staleHead: return "exclamationmark.triangle.fill"
        case .approved: return "checkmark.circle.fill"
        }
    }

    private var tintColor: Color {
        switch signoff.state {
        case .pendingMerge: return .accentColor
        case .mergeRequested: return .blue
        case .staleHead: return .orange
        case .approved: return .green
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: compact ? 6 : 8) {
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                Image(systemName: iconName)
                    .foregroundStyle(tintColor)
                Text(signoff.headline)
                    .font(compact ? .caption.weight(.semibold) : .subheadline.weight(.semibold))
                    .foregroundStyle(.primary)
                if !signoff.reviewedShortSha.isEmpty {
                    Text("commit \(signoff.reviewedShortSha)")
                        .font(.system(.caption2, design: .monospaced))
                        .foregroundStyle(.secondary)
                        .padding(.horizontal, 6)
                        .padding(.vertical, 1)
                        .background(Capsule().fill(Color.secondary.opacity(0.14)))
                }
                Spacer(minLength: 4)
                if !compact {
                    actionButtons
                }
            }

            VStack(alignment: .leading, spacing: 2) {
                HStack(alignment: .firstTextBaseline, spacing: 6) {
                    Text("Plan size:")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(.secondary)
                    Text(signoff.sizeSummary)
                        .font(.caption)
                        .foregroundStyle(.primary)
                        .textSelection(.enabled)
                }
                if let sizeNote = signoff.sizeNote?.trimmingCharacters(in: .whitespacesAndNewlines),
                   !sizeNote.isEmpty {
                    Text(sizeNote)
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .textSelection(.enabled)
                }
            }

            if !signoff.scopeDecisions.isEmpty {
                VStack(alignment: .leading, spacing: 4) {
                    Text("Scope decisions (verbatim from Scope vs. the ask):")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(.secondary)
                    DisclosureContentScrollView(maxHeight: compact ? 140 : 180) {
                        VStack(alignment: .leading, spacing: 4) {
                            ForEach(Array(signoff.scopeDecisions.enumerated()), id: \.offset) { index, decision in
                                HStack(alignment: .firstTextBaseline, spacing: 6) {
                                    Text("\(index + 1).")
                                        .font(.caption.monospacedDigit())
                                        .foregroundStyle(.secondary)
                                    Text(decision)
                                        .font(.caption)
                                        .foregroundStyle(.primary)
                                        .textSelection(.enabled)
                                        .fixedSize(horizontal: false, vertical: true)
                                }
                                .frame(maxWidth: .infinity, alignment: .leading)
                            }
                        }
                        .padding(8)
                        .background(
                            RoundedRectangle(cornerRadius: 6, style: .continuous)
                                .fill(Color(nsColor: .textBackgroundColor).opacity(0.7))
                        )
                    }
                }
            }

            if !signoff.humanSteps.isEmpty {
                VStack(alignment: .leading, spacing: 4) {
                    Text("Owner actions (human tasks — no worker will be started):")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(.secondary)
                    DisclosureContentScrollView(maxHeight: compact ? 140 : 180) {
                        VStack(alignment: .leading, spacing: 6) {
                            ForEach(Array(signoff.humanSteps.enumerated()), id: \.offset) { _, step in
                                VStack(alignment: .leading, spacing: 2) {
                                    HStack(alignment: .firstTextBaseline, spacing: 6) {
                                        Image(systemName: "person.fill")
                                            .font(.caption2)
                                            .foregroundStyle(.orange)
                                        Text(step.title)
                                            .font(.caption.weight(.semibold))
                                            .foregroundStyle(.primary)
                                            .textSelection(.enabled)
                                    }
                                    Text(step.action)
                                        .font(.caption)
                                        .foregroundStyle(.primary)
                                        .textSelection(.enabled)
                                        .fixedSize(horizontal: false, vertical: true)
                                    if !step.whyRequired.isEmpty {
                                        Text("Why required: \(step.whyRequired)")
                                            .font(.caption2)
                                            .foregroundStyle(.secondary)
                                            .textSelection(.enabled)
                                            .fixedSize(horizontal: false, vertical: true)
                                    }
                                    if !step.whyHuman.isEmpty {
                                        Text("Why human: \(step.whyHuman)")
                                            .font(.caption2)
                                            .foregroundStyle(.secondary)
                                            .textSelection(.enabled)
                                            .fixedSize(horizontal: false, vertical: true)
                                    }
                                    if !step.doneWhen.isEmpty {
                                        Text("Done when: \(step.doneWhen)")
                                            .font(.caption2)
                                            .foregroundStyle(.secondary)
                                            .textSelection(.enabled)
                                            .fixedSize(horizontal: false, vertical: true)
                                    }
                                }
                                .frame(maxWidth: .infinity, alignment: .leading)
                            }
                        }
                        .padding(8)
                        .background(
                            RoundedRectangle(cornerRadius: 6, style: .continuous)
                                .fill(Color(nsColor: .textBackgroundColor).opacity(0.7))
                        )
                    }
                }
            }

            Text(signoff.approvalStatement)
                .font(.caption)
                .foregroundStyle(signoff.state == .staleHead ? Color.orange : Color.secondary)
                .fixedSize(horizontal: false, vertical: true)
                .textSelection(.enabled)

            if compact, onOpenDesignDoc != nil || onRequestRevision != nil {
                HStack(spacing: 10) {
                    actionButtons
                }
            }
        }
        .padding(compact ? 10 : 12)
        .background(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .fill(tintColor.opacity(0.08))
        )
        .overlay(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .strokeBorder(tintColor.opacity(0.28), lineWidth: 1)
        )
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("design-plan-signoff-card")
    }

    @ViewBuilder
    private var actionButtons: some View {
        HStack(spacing: 8) {
            if let onReadInlineDesignDoc {
                Button("Read design doc", action: onReadInlineDesignDoc)
                    .controlSize(.small)
                    .accessibilityIdentifier("design-plan-read-inline-doc")
            }
            if let onOpenDesignDoc {
                Button(onReadInlineDesignDoc == nil ? "Open design doc" : "Open doc in window", action: onOpenDesignDoc)
                    .controlSize(.small)
                    .accessibilityIdentifier("design-plan-open-doc")
            }
            if let onRequestRevision, signoff.state != .approved {
                Button("Request revision…", action: onRequestRevision)
                    .controlSize(.small)
                    .disabled(actionsDisabled)
                    .accessibilityIdentifier("design-plan-request-revision")
            }
        }
    }
}
