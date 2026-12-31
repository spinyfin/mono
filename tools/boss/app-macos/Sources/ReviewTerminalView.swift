import AppKit
import SwiftUI

/// Value type passed to the `"review-terminal"` Window to carry the
/// workspace details once the engine has finished leasing and setting up
/// the PR branch checkout.
struct ReviewTerminalContent: Codable, Hashable, Identifiable {
    let workItemID: String
    let workspacePath: String
    /// `Some` for a fresh PR-branch workspace leased just for this window
    /// (the Review/Done-lane flow) — released when the window closes.
    /// `nil` for a Doing-lane live-execution workspace, whose lease is
    /// owned by the running worker and must be left untouched.
    let leaseID: String?
    /// Human-readable task name, e.g. "Fix the fencer scraper".
    var taskName: String?
    /// Per-product numeric short id shown in the terminal title.
    var taskShortID: Int?

    var id: String { workItemID }

    /// Formatted window title: "Terminal — <name>" when the task name is
    /// available; falls back to just "Terminal" when it is not.
    var windowTitle: String {
        if let name = taskName, !name.isEmpty {
            return "Terminal \u{2014} \(name)"
        }
        return "Terminal"
    }
}

/// Full-window terminal opened from a Review-column card's terminal
/// button. Shows timed preparation steps immediately when clicked; transitions
/// to a live Ghostty surface once the engine finishes leasing the
/// workspace and checking out the PR branch.
///
/// State transitions: idle → loading (click) → ready or failed (engine response).
/// Lease lifecycle: the engine holds the lease while the window is open.
/// The outer onDisappear releases it if the window closes after becoming
/// ready, or no-ops if still loading (ChatViewModel's reviewTerminalReady
/// handler releases the lease in that case).
struct ReviewTerminalView: View {
    @EnvironmentObject private var chatModel: ChatViewModel

    var body: some View {
        ReviewTerminalWindowHost(model: chatModel).equatable()
    }
}

private struct ReviewTerminalWindowHost: View, @MainActor Equatable {
    let model: ChatViewModel
    @StateObject private var scope: WindowScopedModel

    init(model: ChatViewModel) {
        self.model = model
        _scope = StateObject(wrappedValue: WindowScopedModel(model: model))
    }

    var body: some View {
        ReviewTerminalWindowContent()
            .environmentObject(scope)
            .background(
                WindowVisibilityProbe { visible in scope.setWindowVisible(visible) }
                    .frame(width: 0, height: 0)
                    .allowsHitTesting(false)
            )
    }

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.model === rhs.model
    }
}

private struct ReviewTerminalWindowContent: View {
    @EnvironmentObject private var vm: ReviewTerminalViewModel
    @EnvironmentObject private var windowModel: WindowScopedModel
    private var chatModel: ChatViewModel { windowModel.model }

    var body: some View {
        ZStack {
            switch vm.state {
            case .idle:
                Color(nsColor: .black)
            case .loading(let taskName):
                TerminalPreparationStatus(taskName: taskName)
            case .failed(let message):
                Text(message)
                    .textSelection(.enabled)
                    .foregroundStyle(.white)
                    .padding(24)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .background(.black)
            case .ready(let content):
                ReviewTerminalSurface(content: content)
                    .id(vm.requestID)
                    .navigationTitle(content.windowTitle)
            }
        }
        .onAppear {
            vm.windowIsOpen = true
        }
        .onDisappear {
            vm.windowIsOpen = false
            if case .ready(let content) = vm.state, let leaseID = content.leaseID {
                chatModel.releaseReviewTerminal(leaseID: leaseID)
            }
            vm.close()
        }
    }
}

/// NSViewRepresentable wrapper that hosts the Ghostty surface for the
/// review terminal. Creates a fresh `TerminalPaneSession` each time the
/// view is constructed (i.e. once per window open).
private struct ReviewTerminalSurface: View {
    let content: ReviewTerminalContent
    @EnvironmentObject private var vm: ReviewTerminalViewModel
    @StateObject private var session: TerminalPaneSession

    init(content: ReviewTerminalContent) {
        self.content = content
        let spec = TerminalLaunchSpec(
            fontSize: 12.0,
            workingDirectory: content.workspacePath,
            initialInput: ""
        )
        _session = StateObject(wrappedValue: TerminalPaneSession(
            id: "review-terminal-\(content.workItemID)",
            role: .boss,
            launchSpec: spec
        ))
    }

    var body: some View {
        GhosttyTerminalView(
            runtime: GhosttyRuntime.shared,
            session: session,
            launchSpec: session.launchSpec,
            paneMonitorEnabled: false
        )
        .background(Color(nsColor: .black))
        .overlay(alignment: .top) {
            if let message = vm.shellMessage {
                TimelineView(.periodic(from: .now, by: 1)) { context in
                    Text(message == "Starting shell…" ? "Starting shell… \(vm.shellElapsed(at: context.date))s" : message)
                        .textSelection(.enabled).padding(12)
                        .frame(maxWidth: .infinity).background(.black.opacity(0.9)).foregroundStyle(.white)
                }
            }
        }
        .task {
            vm.shellStarted()
            while !Task.isCancelled {
                vm.observeShell(ready: session.terminalReady, hasOutput: session.hostView?.hasVisibleOutput == true,
                                surfaceFailure: session.surfaceFailure, childExited: session.childExited)
                if vm.shellHasOutput { break }
                try? await Task.sleep(for: .milliseconds(500))
            }
        }
        .onChange(of: session.childExited) { _, exited in
            if exited { vm.shellFailed("The shell exited. Close this window and open Terminal again to retry.") }
        }
    }
}
