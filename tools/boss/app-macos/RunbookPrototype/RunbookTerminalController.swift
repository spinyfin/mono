import AppKit
import Darwin
import Foundation
import SwiftUI

enum CommandPlaceholderDetector {
    /// Detects values the owner must fill in before running a command:
    /// `<placeholder>` tokens and empty `VAR=''` or `VAR=""` environment assignments.
    static func detect(in command: String) -> [String] {
        var found: [String] = []
        var seen = Set<String>()

        // 1. Empty assignments like BUDGET_AMOUNT='' or CONFIRM=""
        if let emptyVarRegex = try? NSRegularExpression(pattern: #"\b([A-Z][A-Z0-9_]{2,})=(?:''|"")"#) {
            let nsRange = NSRange(command.startIndex..<command.endIndex, in: command)
            for match in emptyVarRegex.matches(in: command, range: nsRange) {
                if let r = Range(match.range(at: 1), in: command) {
                    let token = "\(command[r])='…'"
                    if seen.insert(token).inserted {
                        found.append(token)
                    }
                }
            }
        }

        // 2. Angle-bracket placeholders like <host>, <path-to-cert.p12>, <build>
        // Ignore shell redirections like <<'PY', <<'EOF', >&2, <=, >=
        if let angleRegex = try? NSRegularExpression(pattern: #"<([a-zA-Z][a-zA-Z0-9_.-]{1,36})>"#) {
            let nsRange = NSRange(command.startIndex..<command.endIndex, in: command)
            for match in angleRegex.matches(in: command, range: nsRange) {
                if let full = Range(match.range(at: 0), in: command) {
                    // Skip heredoc markers like <<'PY' (already excluded because of quotes, double check preceding '<')
                    if full.lowerBound > command.startIndex {
                        let prev = command[command.index(before: full.lowerBound)]
                        if prev == "<" { continue }
                    }
                    let token = String(command[full])
                    if seen.insert(token).inserted {
                        found.append(token)
                    }
                }
            }
        }

        return found
    }
}

/// Pure staging contract for `"Put in terminal"`: what may reach the terminal, one line at a time.
///
/// The terminal turns a line break into Return whenever the program in it has not enabled bracketed
/// paste, so no payload ever contains one, or any other control or invisible formatting character.
struct TerminalStagePlan: Equatable, Sendable {
    /// One payload per press. Backslash continuations are already joined.
    let lines: [String]
    /// Set when nothing may be typed at all.
    let refusal: String?
    let placeholdersToFillIn: [String]

    static func make(for rawCommand: String) -> TerminalStagePlan {
        let normalized = rawCommand
            .replacingOccurrences(of: "\r\n", with: "\n")
            .replacingOccurrences(of: "\r", with: "\n")
        let body = normalized.trimmingCharacters(in: .newlines)

        var lines: [String] = []
        var pending = ""
        for line in body.split(separator: "\n", omittingEmptySubsequences: false) {
            // An odd number of trailing backslashes continues onto the next line, as in the shell.
            if line.reversed().prefix(while: { $0 == "\\" }).count % 2 == 1 {
                pending += line.dropLast()
            } else {
                lines.append(pending + line)
                pending = ""
            }
        }
        if !pending.isEmpty { lines.append(pending) }

        let unsafe = lines.contains { line in
            line.unicodeScalars.contains {
                switch $0.properties.generalCategory {
                case .control, .format, .lineSeparator, .paragraphSeparator: true
                default: false
                }
            }
        }
        if unsafe {
            return TerminalStagePlan(
                lines: [],
                refusal: "This command contains a tab, control or invisible character, so it was not typed. Copy it and check it first.",
                placeholdersToFillIn: [])
        }
        return TerminalStagePlan(
            lines: body.isEmpty ? [] : lines,
            refusal: nil,
            placeholdersToFillIn: CommandPlaceholderDetector.detect(in: body))
    }
}

