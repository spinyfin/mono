import AppKit
import SwiftUI

/// The engine validates and owns all review wording; the app only lays it out.
struct WorkMergeRepairReview: Hashable {
    struct Item: Hashable {
        let file: String
        let description: String
    }

    let summary: String
    let items: [Item]
    let detail: String

    var visibleItems: [Item] { Array(items.prefix(5)) }
    var remainingCount: Int { max(0, items.count - 5) }

    static func parse(_ payload: Any?) -> Self? {
        guard let object = payload as? [String: Any],
              let summary = object["summary"] as? String,
              let detail = object["detail"] as? String,
              let rows = object["items"] as? [[String: Any]] else { return nil }
        let items = rows.compactMap { row -> Item? in
            guard let file = row["file"] as? String,
                  let description = row["description"] as? String else { return nil }
            return Item(file: file, description: description)
        }
        guard items.count == rows.count else { return nil }
        return Self(summary: summary, items: items, detail: detail)
    }
}

struct MergeRepairReviewContent: View {
    let review: WorkMergeRepairReview
    let explanation: String

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(explanation)
                .font(.callout)
                .lineLimit(6)
                .fixedSize(horizontal: false, vertical: true)
            ForEach(Array(review.visibleItems.enumerated()), id: \.offset) { _, item in
                HStack(alignment: .top, spacing: 6) {
                    Text("•").font(.caption)
                    Text(AttributedString(MergeGateFindingPresentation.nsAttributedString(
                        for: "`\(item.file)` — \(item.description)", textStyle: .caption
                    )))
                    .lineLimit(3)
                    .fixedSize(horizontal: false, vertical: true)
                    .frame(maxWidth: .infinity, alignment: .leading)
                }
            }
            if review.remainingCount > 0 {
                Text("and \(review.remainingCount) more").font(.caption).foregroundStyle(.secondary)
            }
            Button("View full details") { MergeRepairReviewWindow.show(review: review) }
                .buttonStyle(.link)
                .font(.caption)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

private struct MergeRepairReviewDetail: View {
    let review: WorkMergeRepairReview
    let close: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("Merge review details").font(.headline)
            ScrollView {
                VStack(alignment: .leading, spacing: 10) {
                    Text(review.summary).font(.callout)
                    ForEach(Array(review.items.enumerated()), id: \.offset) { _, item in
                        MergeGateFindingText("`\(item.file)` — \(item.description)", textStyle: .body)
                    }
                    if !review.detail.isEmpty {
                        Text(review.detail).font(.body).textSelection(.enabled)
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
            }
            HStack { Spacer(); Button("Done") { close() }.keyboardShortcut(.defaultAction) }
        }
        .padding(20)
        .frame(width: 640, height: 500)
    }
}

@MainActor
enum MergeRepairReviewWindow {
    private(set) static var window: NSWindow?

    static func makeWindow(review: WorkMergeRepairReview) -> NSWindow {
        let detailWindow = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 680, height: 540),
            styleMask: [.titled, .closable, .resizable], backing: .buffered, defer: false
        )
        detailWindow.isReleasedWhenClosed = false
        detailWindow.title = "Merge review details"
        SecondaryWindowConfiguration.apply(to: detailWindow)
        detailWindow.contentViewController = NSHostingController(rootView: MergeRepairReviewDetail(review: review) { [weak detailWindow] in
            detailWindow?.close()
        })
        return detailWindow
    }

    static func show(review: WorkMergeRepairReview) {
        window?.close()
        let detailWindow = makeWindow(review: review)
        window = detailWindow
        detailWindow.center()
        detailWindow.makeKeyAndOrderFront(nil)
    }
}
