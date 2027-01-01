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
    struct LineSpec: Equatable {
        var path: String
        var side: DiffSide
        var first: Int
        var last: Int
    }

    struct MarkSpec: Equatable {
        var path: String
        var side: DiffSide
        var line: Int
        var symbol: String
        var count: Int?
    }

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
           diff_viewer_demo capture --comments <state> --output <png> [options]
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
      --pick <path>:<side>:<line>[-<last>]
                               pick lines, on old or new side
      --hover <path>:<side>:<line>
                               show the add button on a line
      --mark <path>:<side>:<line>:<symbol>[:<count>]
                               add a gutter mark; repeatable
      --inline-content <path>:<side>:<line>[-<last>]
                               show an example conversation below a line or
                               range; repeatable
      --keys <characters>     send keys before capture (enables line picking)
      --comments <state>       show the commenting example, a built-in patch
                               with an in-memory backend, in one state:
                               \(DemoCommentState.allCases.map(\.rawValue).joined(separator: ", "))
      --moves on|off           show moved code as moves, default on
      --wrap on|off            wrap Markdown and prose in comments/strings,
                               default on
      --context patch|syntax   initial unchanged context, default patch
      --inline-count <n>       bench only: insert n example conversations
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
    var keys = ""
    var pick: LineSpec?
    var hover: LineSpec?
    var marks: [MarkSpec] = []
    var inlineContent: [LineSpec] = []
    var inlineCount = 0
    /// The state of the commenting example to show in place of a patch.
    var comments: DemoCommentState?

    private static func side(_ text: Substring, invalid: DemoError) throws -> DiffSide {
        switch text {
        case "old": return .old
        case "new": return .new
        default: throw invalid
        }
    }

    private static func lineSpec(_ value: String, invalid: DemoError) throws -> LineSpec {
        let parts = value.split(separator: ":", maxSplits: 2, omittingEmptySubsequences: false)
        guard parts.count == 3, !parts[0].isEmpty else { throw invalid }
        let lines = parts[2].split(separator: "-", omittingEmptySubsequences: false)
        guard lines.count <= 2,
              let first = Int(lines[0]), first > 0,
              let last = lines.count == 1 ? first : Int(lines[1]), last >= first
        else { throw invalid }
        return LineSpec(path: String(parts[0]), side: try side(parts[1], invalid: invalid),
                        first: first, last: last)
    }

    private static func markSpec(_ value: String, invalid: DemoError) throws -> MarkSpec {
        let parts = value.split(separator: ":", maxSplits: 4, omittingEmptySubsequences: false)
        guard parts.count >= 4, !parts[0].isEmpty, !parts[3].isEmpty,
              let line = Int(parts[2]), line > 0 else { throw invalid }
        let count = parts.count == 5 ? Int(parts[4]) : nil
        guard parts.count == 4 || count != nil else { throw invalid }
        return MarkSpec(path: String(parts[0]), side: try side(parts[1], invalid: invalid),
                        line: line, symbol: String(parts[3]), count: count)
    }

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
                              "--size", "--scale", "--moves", "--wrap", "--context", "--inline-count"]
            let captureOnlyRejected = ["--highlight", "--inline-count"]
            if command == .bench ? !benchmarks.contains(argument)
                : captureOnlyRejected.contains(argument) {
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
            case "--keys":
                keys = value
            case "--pick":
                pick = try Self.lineSpec(value, invalid: invalid)
            case "--hover":
                hover = try Self.lineSpec(value, invalid: invalid)
            case "--mark":
                marks.append(try Self.markSpec(value, invalid: invalid))
            case "--inline-content":
                inlineContent.append(try Self.lineSpec(value, invalid: invalid))
            case "--comments":
                guard let state = DemoCommentState(rawValue: value) else { throw invalid }
                comments = state
            case "--inline-count":
                guard let number = Int(value), (0...1_000).contains(number) else { throw invalid }
                inlineCount = number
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
        } else if comments != nil {
            guard inputs.isEmpty, base == nil, baseDirectory == nil, output != nil else {
                throw DemoError.usage("--comments shows its own patch and needs only --output")
            }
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