struct StagedCommandNotice: Equatable, Sendable {
    let stepID: String
    let stepCode: String
    let snippetLabel: String
    let lines: [String]
    let placeholders: [String]
    /// False for the remote session command, which belongs to the runbook rather than a step.
    var checksStep = true
    /// Lines already typed at the prompt.
    var typedCount = 0
    /// Whether the first line went into a running program (a remote session) rather than the shell.
    var startedInProgram = false
    /// Why the next line is waiting for the owner's go-ahead, if it is.
    var confirmation: String?
    var readinessRefused = false
    /// The prompt the last line was typed at.
    var typedAtPrompt = 0

    var hasNextLine: Bool { typedCount < lines.count }
}

struct SelectionQuestionPreview: Equatable, Identifiable, Sendable {
    let id = UUID()
    let stepID: String
    let stepCode: String
    let stepTitle: String
    var selectedOutput: String
    var question: String
}

@MainActor
final class RunbookTerminalController: ObservableObject {
    let liveSurfaceEnabled: Bool
    let startingDirectory: String

    @Published var isOpen: Bool = false {
        didSet {
            if !isOpen {
                hostView?.setLogicalVisible(false)
            } else {
                hostView?.setLogicalVisible(true)
            }
            onSettingsChanged?()
        }
    }
    @Published var placementOverride: TerminalPlacement? = nil {
        didSet { onSettingsChanged?() }
    }
    @Published var autoCheckOnCommandFinish: Bool = true {
        didSet { onSettingsChanged?() }
    }
    @Published var bottomHeight: CGFloat = 265
    @Published var sideWidth: CGFloat = 470

    @Published private(set) var currentWorkingDirectory: String
    @Published private(set) var shellTitle: String = "Login shell"
    @Published private(set) var shell = ShellStateTracker()
    @Published private(set) var stagedNotice: StagedCommandNotice?
    @Published var selectionPreview: SelectionQuestionPreview?
    @Published var transientHint: String?
    @Published var surfaceError: String?

    var onSettingsChanged: (() -> Void)?
    var onAutoCheckStepRequested: ((String, Int) -> Void)?
    var onActiveStepLookup: (() -> RunbookStepDefinition)?

    private var hostView: RunbookGhosttyHostView?
    private var monitorTimer: Timer?
    /// The step whose command was last actually typed into the terminal.
    private var armedStepIDForAutoCheck: String?
    /// Steps with a multi-line command only partly typed. A successful exit cannot check these.
    private var unfinishedStepIDs: Set<String> = []
    private var pendingStageWork: Task<Void, Never>?
    private var shellHook: RunbookShellHook?
    private var surfaceStarted = false
    /// The prompt this terminal last typed a line at, across stagings.
    private var lastTypedPromptSerial: Int?
    /// Replaces the live surface in verification, so the emitted payloads can be inspected.
    var emitOverride: ((String) -> Void)?
    /// How long a press waits for the shell's first prompt before refusing typing.
    var readinessWait: Duration = .seconds(5)

    init(liveSurfaceEnabled: Bool = true, startingDirectory: String? = nil) {
        self.liveSurfaceEnabled = liveSurfaceEnabled
        let resolvedDir = startingDirectory ?? Self.sensibleStartingDirectory()
        self.startingDirectory = resolvedDir
        self.currentWorkingDirectory = Self.abbreviatePath(resolvedDir)
    }

    static func sensibleStartingDirectory() -> String {
        let fm = FileManager.default
        if let workspace = ProcessInfo.processInfo.environment["BUILD_WORKSPACE_DIRECTORY"],
           !workspace.isEmpty {
            var isDir: ObjCBool = false
            if fm.fileExists(atPath: workspace, isDirectory: &isDir), isDir.boolValue {
                return workspace
            }
        }
        return fm.homeDirectoryForCurrentUser.path
    }

