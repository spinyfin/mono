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

/// Pure staging contract for `"Put in terminal"`:
/// strips trailing CR/LF so a trailing newline never runs a command, normalizes internal CRLF,
/// extracts obvious fill-in placeholders, and sets `sendReturn = false` unconditionally.
struct TerminalStagePlan: Equatable, Sendable {
    let body: String
    let sendReturn: Bool
    let isMultiLine: Bool
    let placeholdersToFillIn: [String]

    static func make(for rawCommand: String) -> TerminalStagePlan {
        let normalized = rawCommand
            .replacingOccurrences(of: "\r\n", with: "\n")
            .replacingOccurrences(of: "\r", with: "\n")

        var scalars = normalized.unicodeScalars
        while let first = scalars.first, first == "\n" {
            scalars.removeFirst()
        }
        while let last = scalars.last, last == "\n" {
            scalars.removeLast()
        }
        let cleanBody = String(scalars)
        return TerminalStagePlan(
            body: cleanBody,
            sendReturn: false,
            isMultiLine: cleanBody.contains("\n"),
            placeholdersToFillIn: CommandPlaceholderDetector.detect(in: cleanBody)
        )
    }
}

struct StagedCommandNotice: Equatable, Sendable {
    let stepID: String
    let stepCode: String
    let snippetLabel: String
    let stagedBody: String
    let placeholders: [String]
    let isMultiLine: Bool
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
    @Published private(set) var hasRunningForegroundCommand: Bool = false
    @Published private(set) var runningForegroundPid: Int32 = 0
    @Published private(set) var rootShellPid: Int32 = 0
    @Published var stagedNotice: StagedCommandNotice?
    @Published var selectionPreview: SelectionQuestionPreview?
    @Published var transientHint: String?
    @Published var surfaceError: String?

    var onSettingsChanged: (() -> Void)?
    var onAutoCheckStepRequested: ((String) -> Void)?
    var onActiveStepLookup: (() -> RunbookStepDefinition)?

    private var hostView: RunbookGhosttyHostView?
    private var monitorTimer: Timer?
    private var armedStepIDForAutoCheck: String?
    private var returnKeyTimestamp: TimeInterval?
    private var pendingStageWork: Task<Void, Never>?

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

    func effectivePlacement(for design: RunbookDesign) -> TerminalPlacement {
        placementOverride ?? design.defaultTerminalPlacement
    }

