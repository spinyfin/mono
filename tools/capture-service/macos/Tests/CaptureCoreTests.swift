import CaptureCore
import Foundation
import XCTest
import os

private final class FakeBackend: CaptureBackend {
  private let session: SessionState
  private let granted: Bool
  private let listed: [WindowInfo]
  private let hang: Bool
  private let calls = OSAllocatedUnfairLock(initialState: [String]())

  init(
    session: SessionState = .usable, granted: Bool = true, windows: [WindowInfo] = [],
    hang: Bool = false
  ) {
    self.session = session
    self.granted = granted
    self.listed = windows
    self.hang = hang
  }

  var log: [String] { calls.withLock { $0 } }

  func sessionState() -> SessionState { session }
  func screenRecordingGranted() -> Bool { granted }

  func windows() async throws -> [WindowInfo] {
    calls.withLock { $0.append("windows") }
    return listed
  }

  func capture(windowID: UInt32) async throws -> CapturedImage {
    calls.withLock { $0.append("capture \(windowID)") }
    if hang { try await Task.sleep(for: .seconds(60)) }
    return CapturedImage(png: Data("image \(windowID)".utf8), width: 4, height: 2)
  }
}

final class CaptureCoreTests: XCTestCase {
  private let app: Int32 = 42
  private var directory = URL(fileURLWithPath: "/")

  override func setUpWithError() throws {
    // The sandbox allows writes only under TEST_TMPDIR.
    let root = try XCTUnwrap(ProcessInfo.processInfo.environment["TEST_TMPDIR"])
    directory = URL(fileURLWithPath: root).appendingPathComponent(UUID().uuidString)
    try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
  }

  private var output: String { directory.appendingPathComponent("shot.png").path }

  private func windows() -> [WindowInfo] {
    [
      WindowInfo(id: 1, ownerPID: app, title: "Main"),
      WindowInfo(id: 2, ownerPID: app, title: "Twin"),
      WindowInfo(id: 3, ownerPID: app, title: "Twin"),
      WindowInfo(id: 4, ownerPID: app + 1, title: "Main"),
      WindowInfo(id: 5, ownerPID: app + 1, title: "Elsewhere"),
    ]
  }

  private func run(
    _ selector: [String], backend: FakeBackend, timeout: Int = 5000
  ) async -> Report {
    await runCommand(
      ["capture", "--pid", "\(app)"] + selector
        + ["--output", output, "--timeout-ms", "\(timeout)"],
      backend: backend)
  }

  private func assertFailed(
    _ report: Report, _ code: FailureCode, file: StaticString = #filePath, line: UInt = #line
  ) {
    XCTAssertEqual(report.status, "error", file: file, line: line)
    XCTAssertEqual(report.code, code.rawValue, file: file, line: line)
    XCTAssertFalse(FileManager.default.fileExists(atPath: output), file: file, line: line)
  }

  func testCapturesOnlyTheTrackedProcessWindow() async throws {
    for selector in [["--title", "Main"], ["--window-id", "1"]] {
      let backend = FakeBackend(windows: windows())
      let report = await run(selector, backend: backend)
      XCTAssertEqual(report, Report(status: "ok", windowID: 1, width: 4, height: 2))
      XCTAssertEqual(backend.log, ["windows", "capture 1"])
      XCTAssertEqual(try String(contentsOfFile: output, encoding: .utf8), "image 1")
      XCTAssertEqual(
        try FileManager.default.contentsOfDirectory(atPath: directory.path), ["shot.png"])
      try FileManager.default.removeItem(atPath: output)
    }
  }

  func testAmbiguousAndMissingWindowsFailWithoutCapturing() async {
    let cases: [([String], FailureCode)] = [
      (["--title", "Twin"], .windowAmbiguous),
      (["--title", "Absent"], .windowNotFound),
      (["--title", "Elsewhere"], .windowNotFound),
      (["--window-id", "4"], .windowNotFound),
    ]
    for (selector, code) in cases {
      let backend = FakeBackend(windows: windows())
      assertFailed(await run(selector, backend: backend), code)
      XCTAssertEqual(backend.log, ["windows"])
    }
  }

  func testDenialAndUnusableSessionsTouchNoWindow() async {
    let cases: [(FakeBackend, FailureCode)] = [
      (FakeBackend(granted: false), .screenRecordingDenied),
      (FakeBackend(session: .locked), .guiSessionUnavailable),
      (FakeBackend(session: .absent), .guiSessionUnavailable),
    ]
    for (backend, code) in cases {
      assertFailed(await run(["--title", "Main"], backend: backend), code)
      XCTAssertEqual(backend.log, [])
    }
  }

  func testHungCaptureTimesOut() async {
    let backend = FakeBackend(windows: windows(), hang: true)
    assertFailed(await run(["--title", "Main"], backend: backend, timeout: 200), .captureTimeout)
  }

  func testExistingOutputIsNeverReplaced() async throws {
    try Data("old".utf8).write(to: URL(fileURLWithPath: output))
    let backend = FakeBackend(windows: windows())
    let report = await run(["--title", "Main"], backend: backend)
    XCTAssertEqual(report.code, FailureCode.invalidRequest.rawValue)
    XCTAssertEqual(backend.log, [])
    XCTAssertEqual(try String(contentsOfFile: output, encoding: .utf8), "old")
  }

  func testMalformedRequestsAreRejected() {
    let base = ["capture", "--pid", "1", "--output", "a", "--timeout-ms", "1"]
    let rejected: [[String]] = [
      [],
      ["capture"],
      base,
      base + ["--title"],
      base + ["--title", ""],
      base + ["--window-id", "0"],
      base + ["--display", "1"],
      base + ["--title", "a", "--window-id", "1"],
      base + ["--title", "a", "--pid", "2"],
    ]
    for arguments in rejected {
      XCTAssertThrowsError(try parseCommand(arguments), "\(arguments)")
    }
  }
}