    static func abbreviatePath(_ path: String) -> String {
        let home = FileManager.default.homeDirectoryForCurrentUser.path
        if path == home { return "~" }
        if path.hasPrefix(home + "/") {
            return "~" + path.dropFirst(home.count)
        }
        return path
    }

    var effectivePlacement: TerminalPlacement {
        placementOverride ?? .below
    }

    func setPlacement(_ placement: TerminalPlacement) {
        if placement == .below {
            placementOverride = nil
        } else {
            placementOverride = placement
        }
        if !isOpen {
            isOpen = true
        }
    }

    func toggleOpen() {
        isOpen.toggle()
    }

    /// Closing asks unless the shell has reported that it is idle at its primary prompt.
    var shouldConfirmWindowClose: Bool {
        readShellEvents()
        return surfaceStarted && shell.state != .atPrompt
    }

    func ensureHostView() -> RunbookGhosttyHostView? {
        guard liveSurfaceEnabled else { return nil }
        if let existing = hostView, !existing.isTornDown {
            startProcessMonitorIfNeeded()
            return existing
        }

        shell = ShellStateTracker()
        lastTypedPromptSerial = nil
        armedStepIDForAutoCheck = nil
        shellHook = try? RunbookShellHook()
        let view = RunbookGhosttyHostView(
            workingDirectory: startingDirectory,
            environment: shellHook?.environment ?? [:],
            surfaceCreationEnabled: liveSurfaceEnabled
        )
        surfaceStarted = true
        view.onWorkingDirectoryChanged = { [weak self] pwd in
            guard let self, !pwd.isEmpty else { return }
            self.currentWorkingDirectory = Self.abbreviatePath(pwd)
        }
        view.onTitleChanged = { [weak self] title in
            if !title.isEmpty {
                self?.shellTitle = title
            }
        }
        view.onAskAboutSelectionRequested = { [weak self] selected in
            self?.openSelectionQuestionPreview(selectedText: selected)
        }
        view.onSurfaceFailure = { [weak self] msg in
            self?.surfaceError = msg
        }
        view.onShellExited = { [weak self] in
            self?.surfaceStarted = false
            self?.armedStepIDForAutoCheck = nil
            self?.transientHint = "Shell exited — hide and reopen Terminal to start a fresh login shell."
            self?.hostView?.tearDown()
            self?.hostView = nil
            self?.shellHook = nil
        }
        self.hostView = view
        startProcessMonitorIfNeeded()
        return view
    }

    /// Opens the terminal (if hidden) and types the first line of `rawCommand` WITHOUT pressing Return.
    @discardableResult
    func putInTerminal(rawCommand: String, label: String, for step: RunbookStepDefinition) -> TerminalStagePlan {
        stage(rawCommand: rawCommand, label: label, for: step, checksStep: true)
    }

    /// Types the remote machine session command (e.g. `ssh bduff@horza`) without running it. No
    /// step is armed: the session belongs to the runbook, not to one step.
    @discardableResult
    func prepareRemoteSession(_ spec: RemoteHostSessionSpec, currentStep: RunbookStepDefinition) -> TerminalStagePlan {
        stage(rawCommand: spec.sshCommand, label: "Session to \(spec.hostName)", for: currentStep, checksStep: false)
    }

    private func stage(
        rawCommand: String, label: String, for step: RunbookStepDefinition, checksStep: Bool
    ) -> TerminalStagePlan {
        let plan = TerminalStagePlan.make(for: rawCommand)
        if !isOpen {
            isOpen = true
        }
        transientHint = plan.refusal
        pendingStageWork?.cancel()
        // A new staging abandons whatever was left of a partly typed command.
        disarmIfUnfinished()
        guard !plan.lines.isEmpty else {
            stagedNotice = nil
            return plan
        }
        stagedNotice = StagedCommandNotice(
            stepID: step.id,
            stepCode: step.code,
            snippetLabel: label,
            lines: plan.lines,
            placeholders: plan.placeholdersToFillIn,
            checksStep: checksStep
        )
        requestNextLine()
        return plan
    }