    func setPlacement(_ placement: TerminalPlacement, for design: RunbookDesign) {
        if placement == design.defaultTerminalPlacement {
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

    /// True whenever a foreground child command is actively running inside the terminal,
    /// used to ask confirmation before closing the runbook window.
    var shouldConfirmWindowClose: Bool {
        hasRunningForegroundCommand
    }

    func ensureHostView() -> RunbookGhosttyHostView? {
        guard liveSurfaceEnabled else { return nil }
        if let existing = hostView, !existing.isTornDown {
            startProcessMonitorIfNeeded()
            return existing
        }

        let view = RunbookGhosttyHostView(
            workingDirectory: startingDirectory,
            surfaceCreationEnabled: liveSurfaceEnabled
        )
        view.onWorkingDirectoryChanged = { [weak self] pwd in
            guard let self, !pwd.isEmpty else { return }
            self.currentWorkingDirectory = Self.abbreviatePath(pwd)
            // macOS /etc/zshrc emits OSC 7 (PWD) from precmd right as the idle prompt appears,
            // when the login shell itself is the foreground process group leader.
            if let host = self.hostView {
                let pid = host.foregroundPid
                if pid > 0, (self.rootShellPid == 0 || Darwin.kill(self.rootShellPid, 0) != 0) {
                    self.rootShellPid = pid
                }
            }
        }
        view.onTitleChanged = { [weak self] title in
            if !title.isEmpty {
                self?.shellTitle = title
            }
        }
        view.onReturnKeyPressed = { [weak self] in
            self?.recordUserReturnKeypress()
        }
        view.onAskAboutSelectionRequested = { [weak self] selected in
            self?.openSelectionQuestionPreview(selectedText: selected)
        }
        view.onSurfaceFailure = { [weak self] msg in
            self?.surfaceError = msg
        }
        view.onShellExited = { [weak self] in
            self?.hasRunningForegroundCommand = false
            self?.transientHint = "Shell exited — hide and reopen Terminal to start a fresh login shell."
            self?.hostView?.tearDown()
            self?.hostView = nil
            self?.rootShellPid = 0
        }
        self.hostView = view
        startProcessMonitorIfNeeded()
        return view
    }

    /// Opens the terminal (if hidden) and types `rawCommand` at the prompt WITHOUT pressing Return.
    @discardableResult
    func putInTerminal(rawCommand: String, label: String, for step: RunbookStepDefinition) -> TerminalStagePlan {
        let plan = TerminalStagePlan.make(for: rawCommand)
        if !isOpen {
            isOpen = true
        }
        armedStepIDForAutoCheck = step.id
        transientHint = nil
        stagedNotice = StagedCommandNotice(
            stepID: step.id,
            stepCode: step.code,
            snippetLabel: label,
            stagedBody: plan.body,
            placeholders: plan.placeholdersToFillIn,
            isMultiLine: plan.isMultiLine
        )

        guard liveSurfaceEnabled, !plan.body.isEmpty else {
            return plan
        }

        pendingStageWork?.cancel()
        pendingStageWork = Task { @MainActor [weak self] in
            guard let self else { return }
            let host = self.ensureHostView()
            // Wait for a newly spawned login shell to attach and enable bracketed paste (?2004h)
            // so even multi-line scripts land cleanly in the prompt buffer without running any line.
            if let host {
                let age = ProcessInfo.processInfo.systemUptime - host.createdAtUptime
                if age < 0.55 || self.rootShellPid == 0 {
                    for _ in 0..<12 {
                        try? await Task.sleep(for: .milliseconds(50))
                        guard !Task.isCancelled else { return }
                        self.pollForegroundProcess()
                        if self.rootShellPid > 0,
                           (ProcessInfo.processInfo.systemUptime - host.createdAtUptime) >= 0.45 {
                            break
                        }
                    }
                }
                guard !Task.isCancelled else { return }
                host.stageTextWithoutReturn(plan.body)
            }
        }
        return plan
    }

    /// Stages the remote machine session command (e.g. `ssh bduff@horza`) at the prompt without running it.
    @discardableResult
    func prepareRemoteSession(_ spec: RemoteHostSessionSpec, currentStep: RunbookStepDefinition) -> TerminalStagePlan {
        putInTerminal(
            rawCommand: spec.sshCommand,
            label: "Session to \(spec.hostName)",
            for: currentStep
        )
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

    // MARK: - Foreground Process Monitor & Auto-Check

    private func recordUserReturnKeypress() {
        returnKeyTimestamp = ProcessInfo.processInfo.systemUptime
        stagedNotice = nil
        if armedStepIDForAutoCheck == nil, let step = onActiveStepLookup?() {
            armedStepIDForAutoCheck = step.id
        }
    }

    private func startProcessMonitorIfNeeded() {
        guard liveSurfaceEnabled, monitorTimer == nil else { return }
        let timer = Timer.scheduledTimer(withTimeInterval: 0.25, repeats: true) { [weak self] _ in
            Task { @MainActor [weak self] in
                self?.pollForegroundProcess()
            }
        }
        timer.tolerance = 0.05
        monitorTimer = timer
        pollForegroundProcess()
    }

    func pollForegroundProcess() {
        guard let hostView, !hostView.isTornDown else { return }
        let age = ProcessInfo.processInfo.systemUptime - hostView.createdAtUptime
        // Let /usr/bin/login and ~/.zshrc finish initial subshells before latching the idle login shell PID.
        guard age >= 0.48 else { return }

        let pid = hostView.foregroundPid
        guard pid > 0 else { return }

        if rootShellPid == 0 || Darwin.kill(rootShellPid, 0) != 0 {
            rootShellPid = pid
        }

        let wasRunning = hasRunningForegroundCommand
        let nowRunning = (pid != rootShellPid)
        runningForegroundPid = nowRunning ? pid : 0
        hasRunningForegroundCommand = nowRunning

        if nowRunning {
            // A real child process took the foreground; wait for it to return to rootShellPid.
            returnKeyTimestamp = nil
            stagedNotice = nil
            return
        }

        if wasRunning && !nowRunning {
            // Foreground command finished and returned to the login shell prompt!
            notifyCommandFinished()
            return
        }

        if let pressedAt = returnKeyTimestamp,
           (ProcessInfo.processInfo.systemUptime - pressedAt) >= 0.35,
           !nowRunning {
            returnKeyTimestamp = nil
            notifyCommandFinished()
        }
    }

    /// Test & simulation seam for verifying foreground-PID state transitions and auto-check triggers.
    func applyObservedForegroundPidForTesting(rootPid: Int32, currentPid: Int32) {
        self.rootShellPid = rootPid
        let wasRunning = hasRunningForegroundCommand
        let nowRunning = (currentPid > 0 && rootPid > 0 && currentPid != rootPid)
        self.runningForegroundPid = nowRunning ? currentPid : 0
        self.hasRunningForegroundCommand = nowRunning
        if wasRunning && !nowRunning {
            notifyCommandFinished()
        }
    }

    private func notifyCommandFinished() {
        guard autoCheckOnCommandFinish else { return }
        let stepID = armedStepIDForAutoCheck ?? onActiveStepLookup?().id
        guard let stepID else { return }
        onAutoCheckStepRequested?(stepID)
    }

    func tearDownForTermination() {
        pendingStageWork?.cancel()
        monitorTimer?.invalidate()
        monitorTimer = nil
        hasRunningForegroundCommand = false
        hostView?.tearDown()
        hostView = nil
    }
}
