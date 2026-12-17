// Window selection, permission and timeout rules of the capture helper, kept
// apart from ScreenCaptureKit so they can be tested without a GUI session.
import Foundation
import os

/// Stable failure names. The runner reports these unchanged.
public enum FailureCode: String, Sendable {
  case invalidRequest = "invalid_request"
  case screenRecordingDenied = "screen_recording_denied"
  case guiSessionUnavailable = "gui_session_unavailable"
  case windowNotFound = "window_not_found"
  case windowAmbiguous = "window_ambiguous"
  case captureTimeout = "capture_timeout"
  case captureFailed = "capture_failed"
}

public struct Failure: Error, Equatable, Sendable {
  public let code: FailureCode
  public let message: String

  public init(_ code: FailureCode, _ message: String) {
    self.code = code
    self.message = message
  }
}

public enum WindowSelector: Equatable, Sendable {
  case id(UInt32)
  case title(String)
}

public struct WindowInfo: Equatable, Sendable {
  public let id: UInt32
  public let ownerPID: Int32
  public let title: String?

  public init(id: UInt32, ownerPID: Int32, title: String?) {
    self.id = id
    self.ownerPID = ownerPID
    self.title = title
  }
}

public struct CapturedImage: Sendable {
  public let png: Data
  public let width: Int
  public let height: Int

  public init(png: Data, width: Int, height: Int) {
    self.png = png
    self.width = width
    self.height = height
  }
}

public enum SessionState: Sendable {
  case usable
  case locked
  case absent
}

/// The operating system calls the helper needs. There is deliberately no way
/// to capture a display: the only image source is a single window.
public protocol CaptureBackend: Sendable {
  func sessionState() -> SessionState
  /// Must not show a consent prompt.
  func screenRecordingGranted() -> Bool
  /// On-screen windows of every process.
  func windows() async throws -> [WindowInfo]
  func capture(windowID: UInt32) async throws -> CapturedImage
}

public struct CaptureRequest: Equatable, Sendable {
  public let pid: Int32
  public let selector: WindowSelector
  public let output: String
  public let timeoutMilliseconds: Int
}

public enum Command: Equatable, Sendable {
  case preflight
  case capture(CaptureRequest)
}

public func parseCommand(_ arguments: [String]) throws -> Command {
  let usage = Failure(
    .invalidRequest,
    "usage: capture-helper preflight | capture --pid N (--window-id N | --title T) "
      + "--output PATH --timeout-ms N")
  if arguments == ["preflight"] { return .preflight }
  guard arguments.first == "capture", arguments.count % 2 == 1 else { throw usage }
  var options: [String: String] = [:]
  for index in stride(from: 1, to: arguments.count, by: 2) {
    guard options.updateValue(arguments[index + 1], forKey: arguments[index]) == nil else {
      throw usage
    }
  }
  guard let pid = options.removeValue(forKey: "--pid").flatMap({ Int32($0) }), pid > 0,
    let output = options.removeValue(forKey: "--output"), !output.isEmpty,
    let timeout = options.removeValue(forKey: "--timeout-ms").flatMap({ Int($0) }), timeout > 0,
    options.count == 1, let (flag, value) = options.first
  else { throw usage }
  let selector: WindowSelector
  switch flag {
  case "--window-id":
    guard let id = UInt32(value), id > 0 else { throw usage }
    selector = .id(id)
  case "--title":
    guard !value.isEmpty else { throw usage }
    selector = .title(value)
  default:
    throw usage
  }
  return .capture(
    CaptureRequest(pid: pid, selector: selector, output: output, timeoutMilliseconds: timeout))
}

/// Exactly one window of `pid` must match. Windows of other processes never
/// match, whatever their identifier or title.
public func selectWindow(
  _ windows: [WindowInfo], pid: Int32, selector: WindowSelector
) throws -> WindowInfo {
  let matches = windows.filter { window in
    guard window.ownerPID == pid else { return false }
    switch selector {
    case .id(let id): return window.id == id
    case .title(let title): return window.title == title
    }
  }
  guard let match = matches.first else {
    throw Failure(.windowNotFound, "process \(pid) has no on-screen window matching \(selector)")
  }
  guard matches.count == 1 else {
    throw Failure(
      .windowAmbiguous,
      "process \(pid) has \(matches.count) on-screen windows matching \(selector)")
  }
  return match
}

