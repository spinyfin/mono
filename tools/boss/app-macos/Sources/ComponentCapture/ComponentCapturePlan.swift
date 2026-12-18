import CoreFoundation
import CoreGraphics
import Foundation

/// One logical entry in a component-capture plan. An entry with multiple
/// appearances (or no explicit appearance, which defaults to light + dark)
/// expands into one concrete `ComponentCaptureJob` per appearance.
struct ComponentCapturePlanEntry: Equatable, Sendable {
    var component: String
    var state: String?
    var output: String
    var appearances: [ComponentCaptureAppearance]
    /// `true` when the user specified a single explicit appearance and expects
    /// `output` to be written verbatim without a `-light`/`-dark` suffix.
    var usesVerbatimOutputPath: Bool
    var size: CGSize?
    var after: TimeInterval?
    var fixtureFile: String?
    var arguments: [String]
    var expandDisclosures: Bool
    var includeWindowChrome: Bool
    /// Describes the entry in `--attach` captions.
    var caption: String? = nil

    /// Expand this logical entry into one concrete render job per appearance.
    func expandedJobs() -> [ComponentCaptureJob] {
        appearances.map { appearance in
            let resolvedOutput = usesVerbatimOutputPath
                ? output
                : Self.suffixedOutputPath(output, appearance: appearance)
            return ComponentCaptureJob(
                component: component,
                state: state,
                output: resolvedOutput,
                appearance: appearance,
                size: size,
                after: after ?? ComponentCapturePlan.defaultSettleSeconds,
                fixtureFile: fixtureFile,
                arguments: arguments,
                expandDisclosures: expandDisclosures,
                includeWindowChrome: includeWindowChrome,
                caption: caption
            )
        }
    }

    /// Insert `-<appearance>` before the file extension (e.g. `/tmp/a.png` -> `/tmp/a-light.png`).
    static func suffixedOutputPath(_ path: String, appearance: ComponentCaptureAppearance) -> String {
        let url = URL(fileURLWithPath: path)
        let ext = url.pathExtension
        let stem = ext.isEmpty ? url.lastPathComponent : url.deletingPathExtension().lastPathComponent
        let suffix = "-\(appearance.rawValue)"
        let name = ext.isEmpty ? "\(stem)\(suffix).png" : "\(stem)\(suffix).\(ext)"
        return url.deletingLastPathComponent().appendingPathComponent(name).path
    }
}

/// One concrete PNG render to execute.
struct ComponentCaptureJob: Equatable, Sendable {
    var component: String
    var state: String?
    var output: String
    var appearance: ComponentCaptureAppearance
    var size: CGSize?
    var after: TimeInterval
    var fixtureFile: String?
    var arguments: [String]
    var expandDisclosures: Bool
    var includeWindowChrome: Bool
    var caption: String? = nil
}

/// A batch of component captures executed in one headless invocation.
struct ComponentCapturePlan: Equatable, Sendable {
    static let defaultTimeout: TimeInterval = 120
    static let defaultSettleSeconds: TimeInterval = 0.15

    var entries: [ComponentCapturePlanEntry]
    var timeout: TimeInterval?

    var jobs: [ComponentCaptureJob] {
        entries.flatMap { $0.expandedJobs() }
    }

    static func load(path: String) throws -> ComponentCapturePlan {
        do {
            return try parseJSON(data: CapturePlanEnvelope.read(path: path), sourceLabel: path)
        } catch let error as CapturePlanEnvelopeError {
            throw ComponentCapturePlanError(problems: [error.problem])
        }
    }

    static func parseJSON(data: Data, sourceLabel: String = "<json>") throws -> ComponentCapturePlan {
        let envelope: CapturePlanEnvelope
        do {
            envelope = try CapturePlanEnvelope.parse(data: data, sourceLabel: sourceLabel)
        } catch {
            throw ComponentCapturePlanError(problems: [error.problem])
        }
        let (entries, problems) = envelope.parseEntries(parseEntry)
        guard problems.isEmpty else {
            throw ComponentCapturePlanError(problems: problems)
        }
        return ComponentCapturePlan(entries: entries, timeout: envelope.timeout)
    }

