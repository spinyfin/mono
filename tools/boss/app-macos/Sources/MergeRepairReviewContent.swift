import AppKit
import CryptoKit
import SwiftUI
import Textual

/// The engine validates and owns all review wording; the app only lays it out.
struct WorkMergeRepairReview: Hashable {
    struct Item: Hashable {
        let file: String
        let description: String

        func diffURL(prURL: URL?) -> URL? {
            guard let prURL, let (owner, repo, number) = parseGitHubPRURL(prURL.absoluteString) else { return nil }
            let digest = SHA256.hash(data: Data(file.utf8)).map { String(format: "%02x", $0) }.joined()
            return URL(string: "https://github.com/\(owner)/\(repo)/pull/\(number)/files#diff-\(digest)")
        }
    }

    let summary: String
    let items: [Item]
    let detail: String
    var primaryConcern: String? = nil

    var visibleItems: [Item] { Array(items.prefix(5)) }
    var remainingCount: Int { max(0, items.count - 5) }

    /// The engine's `detail` is a legacy full-text rendering of the same
    /// summary, differences, primary concern, and file list that the sheet
    /// already lays out from the structured fields. Return only the body
    /// content that adds something those fields do not already show.
    var additionalDetail: String {
        MergeRepairReviewDetailText.additionalDetail(
            detail: detail, summary: summary, primaryConcern: primaryConcern, items: items
        )
    }

    static func filesURL(prURL: URL?) -> URL? {
        guard let prURL, let (owner, repo, number) = parseGitHubPRURL(prURL.absoluteString) else { return nil }
        return URL(string: "https://github.com/\(owner)/\(repo)/pull/\(number)/files")
    }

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
        return Self(summary: summary, items: items, detail: detail, primaryConcern: object["primary_concern"] as? String)
    }
}

/// Splits a legacy review body into the parts the structured fields already
/// show (summary, per-file differences, primary concern, file list) and keeps
/// only content that is genuinely additional. The engine normalizes new
/// payloads the same way; doing it here too keeps older persisted payloads
/// from repeating every finding in the sheet.
private enum MergeRepairReviewDetailText {
    static let kindPrefixes = [
        "Removed tests: ",
        "Changed tests: ",
        "Reverted docs: ",
        "Behavior change: ",
        "Other: ",
    ]

    static func additionalDetail(
        detail: String,
        summary: String,
        primaryConcern: String?,
        items: [WorkMergeRepairReview.Item]
    ) -> String {
        var output: [String] = []
        var section: String?
        var buffer: [String] = []

        func flush() {
            let lines = buffer
            buffer.removeAll()
            guard lines.contains(where: { !$0.trimmingCharacters(in: .whitespaces).isEmpty }) else { return }

            var kept: [String] = []
            switch section {
            case nil:
                kept = dedupePreamble(lines, summary: summary, primaryConcern: primaryConcern, items: items)
            case "Differences:":
                kept = dedupeDifferences(lines, items: items)
            case "Primary concern:":
                let text = lines.joined(separator: "\n").trimmingCharacters(in: .whitespacesAndNewlines)
                let trimmedPrimary = primaryConcern?.trimmingCharacters(in: .whitespacesAndNewlines)
                let represented = text == summary.trimmingCharacters(in: .whitespacesAndNewlines)
                    || (trimmedPrimary.map { text == $0 } ?? false)
                if !represented {
                    kept = lines
                }
            case "Files:":
                let presented = Set(output.compactMap { parseFileBullet($0)?.file })
                kept = dedupeFiles(lines, items: items, alreadyPresented: presented)
            default:
                kept = lines
            }

            guard !kept.isEmpty else { return }
            if !output.isEmpty {
                output.append("")
            }
            if let section {
                output.append(section)
            }
            output.append(contentsOf: kept)
        }

        for line in detail.components(separatedBy: .newlines) {
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            if MergeGateFindingPresentation.sectionHeadings.contains(trimmed) {
                flush()
                section = trimmed
            } else {
                buffer.append(line)
            }
        }
        flush()

        while output.first?.trimmingCharacters(in: .whitespaces).isEmpty == true {
            output.removeFirst()
        }
        while output.last?.trimmingCharacters(in: .whitespaces).isEmpty == true {
            output.removeLast()
        }
        return output.joined(separator: "\n")
    }

