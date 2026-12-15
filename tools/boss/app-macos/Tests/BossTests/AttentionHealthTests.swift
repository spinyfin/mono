import XCTest
@testable import Boss

@MainActor
final class AttentionHealthTests: XCTestCase {
    // Serialized payload from the protocol's attention_report_round_trips_all_metric_variants fixture.
    private let recordedReport = #"""
    {"generated_at_epoch_s":1790000000,"since_epoch_s":1789395200,"sections":[
      {"id":"card_questions","title":"Card questions","description":"Windowed outcomes and open backlog.","values":[
        {"key":"opened","label":"Opened","value":{"kind":"count","count":12}},
        {"key":"acted_on_share","label":"Acted-on share","value":{"kind":"share","numerator":3,"denominator":12,"ratio":0.25},"group":"Closed"},
        {"key":"empty_share","label":"Empty share","value":{"kind":"share","numerator":0,"denominator":0}},
        {"key":"median","label":"Median time to answer","value":{"kind":"duration_secs","seconds":420}},
        {"key":"missing","label":"No samples","value":{"kind":"duration_secs"}},
        {"key":"stale_kinds","label":"Stale kinds","value":{"kind":"text","text":"none"},"note":"Checked over 30d"}
      ]}
    ]}
    """#

    func testDecodesRecordedReportWithoutLosingGroupsNotesOrMissingSamples() throws {
        let report = try AttentionReport.decode(Data(recordedReport.utf8))
        XCTAssertEqual(report.generatedAtEpochS, 1_790_000_000)
        XCTAssertEqual(report.sinceEpochS, 1_789_395_200)
        let section = try XCTUnwrap(report.sections.first)
        XCTAssertEqual(section.title, "Card questions")
        XCTAssertEqual(section.description, "Windowed outcomes and open backlog.")
        XCTAssertEqual(section.values[0].value, .count(12))
        XCTAssertEqual(section.values[1].value, .share(numerator: 3, denominator: 12, ratio: 0.25))
        XCTAssertEqual(section.values[1].group, "Closed")
        XCTAssertEqual(section.values[2].value.displayText, "No samples (0/0)")
        XCTAssertEqual(section.values[3].value, .durationSecs(420))
        XCTAssertEqual(section.values[4].value.displayText, "No samples")
        XCTAssertEqual(section.values[5].value.displayText, "none")
        XCTAssertEqual(section.values[5].note, "Checked over 30d")
    }

    func testNewSectionsAndMetricKindsDoNotHideKnownMeasurements() throws {
        let payload = #"""
        {"generated_at_epoch_s":1790000000,"sections":[
          {"id":"new_section","title":"New measurement area","values":[
            {"key":"new_metric","label":"New metric","value":{"kind":"histogram","buckets":[]}},
            {"key":"missed_inline","label":"Missed inline withdrawals","value":{"kind":"count","count":2},"target":{"kind":"count","count":0}}
          ]}
        ]}
        """#
        let report = try AttentionReport.decode(Data(payload.utf8))
        XCTAssertNil(report.sinceEpochS)
        let section = try XCTUnwrap(report.sections.first)
        XCTAssertEqual(section.title, "New measurement area")
        XCTAssertEqual(section.values[0].value, .unsupported("histogram"))
        XCTAssertEqual(section.values[1].value, .count(2))
        XCTAssertEqual(section.values[1].target?.displayText, "0")
    }

    func testWindowRequestsUseEpochBoundsAndLatestReplyWins() throws {
        let model = connectedModel()
        var sent: [[String: Any]] = []
        model.outboundRecorder = { sent.append($0) }
        let now = Date(timeIntervalSince1970: 1_800_000_000)
        let old = try AttentionReport.decode(Data(recordedReport.utf8))
        model.refreshAttentionHealth(now: now)
        let firstID = try XCTUnwrap(model.attentionHealthRequestID)
        XCTAssertEqual(sent.last?["type"] as? String, "get_attention_report")
        XCTAssertEqual(sent.last?["since_epoch_s"] as? Int64, 1_799_395_200)

        model.attentionHealthWindow = .days28
        model.refreshAttentionHealth(now: now)
        XCTAssertEqual(sent.last?["since_epoch_s"] as? Int64, 1_797_580_800)
        let secondID = try XCTUnwrap(model.attentionHealthRequestID)
        model.applyEventForTest(.attentionReport(report: old, requestId: firstID))
        XCTAssertNil(model.attentionHealthReport)
        XCTAssertEqual(model.attentionHealthRequestID, secondID)

        model.attentionHealthWindow = .days90
        model.refreshAttentionHealth(now: now)
        XCTAssertEqual(sent.last?["since_epoch_s"] as? Int64, 1_792_224_000)
        let thirdID = try XCTUnwrap(model.attentionHealthRequestID)
        let fresh = AttentionReport(generatedAtEpochS: 1_800_000_000, sections: [], sinceEpochS: 1_792_224_000)
        model.applyEventForTest(.attentionReport(report: fresh, requestId: thirdID))
        model.applyEventForTest(.attentionReport(report: old, requestId: secondID))
        XCTAssertEqual(model.attentionHealthReport, fresh)
        XCTAssertNil(model.attentionHealthRequestID)
        XCTAssertTrue(model.attentionHealthRequests.isEmpty)
    }

    func testErrorsStayInlineAndStaleErrorsDoNotReplaceNewRequest() throws {
        let model = connectedModel()
        model.refreshAttentionHealth()
        let oldID = try XCTUnwrap(model.attentionHealthRequestID)
        model.refreshAttentionHealth()
        let newID = try XCTUnwrap(model.attentionHealthRequestID)
        model.applyEventForTest(.error(message: "Old error", requestId: oldID))
        XCTAssertNil(model.attentionHealthError)
        XCTAssertEqual(model.attentionHealthRequestID, newID)
        model.applyEventForTest(.workError(message: "Report unavailable", requestId: newID))
        XCTAssertEqual(model.attentionHealthError, "Report unavailable")
        XCTAssertNil(model.attentionHealthRequestID)
        XCTAssertNil(model.workErrorMessage)
        model.refreshAttentionHealth()
        XCTAssertNil(model.attentionHealthError)
        XCTAssertNotNil(model.attentionHealthRequestID)
        model.isAttentionHealthVisible = true
        model.attentionHealthDisconnected()
        XCTAssertNil(model.attentionHealthRequestID)
        XCTAssertTrue(model.attentionHealthRequests.isEmpty)
        XCTAssertNotNil(model.attentionHealthError)
    }

    func testWireEventAndMalformedReportKeepRequestCorrelation() async throws {
        let model = connectedModel()
        var events: [EngineEvent] = []
        model.engine.onEvent = { events.append($0) }
        let payload = try JSONSerialization.jsonObject(with: Data(recordedReport.utf8))
        let envelope: [String: Any] = [
            "request_id": "valid",
            "payload": ["type": "attention_report", "report": payload],
        ]
        let frame = try JSONSerialization.data(withJSONObject: envelope)
        model.engine.consumeLineForTesting(String(decoding: frame, as: UTF8.self))
        model.engine.consumeLineForTesting(#"{"request_id":"invalid","payload":{"type":"attention_report","report":{"sections":[]}}}"#)
        let deadline = ContinuousClock.now + .seconds(2)
        while events.count < 2, ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(10))
        }
        XCTAssertEqual(events.count, 2)
        guard events.count == 2 else { return }
        guard case .attentionReport(let report, let requestID) = events[0] else {
            return XCTFail("Expected a decoded report")
        }
        XCTAssertEqual(requestID, "valid")
        XCTAssertEqual(report.sections.first?.values.first?.value, .count(12))
        guard case .error(_, let failedID) = events[1] else {
            return XCTFail("Expected an inline-correlated decoding error")
        }
        XCTAssertEqual(failedID, "invalid")
    }

    private func connectedModel() -> ChatViewModel {
        let model = ChatViewModel(socketPath: "/tmp/boss-attention-health-\(UUID().uuidString).sock")
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        model.outboundRecorder = { _ in }
        return model
    }
}
