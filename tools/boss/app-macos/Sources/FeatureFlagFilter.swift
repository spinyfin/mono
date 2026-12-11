import Foundation

/// Live matching for the Feature Flags settings pane.
///
/// Text is case-insensitive. Flag names also match when spaces and
/// underscores are treated as equivalent, so `"ci fix"` finds
/// `ci_fix_standard_tier`. Description matches are case-insensitive
/// substrings of the registered text. Quick filters (overridden,
/// experiments) AND with the text query.
enum FeatureFlagFilter {
    static let experimentCategory = "experiments"
    static let abSplitSuffix = "_ab_split"

    struct Query: Equatable, Sendable {
        var text: String = ""
        var overriddenOnly: Bool = false
        var experimentsOnly: Bool = false

        var isActive: Bool {
            overriddenOnly
                || experimentsOnly
                || !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        }
    }

    struct Candidate: Equatable, Sendable {
        var name: String
        var description: String
        var category: String
        var defaultEnabled: Bool
        var enabled: Bool

        var isOverridden: Bool { enabled != defaultEnabled }

        var isExperiment: Bool {
            category == FeatureFlagFilter.experimentCategory
                || name.hasSuffix(FeatureFlagFilter.abSplitSuffix)
        }

        init(
            name: String,
            description: String,
            category: String,
            defaultEnabled: Bool,
            enabled: Bool
        ) {
            self.name = name
            self.description = description
            self.category = category
            self.defaultEnabled = defaultEnabled
            self.enabled = enabled
        }

        init(_ flag: FeatureFlag) {
            self.init(
                name: flag.name,
                description: flag.description,
                category: flag.category,
                defaultEnabled: flag.defaultEnabled,
                enabled: flag.enabled
            )
        }
    }

    static func matches(_ candidate: Candidate, query: Query) -> Bool {
        if query.overriddenOnly && !candidate.isOverridden { return false }
        if query.experimentsOnly && !candidate.isExperiment { return false }
        let needle = query.text.trimmingCharacters(in: .whitespacesAndNewlines)
        if needle.isEmpty { return true }
        return matchesName(candidate.name, query: needle)
            || matchesDescription(candidate.description, query: needle)
    }

    static func matches(_ flag: FeatureFlag, query: Query) -> Bool {
        matches(Candidate(flag), query: query)
    }

    /// Case-insensitive substring, plus underscore/space-insensitive
    /// matching so a typed phrase can hit a snake_case flag name.
    static func matchesName(_ name: String, query: String) -> Bool {
        let needle = query.trimmingCharacters(in: .whitespacesAndNewlines)
        if needle.isEmpty { return true }
        if containsCaseInsensitive(haystack: name, needle: needle) { return true }

        let nameSpaced = name.lowercased().replacingOccurrences(of: "_", with: " ")
        let needleLower = needle.lowercased()
        if nameSpaced.contains(needleLower) { return true }

        let collapsedName = collapseAlphanumerics(name)
        let collapsedNeedle = collapseAlphanumerics(needle)
        if !collapsedNeedle.isEmpty && collapsedName.contains(collapsedNeedle) {
            return true
        }

        let tokens = needleLower.split { $0.isWhitespace }
        if tokens.count > 1 {
            return tokens.allSatisfy { token in
                matchesName(name, query: String(token))
            }
        }
        return false
    }

    static func matchesDescription(_ description: String, query: String) -> Bool {
        containsCaseInsensitive(haystack: description, needle: query)
    }

    /// Flags grouped by category, preserving first-seen category order
    /// and registry order within each group. Empty groups are omitted.
    static func grouped(_ flags: [FeatureFlag], query: Query) -> [(String, [FeatureFlag])] {
        var seenCategoriesInOrder: [String] = []
        var byCategory: [String: [FeatureFlag]] = [:]
        for flag in flags where matches(flag, query: query) {
            if byCategory[flag.category] == nil {
                seenCategoriesInOrder.append(flag.category)
            }
            byCategory[flag.category, default: []].append(flag)
        }
        return seenCategoriesInOrder.compactMap { category in
            let flagsInCategory = byCategory[category] ?? []
            guard !flagsInCategory.isEmpty else { return nil }
            return (category, flagsInCategory)
        }
    }

    static func matching(_ flags: [FeatureFlag], query: Query) -> [FeatureFlag] {
        flags.filter { matches($0, query: query) }
    }

    /// Filter the pair as one item: a split-only match still reveals its experiment.
    static func items(_ flags: [FeatureFlag], experiments: [ExperimentListEntry], query: Query) -> [FeatureFlag] {
        return flags.filter { flag in
            guard FlagCleanupPreview.experimentKey(forSplitFlag: flag.name, experiments: experiments) == nil else {
                return false
            }
            guard experiments.contains(where: { $0.key == flag.name }) else {
                return matches(flag, query: query)
            }
            let members = [flag] + flags.filter {
                FlagCleanupPreview.experimentKey(forSplitFlag: $0.name, experiments: experiments) == flag.name
            }
            if query.overriddenOnly && !members.contains(where: { $0.enabled != $0.defaultEnabled }) {
                return false
            }
            var textQuery = query
            textQuery.overriddenOnly = false
            return members.contains { matches($0, query: textQuery) }
        }
    }

    /// Header caption. Unfiltered keeps `"57 flags"`; a live filter
    /// becomes `"3 of 57 flags"`.
    static func countLabel(matched: Int, total: Int, filterActive: Bool) -> String {
        let noun = total == 1 ? "flag" : "flags"
        if filterActive {
            return "\(matched) of \(total) \(noun)"
        }
        return "\(total) \(noun)"
    }

    private static func containsCaseInsensitive(haystack: String, needle: String) -> Bool {
        let trimmed = needle.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.isEmpty { return true }
        return haystack.range(of: trimmed, options: [.caseInsensitive, .diacriticInsensitive]) != nil
    }

    private static func collapseAlphanumerics(_ value: String) -> String {
        value.lowercased().filter { $0.isLetter || $0.isNumber }
    }
}
