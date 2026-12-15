import AppKit
import SwiftUI
import UpdateCore

/// Quiet captures of the real operational views, with engine-shaped fixtures.
@MainActor
enum BossCIHealthCapture {
    private static var window: NSWindow?

    static func start(path: String, state: String, updateModel: UpdateModel) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        let model = ChatViewModel(paths: BossEnginePaths.production())
        let now = Int(Date().timeIntervalSince1970)
        let exhausted = state.contains("exhausted")
        let fallback = state.contains("fallback")
        var condition = EngineCondition(
            kind: "ci_infrastructure_failure", scopeKind: "host", scopeTarget: "gravitas-3",
            sinceEpochS: now - 240, lastSeenEpochS: now - 60,
            evidence: "Disk full across two open PRs on buildkite/mono/bazel-build-test. Latest log: No space left on device.",
            recommendedHandling: exhausted ? "Inspect the host and latest job result; a manual retry is allowed."
                : "Wait for the automatic Buildkite retry; no code fix is needed.",
            ownerActionRequired: exhausted,
            handlingSummary: exhausted ? "Automatic CI repair exhausted — manual intervention required"
                : fallback ? "No action needed — automatic CI repair fallback in progress"
                : "No action needed — retrying",
            checks: ["buildkite/mono/bazel-build-test"], affectedPRCount: 2,
            coordinatorExplanation: "The build host ran out of disk; the failure is unrelated to the code change."
        )
        let stalled = state.contains("stall")
        if stalled {
            condition = EngineCondition(
                kind: "ci_stalled", scopeKind: "queue", scopeTarget: "ci",
                sinceEpochS: now - 1800, lastSeenEpochS: now,
                evidence: "Three open PRs waiting on required checks with no check or job state change for 30 minutes after automatic retries.",
                recommendedHandling: "Inspect CI provider and runner status. The condition clears when any check moves.",
                ownerActionRequired: !state.contains("before"),
                handlingSummary: state.contains("before") ? ""
                    : "CI has stopped moving across multiple PRs — inspect provider and runner health")
        }
        model.engineConditionsEnabled = !state.contains("disabled")
        model.engineConditions = state.contains("empty") || state.contains("disabled") ? [] : [condition]
        if state.contains("multiple") {
            let other = EngineCondition(kind: condition.kind, scopeKind: "host", scopeTarget: "gravitas-4",
                sinceEpochS: now - 120, lastSeenEpochS: now, evidence: "Worker disconnected during build.",
                recommendedHandling: "Wait for automatic retry.", handlingSummary: "No action needed — retrying",
                checks: ["buildkite/mono/integrity-bazel"], affectedPRCount: 1)
            model.engineConditions.append(other)
        }
        model.engineAnthropicApiKeyPresent = true
        let classification = WorkCiFailureClassification(
            id: "capture", checkName: "buildkite/mono/bazel-build-test", buildId: nil,
            jobId: "job", host: "gravitas-3", verdict: "infra",
            decision: exhausted ? "fallback_retry_limit" : fallback ? "fallback_retry_failed" : "retried", matchedSignature: "disk_full",
            signalLabel: "Disk full", sameHostRetry: false, automaticRemediesExhausted: exhausted, refundedAttemptId: nil, displaySummary: nil)
        let root: AnyView
        let size: CGSize
        if state.contains("settings") {
            root = AnyView(SettingsView(tab: .engine).environmentObject(updateModel))
            size = CGSize(width: 1100, height: 1500)
        } else if state.contains("card") {
            root = AnyView(WorkBoardCardCIInfraRow(classifications: [classification]).padding())
            size = CGSize(width: 460, height: 100)
        } else if state.contains("banner") {
            root = AnyView(VStack {
                if !model.bannerConditions.isEmpty {
                    EngineHealthBanner(issues: [], onUnpauseDispatch: {}, conditions: model.bannerConditions)
                }
                if !stalled {
                    WorkBoardCardCIInfraRow(classifications: [classification])
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                }
            }.padding())
            size = CGSize(width: 760, height: exhausted ? 140 : 80)
        } else if state.contains("details") {
            root = AnyView(OperationalConditionRow(condition: condition, detailsExpanded: true).padding())
            size = CGSize(width: 760, height: 300)
        } else {
            root = AnyView(CIHealthView())
            size = CGSize(width: 900, height: state.contains("empty") || state.contains("disabled") ? 700 : 1150)
        }
        let captureWindow = NSWindow(contentRect: NSRect(origin: .zero, size: size),
            styleMask: [.titled], backing: .buffered, defer: false)
        captureWindow.contentView = NSHostingView(rootView: root.environmentObject(model)
            .frame(width: size.width, height: size.height))
        window = captureWindow
        captureWindow.contentView?.layoutSubtreeIfNeeded()
        DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
            do {
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("CI health capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }
}
