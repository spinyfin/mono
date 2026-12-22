import Foundation

/// Representative report data rendered by the real pane in the digest capture.
enum BossAttentionHealthCapture {
    static let reportJSON = #"""
    {
      "generated_at_epoch_s": 1796400000,
      "since_epoch_s": 1795795200,
      "sections": [
        {
          "id": "card_questions", "title": "Card questions",
          "description": "Outcomes for questions opened in the window; current open backlog.",
          "values": [
            {"key":"opened","label":"Opened","value":{"kind":"count","count":77}},
            {"key":"answered","label":"Answered by owner","value":{"kind":"count","count":71}},
            {"key":"median","label":"Median time to answer","value":{"kind":"duration_secs","seconds":420}},
            {"key":"p90","label":"90th-percentile time to answer","value":{"kind":"duration_secs","seconds":21600}}
          ]
        },
        {
          "id": "attention_groups", "title": "Attention groups",
          "values": [
            {"key":"acted_on_share","label":"Acted-on share","value":{"kind":"share","numerator":8,"denominator":100,"ratio":0.08},"note":"Share of closed groups that were acted on."},
            {"key":"open","label":"Open groups","value":{"kind":"count","count":256},"group":"Current backlog"}
          ]
        },
        {
          "id": "engine_signals", "title": "Engine signals",
          "values": [
            {"key":"open_over_7d","label":"Open longer than seven days","value":{"kind":"count","count":262}},
            {"key":"stale_kinds","label":"Stale kinds","value":{"kind":"text","text":"No clearing activity in the last 30 days"},"note":"A stale signal is a diagnostic, not a gate."}
          ]
        },
        {
          "id": "future_section", "title": "Additional measurements",
          "description": "New report sections appear without changes to the app.",
          "values": [
            {"key":"no_samples","label":"Time to answer","value":{"kind":"duration_secs"}},
            {"key":"no_outcomes","label":"Outcome share","value":{"kind":"share","numerator":0,"denominator":0}},
            {"key":"missed_inline","label":"Missed inline withdrawals","value":{"kind":"count","count":2},"target":{"kind":"count","count":0},"note":"Illustrative future measurement with a reference target."}
          ]
        }
      ]
    }
    """#

    @MainActor
    static func configure(_ model: ChatViewModel, scene: BossGatekeeperDigestCapture.Scene) {
        // Keep the absent fixture socket from replacing the chosen visual state.
        model.engine.onEvent = nil
        model.engine.stop()
        model.isConnected = true
        let prefix = "--capture-attention-days="
        if let argument = CommandLine.arguments.first(where: { $0.hasPrefix(prefix) }),
           let days = Int(argument.dropFirst(prefix.count)),
           let window = AttentionHealthWindow(rawValue: days) {
            model.attentionHealthWindow = window
        }
        model.attentionHealthError = nil
        model.attentionHealthRequestID = nil
        guard scene != .attentionError, scene != .attentionLoading else {
            if scene == .attentionLoading {
                model.attentionHealthRequestID = "capture-loading"
            } else {
                model.attentionHealthError = "The report could not be loaded. Try refreshing attention health."
            }
            return
        }
        guard let report = try? AttentionReport.decode(Data(reportJSON.utf8)) else {
            preconditionFailure("Invalid attention health capture fixture")
        }
        let sections: [AttentionReportSection]
        switch scene {
        case .attentionEmpty: sections = []
        case .attentionSingle: sections = Array(report.sections.prefix(1))
        default: sections = report.sections
        }
        model.attentionHealthReport = AttentionReport(
            generatedAtEpochS: report.generatedAtEpochS, sections: sections,
            sinceEpochS: model.attentionHealthWindow.since(now: Date(timeIntervalSince1970: TimeInterval(report.generatedAtEpochS)))
        )
    }
}
