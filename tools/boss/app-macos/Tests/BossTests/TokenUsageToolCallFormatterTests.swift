import XCTest
@testable import Boss

final class TokenUsageToolCallFormatterTests: XCTestCase {
    func testUnknownNeverBecomesZeroOrAnEstimate() {
        XCTAssertEqual(TokenUsageFormatter.toolFigure(nil), "unknown")
        XCTAssertEqual(TokenUsageFormatter.toolFigure(nil, unit: " B", approximate: true), "unknown")
        XCTAssertEqual(TokenUsageFormatter.toolDuration(nil), "unknown")
        XCTAssertEqual(TokenUsageFormatter.toolFigure(.infinity), "unknown")
        XCTAssertEqual(TokenUsageFormatter.toolFigure(0), "0")
        XCTAssertEqual(TokenUsageFormatter.toolFigure(0, unit: " B"), "0 B")
        XCTAssertEqual(TokenUsageFormatter.toolDuration(0), "0 s")
    }

    func testFractionalAveragesUnitsAndApproximationAreVisible() {
        XCTAssertEqual(TokenUsageFormatter.toolFigure(2.5), 2.5.formatted(.number))
        XCTAssertTrue(TokenUsageFormatter.toolFigure(12, unit: " B", approximate: true).hasSuffix(" B ≈"))
        XCTAssertFalse(TokenUsageFormatter.toolFigure(12).contains("≈"))
        XCTAssertEqual(TokenUsageFormatter.toolDuration(1500), 1.5.formatted(.number) + " s")
        XCTAssertEqual(TokenUsageFormatter.toolDuration(1500, approximate: true), 1.5.formatted(.number) + " s ≈")
    }

    func testLegacyAndEmptyCaptureKeepUnmeasuredTimingUnknown() throws {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let legacy = try decoder.decode(RunToolCalls.self, from: Data(#"{"wait":{"calls":1,"result_bytes":0}}"#.utf8))
        XCTAssertEqual(legacy.wait?.calls, 1)
        XCTAssertNil(legacy.waitWallGapMs)
        XCTAssertNil(legacy.pollWallGapMs)
        XCTAssertNil(legacy.pollRequestedYieldMs)
        let stats = try decoder.decode(ToolCallStats.self, from: Data(#"{"file_read":{"calls":0,"result_bytes":0},"runs_with_tool_calls":0}"#.utf8))
        XCTAssertNil(stats.fileRead?.callsPerRun)
        XCTAssertNil(stats.fileRead?.resultBytesPerRun)
    }
}
