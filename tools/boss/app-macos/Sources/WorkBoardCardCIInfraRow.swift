import SwiftUI

/// Compact explanation of why a PR's CI is red when the engine classified the
/// failure as infrastructure. Rendered directly on the card so the owner does
/// not have to open the CI popover. The full engine-authored summary stays one
/// hover away, and the CI popover keeps the complete classification history.
struct WorkBoardCardCIInfraRow: View, @MainActor Equatable {
    let classifications: [WorkCiFailureClassification]

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.classifications == rhs.classifications
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            ForEach(Array(classifications.prefix(2))) { classification in
                HStack(alignment: .firstTextBaseline, spacing: 4) {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .font(.caption2)
                        .foregroundStyle(.orange)
                    Text(Self.line(for: classification))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(2)
                        .truncationMode(.tail)
                }
                .help(classification.summaryLine)
                .accessibilityLabel(Self.line(for: classification))
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    static func line(for classification: WorkCiFailureClassification) -> String {
        var parts = ["CI infrastructure"]
        if let host = classification.host?.trimmingCharacters(in: .whitespacesAndNewlines),
           !host.isEmpty {
            parts.append("on \(host)")
        }
        parts.append("· \(classification.checkName)")
        let handling = classification.handlingLabel
        if !handling.isEmpty {
            parts.append("— \(handling)")
        }
        return parts.joined(separator: " ")
    }
}
