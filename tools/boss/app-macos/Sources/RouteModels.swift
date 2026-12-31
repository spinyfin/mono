import Foundation

/// One stored routing decision, matching the engine's `route_decisions` row.
struct RouteDecision: Codable, Equatable, Hashable, Identifiable, Sendable {
    var id: Int64
    var executionId: String
    var decidedAt: Int64
    var mode: String
    var policyDigest: String
    var workClass: String
    var band: String
    var tier: String
    var chosenDriver: String?
    var chosenModel: String?
    var chosenEffort: String?
    var basis: String
    var legacyDriver: String?
    var waitReason: String?
    var nextEligibleAt: Int64?
    var launchOutcome: String?
    var trialKey: String?
    var trialArm: String?
    /// JSON payload of inputs and candidates, or `nil` after the 30-day clear.
    var snapshotJson: String?

    var snapshot: RouteSnapshot? {
        snapshotJson.flatMap(RouteSnapshot.parse)
    }

    static func parse(_ value: Any) -> RouteDecision? {
        guard JSONSerialization.isValidJSONObject(value),
              let data = try? JSONSerialization.data(withJSONObject: value)
        else { return nil }
        return parse(data: data)
    }

    static func parse(data: Data) -> RouteDecision? {
        try? RouteJSON.decoder.decode(RouteDecision.self, from: data)
    }

    static func parseList(_ value: Any) -> [RouteDecision]? {
        guard let rows = value as? [Any] else { return nil }
        let parsed = rows.compactMap(parse)
        return parsed.count == rows.count ? parsed : nil
    }
}

/// Filters sent on `list_route_decisions`. Omitted fields are unrestricted.
struct RouteDecisionFilter: Equatable, Sendable {
    var driver: String? = nil
    var workClass: String? = nil
    var basis: String? = nil
    var mode: String? = nil
    var sinceEpochS: Int64? = nil
    var untilEpochS: Int64? = nil
    var limit: UInt32? = nil

    var wireValue: [String: Any] {
        var payload: [String: Any] = [:]
        if let driver { payload["driver"] = driver }
        if let workClass { payload["work_class"] = workClass }
        if let basis { payload["basis"] = basis }
        if let mode { payload["mode"] = mode }
        if let sinceEpochS { payload["since_epoch_s"] = sinceEpochS }
        if let untilEpochS { payload["until_epoch_s"] = untilEpochS }
        if let limit { payload["limit"] = limit }
        return payload
    }
}

/// `snapshot_json` body: the policy decision plus the legacy path's choice.
struct RouteSnapshot: Codable, Equatable, Hashable, Sendable {
    var decision: RouteDecisionDetail?
    var legacy: RouteLegacySnapshot?

    static func parse(_ json: String) -> RouteSnapshot? {
        guard let data = json.data(using: .utf8) else { return nil }
        return try? RouteJSON.decoder.decode(RouteSnapshot.self, from: data)
    }
}

/// The policy decision stored under `snapshot.decision`.
struct RouteDecisionDetail: Codable, Equatable, Hashable, Sendable {
    var signals: RouteSignals?
    var pins: [RoutePin]?
    var candidates: [RouteCandidate]?
    var pick: RoutePick?
    var basis: String?
    var outcome: String?
    var route: RouteChoice?
    var reason: String?
    var nextEligibleAt: Int64?
}

struct RouteSignals: Codable, Equatable, Hashable, Sendable {
    var effortLevel: String?
    var reasoning: String?
    var product: String?
    var family: String?
    var familyCiFixLoops: UInt32?
    var familyRevisions: UInt32?
    var familyFirstDriver: String?
}

struct RoutePin: Codable, Equatable, Hashable, Sendable {
    var source: String?
    var driver: String?
    var model: String?
    var effort: String?
}

struct RouteCandidate: Codable, Equatable, Hashable, Identifiable, Sendable {
    var driver: String
    var model: String?
    var effort: String?
    var modelSource: String?
    var effortSource: String?
    var group: Int?
    var band: String?
    var weight: UInt32?
    var verdict: String
    var rejection: String?
    var reason: String?
    var nextEligibleAt: Int64?

    var id: String { "\(driver)-\(verdict)-\(reason ?? "")" }
}

struct RoutePick: Codable, Equatable, Hashable, Sendable {
    var point: UInt64?
    var group: Int?
}

struct RouteChoice: Codable, Equatable, Hashable, Sendable {
    var driver: String
    var model: String
    var effort: String?
}

struct RouteLegacySnapshot: Codable, Equatable, Hashable, Sendable {
    var driver: String?
    var reason: String?
}

enum RouteJSON {
    static var decoder: JSONDecoder {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return decoder
    }
}

