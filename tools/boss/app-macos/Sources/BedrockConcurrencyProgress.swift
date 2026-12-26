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
        return rule + " A throttling storm or final HTTP 429 steps it down."
    }

    private static func percent(_ value: Double) -> String {
        value.formatted(.number.precision(.fractionLength(0...2)))
    }
}
