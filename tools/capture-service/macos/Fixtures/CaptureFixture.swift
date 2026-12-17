// A small real AppKit app for the GUI tests. It opens solid-colour windows and
// writes their window numbers once they are on screen.
//
//   CaptureFixture single|duplicate READY_FILE
//
// `single` opens one window; `duplicate` opens two with the same title and
// identifier.
import AppKit

private struct Declared: Encodable {
  let identifier: String
  let windowID: Int

  enum CodingKeys: String, CodingKey {
    case identifier
    case windowID = "window_id"
  }
}

@main
struct CaptureFixture {
  @MainActor
  static func main() {
    let arguments = CommandLine.arguments
    guard arguments.count == 3, ["single", "duplicate"].contains(arguments[1]) else {
      FileHandle.standardError.write(Data("usage: single|duplicate READY_FILE\n".utf8))
      exit(2)
    }
    let ready = URL(fileURLWithPath: arguments[2])
    let application = NSApplication.shared
    application.setActivationPolicy(.accessory)

    let windows = (0..<(arguments[1] == "duplicate" ? 2 : 1)).map { index in
      let window = NSWindow(
        contentRect: NSRect(x: 100 + index * 360, y: 100, width: 320, height: 200),
        styleMask: [.titled], backing: .buffered, defer: false)
      window.title = "Capture Fixture"
      window.backgroundColor = .systemRed
      window.orderFrontRegardless()
      return window
    }

    // Give the window server time to list the windows before declaring them.
    DispatchQueue.main.asyncAfter(deadline: .now() + 1) {
      let declared = windows.map { Declared(identifier: "main", windowID: $0.windowNumber) }
      do {
        try JSONEncoder().encode(declared).write(to: ready, options: .atomic)
      } catch {
        exit(1)
      }
    }
    // Never outlive an abandoned test.
    DispatchQueue.main.asyncAfter(deadline: .now() + 60) { exit(3) }
    application.run()
  }
}