typealias RouteDecisionSessionState = UsageRequestState<[RouteDecision]>

/// Display strings for routing decisions. The engine owns the facts; this
/// formatter only names them in plain language.
enum RouteFormatter {
    static let drivers: [(id: String, title: String)] = DriverSlug.allCases.map {
        (id: $0.rawValue, title: $0.displayName)
    }

    static let workClasses: [(id: String, title: String)] = [
        ("implementation", "Implementation"),
        ("investigation", "Investigation"),
        ("design", "Design"),
        ("revision_conflict", "Revision · conflict"),
        ("revision_ci", "Revision · CI"),
        ("revision_review", "Revision · review"),
        ("revision_other", "Revision · other"),
        ("review_member", "Review member"),
        ("review_solo", "Solo review"),
        ("review_supervisor", "Supervisor"),
        ("review_guide", "Review guide"),
        ("answer_agent", "Answer agent"),
        ("review_post_merge", "Post-merge review"),
        ("automation_triage", "Automation triage"),
        ("progression", "Progression"),
    ]

    static let bases: [(id: String, title: String)] = [
        ("pin", "Pinned"),
        ("only_candidate", "Only candidate"),
        ("weighted", "Weighted"),
        ("next_group", "Next group"),
        ("metered", "Metered"),
        ("trial", "Trial"),
        ("fallback", "Fallback"),
        ("wait", "Wait"),
    ]

    static let modes: [(id: String, title: String)] = [
        ("shadow", "Shadow"),
        ("enforce", "Enforce"),
    ]

    static func driverLabel(_ raw: String?) -> String {
        guard let raw, !raw.isEmpty else { return "—" }
        return DriverSlug(rawValue: raw)?.displayName ?? raw
    }

    static func workClassLabel(_ raw: String) -> String {
        workClasses.first { $0.id == raw }?.title ?? titleCase(raw)
    }

    static func basisLabel(_ raw: String) -> String {
        bases.first { $0.id == raw }?.title ?? titleCase(raw)
    }

    static func modeLabel(_ raw: String) -> String {
        switch raw {
        case "shadow": return "Shadow"
        case "enforce", "enforced": return "Enforce"
        default: return titleCase(raw)
        }
    }

    static func bandLabel(_ raw: String) -> String {
        titleCase(raw)
    }

    static func tierLabel(_ raw: String) -> String {
        titleCase(raw)
    }

    static func verdictLabel(_ raw: String) -> String {
        switch raw {
        case "chosen": return "chosen"
        case "admissible": return "admissible"
        case "rejected": return "rejected"
        default: return raw
        }
    }

    static func launchOutcomeLabel(_ raw: String?) -> String? {
        switch raw {
        case nil, .some(""): return nil
        case "started": return "Started"
        case "failed_before_brief": return "Failed before the brief"
        case let other?: return titleCase(other)
        }
    }

    static func titleCase(_ raw: String) -> String {
        raw.split(separator: "_")
            .map { part in
                guard let first = part.first else { return "" }
                return String(first).uppercased() + part.dropFirst()
            }
            .joined(separator: " ")
    }

    static func timeLabel(_ epoch: Int64?) -> String {
        guard let epoch else { return "—" }
        return FriendlyDate.format(epochSeconds: epoch) ?? "—"
    }

    /// A shadow decision is only recorded; the launch follows the legacy path.
    static func isShadow(_ decision: RouteDecision) -> Bool {
        decision.mode == "shadow"
    }

    private static func isWait(_ decision: RouteDecision) -> Bool {
        decision.basis == "wait" || decision.chosenDriver == nil
    }

    /// Compact one-line summary for a table row or work-item line.
    static func summaryLine(_ decision: RouteDecision) -> String {
        let shadow = isShadow(decision)
        if isWait(decision) {
            let head = shadow ? "Would wait" : "Waiting"
            if let reason = optionalText(decision.waitReason) {
                if let until = decision.nextEligibleAt {
                    return "\(head): \(reason) until \(timeLabel(until))"
                }
                return "\(head): \(reason)"
            }
            return head
        }
        var parts = [driverLabel(decision.chosenDriver)]
        if shadow { parts[0] = "Would choose \(parts[0])" }
        if let model = decision.chosenModel, !model.isEmpty { parts.append(model) }
        if let effort = decision.chosenEffort, !effort.isEmpty { parts.append(effort) }
        parts.append(basisLabel(decision.basis))
        return parts.joined(separator: " · ")
    }

