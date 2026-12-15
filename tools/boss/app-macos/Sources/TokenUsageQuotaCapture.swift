import Foundation

/// Seeded engine-shaped replies for quiet captures of the actual Over time UI.
enum TokenUsageQuotaCapture {
    static func report(_ original: TokenUsageSeriesReport, state: String) -> TokenUsageSeriesReport {
        var report = original
        report.bucketWidth = .hour
        report.bucketSecs = 3600
        report.untilEpochS = report.sinceEpochS + 6 * 3600
        report.maxGapSeconds = 1_800
        report.retentionDays = 30
        if state == "empty" { return report }
        if state == "error" {
            report.quotaHistoryError = "quota tables could not be read"
            report.quotaBuckets = []
            return report
        }
        let drivers = (state == "multiple" || state == "codex") ? ["claude", "codex"] : ["claude"]
        report.quotaBuckets = drivers.flatMap { driver in
            (0..<6).map { index in
                let isCodex = driver == "codex"
                var bucket = UsageQuotaBucket(
                    driver: driver, limitId: "weekly", limitLabel: "Weekly · all models",
                    window: .init(kind: "weekly"), startEpochS: report.sinceEpochS + Int64(index) * 3600,
                    usedPercentChange: isCodex
                        ? [0.4, 0.9, 1.1, 0.2, 0.6, 0.3][index]
                        : [1.2, 2.4, 0, 3.1, 1.8, 0.7][index],
                    crossedReset: false, hasGap: false, observedSeconds: 2700,
                    inputTokens: Int64((isCodex ? 800 : 3000) + index * 1000),
                    outputTokens: Int64((isCodex ? 200 : 1000) + index * 500),
                    cacheCreationTokens: isCodex ? 400 : 2000,
                    cacheReadTokens: Int64((isCodex ? 2_000 : 10_000) + index * 3000)
                )
                if state == "reset", index == 3 {
                    bucket.crossedReset = true
                    bucket.usedPercentChange = nil
                    bucket.observedSeconds = 0
                    bucket.inputTokens = nil
                    bucket.outputTokens = nil
                    bucket.cacheCreationTokens = nil
                    bucket.cacheReadTokens = nil
                }
                if state == "gap", index == 2 {
                    bucket.hasGap = true
                }
                if state == "gap", index == 3 {
                    bucket.hasGap = true
                    bucket.crossedReset = true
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
                session.usedPercentChange = (session.usedPercentChange ?? 0) * 0.4
                return session
            }
        }
        // Preset ranges usually start partway through the first UTC bucket.
        report.sinceEpochS += 2700
        return report
    }
}
