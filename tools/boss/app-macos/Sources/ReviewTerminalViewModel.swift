import Foundation
import OSLog
import SwiftUI

@MainActor
final class ReviewTerminalViewModel: ObservableObject {
    enum State {
        case idle
        case loading(taskName: String)
        case ready(ReviewTerminalContent)
        case failed(String)
    }
    struct Step: Identifiable {
        let id = UUID()
        let name: String
        let started: Date
        var elapsed: TimeInterval?
        var failed = false
    }

    @Published var state: State = .idle
    @Published private(set) var steps: [Step] = []
    @Published private(set) var shellMessage: String?
    private(set) var shellHasOutput = false
    private(set) var requestID: String?
    private(set) var workItemID = ""
    var windowIsOpen = false
    var onPreparationStopped: (() -> Void)?
    private var started = Date()
    private var shellStart = Date()
    private var watchdog: Task<Void, Never>?
    private static let log = Logger(subsystem: "dev.spinyfin.bossmacapp", category: "terminal-open")

    func begin(workItemID: String, taskName: String) {
        close()
        self.workItemID = workItemID
        started = Date()
        state = .loading(taskName: taskName)
        steps = [Step(name: "Waiting for the engine", started: started)]
    }

    func bind(requestID: String?) {
        self.requestID = requestID
        record("requested")
        guard requestID != nil else {
            fail("Could not send the terminal request. Check the engine connection.")
            return
        }
        armWatchdog()
    }

    func progress(requestID: String?, workItemID: String, step: String, status: String, elapsedMS: UInt64, error: String?) {
        guard matches(requestID), self.workItemID == workItemID, case .loading = state else { return }
        record("\(step): \(status), step_elapsed_ms=\(elapsedMS)")
        if status == "started" {
            if let last = steps.indices.last, steps[last].elapsed == nil {
                steps[last].elapsed = Date().timeIntervalSince(steps[last].started)
            }
            steps.append(Step(name: step, started: Date()))
            armWatchdog()
        } else if let last = steps.indices.last, steps[last].name == step {
            steps[last].elapsed = Double(elapsedMS) / 1000
            steps[last].failed = status == "failed"
        }
        if let error { fail(error) }
    }

    func matches(_ requestID: String?) -> Bool {
        requestID != nil && self.requestID == requestID
    }

    func accept(_ content: ReviewTerminalContent, requestID: String?) -> Bool {
        guard matches(requestID), workItemID == content.workItemID, windowIsOpen,
              case .loading = state else { return false }
        watchdog?.cancel()
        record("workspace ready")
        state = .ready(content)
        return true
    }

    func fail(_ message: String, requestID: String? = nil) {
        guard requestID == nil || matches(requestID), case .loading = state else { return }
        watchdog?.cancel()
        record("failed: \(message)")
        state = .failed(message)
        onPreparationStopped?()
    }

    func preparationExpired() {
        fail("\(steps.last?.name ?? "Preparing terminal") has not finished after 10 minutes. Close this window and try again.")
    }

    private func armWatchdog() {
        watchdog?.cancel()
        watchdog = Task { [weak self] in
            do { try await Task.sleep(for: .seconds(600)) } catch { return }
            self?.preparationExpired()
        }
    }

    func close() {
        onPreparationStopped?()
        onPreparationStopped = nil
        watchdog?.cancel()
        requestID = nil
        state = .idle
        shellMessage = nil
        shellHasOutput = false
    }

    func shellStarted() {
        shellStart = Date()
        shellMessage = "Starting shell…"
        record("starting shell")
    }

    func shellElapsed(at date: Date) -> Int { max(0, Int(date.timeIntervalSince(shellStart))) }

    func observeShell(ready: Bool, hasOutput: Bool, surfaceFailure: String?, childExited: Bool = false, now: Date = Date()) {
        if childExited {
            shellFailed("The shell exited. Close this window and open Terminal again to retry.")
            return
        }
        guard !shellHasOutput else { return }
        if hasOutput {
            shellHasOutput = true
            shellMessage = nil
            record("first visible shell output, step_elapsed_ms=\(Int(now.timeIntervalSince(shellStart) * 1000))")
        } else if let surfaceFailure {
            shellFailed("The terminal pane failed to start: \(surfaceFailure)")
        } else if now.timeIntervalSince(shellStart) >= 15 {
            shellFailed(ready
                ? "The shell has produced no visible output after 15 seconds. Its startup may be stalled. You can press Return, or close this window and retry."
                : "The terminal pane has not started after 15 seconds. Close this window and retry.")
        }
    }

    func shellFailed(_ message: String) {
        guard shellMessage != message else { return }
        shellMessage = message
        record("shell: \(message)")
    }

    private func record(_ message: String) {
        Self.log.info("terminal open work_item=\(self.workItemID, privacy: .public) request=\(self.requestID ?? "unsent", privacy: .public) elapsed_ms=\(Int(Date().timeIntervalSince(self.started) * 1000)) \(message, privacy: .public)")
    }
}

struct TerminalPreparationStatus: View {
    let taskName: String
    let windowVisible: Bool
    let vm: ReviewTerminalViewModel

    var body: some View {
        Group {
            if windowVisible {
                TimelineView(.periodic(from: .now, by: 1)) { context in
                    let _ = HiddenWindowTimelineDiagnostics.reviewTerminalTicks += 1
                    preparationStack(now: context.date)
                }
            } else {
                preparationStack(now: Date())
            }
        }
        .navigationTitle("Terminal — \(taskName)")
    }

    private func preparationStack(now: Date) -> some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("Preparing terminal").font(.headline)
            ForEach(vm.steps) { step in
                HStack {
                    Image(systemName: step.failed ? "exclamationmark.triangle" : step.elapsed == nil ? "clock" : "checkmark")
                    Text(step.name)
                    Spacer()
                    Text("\(Int(step.elapsed ?? now.timeIntervalSince(step.started)))s").monospacedDigit()
                }
            }
        }
        .padding(24).frame(maxWidth: 650)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .foregroundStyle(.white).background(.black)
    }
}