    private static func parseEntry(
        _ raw: Any,
        index: Int,
        problems: inout [String]
    ) -> ComponentCapturePlanEntry? {
        let label = "capture \(index + 1)"
        guard let object = raw as? [String: Any] else {
            problems.append("\(label): expected a JSON object")
            return nil
        }

        var entryProblems: [String] = []

        let component = (object["component"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        if component.isEmpty {
            entryProblems.append("missing non-empty 'component'")
        }

        let output = (object["output"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        if output.isEmpty {
            entryProblems.append("missing non-empty 'output' path")
        }

        var state: String?
        if let value = object["state"] {
            if let str = value as? String, !str.isEmpty {
                state = str
            } else {
                entryProblems.append("'state' must be a non-empty string")
            }
        }

        let hasSingleAppearance = object["appearance"] != nil
        let hasAppearances = object["appearances"] != nil
        var appearances: [ComponentCaptureAppearance] = [.light, .dark]
        var usesVerbatimOutputPath = false

        if hasSingleAppearance && hasAppearances {
            entryProblems.append("specify either 'appearance' or 'appearances', not both")
        } else if let rawAppearance = object["appearance"] {
            if let str = rawAppearance as? String {
                if str.lowercased() == "both" {
                    appearances = [.light, .dark]
                    usesVerbatimOutputPath = false
                } else if let parsed = ComponentCaptureAppearance.parse(str) {
                    appearances = [parsed]
                    usesVerbatimOutputPath = true
                } else {
                    entryProblems.append("'appearance' must be 'light', 'dark', or 'both'")
                }
            } else {
                entryProblems.append("'appearance' must be 'light', 'dark', or 'both'")
            }
        } else if let rawAppearances = object["appearances"] {
            if let list = rawAppearances as? [String], !list.isEmpty {
                var parsedList: [ComponentCaptureAppearance] = []
                for item in list {
                    if let parsed = ComponentCaptureAppearance.parse(item) {
                        if !parsedList.contains(parsed) {
                            parsedList.append(parsed)
                        }
                    } else {
                        entryProblems.append("invalid appearance '\(item)' in 'appearances': expected 'light' or 'dark'")
                    }
                }
                appearances = parsedList
                usesVerbatimOutputPath = parsedList.count == 1
            } else {
                entryProblems.append("'appearances' must be a non-empty array of 'light'/'dark'")
            }
        }

        var size: CGSize?
        if let value = object["size"] {
            if let raw = value as? String, let parsed = BossCaptureArgs.parseSize(raw) {
                size = parsed
            } else {
                entryProblems.append("'size' must be WxH with finite width and height > 1")
            }
        }

        var after: TimeInterval?
        if let value = object["after"] {
            if let number = CapturePlanEnvelope.finiteNumber(value), number >= 0 {
                after = number
            } else {
                entryProblems.append("'after' must be finite seconds >= 0")
            }
        }

        var fixtureFile: String?
        if let value = object["fixture"] ?? object["fixtureFile"] {
            if let str = value as? String, !str.isEmpty {
                fixtureFile = str
            } else {
                entryProblems.append("'fixture' must be a non-empty file path")
            }
        }

        var arguments: [String] = []
        if let value = object["arguments"] {
            if let list = value as? [String] {
                arguments = list
            } else {
                entryProblems.append("'arguments' must be an array of strings")
            }
        }

        var expandDisclosures = false
        if let value = object["expandDisclosures"] {
            if let flag = booleanValue(value) {
                expandDisclosures = flag
            } else {
                entryProblems.append("'expandDisclosures' must be a boolean")
            }
        }

        var includeWindowChrome = false
        if let value = object["includeWindowChrome"] {
            if let flag = booleanValue(value) {
                includeWindowChrome = flag
            } else {
                entryProblems.append("'includeWindowChrome' must be a boolean")
            }
        }

        var caption: String?
        if let value = object["caption"] {
            if let str = value as? String, !str.isEmpty {
                caption = str
            } else {
                entryProblems.append("'caption' must be a non-empty string")
            }
        }

        guard entryProblems.isEmpty else {
            problems.append("\(label): \(entryProblems.joined(separator: "; "))")
            return nil
        }

        return ComponentCapturePlanEntry(
            component: component,
            state: state,
            output: output,
            appearances: appearances,
            usesVerbatimOutputPath: usesVerbatimOutputPath,
            size: size,
            after: after,
            fixtureFile: fixtureFile,
            arguments: arguments,
            expandDisclosures: expandDisclosures,
            includeWindowChrome: includeWindowChrome,
            caption: caption
        )
    }

    private static func booleanValue(_ value: Any) -> Bool? {
        guard let number = value as? NSNumber,
              CFGetTypeID(number) == CFBooleanGetTypeID()
        else { return nil }
        return number.boolValue
    }
}

struct ComponentCapturePlanError: Error, CustomStringConvertible, Equatable {
    var problems: [String]

    var description: String {
        "invalid component capture plan: \(problems.joined(separator: "; "))"
    }
}

/// Parsed CLI command for `//tools/boss/app-macos:component_capture`.
enum ComponentCaptureCommand: Equatable, Sendable {
    case help
    case list
    case runPlan(path: String, timeoutOverride: TimeInterval?, attach: ComponentCaptureAttachOptions? = nil)
    case runSingle(
        entry: ComponentCapturePlanEntry,
        timeoutOverride: TimeInterval?,
        attach: ComponentCaptureAttachOptions? = nil
    )
    case invalid(errors: [String])

    static func parse(_ arguments: [String]) -> ComponentCaptureCommand {
        var showHelp = false
        var showList = false
        var planPath: String?
        var component: String?
        var state: String?
        var output: String?
        var appearanceRaw: String?
        var sizeRaw: String?
        var afterRaw: String?
        var fixtureFile: String?
        var timeoutRaw: String?
        var extraArgs: [String] = []
        var expandDisclosures = false
        var includeWindowChrome = false
        var attachRequested = false
        var dryRun = false
        var captionPrefix: String?
        var errors: [String] = []

        var i = 1 // skip argv[0]
        func nextValue(for flag: String) -> String? {
            if i + 1 < arguments.count {
                i += 2
                return arguments[i - 1]
            }
            errors.append("missing value for \(flag)")
            i += 1
            return nil
        }

        while i < arguments.count {
            let arg = arguments[i]
            switch arg {
            case "-h", "--help":
                showHelp = true
                i += 1
            case "-l", "--list":
                showList = true
                i += 1
            case "--attach":
                attachRequested = true
                i += 1
            case "--dry-run":
                dryRun = true
                i += 1
            case "--caption-prefix":
                captionPrefix = nextValue(for: arg)
            case "--plan", "--capture-plan":
                planPath = nextValue(for: arg)
            case "--component":
                component = nextValue(for: arg)
            case "--state":
                state = nextValue(for: arg)
            case "--output", "--capture-to":
                output = nextValue(for: arg)
            case "--appearance", "--capture-appearance":
                appearanceRaw = nextValue(for: arg)
            case "--size", "--capture-size":
                sizeRaw = nextValue(for: arg)
            case "--after", "--capture-after":
                afterRaw = nextValue(for: arg)
            case "--fixture":
                fixtureFile = nextValue(for: arg)
            case "--timeout", "--capture-timeout":
                timeoutRaw = nextValue(for: arg)
            case "--arg":
                if let value = nextValue(for: arg) { extraArgs.append(value) }
            case "--expand-disclosures":
                expandDisclosures = true
                i += 1
            case "--include-window-chrome":
                includeWindowChrome = true
                i += 1
            default:
                if let value = splitFlag(arg, prefix: "--plan=") ?? splitFlag(arg, prefix: "--capture-plan=") {
                    planPath = value
                } else if let value = splitFlag(arg, prefix: "--caption-prefix=") {
                    captionPrefix = value
                } else if let value = splitFlag(arg, prefix: "--component=") {
                    component = value
                } else if let value = splitFlag(arg, prefix: "--state=") {
                    state = value
                } else if let value = splitFlag(arg, prefix: "--output=") ?? splitFlag(arg, prefix: "--capture-to=") {
                    output = value
                } else if let value = splitFlag(arg, prefix: "--appearance=") ?? splitFlag(arg, prefix: "--capture-appearance=") {
                    appearanceRaw = value
                } else if let value = splitFlag(arg, prefix: "--size=") ?? splitFlag(arg, prefix: "--capture-size=") {
                    sizeRaw = value
                } else if let value = splitFlag(arg, prefix: "--after=") ?? splitFlag(arg, prefix: "--capture-after=") {
                    afterRaw = value
                } else if let value = splitFlag(arg, prefix: "--fixture=") {
                    fixtureFile = value
                } else if let value = splitFlag(arg, prefix: "--timeout=") ?? splitFlag(arg, prefix: "--capture-timeout=") {
                    timeoutRaw = value
                } else if let value = splitFlag(arg, prefix: "--arg=") {
                    extraArgs.append(value)
                } else {
                    errors.append("unknown argument '\(arg)'")
                }
                i += 1
            }
        }

        if showHelp { return .help }
        if showList { return .list }

        var timeoutOverride: TimeInterval?
        if let timeoutRaw {
            if let value = TimeInterval(timeoutRaw), value.isFinite, value > 0 {
                timeoutOverride = value
            } else {
                errors.append("invalid --timeout '\(timeoutRaw)': expected finite seconds > 0")
            }
        }

        if !attachRequested && (dryRun || captionPrefix != nil) {
            errors.append("--dry-run and --caption-prefix require --attach")
        }
        let attach = attachRequested
            ? ComponentCaptureAttachOptions(captionPrefix: captionPrefix, dryRun: dryRun)
            : nil

        if let planPath {
            if component != nil || output != nil {
                errors.append("use either --plan or --component/--output, not both")
            }
            if !errors.isEmpty { return .invalid(errors: errors) }
            return .runPlan(path: planPath, timeoutOverride: timeoutOverride, attach: attach)
        }

        guard let component, !component.isEmpty else {
            if errors.isEmpty {
                errors.append("specify --plan <file.json>, --component <name> --output <path.png>, or --list")
            }
            return .invalid(errors: errors)
        }
        guard let output, !output.isEmpty else {
            errors.append("missing required --output <path.png>")
            return .invalid(errors: errors)
        }

        var appearances: [ComponentCaptureAppearance] = [.light, .dark]
        var usesVerbatimOutputPath = false
        if let appearanceRaw {
            if appearanceRaw.lowercased() == "both" {
                appearances = [.light, .dark]
                usesVerbatimOutputPath = false
            } else if let parsed = ComponentCaptureAppearance.parse(appearanceRaw) {
                appearances = [parsed]
                usesVerbatimOutputPath = true
            } else {
                errors.append("invalid --appearance '\(appearanceRaw)': expected 'light', 'dark', or 'both'")
            }
        }

        var size: CGSize?
        if let sizeRaw {
            if let parsed = BossCaptureArgs.parseSize(sizeRaw) {
                size = parsed
            } else {
                errors.append("invalid --size '\(sizeRaw)': expected WxH (e.g. 860x850)")
            }
        }

        var after: TimeInterval?
        if let afterRaw {
            if let parsed = TimeInterval(afterRaw), parsed.isFinite, parsed >= 0 {
                after = parsed
            } else {
                errors.append("invalid --after '\(afterRaw)': expected finite seconds >= 0")
            }
        }

        if !errors.isEmpty { return .invalid(errors: errors) }
        return .runSingle(
            entry: ComponentCapturePlanEntry(
                component: component,
                state: state,
                output: output,
                appearances: appearances,
                usesVerbatimOutputPath: usesVerbatimOutputPath,
                size: size,
                after: after,
                fixtureFile: fixtureFile,
                arguments: extraArgs,
                expandDisclosures: expandDisclosures,
                includeWindowChrome: includeWindowChrome
            ),
            timeoutOverride: timeoutOverride,
            attach: attach
        )
    }

    private static func splitFlag(_ arg: String, prefix: String) -> String? {
        guard arg.hasPrefix(prefix) else { return nil }
        return String(arg.dropFirst(prefix.count))
    }
}