    func dismissStagedNotice() {
        pendingStageWork?.cancel()
        disarmIfUnfinished()
        stagedNotice = nil
    }

    /// Forgets everything staged, including which steps are partly typed.
    func resetStaging() {
        dismissStagedNotice()
        armedStepIDForAutoCheck = nil
        unfinishedStepIDs = []
    }

    private func disarmIfUnfinished() {
        if let armed = armedStepIDForAutoCheck, unfinishedStepIDs.contains(armed) {
            armedStepIDForAutoCheck = nil
        }
    }

    /// Types the next line once the shell reports a prompt for it; otherwise asks first.
    func requestNextLine() {
        guard let notice = stagedNotice, notice.hasNextLine, liveSurfaceEnabled || emitOverride != nil else {
            return
        }
        if ensureHostView() == nil, emitOverride == nil { return }
        pendingStageWork?.cancel()
        readShellEvents()
        if shell.state == .unknown {
            // A new shell is still loading its startup files.
            pendingStageWork = Task { @MainActor [weak self] in
                let clock = ContinuousClock()
                guard let deadline = self.map({ clock.now + $0.readinessWait }) else { return }
                while let self, self.shell.state == .unknown, clock.now < deadline {
                    try? await Task.sleep(for: .milliseconds(50))
                    guard !Task.isCancelled else { return }
                    self.readShellEvents()
                }
                guard !Task.isCancelled else { return }
                self?.typeNextLineIfSafe()
            }
        } else {
            typeNextLineIfSafe()
        }
    }

    private func typeNextLineIfSafe() {
        guard var notice = stagedNotice, notice.hasNextLine else { return }
        switch shell.state {
        case .atPrompt, .continuation:
            if notice.typedCount > 0, shell.promptSerial == notice.typedAtPrompt {
                transientHint = "Press Return in the terminal to run the previous line first."
            } else if notice.typedCount == 0, shell.state == .continuation {
                ask("The shell is still waiting for the rest of an earlier command.")
            } else if notice.typedCount == 0, shell.promptSerial == lastTypedPromptSerial {
                ask("An earlier command is already typed at this prompt.")
            } else {
                typeNextLine()
            }
        case .running:
            ask("A program is running in the terminal. Type into it only if it is the session this command is meant for.")
        case .unknown:
            notice.readinessRefused = true
            ask("The shell did not report a ready prompt. Nothing was typed. Copy the command instead.")
        }

        func ask(_ reason: String) {
            notice.confirmation = reason
            stagedNotice = notice
        }
    }

    /// Types the next line. Called directly only when the owner answers the confirmation.
    func typeNextLine() {
        guard var notice = stagedNotice, notice.hasNextLine, !notice.readinessRefused,
              shell.state != .unknown else { return }
        let line = notice.lines[notice.typedCount]
        if !line.isEmpty {
            if let emitOverride {
                emitOverride(line)
            } else {
                hostView?.stageTextWithoutReturn(line)
            }
        }
        if notice.typedCount == 0 {
            notice.startedInProgram = shell.state == .running
        }
        // A later line typed while the previous one is still running at the shell: the next exit
        // status belongs to that earlier line, so it cannot stand for the whole command.
        let overtakesRunningLine = shell.state == .running && notice.typedCount > 0 && !notice.startedInProgram
        notice.typedCount += 1
        armStepCheck(for: notice, overtakesRunningLine: overtakesRunningLine)
        notice.typedAtPrompt = shell.promptSerial
        lastTypedPromptSerial = shell.promptSerial
        notice.confirmation = nil
        transientHint = nil
        stagedNotice = notice
    }