    private static func dedupePreamble(
        _ lines: [String],
        summary: String,
        primaryConcern: String?,
        items: [WorkMergeRepairReview.Item]
    ) -> [String] {
        var output: [String] = []
        for (index, var block) in splitBlocks(lines).enumerated() {
            // The summary and primary concern only lead the body; a later
            // paragraph that happens to start with the same words is distinct.
            if index == 0 {
                stripCandidate(&block, primaryConcern)
                stripCandidate(&block, summary)
            }
            let kept = block.filter { line in
                !line.trimmingCharacters(in: .whitespaces).isEmpty
                    && !isDuplicateItemBullet(line, items: items)
            }
            guard !kept.isEmpty else { continue }
            if !output.isEmpty {
                output.append("")
            }
            output.append(contentsOf: kept)
        }
        return output
    }

    private static func stripCandidate(_ block: inout [String], _ candidate: String?) {
        guard let candidate = candidate?.trimmingCharacters(in: .whitespacesAndNewlines),
              !candidate.isEmpty,
              let first = block.first else { return }
        let trimmed = first.trimmingCharacters(in: .whitespaces)
        if trimmed == candidate {
            block.removeFirst()
        } else if trimmed.hasPrefix(candidate) {
            let rest = trimmed.dropFirst(candidate.count)
            if rest.first?.isWhitespace == true {
                block[0] = String(rest).trimmingCharacters(in: .whitespaces)
            }
        }
    }

    private static func dedupeDifferences(_ lines: [String], items: [WorkMergeRepairReview.Item]) -> [String] {
        var used = Array(repeating: false, count: items.count)
        var output: [String] = []
        for line in lines {
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            guard !trimmed.isEmpty else { continue }
            if let (file, rest) = parseFileBullet(line) {
                let description = stripKindPrefix(rest)
                if let index = items.indices.first(where: {
                    !used[$0] && items[$0].file == file
                        && (items[$0].description == rest || items[$0].description == description)
                }) {
                    used[index] = true
                    continue
                }
            }
            output.append(line)
        }
        return output
    }

    private static func dedupeFiles(
        _ lines: [String],
        items: [WorkMergeRepairReview.Item],
        alreadyPresented: Set<String>
    ) -> [String] {
        var seen: Set<String> = []
        var output: [String] = []
        for line in lines {
            guard !line.trimmingCharacters(in: .whitespaces).isEmpty else { continue }
            if let (file, rest) = parseFileBullet(line) {
                if alreadyPresented.contains(file) {
                    continue
                }
                let matching = items.filter { $0.file == file }
                if !matching.isEmpty {
                    let description = stripKindPrefix(rest)
                    if rest.isEmpty || matching.contains(where: {
                        $0.description == rest || $0.description == description
                    }) {
                        continue
                    }
                }
                if !seen.insert(file).inserted {
                    continue
                }
            }
            output.append(line)
        }
        return output
    }

    private static func isDuplicateItemBullet(_ line: String, items: [WorkMergeRepairReview.Item]) -> Bool {
        guard let (file, rest) = parseFileBullet(line) else {
            return false
        }
        let matching = items.filter { $0.file == file }
        guard !matching.isEmpty else { return false }
        if rest.isEmpty {
            return true
        }
        let description = stripKindPrefix(rest)
        return matching.contains { $0.description == rest || $0.description == description }
    }

    private static func splitBlocks(_ lines: [String]) -> [[String]] {
        var blocks: [[String]] = []
        var current: [String] = []
        for line in lines {
            if line.trimmingCharacters(in: .whitespaces).isEmpty {
                if !current.isEmpty {
                    blocks.append(current)
                    current = []
                }
            } else {
                current.append(line)
            }
        }
        if !current.isEmpty {
            blocks.append(current)
        }
        return blocks
    }

