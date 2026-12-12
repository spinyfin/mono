import Foundation

/// Seeded engine-shaped replies for quiet captures of the actual Over time UI.
enum TokenUsageQuotaCapture {
    static func report(_ original: TokenUsageSeriesReport, state: String) -> TokenUsageSeriesReport {
        var report = original
        report.bucketWidth = .hour
        report.bucketSecs = 3600
        report.untilEpochS = report.sinceEpochS + 6 * 3600
        if state == "empty" { return report }
        let drivers = state == "multiple" ? ["claude", "codex"] : ["claude"]
        report.quotaBuckets = drivers.flatMap { driver in
            (0..<6).map { index in
                var bucket = UsageQuotaBucket(
                    driver: driver, limitId: "weekly", limitLabel: "Weekly · all models",
                    window: .init(kind: "weekly"), startEpochS: report.sinceEpochS + Int64(index) * 3600,
                    usedPercentChange: [1.2, 2.4, 0, 3.1, 1.8, 0.7][index],
                    crossedReset: false, hasGap: false, observedSeconds: 2700,
                    inputTokens: Int64(3000 + index * 1000), outputTokens: Int64(1000 + index * 500),
                    cacheCreationTokens: 2000, cacheReadTokens: Int64(10000 + index * 3000)
                )
                if state == "reset", index == 3 {
                    bucket.crossedReset = true
                    bucket.usedPercentChange = nil
                }
                if state == "gap", index == 2 || index == 3 {
                    bucket.hasGap = true
                    bucket.usedPercentChange = nil
                    bucket.observedSeconds = 0
                    bucket.inputTokens = nil
                    bucket.outputTokens = nil
                    bucket.cacheCreationTokens = nil
                    bucket.cacheReadTokens = nil
                }
                if state == "unknown" {
                    bucket.cacheCreationTokens = nil
                }
                return bucket
            }
        }
        if state == "multiple" {
            report.quotaBuckets += report.quotaBuckets.filter { $0.driver == "claude" }.map {
                var session = $0
                session.limitId = "session"
                session.limitLabel = "Session"
                session.window = .init(kind: "other", minutes: 300)
                return session
            }
        }
        return report
    }
}
