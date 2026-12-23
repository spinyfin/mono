import Foundation

extension BedrockConcurrencyLimit {
    var ruleNote: String {
        let rule: String
        if let seconds = stepUpMinActiveSecs, let requests = stepUpMinAdmittedRequests,
           let bps = stepUpMaxThrottledBps {
            let minutes = seconds / 60 + (seconds % 60 == 0 ? 0 : 1)
            rule = "Increases require \(minutes) active minutes, \(requests) admitted requests and under \(Self.percent(Double(bps) / 100))% throttled."
        } else {
            rule = "Increases require enough active time and admitted requests with a low throttled share."
        }
        return rule + " Minutes count only while Bedrock is running at its limit. A throttling storm or final HTTP 429 steps it down."
    }

    var progressLine: String? {
        guard adaptiveEnabled, limit < maxLimit,
              let active = probeActiveSecs, let admitted = probeAdmittedRequests,
              let throttled = probeThrottledAttempts,
              let minSeconds = stepUpMinActiveSecs, let minRequests = stepUpMinAdmittedRequests,
              let bps = stepUpMaxThrottledBps, let nextLimit else { return nil }
        let seconds = minSeconds - min(active, minSeconds)
        let requests = minRequests - min(admitted, minRequests)
        let minutes = seconds / 60 + (seconds % 60 == 0 ? 0 : 1)
        let time = "\(minutes) more active \(minutes == 1 ? "minute" : "minutes")"
        let count = "\(requests) more \(requests == 1 ? "request" : "requests")"
        let remaining: String
        switch (seconds > 0, requests > 0) {
        case (true, true): remaining = "\(time) and \(count)"
        case (true, false): remaining = "\(time); request requirement met"
        case (false, true): remaining = "\(count); active time requirement met"
        case (false, false): remaining = "time and request requirements met"
        }
        let (sum, overflow) = admitted.addingReportingOverflow(throttled)
        let total = overflow ? UInt64.max : sum
        let share = total == 0 ? 0 : Double(throttled) * 100 / Double(total)
        let observed = throttled.multipliedFullWidth(by: 10_000)
        let threshold = total.multipliedFullWidth(by: bps)
        let atOrAbove = observed.high > threshold.high
            || (observed.high == threshold.high && observed.low >= threshold.low)
        let outcome: String
        if total > 0 && atOrAbove {
            outcome = "Window progress: \(remaining). At this throttled share, the completed window will restart instead of raising the limit."
        } else {
            outcome = "Next increase, to \(nextLimit): \(remaining)."
        }
        return outcome + " Throttled so far: \(Self.percent(share))% (must stay under \(Self.percent(Double(bps) / 100))%)."
    }

    private static func percent(_ value: Double) -> String {
        value.formatted(.number.precision(.fractionLength(0...2)))
    }
}