/// Check that this process can capture windows at all, without prompting.
public func preflight(_ backend: some CaptureBackend) throws {
  switch backend.sessionState() {
  case .usable:
    break
  case .locked:
    throw Failure(.guiSessionUnavailable, "the screen is locked; unlock the capture session")
  case .absent:
    throw Failure(
      .guiSessionUnavailable,
      "no console GUI session; run from a LaunchAgent in a logged-in user session")
  }
  guard backend.screenRecordingGranted() else {
    throw Failure(
      .screenRecordingDenied,
      "Screen Recording is not granted to the capture helper; grant it in System Settings > "
        + "Privacy & Security > Screen & System Audio Recording for the signed helper, or for "
        + "the service that launches it")
  }
}

/// Capture one window of the tracked process and publish it at `output`, which
/// must not exist. Returns the captured window and image.
public func captureWindow(
  _ request: CaptureRequest, backend: some CaptureBackend
) async throws -> (windowID: UInt32, image: CapturedImage) {
  guard !FileManager.default.fileExists(atPath: request.output) else {
    throw Failure(.invalidRequest, "output already exists")
  }
  try preflight(backend)
  let captured = try await withDeadline(milliseconds: request.timeoutMilliseconds) {
    let window = try selectWindow(
      try await backend.windows(), pid: request.pid, selector: request.selector)
    return (windowID: window.id, image: try await backend.capture(windowID: window.id))
  }
  // A screen that locked during the capture yields a meaningless image.
  try preflight(backend)
  try publish(captured.image.png, to: request.output)
  return captured
}

private func withDeadline<T: Sendable>(
  milliseconds: Int, _ operation: @escaping @Sendable () async throws -> T
) async throws -> T {
  let finished = OSAllocatedUnfairLock(initialState: false)
  let claim: @Sendable () -> Bool = {
    finished.withLock { done in
      defer { done = true }
      return !done
    }
  }
  // Not a task group: a group waits for a hung system call before returning.
  return try await withCheckedThrowingContinuation { continuation in
    Task {
      do {
        let value = try await operation()
        if claim() { continuation.resume(returning: value) }
      } catch {
        if claim() { continuation.resume(throwing: error) }
      }
    }
    Task {
      try? await Task.sleep(for: .milliseconds(milliseconds))
      if claim() {
        continuation.resume(
          throwing: Failure(.captureTimeout, "no image within \(milliseconds) ms"))
      }
    }
  }
}

/// Write through a temporary file so readers never see a partial image, and
/// never replace an existing one.
private func publish(_ png: Data, to output: String) throws {
  let temporary = "\(output).partial-\(getpid())"
  defer { unlink(temporary) }
  do {
    try png.write(to: URL(fileURLWithPath: temporary), options: .withoutOverwriting)
    try FileManager.default.linkItem(atPath: temporary, toPath: output)
  } catch {
    throw Failure(.captureFailed, "cannot write the PNG: \(error.localizedDescription)")
  }
}

/// The single JSON line the helper prints.
public struct Report: Encodable, Equatable, Sendable {
  public var status: String
  public var code: String?
  public var message: String?
  public var windowID: UInt32?
  public var width: Int?
  public var height: Int?

  public init(
    status: String, code: String? = nil, message: String? = nil, windowID: UInt32? = nil,
    width: Int? = nil, height: Int? = nil
  ) {
    self.status = status
    self.code = code
    self.message = message
    self.windowID = windowID
    self.width = width
    self.height = height
  }

  enum CodingKeys: String, CodingKey {
    case status, code, message, width, height
    case windowID = "window_id"
  }

  public var json: String {
    let encoder = JSONEncoder()
    encoder.outputFormatting = [.sortedKeys, .withoutEscapingSlashes]
    guard let data = try? encoder.encode(self) else { return #"{"status":"error"}"# }
    return String(decoding: data, as: UTF8.self)
  }
}

public func runCommand(_ arguments: [String], backend: some CaptureBackend) async -> Report {
  do {
    switch try parseCommand(arguments) {
    case .preflight:
      try preflight(backend)
      return Report(status: "ok")
    case .capture(let request):
      let (windowID, image) = try await captureWindow(request, backend: backend)
      return Report(status: "ok", windowID: windowID, width: image.width, height: image.height)
    }
  } catch let failure as Failure {
    return Report(status: "error", code: failure.code.rawValue, message: failure.message)
  } catch {
    return Report(
      status: "error", code: FailureCode.captureFailed.rawValue,
      message: error.localizedDescription)
  }
}
