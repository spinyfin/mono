import Foundation

/// Representative live conditions for quiet screenshots of the operational
/// health and Settings surfaces. Opt in with `--capture-fixture-conditions`;
/// normal launches never use it.
@MainActor
enum OperationalHealthFixture {
    static var enabled: Bool {
        CommandLine.arguments.contains("--capture-fixture-conditions")
    }

    static func conditions(now: Date = Date()) -> [EngineCondition] {
        let nowS = Int(now.timeIntervalSince1970)
        return [
            EngineCondition(
                kind: "ci_infrastructure_failure",
                scopeKind: "host",
                scopeTarget: "gravitas-3",
                sinceEpochS: nowS - 240,
                lastSeenEpochS: nowS - 60,
                evidence: "disk full (disk_full) across 2 open PR(s) (mono#4560, mono#4564) on check(s) buildkite/mono/bazel-build-test; decisions: job-1: retried, job-2: retried; latest log: No space left on device",
                recommendedHandling: "CI failure was classified as infrastructure rather than a code defect. Retry or wait for the Buildkite job retry — do not fix code, do not dispatch a CI-fix revision for this check, and do not escalate a retry request to the human unless retries fail across hosts and host-level repair is required.",
                summary: "host:gravitas-3 · buildkite/mono/bazel-build-test · 2 PRs affected",
                handlingSummary: "No action needed — retrying",
                explanation: "Background coordinator: the runner's disk filled while unpacking the Bazel cache; the retry is on a different host.",
                ownerActionRequired: false
            ),
            EngineCondition(
                kind: "ci_infrastructure_failure",
                scopeKind: "host",
                scopeTarget: "gravitas-4",
                sinceEpochS: nowS - 3_000,
                lastSeenEpochS: nowS - 2_700,
                evidence: "disk full (disk_full) across 3 open PR(s) (mono#4558, mono#4561, mono#4562) on check(s) buildkite/mono/bazel-build-test; decisions: job-3: fallback_retry_limit; latest log: No space left on device",
                recommendedHandling: "The automatic infrastructure retry failed or its limit is exhausted; no further automatic retry is promised. Inspect the latest job result and allow the engine CI-fix fallback to proceed where appropriate. A manual retry is allowed; escalate for host repair when needed.",
                summary: "host:gravitas-4 · buildkite/mono/bazel-build-test · 3 PRs affected",
                handlingSummary: "Automatic retry exhausted — inspect the CI job and host",
                explanation: "Background coordinator: the same host has failed two infrastructure retries and needs its disk cleaned before more jobs are scheduled.",
                ownerActionRequired: true
            ),
        ]
    }

    static func ownerHealthIssue(now: Date = Date()) -> EngineHealthIssue {
        let nowS = Int(now.timeIntervalSince1970)
        let since = RelativeDateTimeFormatter()
        since.unitsStyle = .abbreviated
        let sinceText = since.localizedString(
            for: Date(timeIntervalSince1970: TimeInterval(nowS - 2_700)),
            relativeTo: now
        )
        return EngineHealthIssue(
            kind: "ci_infrastructure_failure",
            severity: "error",
            title: "host:gravitas-4 · buildkite/mono/bazel-build-test · 3 PRs affected since \(sinceText)",
            body: "disk full (disk_full) across 3 open PR(s) on check(s) buildkite/mono/bazel-build-test.\n\nBackground coordinator: the same host has failed two infrastructure retries and needs its disk cleaned before more jobs are scheduled.\n\nRecommended: The automatic infrastructure retry failed or its limit is exhausted; no further automatic retry is promised."
        )
    }

    static func cardNotice(now: Date = Date()) -> WorkCiOperationalNotice {
        WorkCiOperationalNotice(
            summary: "host:gravitas-3 · buildkite/mono/bazel-build-test · 2 PRs affected",
            detail: "Infrastructure failure on gravitas-3 (disk full): retried on a different host, no attempt used",
            explanation: "Background coordinator: the runner's disk filled while unpacking the Bazel cache; the retry is on a different host.",
            handling: "No action needed — retrying",
            ownerActionRequired: false,
            sinceEpochS: Int(now.timeIntervalSince1970) - 240
        )
    }
}