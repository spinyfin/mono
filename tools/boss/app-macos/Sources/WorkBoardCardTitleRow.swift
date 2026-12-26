import AppKit
import BossFlowLayout
import SwiftUI

// ===========================================================================
// Card title cluster — name, blocked-by line,
// and free-form tag chips.
//
// Equatable over its own slice of [[WorkCardSnapshot]] so a live-status
// flip or badge churn does not re-lay-out the title (design entry 9).
// ===========================================================================

/// Inputs the title row (and its tag chips) actually paint.
struct WorkBoardCardTitleRowSlice: Equatable {
    let showsBlockedLock: Bool
    let name: String
    /// Used only for the revision 2-line name cap.
    let kind: String
    let blockedBy: String?
    let blockedByDetails: String?
    let blockedByLinkURL: URL?
    let blockedByLinkLabel: String?
    let hasTagChips: Bool
    let tags: [String]

    init(snapshot: WorkCardSnapshot) {
        self.showsBlockedLock = snapshot.showsBlockedLock
        self.name = snapshot.name
        self.kind = snapshot.kind
        if let reason = snapshot.reviewBlockedReason, !reason.isEmpty {
            self.blockedBy = snapshot.reviewCardSummary ?? "Review needs attention"
            self.blockedByDetails = reason
            self.blockedByLinkURL = nil
            self.blockedByLinkLabel = nil
        } else if snapshot.status == "blocked",
           let summary = snapshot.blockedStatusSummary,
           !summary.summary.isEmpty {
            // Keep titles, PR state, and the full engine explanation behind
            // the click; arbitrary prerequisite names can be paragraphs long.
            self.blockedBy = snapshot.reviewCardSummary ?? summary.summary
            self.blockedByDetails = Self.explanation(of: summary)
            self.blockedByLinkURL = summary.parsedLinkURL
            self.blockedByLinkLabel = summary.linkLabel
        } else if let blockedBy = snapshot.blockedBy, !blockedBy.isEmpty {
            self.blockedBy = "Waiting on prerequisites"
            self.blockedByDetails = blockedBy
            self.blockedByLinkURL = nil
            self.blockedByLinkLabel = nil
        } else {
            self.blockedBy = nil
            self.blockedByDetails = nil
            self.blockedByLinkURL = nil
            self.blockedByLinkLabel = nil
        }
        self.hasTagChips = snapshot.hasTagChips
        self.tags = snapshot.tags
    }

    /// Popover text for an engine summary: the next step, then every blocker
    /// it can refer to, then the remaining detail.
    private static func explanation(of summary: StatusReasonSummary) -> String {
        // A summary that already names a blocker keeps its own wording.
        let blockers = summary.blockers
            .filter { !summary.summary.contains($0.title) }
            .map(\.titleWithState)
            .joined(separator: "\n")
        return [summary.summary, summary.nextStep, blockers, summary.detail]
            .compactMap { $0 }
            .filter { !$0.isEmpty }
            .joined(separator: "\n\n")
    }
}

/// Full-width title / blocked-by / tags.
struct WorkBoardCardTitleRow: View, @MainActor Equatable {
    let slice: WorkBoardCardTitleRowSlice
    @State private var showsReason = false

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.slice == rhs.slice
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(alignment: .top, spacing: 6) {
                VStack(alignment: .leading, spacing: 2) {
                    HStack(alignment: .firstTextBaseline, spacing: 4) {
                        if slice.showsBlockedLock {
                            Image(systemName: "lock.fill")
                                .font(.caption)
                                .foregroundStyle(.orange)
                                .accessibilityLabel("Blocked")
                        }
                        Text(slice.name)
                            .font(.body.weight(.medium))
                            .foregroundStyle(.primary)
                            .multilineTextAlignment(.leading)
                            // Revision descriptions can be multi-paragraph; cap
                            // the card body to 2 lines so the card stays compact.
                            // The full text is accessible via the detail popover.
                            .lineLimit(slice.kind == "revision" ? 2 : nil)
                            .truncationMode(.tail)
                    }
                    if let blockedBy = slice.blockedBy {
                        Button { showsReason = true } label: {
                            Text(blockedBy)
                                .font(.caption)
                                .foregroundStyle(.secondary)
                                .lineLimit(1)
                                .truncationMode(.tail)
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .contentShape(Rectangle())
                        }
                        .buttonStyle(.plain)
                        .help("Show full reason")
                        .accessibilityLabel(blockedBy)
                        .accessibilityHint("Show full reason")
                        .popover(isPresented: $showsReason) {
                            WorkCardReasonDetails(
                                text: slice.blockedByDetails ?? blockedBy,
                                linkURL: slice.blockedByLinkURL,
                                linkLabel: slice.blockedByLinkLabel
                            )
                        }
                    }
                    if let linkURL = slice.blockedByLinkURL {
                        Link(slice.blockedByLinkLabel ?? "Failing main build", destination: linkURL)
                            .font(.caption)
                            .lineLimit(1)
                            .truncationMode(.tail)
                    }
                }
                // Pin the title column to the remaining lane width so the
                // title text wraps within the card instead of overflowing past
                // the right edge on long, low-break-opportunity names (#1172).
                .frame(maxWidth: .infinity, alignment: .leading)
            }

            // Free-form tags. Gated on the precomputed visibility flag so
            // zero-tag cards contribute zero height / zero gap.
            if slice.hasTagChips {
                let tagChips = WorkTagPresentation.chips(for: slice.tags)
                FlowLayout(horizontalSpacing: 4, verticalSpacing: 3) {
                    ForEach(tagChips.labels, id: \.self) { label in
                        WorkTagChip(text: label)
                    }
                    if let overflow = tagChips.overflow, overflow > 0 {
                        WorkTagChip(text: "+\(overflow)")
                    }
                }
                .frame(maxWidth: .infinity, alignment: .topLeading)
                .accessibilityElement(children: .contain)
                .accessibilityLabel("Tags: \(tagChips.labels.joined(separator: ", "))")
            }
        }
    }

}

/// Complete engine explanation, shared by the subtitle popover and quiet capture.
struct WorkCardReasonDetails: View {
    let text: String
    var linkURL: URL? = nil
    var linkLabel: String? = nil

    var body: some View {
        ViewThatFits(in: .vertical) {
            explanation
            ScrollView { explanation }
        }
        .frame(width: 540)
        .frame(maxHeight: 520)
        .fixedSize(horizontal: false, vertical: true)
    }

    private var explanation: some View {
        VStack(alignment: .leading, spacing: 10) {
            EngineText(text)
                .font(.body)
                .textSelection(.enabled)
            if let linkURL {
                Link(linkLabel ?? "Failing main build", destination: linkURL)
                    .font(.body)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(16)
    }
}
