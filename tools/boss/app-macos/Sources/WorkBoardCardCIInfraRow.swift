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
            let rows = Self.rows(for: classifications)
            ForEach(rows.shown) { row in
                HStack(alignment: .firstTextBaseline, spacing: 4) {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .font(.caption2)
                        .foregroundStyle(.orange)
                    Text(row.line)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(2)
                        .truncationMode(.tail)
                }
                .help(row.help)
                .accessibilityLabel(row.line)
            }
            if !rows.hidden.isEmpty {
                Text("+\(rows.hidden.count) more")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .help(rows.hidden.map(\.help).joined(separator: "\n"))
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    struct Row: Identifiable, Equatable {
        var id: String { line }
        let line: String
        /// The engine summaries of every classification behind this line.
        var help: String
    }

    /// One row per distinct rendered line, the first two shown. Several jobs of
    /// one check on one host read identically, so they share a row.
    static func rows(for classifications: [WorkCiFailureClassification]) -> (shown: [Row], hidden: [Row]) {
        var rows: [Row] = []
        for classification in classifications {
            let line = line(for: classification)
            let summary = classification.summaryLine
            if let index = rows.firstIndex(where: { $0.line == line }) {
                if !rows[index].help.components(separatedBy: "\n").contains(summary) {
                    rows[index].help += "\n" + summary
                }
            } else {
                rows.append(Row(line: line, help: summary))
            }
        }
        return (Array(rows.prefix(2)), Array(rows.dropFirst(2)))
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
