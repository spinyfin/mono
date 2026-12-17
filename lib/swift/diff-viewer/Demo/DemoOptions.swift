import AppKit
import DiffModel
import DiffViewer

struct DemoError: Error {
    let message: String
    var exitCode: Int32 = 1

    static func usage(_ problem: String) -> DemoError {
        DemoError(message: "\(problem)\n\n\(DemoOptions.usage)", exitCode: 2)
    }
}

struct DemoOptions {
    enum Appearance: String {
        case light, dark

        var name: NSAppearance.Name { self == .light ? .aqua : .darkAqua }
        var theme: DiffTheme { self == .light ? .light : .dark }
    }

    static let usage = """
    usage: diff_viewer_demo capture <patch> --output <png> [options]

      --appearance light|dark  default light
      --mode unified|side-by-side
                               default unified
      --size <w>x<h>           view size in points, default 1200x800
      --scale <n>              pixels per point, default 2
      --collapse <path>        collapse a file; repeatable
      --scroll-to <path>       bring a file to the top
      --scroll-by <x>,<y>      then scroll by this many points
      --select <x>,<y>,<x>,<y> then select between two points of the view
    """

    var patch = URL(fileURLWithPath: "")
    var output = URL(fileURLWithPath: "")
    var appearance = Appearance.light
    var mode = DiffMode.unified
    var size = NSSize(width: 1200, height: 800)
    var scale = 2
    var collapse: [String] = []
    var scrollTo: String?
    var scrollBy = CGPoint.zero
    var select: (from: CGPoint, to: CGPoint)?

    init(arguments: [String], relativeTo directory: URL) throws {
        var rest = arguments[...]
        guard rest.popFirst() == "capture" else { throw DemoError.usage("expected the 'capture' command") }
        var patch: String?
        var output: String?
        while let argument = rest.popFirst() {
            guard argument.hasPrefix("--") else {
                guard patch == nil else { throw DemoError.usage("unexpected argument '\(argument)'") }
                patch = argument
                continue
            }
            guard let value = rest.popFirst() else { throw DemoError.usage("\(argument) needs a value") }
            let invalid = DemoError.usage("invalid value '\(value)' for \(argument)")
            switch argument {
            case "--output":
                output = value
            case "--appearance":
                guard let chosen = Appearance(rawValue: value) else { throw invalid }
                appearance = chosen
            case "--mode":
                switch value {
                case "unified": mode = .unified
                case "side-by-side": mode = .sideBySide
                default: throw invalid
                }
            case "--size":
                let parts = value.split(separator: "x").compactMap { Int($0) }
                guard parts.count == 2, parts.allSatisfy({ (1...8_000).contains($0) }) else { throw invalid }
                size = NSSize(width: parts[0], height: parts[1])
            case "--scale":
                guard let number = Int(value), (1...3).contains(number) else { throw invalid }
                scale = number
            case "--collapse":
                collapse.append(value)
            case "--scroll-to":
                scrollTo = value
            case "--scroll-by":
                let parts = value.split(separator: ",").compactMap { Double($0) }
                guard parts.count == 2 else { throw invalid }
                scrollBy = CGPoint(x: parts[0], y: parts[1])
            case "--select":
                let parts = value.split(separator: ",").compactMap { Double($0) }
                guard parts.count == 4 else { throw invalid }
                select = (CGPoint(x: parts[0], y: parts[1]), CGPoint(x: parts[2], y: parts[3]))
            default:
                throw DemoError.usage("unknown option '\(argument)'")
            }
        }
        guard let patch, let output else { throw DemoError.usage("a patch and --output are required") }
        self.patch = URL(fileURLWithPath: patch, relativeTo: directory)
        self.output = URL(fileURLWithPath: output, relativeTo: directory)
    }
}
