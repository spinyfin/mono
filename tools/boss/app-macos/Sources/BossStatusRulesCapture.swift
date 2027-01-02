import AppKit
import SwiftUI

/// Isolated rendering of the real status model and popover, including absent,
/// waiting, owner-action, reviewer, and evidence-disclosure states.
@MainActor
enum BossStatusRulesCapture {
    private static var window: NSWindow?

    static let scene = ComponentCaptureScene(
        name: "worker-status-rules",
        summary: "Worker status popovers and their labels",
        defaultSize: CGSize(width: 1100, height: 650),
        states: ["worker"],
        makeView: { _ in AnyView(makeView(statusKind: .worker)) }
    )

    static func start(path: String, kind: String) {
        guard let statusKind = WorkCardStatus.Kind(rawValue: kind) else { exit(1) }
        render(makeView(statusKind: statusKind), path: path)
    }

    private static func makeView(statusKind: WorkCardStatus.Kind) -> some View {
        let rows: [(String, [String: Any])]
        switch statusKind {
        case .ci:
            rows = [("No run", [:]), ("Passed", ["ci_required_state": "success"]),
                    ("Running", ["ci_required_state": "in_progress"]),
                    ("Failure diagnosis", ["ci_required_state": "fail"]),
                    ("Repair exhausted", ["ci_required_state": "fail", "blocked_reason": "ci_failure_exhausted"]),
                    ("Repair running", ["ci_required_state": "fail", "has_in_progress_ci_fix_revision": true])]
        case .aiReview:
            rows = [("Not started", [:]), ("Review running", ["ai_review_state": "reviewing"]),
                    ("Queued", ["ai_review_state": "review_queued"]),
                    ("Findings", ["ai_review_state": "reviewed_with_findings"]),
                    ("Clean", ["ai_review_state": "reviewed_all_clear"]),
                    ("Start review", ["ai_review_state": "review_not_required"]),
                    ("Failed", ["ai_review_state": "not_reviewed", "review_blocked_category": "review_gave_up",
                                "review_blocked_reason": "Review evidence: the provider did not return a verdict."])]
        case .revision:
            rows = [("None", [:])] + ["boss", "external", "human"].map { actor in
                (actor, ["has_in_progress_revision": true, "in_progress_revision_status": [
                    "summary": "Revision is waiting", "tone": actor == "boss" ? "progress" : "attention",
                    "next_actor": actor, "detail": "The worker reported that the dependency needs a compatible interface.",
                ]])
            }
        case .worker:
            rows = [("None", [:]), ("Work held", ["status": "blocked", "blocked_reason": "awaiting_gatekeeper"])]
        case .merge:
            rows = [("Review details", ["merge_popover_status": [
                "summary": "Merge: review needed", "tone": "attention", "next_actor": "human",
                "next_step": "Waiting on you.", "action": "request_merge",
                "detail": "Boss could not confirm that the automatic fix kept the changes you approved. Open the pull request to inspect the changes, then request the merge again.",
                "repair_review": ["summary": "The fix changes retry behavior.", "detail": "The retry test was removed.",
                    "items": [["file": "src/client.rs", "description": "The repaired version retries only once."]]],
            ]])]
        }
        let client = EngineClient(socketPath: "/tmp/boss-status-rules-capture.sock")
        let statuses = rows.enumerated().map { index, row -> (String, WorkCardStatus) in
            var payload: [String: Any] = ["id": "capture-\(index)", "product_id": "fixture", "kind": "chore",
                "name": row.0, "description": "", "status": "in_review", "priority": "medium",
                "pr_url": "https://github.com/example/repo/pull/42", "created_at": "", "updated_at": ""]
            payload.merge(row.1) { _, new in new }
            guard let task = client.parseTask(payload),
                  let status = WorkCardStatus.build(task: task, context: .init(column: .review)).first(where: { $0.id == statusKind }) else { exit(1) }
            return (row.0, status)
        }
        return VStack(alignment: .leading, spacing: 14) {
            Text("\(statusKind.rawValue) status popovers").font(.title2.bold())
            VStack(alignment: .leading, spacing: 22) {
                ForEach(0..<((statuses.count + 2) / 3), id: \.self) { group in
                    HStack(alignment: .top, spacing: 22) {
                        ForEach(Array(statuses.enumerated()).filter { $0.offset / 3 == group }, id: \.offset) { _, row in
                            VStack(alignment: .leading, spacing: 6) {
                                Text(row.0).font(.caption.bold())
                                WorkCardStatusPopoverContent(status: row.1,
                                    onFocusAgent: { _ in }, onRevealFindings: {}, onRevealRevision: {},
                                    onGrantCiFixAttempt: { _ in }, onStartAIReview: { _ in },
                                    mergeActions: .init(requestMerge: {}, resumeDispatch: {}))
                                    .background(
                                        RoundedRectangle(cornerRadius: 10)
                                            .fill(Color(nsColor: .controlBackgroundColor))
                                            .overlay(RoundedRectangle(cornerRadius: 10)
                                                .strokeBorder(Color(nsColor: .separatorColor), lineWidth: 1))
                                    )
                            }
                        }
                    }
                }
            }
        }.padding(24)
            .background(Color(nsColor: .windowBackgroundColor))
    }

    private static func render(_ view: some View, path: String) {
        let host = NSHostingView(rootView: view)
        let size = host.fittingSize
        let capture = NSWindow(contentRect: NSRect(origin: .zero, size: size),
                               styleMask: [.titled], backing: .buffered, defer: false)
        capture.contentView = host
        host.frame = NSRect(origin: .zero, size: size)
        host.layoutSubtreeIfNeeded()
        window = capture
        DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
            do { try BossWindowCapture.captureWindow(capture, to: path); NSApp.terminate(nil) }
            catch { fputs("Status rules capture failed: \(error)\n", stderr); exit(1) }
        }
    }
}