    /// What the legacy path did, when it is worth saying beside the router's
    /// choice: a differing driver, or any legacy driver on a shadow wait.
    static func disagreementNote(_ decision: RouteDecision) -> String? {
        guard let legacy = optionalText(decision.legacyDriver) else { return nil }
        let chosen = optionalText(decision.chosenDriver)
        switch decision.mode {
        case "shadow":
            guard isWait(decision) || chosen != legacy else { return nil }
            return "Legacy chose \(driverLabel(legacy))"
        case "enforce", "enforced":
            guard let chosen, chosen != legacy else { return nil }
            return "Legacy would have used \(driverLabel(legacy))"
        default:
            return nil
        }
    }

    static func executionKindLabel(_ raw: String) -> String {
        switch raw {
        case "chore_implementation": return "Chore"
        case "task_implementation": return "Task"
        case "revision_implementation": return "Revision"
        case "investigation_implementation": return "Investigation"
        case "product_design": return "Product design"
        case "project_design": return "Project design"
        case "conflict_resolution": return "Conflict"
        case "ci_remediation": return "CI fix"
        case "pr_review": return "Review"
        case "pr_review_guide": return "Review guide"
        case "answer_agent": return "Answer"
        case "automation_triage": return "Triage"
        case "progression": return "Progression"
        default: return titleCase(raw)
        }
    }

    /// Newest rows requested for the Routing tab.
    static let listLimit: UInt32 = 200

    /// Says that the disagreement figure is partial once the list is full.
    static func disagreementTruncationNote(_ decisions: [RouteDecision]) -> String? {
        decisions.count >= Int(listLimit)
            ? "Covers only the newest \(listLimit) decisions; any older ones in this range are not counted."
            : nil
    }

    struct DisagreementSummary: Equatable, Sendable {
        var shadowCount: Int
        var comparedCount: Int
        var differingCount: Int

        var line: String {
            if shadowCount == 0 {
                return "No shadow decisions in this list."
            }
            if comparedCount == 0 {
                return "\(shadowCount) shadow \(shadowCount == 1 ? "decision" : "decisions"); none recorded a legacy driver to compare."
            }
            if differingCount == 0 {
                return "Every shadow decision matches the legacy driver (\(comparedCount) compared)."
            }
            let percent = Int((Double(differingCount) / Double(comparedCount) * 100).rounded())
            return "\(differingCount) of \(comparedCount) shadow decisions differ from the legacy driver (\(percent)%)."
        }
    }

    static func disagreement(_ decisions: [RouteDecision]) -> DisagreementSummary {
        let shadow = decisions.filter { $0.mode == "shadow" }
        let compared = shadow.filter {
            ($0.chosenDriver?.isEmpty == false) && ($0.legacyDriver?.isEmpty == false)
        }
        let differing = compared.filter { $0.chosenDriver != $0.legacyDriver }
        return DisagreementSummary(
            shadowCount: shadow.count,
            comparedCount: compared.count,
            differingCount: differing.count
        )
    }

    struct InputLine: Equatable, Identifiable, Sendable {
        var label: String
        var value: String
        var id: String { label }
    }

    static func inputLines(_ decision: RouteDecision) -> [InputLine] {
        var lines: [InputLine] = [
            InputLine(label: "Execution", value: decision.executionId),
            InputLine(label: "Class", value: workClassLabel(decision.workClass)),
            InputLine(label: "Band", value: bandLabel(decision.band)),
            InputLine(label: "Tier", value: tierLabel(decision.tier)),
            InputLine(label: "Mode", value: modeLabel(decision.mode)),
            InputLine(label: "Basis", value: basisLabel(decision.basis)),
            InputLine(label: "Decided", value: timeLabel(decision.decidedAt)),
        ]
        if let digest = optionalText(decision.policyDigest) {
            lines.append(InputLine(label: "Policy", value: digest))
        }
        if let signals = decision.snapshot?.decision?.signals {
            if let effort = optionalText(signals.effortLevel) {
                lines.append(InputLine(label: "Effort", value: effort))
            }
            if let reasoning = optionalText(signals.reasoning) {
                lines.append(InputLine(label: "Reasoning", value: reasoning))
            }
            if let product = optionalText(signals.product) {
                lines.append(InputLine(label: "Product", value: product))
            }
            if let loops = signals.familyCiFixLoops {
                lines.append(InputLine(label: "Family CI-fix loops", value: "\(loops)"))
            }
            if let revisions = signals.familyRevisions {
                lines.append(InputLine(label: "Family revisions", value: "\(revisions)"))
            }
            if let first = optionalText(signals.familyFirstDriver) {
                lines.append(InputLine(label: "Family first driver", value: driverLabel(first)))
            }
        }
        if let pins = decision.snapshot?.decision?.pins, !pins.isEmpty {
            lines.append(InputLine(label: "Pins", value: pins.map(pinText).joined(separator: "; ")))
        }
        if let trial = optionalText(decision.trialKey) {
            let arm = optionalText(decision.trialArm).map { " · \($0)" } ?? ""
            lines.append(InputLine(label: "Trial", value: trial + arm))
        }
        if let outcome = launchOutcomeLabel(decision.launchOutcome) {
            lines.append(InputLine(label: "Launch", value: outcome))
        }
        if let legacy = decision.snapshot?.legacy {
            var text = driverLabel(legacy.driver)
            if let reason = optionalText(legacy.reason) {
                text += " · \(reason)"
            }
            lines.append(InputLine(label: "Legacy", value: text))
        } else if let driver = optionalText(decision.legacyDriver) {
            lines.append(InputLine(label: "Legacy", value: driverLabel(driver)))
        }
        return lines
    }

