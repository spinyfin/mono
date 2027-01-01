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
    enum Command: String {
        case capture, bench, time, context
    }

    enum Appearance: String {
        case light, dark

        var name: NSAppearance.Name { self == .light ? .aqua : .darkAqua }
        var theme: DiffTheme { self == .light ? .light : .dark }
    }

    static let usage = """
    usage: diff_viewer_demo capture <patch> --output <png> [options]
           diff_viewer_demo capture <old> <new> --output <png> [options]
           diff_viewer_demo bench <patch> [--output <json>] [options]
           diff_viewer_demo time <old> <new> [--runs <n>]
           diff_viewer_demo context <corpus.json> [--output <json>]

    A patch alone is coloured from its hunks. Two files have their diff computed.

      --base <file>            the base file of a one-file patch
      --base-dir <dir>         base files at the patch's old paths

    bench takes the two above, --appearance, --highlight, --mode, --size (default
    1400x1000), --scale and --moves. It prints the report unless --output is given.

      --appearance light|dark  default light
      --mode unified|side-by-side
                               default unified
      --size <w>x<h>           view size in points, default 1200x800
      --scale <n>              pixels per point, default 2
      --highlight on|off       bench only: colour source text, default on
      --collapse <path>        collapse a file; repeatable
      --scroll-to <path>       bring a file to the top
      --scroll-by <x>,<y>      then scroll by this many points
      --select <x>,<y>,<x>,<y> then select between two points of the view
      --moves on|off           show moved code as moves, default on
      --wrap on|off            wrap Markdown and prose in comments/strings,
                               default on
      --context patch|syntax   initial unchanged context, default patch
      --expand closed|step|all after the view settles, leave gaps closed,
                               open 20 lines in each, or open them fully
      --runs <n>               times to compute the diff, default 20
    """

    var command = Command.capture
    /// A patch, or the old and new file.
    var inputs: [URL] = []
    var base: URL?
    var baseDirectory: URL?
    var highlight = true
    var runs = 20
    /// Nil only for `bench`, which then prints its report.
    var output: URL?
    var appearance = Appearance.light
    var mode = DiffMode.unified
    var size = NSSize(width: 1200, height: 800)
    var scale = 2
    var collapse: [String] = []
    var scrollTo: String?
    var scrollBy = CGPoint.zero
    var select: (from: CGPoint, to: CGPoint)?
    var showsMoves = true
    var wrapsLines = true
    var contextPolicy = DiffContextPolicy.patch
    /// Nil leaves gaps as the view loaded them.
    var expand: DiffContextExpand?

    init(arguments: [String], relativeTo directory: URL) throws {
        var rest = arguments[...]
        guard let command = rest.popFirst().flatMap(Command.init(rawValue:)) else {
            throw DemoError.usage("expected the 'capture', 'bench' or 'time' command")
        }
        self.command = command
        if command == .bench { size = NSSize(width: 1400, height: 1000) }
        var output: String?
        func url(_ path: String) -> URL { URL(fileURLWithPath: path, relativeTo: directory) }
        while let argument = rest.popFirst() {
            guard argument.hasPrefix("--") else {
                guard inputs.count < 2 else { throw DemoError.usage("unexpected argument '\(argument)'") }
                inputs.append(url(argument))
                continue
            }
            guard let value = rest.popFirst() else { throw DemoError.usage("\(argument) needs a value") }
            let invalid = DemoError.usage("invalid value '\(value)' for \(argument)")
            let benchmarks = ["--output", "--appearance", "--base", "--base-dir", "--highlight", "--mode",
                              "--size", "--scale", "--moves", "--wrap", "--context"]
            if command == .bench ? !benchmarks.contains(argument) : argument == "--highlight" {
                throw DemoError.usage("\(command.rawValue) does not take '\(argument)'")
            }
            switch argument {
            case "--output":
                output = value
            case "--base":
                base = url(value)
            case "--base-dir":
                baseDirectory = url(value)
            case "--highlight":
                guard ["on", "off"].contains(value) else { throw invalid }
                highlight = value == "on"
            case "--runs":
                guard let number = Int(value), (1...1_000).contains(number) else { throw invalid }
                runs = number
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
            case "--moves":
                guard ["on", "off"].contains(value) else { throw invalid }
                showsMoves = value == "on"
            case "--wrap":
                guard ["on", "off"].contains(value) else { throw invalid }
                wrapsLines = value == "on"
            case "--context":
                guard ["patch", "syntax"].contains(value) else { throw invalid }
                contextPolicy = value == "syntax" ? .syntax() : .patch
            case "--expand":
                switch value {
                case "closed": expand = nil
                case "step": expand = .fromBelow
                case "all": expand = .all
                default: throw invalid
                }
            default:
                throw DemoError.usage("unknown option '\(argument)'")
            }
        }
        if command == .context {
            guard inputs.count == 1 else { throw DemoError.usage("context needs a corpus file") }
            self.output = output.map(url)
            return
        }
        if command == .time {
            guard inputs.count == 2 else { throw DemoError.usage("'time' needs an old and a new file") }
            return
        }
        if command == .bench {
            guard inputs.count == 1 else { throw DemoError.usage("'bench' needs one patch") }
        } else {
            guard !inputs.isEmpty, output != nil else { throw DemoError.usage("an input and --output are required") }
        }
        if base != nil || baseDirectory != nil {
            guard inputs.count == 1, base == nil || baseDirectory == nil else {
                throw DemoError.usage("give a patch with one of --base or --base-dir")
            }
        }
        self.output = output.map(url)
    }
}
