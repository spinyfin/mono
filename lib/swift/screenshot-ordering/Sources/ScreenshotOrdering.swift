import Foundation

/// Orders screenshot evidence so explicitly captioned before/after comparisons
/// sit together, before first. Unrelated evidence keeps its input order.
public enum ScreenshotOrdering {
    private struct Phase {
        let subject: String
        let isAfter: Bool
    }

    public static func arrange<T>(_ items: [T], caption: (T) -> String) -> [T] {
        func phase(_ item: T) -> Phase? {
            let words = caption(item).lowercased()
                .components(separatedBy: CharacterSet.alphanumerics.inverted)
                .filter { !$0.isEmpty }
            let phases = words.filter { $0 == "before" || $0 == "after" }
            guard phases.count == 1 else { return nil }
            return Phase(
                subject: words.filter { $0 != "before" && $0 != "after" }.joined(separator: " "),
                isAfter: phases[0] == "after"
            )
        }

        let phases = items.map(phase)
        var groups: [String: [Int]] = [:]
        for (index, phase) in phases.enumerated() {
            if let phase { groups[phase.subject, default: []].append(index) }
        }
        var emitted = Set<String>()
        var result: [T] = []
        for (index, item) in items.enumerated() {
            guard let phase = phases[index], let group = groups[phase.subject],
                  group.contains(where: { phases[$0]?.isAfter == true }),
                  group.contains(where: { phases[$0]?.isAfter == false }) else {
                result.append(item)
                continue
            }
            guard emitted.insert(phase.subject).inserted else { continue }
            let before = group.filter { phases[$0]?.isAfter == false }
            let after = group.filter { phases[$0]?.isAfter == true }
            // Repeated captions still form adjacent pairs, preserving each
            // phase's input order and retaining any unmatched extra images.
            for offset in 0..<max(before.count, after.count) {
                if offset < before.count { result.append(items[before[offset]]) }
                if offset < after.count { result.append(items[after[offset]]) }
            }
        }
        return result
    }
}