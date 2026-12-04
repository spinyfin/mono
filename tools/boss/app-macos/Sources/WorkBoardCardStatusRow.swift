import AppKit
import SwiftUI

extension WorkCardStatus.Tone {
    var color: Color {
        switch self {
        case .good: .green
        case .progress: .blue
        case .pending: .orange
        case .attention: .red
        case .neutral: .secondary
        }
    }
}

/// Status is always in CI / AI review / merge / worker / revision order.
/// Attention-state workers re-check engine liveness when their details open.
struct WorkBoardCardStatusRow: View, @MainActor Equatable {
    let statuses: [WorkCardStatus]
    var onCheckWorker: ((WorkCardStatus) -> Void)? = nil
    var onFocusAgent: (() -> Void)? = nil
    var onRevealFindings: (() -> Void)? = nil
    var onRevealRevision: (() -> Void)? = nil
    var onRevisionHover: ((Bool) -> Void)? = nil
    /// Optional counter for tooltip-bearing button body evaluations.
    var didEvaluateStatus: ((WorkCardStatus.Kind) -> Void)? = nil
    @State private var presented: WorkCardStatus.Kind?

    static func == (lhs: Self, rhs: Self) -> Bool { lhs.statuses == rhs.statuses }

    var body: some View {
        HStack(spacing: 12) {
            ForEach(statuses) { status in
                WorkBoardCardStatusButton(
                    status: status, isPresented: presented == status.id, presented: $presented,
                    onCheckWorker: onCheckWorker, onFocusAgent: onFocusAgent, onRevealFindings: onRevealFindings,
                    onRevealRevision: onRevealRevision, onRevisionHover: onRevisionHover,
                    didEvaluateStatus: didEvaluateStatus
                )
                .equatable()
            }
            Spacer(minLength: 0)
        }
    }
}

/// A live worker status changes frequently. Compare each icon separately so
/// rebuilding that status does not rebuild its siblings' native help modifiers.
/// Keep the row's shared popover selection; action closures follow the row's
/// existing equality convention and do not participate in rendering equality.
private struct WorkBoardCardStatusButton: View, @MainActor Equatable {
    let status: WorkCardStatus
    let isPresented: Bool
    @Binding var presented: WorkCardStatus.Kind?
    let onCheckWorker: ((WorkCardStatus) -> Void)?
    let onFocusAgent: (() -> Void)?
    let onRevealFindings: (() -> Void)?
    let onRevealRevision: (() -> Void)?
    let onRevisionHover: ((Bool) -> Void)?
    let didEvaluateStatus: ((WorkCardStatus.Kind) -> Void)?
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.status == rhs.status && lhs.isPresented == rhs.isPresented
    }

    var body: some View {
        let _ = didEvaluateStatus?(status.id)
        Button {
            presented = status.id
            if status.id == .worker || status.id == .ci { onCheckWorker?(status) }
        } label: {
            Image(systemName: status.symbol)
                .font(.system(size: 13, weight: .semibold))
                .foregroundStyle(status.tone.color)
                // The default layer pulse leaves filled enclosed glyphs visually static.
                // Pulse the whole symbol consistently for every progress status.
                .symbolEffect(.pulse.wholeSymbol, options: .repeating, isActive: status.tone == .progress && !reduceMotion)
                .overlay(alignment: .topTrailing) {
                    if let position = status.position {
                        Text(String(position)).font(.system(size: 8, weight: .bold))
                            .padding(2).background(.background, in: Circle()).offset(x: 5, y: -5)
                    }
                }
                .frame(width: 24, height: 18)
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .help(status.iconLabel)
        .accessibilityLabel(status.iconLabel)
        .accessibilityHint("Show status details")
        .popover(isPresented: Binding(
            get: { isPresented },
            set: { if !$0 { presented = nil } }
        )) {
            WorkCardStatusPopoverContent(
                status: status,
                onFocusAgent: onFocusAgent.map { action in { presented = nil; action() } },
                onRevealFindings: onRevealFindings.map { action in { presented = nil; action() } },
                onRevealRevision: onRevealRevision.map { action in { presented = nil; action() } }
            )
        }
        .onHover { hovering in
            if status.id == .revision && status.tone != .neutral { onRevisionHover?(hovering) }
        }
    }
}

struct WorkCardStatusPopoverContent: View {
    let status: WorkCardStatus
    var detailsExpanded: Bool = false
    var onFocusAgent: (() -> Void)? = nil
    var onRevealFindings: (() -> Void)? = nil
    var onRevealRevision: (() -> Void)? = nil

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            WorkCardStatusDetail(status: status, detailsExpanded: detailsExpanded)
            ForEach(status.blockerLinks, id: \.url) { blocker in
                Link(blocker.name, destination: blocker.url)
            }
            if status.checks.isEmpty {
                ForEach(status.builds, id: \.url) { build in
                    Link(build.name, destination: build.url)
                }
            }
            if let url = status.link {
                Link(status.linkTitle, destination: url)
            }
            if status.id == .worker, status.tone != .neutral, let onFocusAgent {
                Button("View agent", action: onFocusAgent)
            }
            if status.id == .aiReview, let onRevealFindings {
                Button("Read findings", action: onRevealFindings)
            }
            if status.id == .revision, status.tone != .neutral, let onRevealRevision {
                Button("Show revisions", action: onRevealRevision)
            }
        }
        .padding(14)
        .frame(width: status.findingDetails.isEmpty ? 320 : 360, alignment: .leading)
    }
}

