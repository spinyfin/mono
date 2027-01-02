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

    /// Extra body the engine kept after stripping summary, concern, and files.
    /// The engine owns this wording; the app renders it as received.
    var additionalDetail: String {
        detail.trimmingCharacters(in: .whitespacesAndNewlines)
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

struct MergeRepairReviewContent: View {
    let review: WorkMergeRepairReview
    let explanation: String
    var extraDetails: [String] = []
    var prURL: URL? = nil
    var actions: MergeRepairReviewActions? = nil
    @State private var showingDetails: Bool

    init(review: WorkMergeRepairReview, explanation: String, prURL: URL? = nil,
         actions: MergeRepairReviewActions? = nil, detailsExpanded: Bool = false, extraDetails: [String] = []) {
        self.review = review
        self.explanation = explanation
        self.prURL = prURL
        self.actions = actions
        self.extraDetails = extraDetails
        _showingDetails = State(initialValue: detailsExpanded)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(AttributedString(MergeGateFindingPresentation.nsAttributedString(for: explanation, textStyle: .callout)))
                .font(.callout)
                .help(FriendlyDateProse.engine(explanation).help)
                .lineLimit(6)
                .fixedSize(horizontal: false, vertical: true)
            DisclosureGroup("Details", isExpanded: $showingDetails) {
                ScrollView {
                    VStack(alignment: .leading, spacing: 8) {
                        MergeGateFindingText(review.primaryConcern ?? review.summary, textStyle: .caption)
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
                        if !review.additionalDetail.isEmpty {
                            Text(review.additionalDetail).font(.caption).textSelection(.enabled)
                        }
                        ForEach(Array(extraDetails.enumerated()), id: \.offset) { _, line in
                            MergeGateFindingText(line, textStyle: .caption)
                                .fixedSize(horizontal: false, vertical: true)
                        }
                        HStack(spacing: 12) {
                            Button("View full details") { MergeRepairReviewWindow.show(review: review, prURL: prURL, actions: actions) }
                                .buttonStyle(.link)
                                .font(.caption)
                            if review.items.isEmpty, let filesURL = WorkMergeRepairReview.filesURL(prURL: prURL) {
                                Link("Open changed files", destination: filesURL).font(.caption)
                            }
                        }
                    }
                }
                .frame(maxHeight: 220)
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
                                          designPlanSignoff: actions.designPlanSignoff,
                                          onPresentConfirmation: actions.presentConfirmation,
                                          onConfirmWithSignoff: { captured in
                                              close()
                                              if let mergeWithConsent = actions.mergeWithConsent {
                                                  mergeWithConsent(captured)
                                              } else {
                                                  actions.merge()
                                              }
                                          })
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
    /// Design plan shown and captured by the merge confirmation in this window.
    var designPlanSignoff: WorkDesignPlanSignoff? = nil
    /// Sends the merge request with the signoff captured when confirmation opened.
    var mergeWithConsent: ((WorkDesignPlanSignoff?) -> Void)? = nil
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
                self?.sendRepairReviewMerge(for: reviewed, consent: .task)
            },
            requestRevision: { [weak self] in self?.revisionComposerTaskID = reviewed.id },
            designPlanSignoff: reviewed.designPlanSignoff,
            mergeWithConsent: { [weak self] captured in
                self?.sendRepairReviewMerge(for: reviewed, consent: .captured(captured))
            }
        )
    }

    private func sendRepairReviewMerge(for reviewed: WorkTask, consent: DesignPlanConsentSource) {
        guard let current = workTask(withID: reviewed.id), current.isMergeWhenReadyEligible,
              current.prURL == reviewed.prURL, current.mergeIntent == reviewed.mergeIntent,
              current.mergePopoverStatus == reviewed.mergePopoverStatus else {
            MergeRequestDiagnostics.record("click_dropped", body: ["work_item_id": reviewed.id, "reason": "review_changed"])
            workErrorMessage = "The pull request or its review changed while the details were open. Reopen the merge details before accepting the fix."
            return
        }
        mergeWhenReady(for: current, origin: .board, consent: consent)
    }
}