    static func candidateLine(_ candidate: RouteCandidate) -> String {
        var parts = [driverLabel(candidate.driver)]
        if let model = optionalText(candidate.model) { parts.append(model) }
        if let effort = optionalText(candidate.effort) { parts.append(effort) }
        var detail = [verdictLabel(candidate.verdict)]
        if let band = optionalText(candidate.band) { detail.append(bandLabel(band)) }
        if let weight = candidate.weight { detail.append("weight \(weight)") }
        if let reason = optionalText(candidate.reason) { detail.append(reason) }
        if let until = candidate.nextEligibleAt { detail.append("until \(timeLabel(until))") }
        return "\(parts.joined(separator: " · ")) — \(detail.joined(separator: " · "))"
    }

    static func verdictParagraph(_ decision: RouteDecision) -> String {
        let shadow = isShadow(decision)
        var sentences: [String] = []
        if isWait(decision) {
            if let reason = optionalText(decision.waitReason) {
                sentences.append("Nothing was admissible. \(shadow ? "The router would have waited" : "Waiting"): \(reason).")
                if let until = decision.nextEligibleAt {
                    sentences.append("Next eligible \(timeLabel(until)).")
                }
            } else {
                sentences.append("Nothing was admissible; the router \(shadow ? "would have waited" : "waited").")
            }
        } else {
            var sentence = "\(shadow ? "The router would have chosen" : "Chose") \(driverLabel(decision.chosenDriver))"
            var extras: [String] = []
            if let model = optionalText(decision.chosenModel) { extras.append(model) }
            if let effort = optionalText(decision.chosenEffort) { extras.append(effort) }
            if !extras.isEmpty {
                sentence += " (\(extras.joined(separator: ", ")))"
            }
            sentences.append(sentence + " because \(basisReason(decision.basis)).")
        }
        if shadow {
            sentences.append(isWait(decision)
                ? "Shadow only: the router did not hold the launch."
                : "Shadow only: the router did not change the launch.")
        }
        if let note = disagreementNote(decision) {
            sentences.append("\(note).")
        }
        return sentences.joined(separator: " ")
    }

    static func snapshotMissingNote(_ decision: RouteDecision) -> String? {
        decision.snapshotJson == nil
            ? "Inputs and candidates were cleared after 30 days."
            : nil
    }

    static func latestPerExecution(_ decisions: [RouteDecision]) -> [RouteDecision] {
        var latest: [String: RouteDecision] = [:]
        for decision in decisions {
            if let existing = latest[decision.executionId] {
                if decision.id > existing.id { latest[decision.executionId] = decision }
            } else {
                latest[decision.executionId] = decision
            }
        }
        return latest.values.sorted { $0.decidedAt > $1.decidedAt || ($0.decidedAt == $1.decidedAt && $0.id > $1.id) }
    }

    private static func basisReason(_ basis: String) -> String {
        switch basis {
        case "pin": return "an owner pin or product default fixed it"
        case "only_candidate": return "it was the only driver that could run this work"
        case "weighted": return "it won the weighted draw among open candidates"
        case "next_group": return "the first preference group had no admissible candidate"
        case "metered": return "it draws on metered use after included budget was gone"
        case "trial": return "the family is in a trial treatment arm"
        case "fallback": return "the router was off or faulted, so the legacy decision was used"
        case "wait": return "nothing was admissible"
        default: return basisLabel(basis).lowercased()
        }
    }

    private static func pinText(_ pin: RoutePin) -> String {
        var parts: [String] = []
        if let source = optionalText(pin.source) { parts.append(titleCase(source)) }
        if let driver = optionalText(pin.driver) { parts.append(driverLabel(driver)) }
        if let model = optionalText(pin.model) { parts.append(model) }
        if let effort = optionalText(pin.effort) { parts.append(effort) }
        return parts.isEmpty ? "pin" : parts.joined(separator: " · ")
    }

    private static func optionalText(_ raw: String?) -> String? {
        guard let raw else { return nil }
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? nil : trimmed
    }
}
