import Foundation

enum AttentionHealthWindow: Int, CaseIterable, Identifiable {
    case days7 = 7, days28 = 28, days90 = 90

    var id: Int { rawValue }
    var label: String { "\(rawValue) days" }
    func since(now: Date) -> Int64 {
        Int64(now.timeIntervalSince1970) - Int64(rawValue) * 86_400
    }
}

struct AttentionReport: Decodable, Equatable {
    let generatedAtEpochS: Int64
    let sections: [AttentionReportSection]
    let sinceEpochS: Int64?

    static func decode(_ data: Data) throws -> Self {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try decoder.decode(Self.self, from: data)
    }
}

struct AttentionReportSection: Decodable, Equatable, Identifiable {
    let id: String
    let title: String
    let values: [AttentionReportValue]
    let description: String?
}

struct AttentionReportValue: Decodable, Equatable, Identifiable {
    let key: String
    let label: String
    let value: AttentionReportMetric
    let group: String?
    let note: String?
    /// Optional reference marker; older reports carry no targets.
    let target: AttentionReportMetric?
    var id: String { key }
}

enum AttentionReportMetric: Decodable, Equatable {
    case count(UInt64)
    case durationSecs(Int64?)
    case share(numerator: UInt64, denominator: UInt64, ratio: Double?)
    case text(String)
    case unsupported(String)

    private enum CodingKeys: String, CodingKey {
        case kind, count, seconds, numerator, denominator, ratio, text
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        let kind = try container.decode(String.self, forKey: .kind)
        switch kind {
        case "count": self = .count(try container.decode(UInt64.self, forKey: .count))
        case "duration_secs": self = .durationSecs(try container.decodeIfPresent(Int64.self, forKey: .seconds))
        case "share":
            self = .share(
                numerator: try container.decode(UInt64.self, forKey: .numerator),
                denominator: try container.decode(UInt64.self, forKey: .denominator),
                ratio: try container.decodeIfPresent(Double.self, forKey: .ratio)
            )
        case "text": self = .text(try container.decode(String.self, forKey: .text))
        default: self = .unsupported(kind)
        }
    }

    var displayText: String {
        switch self {
        case .count(let count): return count.formatted()
        case .durationSecs(let seconds):
            guard let seconds else { return "No samples" }
            return TokenUsageFormatter.durationSeconds(Double(seconds), unknownReason: "No samples").text
        case .share(let numerator, let denominator, let ratio):
            guard denominator > 0, let ratio else { return "No samples (\(numerator)/\(denominator))" }
            return "\(ratio.formatted(.percent.precision(.fractionLength(1)))) (\(numerator)/\(denominator))"
        case .text(let text): return text
        case .unsupported: return "Unsupported measurement — update Boss to view"
        }
    }
}