    /// Parses the file bullets the engine emits in detail bodies:
    /// `- `path` — description`, `- `path``, or the same with bare paths.
    private static func parseFileBullet(_ line: String) -> (file: String, rest: String)? {
        let trimmed = line.trimmingCharacters(in: .whitespaces)
        guard trimmed.hasPrefix("- ") else { return nil }
        let rest = String(trimmed.dropFirst(2))
        guard !rest.isEmpty else { return nil }
        if rest.hasPrefix("`") {
            let afterOpen = rest.index(after: rest.startIndex)
            if let close = rest[afterOpen...].firstIndex(of: "`") {
                let file = String(rest[afterOpen..<close])
                let tail = String(rest[rest.index(after: close)...]).trimmingCharacters(in: .whitespaces)
                return (file, stripLeadingSeparator(tail))
            }
        }
        for separator in [" — ", " - ", ": "] {
            if let range = rest.range(of: separator) {
                let file = String(rest[..<range.lowerBound]).trimmingCharacters(in: .whitespaces)
                let tail = String(rest[range.upperBound...]).trimmingCharacters(in: .whitespaces)
                return (file, tail)
            }
        }
        return (rest.trimmingCharacters(in: .whitespaces), "")
    }

    private static func stripLeadingSeparator(_ text: String) -> String {
        for separator in ["—", "-", ":"] where text.hasPrefix(separator) {
            return String(text.dropFirst(separator.count)).trimmingCharacters(in: .whitespaces)
        }
        return text
    }

    private static func stripKindPrefix(_ text: String) -> String {
        for prefix in kindPrefixes where text.hasPrefix(prefix) {
            return String(text.dropFirst(prefix.count))
        }
        return text
    }
}

