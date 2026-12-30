import Foundation

/// Mirror of the engine's `DriverTrafficLevel`. Wire names are snake_case.
enum DriverTrafficLevel: String, CaseIterable, Equatable, Hashable, Sendable {
    case off
    case aLittle = "a_little"
    case normal
    case aLot = "a_lot"

    var displayLabel: String {
        switch self {
        case .off: return "Off"
        case .aLittle: return "A little"
        case .normal: return "Normal"
        case .aLot: return "A lot"
        }
    }
}

/// Mirror of the engine's `DriverTrafficLevels`.
struct DriverTrafficLevels: Equatable, Sendable {
    var claude: DriverTrafficLevel
    var codex: DriverTrafficLevel
    var grok: DriverTrafficLevel
    var agy: DriverTrafficLevel
    var agy3p: DriverTrafficLevel
    var kiro: DriverTrafficLevel
    var bedrock: DriverTrafficLevel
    var openrouter: DriverTrafficLevel = .off

    func level(for driver: DriverSlug) -> DriverTrafficLevel {
        switch driver {
        case .codex: return codex
        case .claude: return claude
        case .grok: return grok
        case .agy: return agy
        case .agy3p: return agy3p
        case .kiro: return kiro
        case .bedrock: return bedrock
        case .openrouter: return openrouter
        }
    }

    static func decode(_ raw: [String: Any]) -> DriverTrafficLevels? {
        func parse(_ key: String) -> DriverTrafficLevel? {
            guard let value = raw[key] as? String else { return nil }
            return DriverTrafficLevel(rawValue: value)
        }
        guard let claude = parse("claude"),
              let codex = parse("codex"),
              let grok = parse("grok"),
              let agy = parse("agy"),
              let agy3p = parse("agy-3p"),
              let kiro = parse("kiro"),
              let bedrock = parse("bedrock") else {
            return nil
        }
        // Engines from before OpenRouter took a share send no key for it.
        let openrouter = raw["openrouter"] == nil ? DriverTrafficLevel.off : parse("openrouter")
        guard let openrouter else { return nil }
        return DriverTrafficLevels(
            claude: claude, codex: codex, grok: grok, agy: agy,
            agy3p: agy3p, kiro: kiro, bedrock: bedrock, openrouter: openrouter
        )
    }
}

/// Additive flattened levels status on `driver_traffic_split_result`.
struct DriverTrafficLevelsStatus: Equatable, Sendable {
    var custom: Bool
    var lastOn: String?
    var levels: DriverTrafficLevels?
    var preview: Bool

    static let empty = DriverTrafficLevelsStatus(custom: false, lastOn: nil, levels: nil, preview: false)

    static func decode(from payload: [String: Any]) -> DriverTrafficLevelsStatus {
        let custom = EngineClient.optionalBool(from: payload, key: "custom") ?? false
        let preview = EngineClient.optionalBool(from: payload, key: "preview") ?? false
        let lastOn = payload["last_on"] as? String
        let levels = (payload["levels"] as? [String: Any]).flatMap(DriverTrafficLevels.decode)
        return DriverTrafficLevelsStatus(custom: custom, lastOn: lastOn, levels: levels, preview: preview)
    }
}
