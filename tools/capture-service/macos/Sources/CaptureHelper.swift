// The signed capture helper: the ScreenCaptureKit side of CaptureCore.
import AppKit
import CaptureCore
import ImageIO
@preconcurrency import ScreenCaptureKit
import UniformTypeIdentifiers

struct ScreenCaptureBackend: CaptureBackend {
  func sessionState() -> SessionState {
    guard let session = CGSessionCopyCurrentDictionary() as? [String: Any],
      session[kCGSessionOnConsoleKey as String] as? Bool == true
    else { return .absent }
    return session["CGSSessionScreenIsLocked"] as? Bool == true ? .locked : .usable
  }

  func screenRecordingGranted() -> Bool {
    // Preflight never prompts. The helper never calls the requesting variant.
    CGPreflightScreenCaptureAccess()
  }

  private func shareableWindows() async throws -> [SCWindow] {
    try await SCShareableContent.excludingDesktopWindows(true, onScreenWindowsOnly: true).windows
  }

  func windows() async throws -> [WindowInfo] {
    try await shareableWindows().compactMap { window in
      guard let owner = window.owningApplication else { return nil }
      return WindowInfo(id: window.windowID, ownerPID: owner.processID, title: window.title)
    }
  }

  func capture(windowID: UInt32) async throws -> CapturedImage {
    guard let window = try await shareableWindows().first(where: { $0.windowID == windowID })
    else { throw Failure(.windowNotFound, "window \(windowID) closed before capture") }
    let filter = SCContentFilter(desktopIndependentWindow: window)
    let configuration = SCStreamConfiguration()
    let scale = CGFloat(filter.pointPixelScale)
    configuration.width = Int((filter.contentRect.width * scale).rounded())
    configuration.height = Int((filter.contentRect.height * scale).rounded())
    configuration.showsCursor = false
    configuration.ignoreShadowsSingleWindow = true
    let image = try await SCScreenshotManager.captureImage(
      contentFilter: filter, configuration: configuration)

    let data = NSMutableData()
    guard
      let destination = CGImageDestinationCreateWithData(
        data, UTType.png.identifier as CFString, 1, nil)
    else { throw Failure(.captureFailed, "cannot create a PNG encoder") }
    CGImageDestinationAddImage(destination, image, nil)
    guard CGImageDestinationFinalize(destination) else {
      throw Failure(.captureFailed, "PNG encoding failed")
    }
    return CapturedImage(png: data as Data, width: image.width, height: image.height)
  }
}

@main
struct CaptureHelper {
  @MainActor
  static func main() async {
    // Connect to the window server before any ScreenCaptureKit call.
    _ = NSApplication.shared
    let report = await runCommand(
      Array(CommandLine.arguments.dropFirst()), backend: ScreenCaptureBackend())
    print(report.json)
    exit(report.status == "ok" ? 0 : 1)
  }
}