    private func armStepCheck(for notice: StagedCommandNotice, overtakesRunningLine: Bool) {
        guard notice.checksStep else {
            armedStepIDForAutoCheck = nil
            return
        }
        if notice.hasNextLine || overtakesRunningLine {
            unfinishedStepIDs.insert(notice.stepID)
        } else {
            unfinishedStepIDs.remove(notice.stepID)
        }
        armedStepIDForAutoCheck = overtakesRunningLine ? nil : notice.stepID
    }

    func requestAskAboutCurrentSelection() {
        if let selected = hostView?.readSelectedText() {
            openSelectionQuestionPreview(selectedText: selected)
        } else {
            transientHint = "Select the terminal lines you want to ask about first — nothing is read from your terminal unless you highlight it."
        }
    }

    func openSelectionQuestionPreview(selectedText: String, for explicitStep: RunbookStepDefinition? = nil) {
        let trimmed = selectedText.trimmingCharacters(in: .newlines)
        guard !trimmed.isEmpty else {
            transientHint = "Select some terminal output first."
            return
        }
        guard let step = explicitStep ?? onActiveStepLookup?() else { return }
        transientHint = nil
        selectionPreview = SelectionQuestionPreview(
            stepID: step.id,
            stepCode: step.code,
            stepTitle: step.title,
            selectedOutput: trimmed,
            question: "What does this output mean for \(step.code)?"
        )
    }

    func cancelSelectionQuestion() {
        selectionPreview = nil
    }

    // MARK: - Shell State & Auto-Check

    private func startProcessMonitorIfNeeded() {
        guard liveSurfaceEnabled, monitorTimer == nil else { return }
        let timer = Timer.scheduledTimer(withTimeInterval: 0.25, repeats: true) { [weak self] _ in
            Task { @MainActor [weak self] in
                self?.readShellEvents()
            }
        }
        timer.tolerance = 0.05
        monitorTimer = timer
    }

    func readShellEvents() {
        guard let shellHook else { return }
        shellHook.newEvents().forEach(applyShellEvent)
    }

    func applyShellEvent(_ event: Substring) {
        surfaceStarted = true
        if shell.apply(event) {
            notifyCommandFinished()
        }
        // The banner goes once every line has been typed and the owner has submitted the last one.
        if event == "submitted", stagedNotice?.hasNextLine == false {
            stagedNotice = nil
        }
    }

    /// Attributes a finished command to a step. The shell reports no command text, so only a step
    /// whose command was typed here can be failed; success may also check the selected step.
    private func notifyCommandFinished() {
        guard let exitCode = shell.lastExitCode else { return }
        let armed = armedStepIDForAutoCheck
        if exitCode != 0 {
            armedStepIDForAutoCheck = nil
            // Do not offer the rest of a command whose earlier line failed.
            if let notice = stagedNotice, notice.stepID == armed, notice.typedCount > 0, notice.hasNextLine {
                stagedNotice = nil
            }
            guard autoCheckOnCommandFinish else { return }
            transientHint = armed == nil
                ? "Command failed with exit code \(exitCode). No step was changed."
                : "Command failed with exit code \(exitCode). No simulated check ran."
            if let armed {
                onAutoCheckStepRequested?(armed, exitCode)
            }
            return
        }
        // The selected-step fallback never applies while a command is still waiting to be typed.
        let fallback = stagedNotice?.hasNextLine == true ? nil : onActiveStepLookup?().id
        let target = armed ?? fallback
        if let target, !unfinishedStepIDs.contains(target) {
            armedStepIDForAutoCheck = nil
            guard autoCheckOnCommandFinish else { return }
            transientHint = "Command succeeded (exit code 0). Step checks are simulated."
            onAutoCheckStepRequested?(target, exitCode)
        } else if autoCheckOnCommandFinish {
            transientHint = "Command succeeded (exit code 0). No step was checked: its command has not all run."
        }
    }

    func tearDownForTermination() {
        pendingStageWork?.cancel()
        monitorTimer?.invalidate()
        monitorTimer = nil
        surfaceStarted = false
        hostView?.tearDown()
        hostView = nil
        shellHook = nil
    }
}
