import SwiftUI

/// Hosts Split Workbench alongside the owner's real GhosttyKit terminal
/// in one of three user-selectable placements: `Below` (bottom dock), `Beside` (right split), or `Drawer`.
struct RunbookTerminalContainerView<Content: View>: View {
    @ObservedObject var store: RunbookStore
    @ObservedObject var terminal: RunbookTerminalController
    let content: Content

    init(
        store: RunbookStore,
        terminal: RunbookTerminalController,
        @ViewBuilder content: () -> Content
    ) {
        self.store = store
        self.terminal = terminal
        self.content = content()
    }

    @State private var dragStartHeight: CGFloat?
    @State private var dragStartWidth: CGFloat?

    var body: some View {
        let placement = terminal.effectivePlacement

        GeometryReader { geo in
            if !terminal.isOpen {
                content
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            } else {
                switch placement {
                case .below:
                    VStack(spacing: 0) {
                        content
                            .frame(maxWidth: .infinity, maxHeight: .infinity)
                        horizontalResizeSplitter(maxHeight: geo.size.height * 0.68)
                        RunbookTerminalPaneView(store: store, terminal: terminal)
                            .frame(height: min(max(180, terminal.bottomHeight), max(200, geo.size.height * 0.68)))
                    }

                case .beside:
                    HStack(spacing: 0) {
                        content
                            .frame(maxWidth: .infinity, maxHeight: .infinity)
                        verticalResizeSplitter(maxWidth: geo.size.width * 0.62)
                        RunbookTerminalPaneView(store: store, terminal: terminal)
                            .frame(width: min(max(340, terminal.sideWidth), max(360, geo.size.width * 0.62)))
                    }

                case .drawer:
                    ZStack(alignment: .bottom) {
                        content
                            .frame(maxWidth: .infinity, maxHeight: .infinity)

                        VStack(spacing: 0) {
                            horizontalResizeSplitter(maxHeight: geo.size.height * 0.72)
                            RunbookTerminalPaneView(store: store, terminal: terminal)
                                .frame(height: min(max(195, terminal.bottomHeight), max(210, geo.size.height * 0.72)))
                        }
                        .background(RunbookTheme.surfaceElevated)
                        .clipShape(RoundedRectangle(cornerRadius: 12))
                        .overlay(RoundedRectangle(cornerRadius: 12).strokeBorder(RunbookTheme.border, lineWidth: 1.2))
                        .shadow(color: .black.opacity(0.24), radius: 16, x: 0, y: -4)
                        .padding(.horizontal, 16)
                        .padding(.bottom, 10)
                    }
                }
            }
        }
    }

    private func horizontalResizeSplitter(maxHeight: CGFloat) -> some View {
        ZStack {
            Rectangle()
                .fill(RunbookTheme.surface)
                .frame(height: 8)
            Capsule()
                .fill(RunbookTheme.border)
                .frame(width: 38, height: 3)
        }
        .overlay(alignment: .top) { Divider() }
        .overlay(alignment: .bottom) { Divider() }
        .contentShape(Rectangle())
        .gesture(
            // Global space: the splitter itself moves during the drag.
            DragGesture(minimumDistance: 1, coordinateSpace: .global)
                .onChanged { value in
                    // The translation is measured from where the drag began, so apply it to that size.
                    let start = dragStartHeight ?? terminal.bottomHeight
                    dragStartHeight = start
                    let proposed = start - value.translation.height
                    terminal.bottomHeight = min(max(180, proposed), max(220, maxHeight))
                }
                .onEnded { _ in dragStartHeight = nil }
        )
        .accessibilityLabel("Resize terminal height")
    }

    private func verticalResizeSplitter(maxWidth: CGFloat) -> some View {
        ZStack {
            Rectangle()
                .fill(RunbookTheme.surface)
                .frame(width: 8)
            Capsule()
                .fill(RunbookTheme.border)
                .frame(width: 3, height: 38)
        }
        .overlay(alignment: .leading) { Divider() }
        .overlay(alignment: .trailing) { Divider() }
        .contentShape(Rectangle())
        .gesture(
            // Global space: the splitter itself moves during the drag.
            DragGesture(minimumDistance: 1, coordinateSpace: .global)
                .onChanged { value in
                    // The translation is measured from where the drag began, so apply it to that size.
                    let start = dragStartWidth ?? terminal.sideWidth
                    dragStartWidth = start
                    let proposed = start - value.translation.width
                    terminal.sideWidth = min(max(340, proposed), max(380, maxWidth))
                }
                .onEnded { _ in dragStartWidth = nil }
        )
        .accessibilityLabel("Resize terminal width")
    }
}