struct MergeRepairReviewContent: View {
    let review: WorkMergeRepairReview
    let explanation: String
    var prURL: URL? = nil
    var actions: MergeRepairReviewActions? = nil

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(AttributedString(MergeGateFindingPresentation.nsAttributedString(for: explanation, textStyle: .callout)))
                .font(.callout)
                .lineLimit(6)
                .fixedSize(horizontal: false, vertical: true)
            ForEach(Array(review.visibleItems.enumerated()), id: \.offset) { _, item in
                HStack(alignment: .top, spacing: 6) {
                    Text("•").font(.caption)
                    MergeRepairReviewItemView(item: item, prURL: prURL)
                    .lineLimit(3)
                    .fixedSize(horizontal: false, vertical: true)
                    .frame(maxWidth: .infinity, alignment: .leading)
                }
            }
            if review.remainingCount > 0 {
                Text("and \(review.remainingCount) more").font(.caption).foregroundStyle(.secondary)
            }
            HStack(spacing: 12) {
                Button("View full details") { MergeRepairReviewWindow.show(review: review, prURL: prURL, actions: actions) }
                    .buttonStyle(.link)
                    .font(.caption)
                if review.items.isEmpty, let filesURL = WorkMergeRepairReview.filesURL(prURL: prURL) {
                    Link("Open changed files", destination: filesURL)
                        .font(.caption)
                }
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

struct MergeRepairReviewDetail: View {
    let review: WorkMergeRepairReview
    var prURL: URL? = nil
    var actions: MergeRepairReviewActions? = nil
    let close: () -> Void

    var body: some View {
        let additionalDetail = review.additionalDetail
        VStack(alignment: .leading, spacing: 12) {
            Text("Merge review details").font(.headline)
            ScrollView {
                VStack(alignment: .leading, spacing: 10) {
                    MergeGateFindingText(review.primaryConcern ?? review.summary, textStyle: .callout)
                    if review.items.isEmpty {
                        VStack(alignment: .leading, spacing: 4) {
                            Text("No per-file difference list was recorded for this review result.")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                            if let filesURL = WorkMergeRepairReview.filesURL(prURL: prURL) {
                                Link("Open changed files on GitHub", destination: filesURL)
                                    .font(.caption)
                            }
                        }
                    } else {
                        ForEach(Array(review.items.enumerated()), id: \.offset) { _, item in
                            MergeRepairReviewItemView(item: item, prURL: prURL)
                        }
                    }
                    if !additionalDetail.isEmpty {
                        StructuredText(markdown: additionalDetail)
                            .bossMarkdown()
                            .textual.textSelection(.enabled)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
            }
            if actions != nil {
                Text("Accept the changes and request the merge, or request a revision describing what should change.")
                    .font(.callout)
            }
            HStack {
                if let actions {
                    Button("Request revision") { close(); actions.requestRevision() }
                    MergeWhenReadyControl(style: .regular, workItemID: actions.workItemID, surface: "merge_repair_review",
                                          onPresentConfirmation: actions.presentConfirmation,
                                          onConfirm: { close(); actions.merge() })
                }
                if let prURL { Link("Open pull request", destination: prURL) }
                Spacer()
                Button("Done") { close() }.keyboardShortcut(.defaultAction)
            }
        }
        .padding(20)
        .frame(width: 640, height: 500)
    }
}

@MainActor
enum MergeRepairReviewWindow {
    private(set) static var window: NSWindow?

    static func makeWindow(review: WorkMergeRepairReview, prURL: URL? = nil, actions: MergeRepairReviewActions? = nil) -> NSWindow {
        let detailWindow = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 680, height: 540),
            styleMask: [.titled, .closable, .resizable], backing: .buffered, defer: false
        )
        detailWindow.isReleasedWhenClosed = false
        detailWindow.title = "Merge review details"
        SecondaryWindowConfiguration.apply(to: detailWindow)
        detailWindow.contentViewController = NSHostingController(rootView: MergeRepairReviewDetail(review: review, prURL: prURL, actions: actions) { [weak detailWindow] in
            detailWindow?.close()
        })
        detailWindow.setContentSize(NSSize(width: 640, height: 500))
        detailWindow.contentView?.frame = NSRect(x: 0, y: 0, width: 640, height: 500)
        return detailWindow
    }

    static func show(review: WorkMergeRepairReview, prURL: URL?, actions: MergeRepairReviewActions?) {
        window?.close()
        let detailWindow = makeWindow(review: review, prURL: prURL, actions: actions)
        window = detailWindow
        detailWindow.center()
        detailWindow.makeKeyAndOrderFront(nil)
    }
}

/// Uses the card’s existing merge confirmation and revision composer.
struct MergeRepairReviewActions {
    let workItemID: String
    let presentConfirmation: () -> Void
    let merge: () -> Void
    let requestRevision: () -> Void
}

private struct MergeRepairReviewItemView: View {
    let item: WorkMergeRepairReview.Item
    let prURL: URL?

    private var text: AttributedString {
        var file = AttributedString(item.file)
        file.link = item.diffURL(prURL: prURL)
        let description = AttributedString(MergeGateFindingPresentation.nsAttributedString(
            for: item.description, textStyle: .caption
        ))
        return file + AttributedString(" — ") + description
    }

    var body: some View {
        Text(text).font(.caption)
    }
}

@MainActor
extension ChatViewModel {
    func repairReviewActions(for reviewed: WorkTask) -> MergeRepairReviewActions {
        MergeRepairReviewActions(
            workItemID: reviewed.id,
            presentConfirmation: { [weak self] in self?.presentInitialMergeConfirmation(for: reviewed.id) },
            merge: { [weak self] in
                guard let self else { return }
                guard let current = self.workTask(withID: reviewed.id), current.isMergeWhenReadyEligible,
                      current.prURL == reviewed.prURL, current.mergeIntent == reviewed.mergeIntent,
                      current.mergePopoverStatus == reviewed.mergePopoverStatus else {
                    self.workErrorMessage = "The pull request or its review changed while the details were open. Reopen the merge details before accepting the fix."
                    return
                }
                self.mergeWhenReady(for: current, origin: .board)
            },
            requestRevision: { [weak self] in self?.revisionComposerTaskID = reviewed.id }
        )
    }
}
