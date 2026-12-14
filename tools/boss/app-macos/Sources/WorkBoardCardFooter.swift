import SwiftUI

// ===========================================================================
// Card footer — revision rollups followed by PR links, actions and the short id.
//
// Equatable over its own slice of [[WorkCardSnapshot]] so title / badge /
// live-status churn does not re-lay-out the footer (design entry 9).
// Hover closures stay outside `==`.
// ===========================================================================

/// Inputs the footer / PR rows paint.
struct WorkBoardCardFooterSlice: Equatable {
    let hasPRRow: Bool
    let prURL: String?
    let ambiguousRepoNames: Set<String>
    let shortID: Int?
    let hasRevisionParentPRRow: Bool
    let revisionParentPrUrl: String?
    let hasInReviewRevisions: Bool
    let inReviewRevisions: [WorkCardRevisionRollup]

    init(snapshot: WorkCardSnapshot) {
        hasPRRow = snapshot.hasPRRow
        prURL = snapshot.prURL
        ambiguousRepoNames = snapshot.ambiguousRepoNames
        shortID = snapshot.shortID
        hasRevisionParentPRRow = snapshot.hasRevisionParentPRRow
        revisionParentPrUrl = snapshot.revisionParentPrUrl
        hasInReviewRevisions = snapshot.hasInReviewRevisions
        inReviewRevisions = snapshot.inReviewRevisions
    }

    var isEmpty: Bool {
        !hasPRRow && !hasRevisionParentPRRow && shortID == nil && !hasInReviewRevisions
    }
}

/// Frame of the primary PR link, for render visibility assertions.
struct FooterPRFramePreferenceKey: PreferenceKey {
    static let defaultValue: [CGRect] = []
    static func reduce(value: inout [CGRect], nextValue: () -> [CGRect]) {
        value.append(contentsOf: nextValue())
    }
}

/// Frame (global space) of the rendered short id; lets tests assert its anchor.
struct ShortIDFramePreferenceKey: PreferenceKey {
    static let defaultValue: [CGRect] = []
    static func reduce(value: inout [CGRect], nextValue: () -> [CGRect]) {
        value.append(contentsOf: nextValue())
    }
}

/// Revision rows followed by PR links on the left and actions before the id on the right.
struct WorkBoardCardFooter: View, @MainActor Equatable {
    let slice: WorkBoardCardFooterSlice
    var actions: WorkBoardCardFooterActions? = nil
    @Environment(\.openWindow) private var openWindow
    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.slice == rhs.slice && lhs.actions == rhs.actions
    }

    private func shortIDLabel(_ id: Int) -> some View {
        Text("T" + String(id))
            .background(
                GeometryReader { proxy in
                    Color.clear.preference(
                        key: ShortIDFramePreferenceKey.self,
                        value: [proxy.frame(in: .global)]
                    )
                }
            )
            .font(.system(.caption2, design: .monospaced))
            .foregroundStyle(.secondary)
            .accessibilityLabel("T" + String(id))
            .lineLimit(1)
            .fixedSize(horizontal: true, vertical: false)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            if slice.hasInReviewRevisions {
                WorkCardRevisionsList(revisions: slice.inReviewRevisions, showsTopDivider: true)
                    .equatable()
            }
            HStack(alignment: .center, spacing: 6) {
                if let prURL = slice.hasPRRow ? slice.prURL : slice.revisionParentPrUrl, !prURL.isEmpty {
                    PRURLLink(urlString: prURL, font: .caption, ambiguousRepoNames: slice.ambiguousRepoNames,
                              openDiff: { openWindow(id: "pr-diff", value: PRDiffIdentity.canonicalURL(prURL)) })
                        .fixedSize(horizontal: true, vertical: false)
                        .background(GeometryReader { proxy in
                            Color.clear.preference(key: FooterPRFramePreferenceKey.self,
                                                   value: [proxy.frame(in: .global)])
                        })
                }
                if slice.hasRevisionParentPRRow, slice.hasPRRow, let parent = slice.revisionParentPrUrl {
                    PRURLLink(urlString: parent, font: .caption, ambiguousRepoNames: slice.ambiguousRepoNames,
                              openDiff: { openWindow(id: "pr-diff", value: PRDiffIdentity.canonicalURL(parent)) })
                }
                if let actions, actions.hasActions {
                    actions
                } else {
                    Spacer(minLength: 0)
                }
                if let id = slice.shortID { shortIDLabel(id) }
            }
            .frame(minHeight: (actions?.hasActions ?? false) ? 24 : 16)
        }
    }
}