struct RunbookTerminalPaneView: View {
    @ObservedObject var store: RunbookStore
    @ObservedObject var terminal: RunbookTerminalController

    var body: some View {
        let activePlacement = terminal.effectivePlacement

        VStack(spacing: 0) {
            terminalHeaderBar(activePlacement: activePlacement)

            if let staged = terminal.stagedNotice {
                stagedCommandBanner(staged)
            }

            if let hint = terminal.transientHint {
                HStack(spacing: 7) {
                    Image(systemName: "info.circle")
                        .foregroundStyle(RunbookTheme.ownerInk)
                    Text(hint)
                        .font(.caption)
                        .foregroundStyle(RunbookTheme.ink)
                    Spacer()
                    Button("Dismiss") {
                        terminal.transientHint = nil
                    }
                    .controlSize(.mini)
                    .buttonStyle(.plain)
                }
                .padding(.horizontal, 12)
                .padding(.vertical, 6)
                .background(RunbookTheme.ownerWash)
            }

            if let preview = terminal.selectionPreview {
                selectionQuestionPreviewBar(preview)
            }

            Divider()

            ZStack {
                Color(nsColor: NSColor(srgbRed: 0.07, green: 0.08, blue: 0.11, alpha: 1.0))

                if terminal.liveSurfaceEnabled {
                    RunbookGhosttySurfaceView(controller: terminal)
                }

                if let err = terminal.surfaceError {
                    Text(err)
                        .font(.caption)
                        .foregroundStyle(.white.opacity(0.85))
                        .padding(12)
                }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
        }
        .accessibilityElement(children: .contain)
        .accessibilityLabel("Your private runbook terminal")
    }

    private func terminalHeaderBar(activePlacement: TerminalPlacement) -> some View {
        let compact = activePlacement == .beside
        return VStack(alignment: .leading, spacing: compact ? 5 : 0) {
            HStack(spacing: 8) {
                HStack(spacing: 5) {
                    Image(systemName: "terminal.fill")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(RunbookTheme.ink)
                    Text("Your Terminal")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(RunbookTheme.ink)
                }
                .fixedSize()

                Text(terminal.currentWorkingDirectory)
                    .font(RunbookTheme.monoFont)
                    .foregroundStyle(RunbookTheme.muted)
                    .lineLimit(1)
                    .truncationMode(.middle)

                if terminal.shell.state == .running {
                    HStack(spacing: 4) {
                        ProgressView()
                            .controlSize(.mini)
                        Text("Command running")
                            .font(.caption2.weight(.semibold))
                            .foregroundStyle(RunbookTheme.agentInk)
                    }
                    .padding(.horizontal, 7)
                    .padding(.vertical, 2)
                    .background(Capsule().fill(RunbookTheme.agentWash))
                    .fixedSize()
                } else if !compact {
                    Label("Private · Not read by agents or saved", systemImage: "lock.fill")
                        .font(.caption2)
                        .foregroundStyle(RunbookTheme.muted)
                        .lineLimit(1)
                        .fixedSize()
                }

                Spacer(minLength: 4)

                if !compact {
                    terminalActionControls
                }

                placementAndCloseControls(activePlacement: activePlacement)
            }

            if compact {
                VStack(alignment: .leading, spacing: 5) {
                    Label("Private · Not read by agents or saved", systemImage: "lock.fill")
                        .font(.caption2)
                        .foregroundStyle(RunbookTheme.muted)
                        .lineLimit(1)
                        .fixedSize()
                    ViewThatFits(in: .horizontal) {
                        HStack(spacing: 8) { terminalActionControls }
                        VStack(alignment: .leading, spacing: 5) { terminalActionControls }
                    }
                }
            }
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 6)
        .background(RunbookTheme.surface)
    }

    @ViewBuilder
    private var terminalActionControls: some View {
        if let remote = store.activeRunbook.remoteHostSession {
            Button {
                terminal.prepareRemoteSession(remote, currentStep: store.selectedStep)
            } label: {
                Label(remote.buttonLabel, systemImage: "network")
                    .font(.caption2.weight(.medium))
            }
            .controlSize(.mini)
            .buttonStyle(.bordered)
            .fixedSize()
            .help("Stages '\(remote.sshCommand)' at the prompt without pressing Return")
        }

        Toggle("Auto-check step", isOn: $terminal.autoCheckOnCommandFinish)
            .toggleStyle(.checkbox)
            .font(.caption2)
            .fixedSize()
            .help("Automatically run the active step's check after a command in this terminal finishes")

        Button {
            terminal.requestAskAboutCurrentSelection()
        } label: {
            Label("Ask about selection…", systemImage: "text.quote")
                .font(.caption2.weight(.medium))
        }
        .controlSize(.mini)
        .buttonStyle(.bordered)
        .fixedSize()
        .help("Select lines in the terminal, review exactly what will be sent, and ask a question about the step")
    }

    private func placementAndCloseControls(activePlacement: TerminalPlacement) -> some View {
        HStack(spacing: 6) {
            HStack(spacing: 2) {
                ForEach(TerminalPlacement.allCases) { place in
                    let isCurrent = activePlacement == place
                    Button {
                        terminal.setPlacement(place)
                    } label: {
                        Image(systemName: place.icon)
                            .font(.caption2)
                            .padding(.horizontal, 6)
                            .padding(.vertical, 3)
                            .background(
                                RoundedRectangle(cornerRadius: 5)
                                    .fill(isCurrent ? Color.accentColor.opacity(0.18) : Color.clear)
                            )
                            .foregroundStyle(isCurrent ? Color.accentColor : RunbookTheme.muted)
                    }
                    .buttonStyle(.plain)
                    .help("Place terminal: \(place.rawValue) (\(place.shortHint))")
                    .accessibilityLabel("Place terminal \(place.rawValue)")
                }
            }
            .padding(2)
            .background(RoundedRectangle(cornerRadius: 6).fill(RunbookTheme.ground))
            .overlay(RoundedRectangle(cornerRadius: 6).strokeBorder(RunbookTheme.border, lineWidth: 1))

            Button {
                terminal.isOpen = false
            } label: {
                Image(systemName: "xmark")
                    .font(.caption2.weight(.bold))
            }
            .controlSize(.mini)
            .buttonStyle(.bordered)
            .help("Hide terminal (shell session stays alive while moving between steps)")
            .accessibilityLabel("Hide terminal")
        }
        .fixedSize()
    }

    private func stagedCommandBanner(_ staged: StagedCommandNotice) -> some View {
        HStack(alignment: .center, spacing: 8) {
            Image(systemName: "keyboard")
                .font(.caption.weight(.semibold))
                .foregroundStyle(RunbookTheme.ownerInk)
            Text(Self.bannerText(staged))
                .font(.caption.weight(staged.placeholders.isEmpty ? .regular : .medium))
                .foregroundStyle(staged.placeholders.isEmpty ? RunbookTheme.ink : RunbookTheme.ownerInk)
            Spacer()
            if staged.readinessRefused {
                Button("Copy") { store.copyToPasteboard(staged.lines.joined(separator: "\n"), label: "Command") }
                    .controlSize(.mini)
            } else if staged.confirmation != nil {
                Button("Type it anyway") { terminal.typeNextLine() }
                    .controlSize(.mini)
            } else if staged.typedCount > 0 && staged.hasNextLine {
                Button("Put next line (\(staged.typedCount + 1) of \(staged.lines.count))") {
                    terminal.requestNextLine()
                }
                .controlSize(.mini)
            }
            Button("Dismiss") {
                terminal.dismissStagedNotice()
            }
            .controlSize(.mini)
            .buttonStyle(.plain)
            .foregroundStyle(RunbookTheme.muted)
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 6)
        .background(RunbookTheme.ownerWash)
    }

    private static func bannerText(_ staged: StagedCommandNotice) -> String {
        if let confirmation = staged.confirmation {
            return "Nothing typed for \(staged.stepCode). \(confirmation)"
        }
        if staged.typedCount == 0 {
            return "Waiting for the shell prompt before typing the command for \(staged.stepCode)."
        }
        let part = staged.lines.count > 1 ? "Line \(staged.typedCount) of \(staged.lines.count) typed" : "Typed at prompt"
        if !staged.placeholders.isEmpty {
            return "\(part) for \(staged.stepCode) (not run) — fill in \(staged.placeholders.joined(separator: ", ")) before pressing Return."
        }
        return "\(part) for \(staged.stepCode) (not run) — read it and press Return in the terminal to run."
    }

    private func selectionQuestionPreviewBar(_ preview: SelectionQuestionPreview) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack {
                Label("Review what will be sent for \(preview.stepCode) · \(preview.stepTitle)", systemImage: "eye.fill")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(RunbookTheme.approvalInk)
                Spacer()
                Text("Only this excerpt leaves your private terminal — remove any secrets first")
                    .font(.caption2)
                    .foregroundStyle(RunbookTheme.muted)
            }

            TextEditor(text: Binding(
                get: { terminal.selectionPreview?.selectedOutput ?? preview.selectedOutput },
                set: { terminal.selectionPreview?.selectedOutput = $0 }
            ))
            .font(RunbookTheme.monoFont)
            .frame(height: 54)
            .overlay(RoundedRectangle(cornerRadius: 6).strokeBorder(RunbookTheme.border, lineWidth: 1))

            HStack(spacing: 8) {
                TextField("Your question about this output…", text: Binding(
                    get: { terminal.selectionPreview?.question ?? preview.question },
                    set: { terminal.selectionPreview?.question = $0 }
                ))
                .textFieldStyle(.roundedBorder)
                .font(.caption)

                Button("Send Question") {
                    guard let current = terminal.selectionPreview else { return }
                    store.askQuestion(
                        on: current.stepID,
                        question: current.question,
                        selectedTerminalExcerpt: current.selectedOutput
                    )
                    store.selectStep(current.stepID)
                    terminal.cancelSelectionQuestion()
                }
                .controlSize(.small)
                .buttonStyle(.borderedProminent)

                Button("Cancel") {
                    terminal.cancelSelectionQuestion()
                }
                .controlSize(.small)
                .buttonStyle(.bordered)
            }
        }
        .padding(10)
        .background(RunbookTheme.approvalWash)
    }
}

