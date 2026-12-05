import AppKit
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
    /// "Blocked by" / "Waiting on:" when a blocked-by line is painted from
    /// `blockedBy`; nil when the line is absent, or when
    /// `reviewBlockedReason` is shown (the engine already phrased that
    /// sentence, including "Needs you:" / "CI retrying:"). Derived at init
    /// so raw `status` is not compared when the line is absent (status only
    /// selects this prefix for paint).
    let blockedByPrefix: String?
    let blockedBy: String?
    let hasTagChips: Bool
    let tags: [String]

    init(snapshot: WorkCardSnapshot) {
        self.showsBlockedLock = snapshot.showsBlockedLock
        self.name = snapshot.name
        self.kind = snapshot.kind
        if snapshot.status == "blocked",
           let summary = snapshot.blockedStatusSummary,
           !summary.summary.isEmpty {
            // Engine-owned sentence (title, PR, state). Prefer it over the
            // app-composed `blockedBy` titles so cards do not reconstruct
            // the reason from cached prerequisite names.
            self.blockedBy = summary.summary
            self.blockedByPrefix = nil
        } else if let blockedBy = snapshot.blockedBy, !blockedBy.isEmpty {
            self.blockedBy = blockedBy
            self.blockedByPrefix = snapshot.status == "blocked"
                ? "Blocked by" : "Waiting on:"
        } else if let reason = snapshot.reviewBlockedReason, !reason.isEmpty {
            // The engine's blocked-PR diagnosis: rendered verbatim, the
            // engine already phrased it ("Needs you: …" / "CI retrying: …").
            self.blockedBy = reason
            self.blockedByPrefix = nil
        } else {
            self.blockedBy = nil
            self.blockedByPrefix = nil
        }
        self.hasTagChips = snapshot.hasTagChips
        self.tags = snapshot.tags
    }
}

/// Full-width title / blocked-by / tags.
struct WorkBoardCardTitleRow: View, @MainActor Equatable {
    let slice: WorkBoardCardTitleRowSlice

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
                        let line = slice.blockedByPrefix.map { "\($0) \(blockedBy)" } ?? blockedBy
                        Text(line)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .lineLimit(2)
                            .help(line)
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
