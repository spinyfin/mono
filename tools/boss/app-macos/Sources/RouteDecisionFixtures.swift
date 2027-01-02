import Foundation

/// Representative stored routing decisions for tests and component capture.
enum RouteDecisionFixtures {
    static let decidedAt: Int64 = 1_797_267_600
    static let nextEligibleAt: Int64 = 1_797_354_000

    static let weightedSnapshotJSON = """
    {"decision":{"signals":{"effort_level":"small","reasoning":"standard","product":"boss","family_ci_fix_loops":2,"family_revisions":3,"family_first_driver":"codex"},"pins":[],"overlays":[],"candidates":[{"driver":"claude","model":"sonnet","effort":"medium","model_source":"reasoning","band":"open","weight":4,"verdict":"admissible"},{"driver":"codex","model":"gpt-6.1-sol","effort":"medium","model_source":"driver_default","band":"open","weight":3,"verdict":"chosen"},{"driver":"agy","band":"reserved","weight":0,"verdict":"rejected","reason":"reserved: an open candidate exists"},{"driver":"bedrock","model":"qwen3-coder","effort":"medium","band":"open","weight":2,"verdict":"admissible"}],"pick":{"point":1,"group":1},"basis":"weighted","outcome":"route","route":{"driver":"codex","model":"gpt-6.1-sol","effort":"medium"}},"legacy":{"driver":"claude","reason":"traffic split"}}
    """

    static let waitSnapshotJSON = """
    {"decision":{"signals":{"effort_level":"high","product":"boss"},"candidates":[{"driver":"codex","verdict":"rejected","weight":0,"reason":"held until reset","next_eligible_at":1797354000},{"driver":"claude","verdict":"rejected","weight":0,"reason":"held until reset","next_eligible_at":1797354000}],"basis":"wait","outcome":"wait","reason":"quota held","next_eligible_at":1797354000},"legacy":{"driver":null,"reason":"waiting"}}
    """

    static func weighted(
        id: Int64 = 11,
        executionId: String = "execution-0",
        mode: String = "shadow",
        chosenDriver: String? = "codex",
        legacyDriver: String? = "claude",
        launchOutcome: String? = "started"
    ) -> RouteDecision {
        RouteDecision(
            id: id,
            executionId: executionId,
            decidedAt: decidedAt,
            mode: mode,
            policyDigest: "v1:3f9c2a71",
            workClass: "revision_ci",
            band: "finish",
            tier: "standard",
            chosenDriver: chosenDriver,
            chosenModel: "gpt-6.1-sol",
            chosenEffort: "medium",
            basis: "weighted",
            legacyDriver: legacyDriver,
            waitReason: nil,
            nextEligibleAt: nil,
            launchOutcome: launchOutcome,
            trialKey: nil,
            trialArm: nil,
            snapshotJson: weightedSnapshotJSON
        )
    }

    static func matchingShadow(id: Int64 = 12, executionId: String = "execution-1") -> RouteDecision {
        weighted(id: id, executionId: executionId, chosenDriver: "codex", legacyDriver: "codex")
    }

    static func wait(id: Int64 = 13, executionId: String = "execution-2") -> RouteDecision {
        RouteDecision(
            id: id,
            executionId: executionId,
            decidedAt: decidedAt - 3600,
            mode: "shadow",
            policyDigest: "v1:3f9c2a71",
            workClass: "implementation",
            band: "start",
            tier: "standard",
            chosenDriver: nil,
            chosenModel: nil,
            chosenEffort: nil,
            basis: "wait",
            legacyDriver: nil,
            waitReason: "quota held",
            nextEligibleAt: nextEligibleAt,
            launchOutcome: nil,
            trialKey: nil,
            trialArm: nil,
            snapshotJson: waitSnapshotJSON
        )
    }

    static func expiredSnapshot(id: Int64 = 14, executionId: String = "execution-3") -> RouteDecision {
        var decision = weighted(id: id, executionId: executionId, chosenDriver: "codex", legacyDriver: "codex")
        decision.snapshotJson = nil
        decision.workClass = "implementation"
        decision.basis = "only_candidate"
        decision.chosenModel = "gpt-6.2-sol"
        return decision
    }

    static func enforcedPin(id: Int64 = 15, executionId: String = "execution-4") -> RouteDecision {
        var decision = weighted(
            id: id,
            executionId: executionId,
            mode: "enforce",
            chosenDriver: "claude",
            legacyDriver: "claude",
            launchOutcome: "started"
        )
        decision.basis = "pin"
        decision.workClass = "investigation"
        decision.chosenModel = "sonnet"
        decision.chosenEffort = "high"
        return decision
    }

    static func populatedList() -> [RouteDecision] {
        [
            weighted(),
            matchingShadow(),
            wait(),
            expiredSnapshot(),
            enforcedPin(),
        ]
    }

    static func wireObject(_ decision: RouteDecision) -> [String: Any] {
        let encoder = JSONEncoder()
        encoder.keyEncodingStrategy = .convertToSnakeCase
        let data = try! encoder.encode(decision)
        return try! JSONSerialization.jsonObject(with: data) as! [String: Any]
    }
}