/// Highlights `<placeholder>` and empty `VAR=''` tokens inside a command block so values
/// the owner must fill in are immediately obvious before running it.
struct HighlightedCommandTextView: View {
    let code: String

    var body: some View {
        Text(attributedCode)
            .font(RunbookTheme.monoFont)
            .textSelection(.enabled)
    }

    private var attributedCode: AttributedString {
        var attributed = AttributedString(code)
        attributed.foregroundColor = RunbookTheme.ink

        let patterns = [
            #"\b[A-Z][A-Z0-9_]{2,}=(?:''|"")"#,
            #"<([a-zA-Z][a-zA-Z0-9_.-]{1,36})>"#
        ]
        for pattern in patterns {
            guard let regex = try? NSRegularExpression(pattern: pattern) else { continue }
            let nsRange = NSRange(code.startIndex..<code.endIndex, in: code)
            for match in regex.matches(in: code, range: nsRange) {
                guard let stringRange = Range(match.range, in: code) else { continue }
                if stringRange.lowerBound > code.startIndex,
                   code[code.index(before: stringRange.lowerBound)] == "<" {
                    continue
                }
                if let lower = AttributedString.Index(stringRange.lowerBound, within: attributed),
                   let upper = AttributedString.Index(stringRange.upperBound, within: attributed) {
                    attributed[lower..<upper].foregroundColor = RunbookTheme.ownerInk
                    attributed[lower..<upper].backgroundColor = RunbookTheme.ownerWash
                    attributed[lower..<upper].inlinePresentationIntent = .stronglyEmphasized
                }
            }
        }
        return attributed
    }
}
