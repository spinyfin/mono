import AppKit
import SwiftUI

/// The engine owns the reason, sentence, affected paths, and pinned evidence.
@dynamicMemberLookup
struct WorkMergeRequestEnded: Hashable, Decodable {
    // Match WorkProvenance: growing inline records can exhaust the socket
    // decoder's Dispatch stack through WorkTask and EngineEvent values.
    private indirect enum Storage: Hashable { case record(Record) }
    private let storage: Storage

    struct FileComparison: Hashable, Decodable {
        let file: String
        let approvedPatch: String
        let repairedPatch: String
    }
    struct Comparison: Hashable, Decodable {
        let approvedBase: String
        let repairedBase: String
        let files: [FileComparison]
    }
    struct Record: Hashable, Decodable {
        let reason: String
        let files: [String]
        let approvedHead: String
        let repairedHead: String
        let detail: String
        let comparison: Comparison?
    }

    init(reason: String, files: [String], approvedHead: String, repairedHead: String,
         detail: String, comparison: Comparison?) {
        storage = .record(Record(reason: reason, files: files, approvedHead: approvedHead,
                                 repairedHead: repairedHead, detail: detail, comparison: comparison))
    }

    init(from decoder: Decoder) throws {
        storage = .record(try Record(from: decoder))
    }

    subscript<Value>(dynamicMember keyPath: KeyPath<Record, Value>) -> Value {
        switch storage { case .record(let record): return record[keyPath: keyPath] }
    }

    static func parse(_ payload: Any?) -> Self? {
        guard let payload else { return nil }
        return UsageWireDecoder.decode(Self.self, from: payload)
    }

    func contributionURL(prURL: URL?, base: String, head: String) -> URL? {
        guard let prURL, let (owner, repo, _) = parseGitHubPRURL(prURL.absoluteString),
              [base, head].allSatisfy({ !$0.isEmpty && $0.allSatisfy(\.isHexDigit) }) else { return nil }
        return URL(string: "https://github.com/\(owner)/\(repo)/compare/\(base)...\(head)")
    }
}

struct MergeRequestEndedCardNote: View {
    let summary: String
    let note: WorkMergeRequestEnded
    let prURL: URL?
    var actions: MergeRepairReviewActions? = nil

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(summary).font(.caption).fixedSize(horizontal: false, vertical: true)
            Button("Details") { MergeRequestEndedWindow.show(summary: summary, note: note, prURL: prURL, actions: actions) }
                .buttonStyle(.link).font(.caption)
        }
    }
}

struct MergeRequestEndedDetails: View {
    let summary: String
    let note: WorkMergeRequestEnded
    let prURL: URL?
    var actions: MergeRepairReviewActions? = nil
    var showComparison = false
    var close: () -> Void = {}
    @State private var comparisonExpanded = false

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text(summary).font(.headline).fixedSize(horizontal: false, vertical: true)
            ScrollView {
                VStack(alignment: .leading, spacing: 10) {
                    Text(note.detail).font(.callout).textSelection(.enabled)
                    if note.files.isEmpty {
                        Text("No affected file list was recorded.").font(.caption).foregroundStyle(.secondary)
                    }
                    ForEach(note.files, id: \.self) { file in
                        Text(file).font(.caption.monospaced()).textSelection(.enabled)
                    }
                    if let comparison = note.comparison {
                        Button("View automatic-fix diff") { comparisonExpanded.toggle() }
                            .buttonStyle(.link)
                        if comparisonExpanded || showComparison {
                            Text("Approved → automatic fix. Each PR patch is compared with its own base; changes inherited from main are excluded.")
                                .font(.caption).foregroundStyle(.secondary)
                            HStack {
                                if let url = note.contributionURL(prURL: prURL, base: comparison.approvedBase, head: note.approvedHead) {
                                    Link("Approved contribution on GitHub", destination: url)
                                }
                                if let url = note.contributionURL(prURL: prURL, base: comparison.repairedBase, head: note.repairedHead) {
                                    Link("Repaired contribution on GitHub", destination: url)
                                }
                            }.font(.caption)
                            Text("\(note.approvedHead) → \(note.repairedHead)").font(.caption.monospaced())
                            if comparison.files.isEmpty {
                                Text("No changed PR contributions were recorded in this comparison.")
                                    .font(.caption).foregroundStyle(.secondary)
                            }
                            ForEach(Array(comparison.files.enumerated()), id: \.offset) { _, file in
                                Text(file.file).font(.caption.bold())
                                HStack(alignment: .top, spacing: 16) {
                                    patch("Approved", text: file.approvedPatch)
                                    patch("Automatic fix", text: file.repairedPatch)
                                }
                                Divider()
                            }
                        }
                    } else {
                        Text("The pinned automatic-fix comparison is not available yet.")
                            .font(.caption).foregroundStyle(.secondary)
                    }
                }.frame(maxWidth: .infinity, alignment: .leading)
            }
            HStack {
                if let actions {
                    Button("Request revision") { close(); actions.requestRevision() }
                    MergeWhenReadyControl(style: .regular, workItemID: actions.workItemID, surface: "merge_request_ended",
                                          onPresentConfirmation: actions.presentConfirmation,
                                          onConfirm: { close(); actions.merge() })
                }
                if let prURL { Link("Open pull request", destination: prURL) }
                Spacer()
                Button("Done", action: close).keyboardShortcut(.defaultAction)
            }
        }.padding(20).frame(minWidth: 760, minHeight: 480)
    }

    private func patch(_ title: String, text: String) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(title).font(.caption.bold())
            Text(text).font(.system(size: 11, design: .monospaced)).textSelection(.enabled)
                .frame(maxWidth: .infinity, alignment: .leading)
        }.frame(maxWidth: .infinity, alignment: .leading)
    }
}

@MainActor
enum MergeRequestEndedWindow {
    private static var window: NSWindow?

    static func makeWindow(summary: String, note: WorkMergeRequestEnded, prURL: URL?, actions: MergeRepairReviewActions?) -> NSWindow {
        let next = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 900, height: 600),
                            styleMask: [.titled, .closable, .resizable], backing: .buffered, defer: false)
        next.isReleasedWhenClosed = false
        next.title = "Automatic fix details"
        SecondaryWindowConfiguration.apply(to: next)
        next.contentViewController = NSHostingController(rootView: MergeRequestEndedDetails(
            summary: summary, note: note, prURL: prURL, actions: actions, close: { [weak next] in next?.close() }
        ))
        next.setContentSize(NSSize(width: 900, height: 600))
        next.contentView?.frame = NSRect(x: 0, y: 0, width: 900, height: 600)
        return next
    }

    static func show(summary: String, note: WorkMergeRequestEnded, prURL: URL?, actions: MergeRepairReviewActions?) {
        window?.close()
        let next = makeWindow(summary: summary, note: note, prURL: prURL, actions: actions)
        window = next
        next.center()
        next.makeKeyAndOrderFront(nil)
    }
}
