import Foundation

/// Human-readable names for the driver and model a worker pane is running.
///
/// The engine reports the authoritative driver slug and model id; the pane
/// renders plain names in the header while keeping the exact model id for the
/// tooltip and details popover. Monitor-style ids (`amazon/ergo-1.0`,
/// `global.amazon.ergo-1.0`, `deepseek/deepseek-v4.1-flash-1214`) read as
/// friendly product names; an unrecognised non-empty id is shown verbatim so
/// it is never blank.
enum WorkerModelDisplay {
    private static let providerPrefixes = [
        "openrouter/",
        "amazon-bedrock/",
        "bedrock/",
    ]

    private static let exactNames: [String: String] = [
        "amazon/ergo-1.0": "Ergo 1.0",
        "global.amazon.ergo-1.0": "Ergo 1.0",
        "us.amazon.ergo-1.0": "Ergo 1.0",
        "amazon.ergo-1.0": "Ergo 1.0",
        "deepseek/deepseek-v4.1-flash-1214": "DeepSeek V4.1 Flash",
        "deepseek-v4.1-flash-1214": "DeepSeek V4.1 Flash",
        "opus": "Opus",
        "sonnet": "Sonnet",
        "haiku": "Haiku",
        "fable": "Fable",
    ]

    private static let unknownMarkers: Set<String> = [
        "unknown",
        "model unknown",
        "unknown driver",
    ]

    /// Plain driver name (`openrouter` -> `OpenRouter`, `bedrock` -> `Bedrock`).
    /// Unknown slugs are returned as-is; `nil`/empty yields `nil`.
    static func driverName(_ raw: String?) -> String? {
        guard let trimmed = trimmed(raw) else { return nil }
        return RouteFormatter.driverLabel(trimmed)
    }

    /// Plain model name for the header, or `nil` when the model is not known
    /// yet. A non-empty id with no friendly mapping is returned verbatim.
    static func modelName(_ raw: String?) -> String? {
        guard let trimmed = trimmed(raw) else { return nil }
        let lower = trimmed.lowercased()
        if unknownMarkers.contains(lower) { return nil }
        let candidate = stripProviderPrefixes(lower)
        if let name = exactNames[candidate] { return name }
        if candidate == "ergo-1.0" { return "Ergo 1.0" }
        if candidate.hasPrefix("deepseek/deepseek-v4.1-flash")
            || candidate.hasPrefix("deepseek-v4.1-flash")
        {
            return "DeepSeek V4.1 Flash"
        }
        if let name = claudeName(candidate) { return name }
        if let name = gptName(candidate) { return name }
        if let name = namedVersionedFamily(candidate, family: "grok") { return name }
        if let name = namedVersionedFamily(candidate, family: "gemini") { return name }
        return trimmed
    }

    /// The exact model id reported by the engine, for the tooltip and details
    /// popover. `nil` when the engine has not reported one yet.
    static func modelID(_ raw: String?) -> String? {
        guard let trimmed = trimmed(raw) else { return nil }
        return trimmed
    }

    private static func trimmed(_ raw: String?) -> String? {
        guard let value = raw?.trimmingCharacters(in: .whitespacesAndNewlines), !value.isEmpty else {
            return nil
        }
        return value
    }

    private static func stripProviderPrefixes(_ value: String) -> String {
        var result = value
        var didStrip = true
        while didStrip {
            didStrip = false
            for prefix in providerPrefixes where result.hasPrefix(prefix) {
                result.removeFirst(prefix.count)
                didStrip = true
                break
            }
        }
        return result
    }

    private static func claudeName(_ value: String) -> String? {
        guard value.hasPrefix("claude-") else { return nil }
        let rest = value.dropFirst("claude-".count)
        let parts = rest.split(separator: "-").map(String.init)
        guard let family = parts.first, ["opus", "sonnet", "haiku", "fable"].contains(family) else {
            return nil
        }
        let version = parts.dropFirst().prefix(2).filter { token in
            token.allSatisfy(\.isNumber)
        }
        let base = family.prefix(1).uppercased() + family.dropFirst()
        return version.isEmpty ? base : "\(base) \(version.joined(separator: "."))"
    }

    private static func gptName(_ value: String) -> String? {
        guard value.hasPrefix("gpt-") else { return nil }
        let parts = value.split(separator: "-").map(String.init)
        guard parts.count >= 2 else { return nil }
        let version = parts[1]
        let suffix = parts.dropFirst(2).map(capitalizedToken)
        let head = "GPT-\(version)"
        return suffix.isEmpty ? head : "\(head) \(suffix.joined(separator: " "))"
    }

    private static func namedVersionedFamily(_ value: String, family: String) -> String? {
        guard value.hasPrefix("\(family)-") else { return nil }
        let parts = value.split(separator: "-").map(String.init)
        guard parts.count >= 2 else { return nil }
        let version = parts[1]
        let suffix = parts.dropFirst(2).map(capitalizedToken)
        let head = "\(family.prefix(1).uppercased() + family.dropFirst()) \(version)"
        return suffix.isEmpty ? head : "\(head) \(suffix.joined(separator: " "))"
    }

    private static func capitalizedToken(_ token: String) -> String {
        guard token.contains(where: \.isLetter) else { return token }
        return token.prefix(1).uppercased() + token.dropFirst()
    }
}

/// The worker's driver + model identity as shown in the pane header and the
/// details popover. Header text uses plain names; the exact model id stays
/// available for tooltips and the popover.
struct WorkerModelIdentity: Equatable {
    let driver: String?
    let model: String?

    init(driver: String?, model: String?) {
        self.driver = driver?.trimmingCharacters(in: .whitespacesAndNewlines)
        self.model = model?.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    var driverDisplayName: String? { WorkerModelDisplay.driverName(driver) }
    var modelDisplayName: String? { WorkerModelDisplay.modelName(model) }
    var exactModelID: String? { WorkerModelDisplay.modelID(model) }

    var isEmpty: Bool { displayText == nil }

    /// Header line: `<Driver> · <Model>`, or just the driver before the model
    /// is known. `nil` when neither value is available.
    var displayText: String? {
        switch (driverDisplayName, modelDisplayName) {
        case let (driver?, model?): "\(driver) · \(model)"
        case let (driver?, nil): driver
        case let (nil, model?): model
        case (nil, nil): nil
        }
    }

    /// Tooltip carrying the exact model id alongside the plain driver name.
    var tooltip: String? {
        var parts: [String] = []
        if let driverDisplayName { parts.append(driverDisplayName) }
        if let exactModelID, modelDisplayName != nil { parts.append(exactModelID) }
        return parts.isEmpty ? nil : parts.joined(separator: " · ")
    }

    /// VoiceOver text naming both the driver and model when known.
    var accessibilityLabel: String? {
        switch (driverDisplayName, modelDisplayName) {
        case let (driver?, model?): "Driver \(driver), model \(model)"
        case let (driver?, nil): "Driver \(driver)"
        case let (nil, model?): "Model \(model)"
        case (nil, nil): nil
        }
    }
}