extension WorkCardStatus.CheckItem {
    var markerSymbol: String {
        switch state {
        case .passed: "checkmark.circle.fill"
        case .failed: "xmark.circle.fill"
        case .pending: "clock"
        }
    }

    var markerColor: Color {
        switch state {
        case .passed: .green
        case .failed: .red
        case .pending: .secondary
        }
    }
}

/// Shared with the isolated capture fixture so it renders the actual popover content.
struct WorkCardStatusDetail: View {
    let status: WorkCardStatus
    @State private var showingDetails: Bool

    init(status: WorkCardStatus, detailsExpanded: Bool = false) {
        self.status = status
        _showingDetails = State(initialValue: detailsExpanded)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            popoverHeader
            if let findingSummary = status.findingSummary, !findingSummary.isEmpty {
                MergeGateFindingText(findingSummary, textStyle: .callout)
                    .foregroundStyle(.primary)
                    .textSelection(.enabled)
                    .fixedSize(horizontal: false, vertical: true)
            }
            if !status.findingDetails.isEmpty {
                DisclosureGroup("Show details", isExpanded: $showingDetails) {
                    ScrollView {
                        VStack(alignment: .leading, spacing: 6) {
                            ForEach(Array(status.findingDetails.enumerated()), id: \.offset) { _, line in
                                MergeGateFindingText(line, textStyle: .caption)
                                    .foregroundStyle(.primary)
                                    .textSelection(.enabled)
                                    .fixedSize(horizontal: false, vertical: true)
                                    .frame(maxWidth: .infinity, alignment: .leading)
                            }
                        }
                        .padding(.top, 4)
                        .padding(.trailing, 6)
                    }
                    .frame(maxHeight: 260)
                }
                .font(.caption.weight(.medium))
            }
            if status.workerCheck == .checking {
                HStack { ProgressView().controlSize(.small); Text("Checking…") }
            } else if case .failed(let message) = status.workerCheck {
                Text(message).font(.caption).foregroundStyle(.secondary)
            }
            if status.prCheck == .checking {
                HStack { ProgressView().controlSize(.small); Text("Refreshing checks…").font(.caption).foregroundStyle(.secondary) }
            } else if case .failed(let message) = status.prCheck {
                Text(message).font(.caption).foregroundStyle(.secondary)
            }
            if !status.checks.isEmpty {
                VStack(alignment: .leading, spacing: 6) {
                    ForEach(status.checks) { check in
                        HStack(alignment: .firstTextBaseline, spacing: 6) {
                            Image(systemName: check.markerSymbol)
                                .font(.system(size: 11, weight: .semibold))
                                .foregroundStyle(check.markerColor)
                            if let url = check.url {
                                Link(check.name, destination: url)
                                    .font(.caption)
                                    .lineLimit(1)
                                    .truncationMode(.middle)
                            } else {
                                Text(check.name)
                                    .font(.caption)
                                    .lineLimit(1)
                                    .truncationMode(.middle)
                            }
                            Spacer(minLength: 4)
                            Text(check.statusLabel)
                                .font(.caption)
                                .foregroundStyle(check.state == .failed ? Color.red : Color.secondary)
                        }
                    }
                }
                if let note = status.footerNote, !note.isEmpty {
                    Text(note).font(.caption).foregroundStyle(.secondary)
                }
            } else if status.workerCheck != .checking && !status.detail.isEmpty && status.detail != status.summary {
                Text(status.detail)
                    .font(.caption)
                    .foregroundStyle(status.findingSummary == nil ? .primary : .secondary)
                    .textSelection(.enabled)
                    .fixedSize(horizontal: false, vertical: true)
            }
            if let blocker = status.distinctBlocker {
                Divider()
                VStack(alignment: .leading, spacing: 4) {
                    Label(blocker.text, systemImage: blocker.symbol)
                        .font(.caption)
                        .foregroundStyle(blocker.tone.color)
                    ForEach(blocker.builds, id: \.url) { build in
                        Link(build.name, destination: build.url)
                            .font(.caption)
                    }
                }
            }
        }
    }

    private var headerTitle: String {
        status.workerCheck == .checking ? "Worker" : status.popoverTitle ?? status.summary
    }

    static func headerAvatar(for status: WorkCardStatus) -> NSImage? {
        guard status.id == .worker, let persona = status.workerPersona else { return nil }
        return TrekIconAssets.portrait(forPersona: persona)
    }

    @ViewBuilder
    private var popoverHeader: some View {
        if let nsImage = Self.headerAvatar(for: status) {
            HStack(alignment: .center, spacing: 8) {
                Image(nsImage: nsImage)
                    .resizable()
                    .interpolation(.none)
                    .aspectRatio(contentMode: .fit)
                    .frame(width: 24, height: 24)
                    .clipShape(RoundedRectangle(cornerRadius: 4, style: .continuous))
                    .accessibilityHidden(true)
                Text(headerTitle)
                    .font(.headline)
                    .foregroundStyle(status.tone.color)
            }
        } else {
            Label(headerTitle, systemImage: status.symbol)
                .font(.headline)
                .foregroundStyle(status.tone.color)
        }
    }
}
