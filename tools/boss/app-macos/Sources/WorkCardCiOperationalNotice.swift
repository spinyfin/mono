import SwiftUI

/// One-line, engine-written infrastructure CI context on a work-item card.
/// The engine clears `ci_operational_notice` when the condition clears, so
/// this row needs no local inference from historical classification rows.
struct WorkCardCiOperationalNoticeRow: View, Equatable {
    let notice: WorkCiOperationalNotice

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 5) {
            Image(systemName: notice.ownerActionRequired
                  ? "exclamationmark.triangle.fill"
                  : "arrow.triangle.2.circlepath")
                .font(.caption2)
                .foregroundStyle(notice.ownerActionRequired ? .red : .orange)
            Text(line)
                .font(.caption)
                .foregroundStyle(notice.ownerActionRequired ? .red : .secondary)
                .lineLimit(1)
                .truncationMode(.middle)
                .help(helpText)
        }
        .accessibilityElement(children: .combine)
        .accessibilityLabel(line)
        .accessibilityHint(helpText)
    }

    private var line: String {
        "\(notice.summary) · \(Self.sincePhrase(notice.sinceEpochS)) · \(notice.handling)"
    }

    private var helpText: String {
        [notice.detail, notice.explanation]
            .compactMap { $0?.isEmpty == false ? $0 : nil }
            .joined(separator: "\n")
    }

    static func sincePhrase(_ epochSeconds: Int, now: Date = Date()) -> String {
        let formatter = RelativeDateTimeFormatter()
        formatter.unitsStyle = .abbreviated
        let date = Date(timeIntervalSince1970: TimeInterval(epochSeconds))
        return "since \(formatter.localizedString(for: date, relativeTo: now))"
    }
}