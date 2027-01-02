import Foundation

/// Representative `get_router_state` reports for tests and component capture.
enum RouterStateFixtures {
    static let now: Int64 = 1_797_267_600

    static func window(
        id: String,
        windowMinutes: UInt32? = nil,
        role: String = "pacing",
        status: String = "fresh",
        includedBudget: String = "available",
        observedAtEpochS: Int64 = now - 300,
        usedBps: UInt32 = 0,
        creditsUsedMilli: UInt64? = nil,
        creditsTotalMilli: UInt64? = nil,
        resetsAtEpochS: Int64? = now + 3_600,
        resetsAtDate: String? = nil,
        resetIsBound: Bool = false,
        burnBpsPerWorkerHour: UInt32? = nil,
        creditBurnMilliPerWorkerHour: UInt32? = nil,
        burnSource: String = "unknown"
    ) -> RouteWindowState {
        RouteWindowState(
            id: id,
            windowMinutes: windowMinutes,
            role: role,
            status: status,
            includedBudget: includedBudget,
            observedAtEpochS: observedAtEpochS,
            usedBps: usedBps,
            creditsUsedMilli: creditsUsedMilli,
            creditsTotalMilli: creditsTotalMilli,
            resetsAtEpochS: resetsAtEpochS,
            resetsAtDate: resetsAtDate,
            resetIsBound: resetIsBound,
            burnBpsPerWorkerHour: burnBpsPerWorkerHour,
            creditBurnMilliPerWorkerHour: creditBurnMilliPerWorkerHour,
            burnSource: burnSource
        )
    }

    static func allowance(
        _ id: String,
        consumers: [String],
        runningWorkers: UInt32 = 0,
        band: String = "open",
        sustainableWorkersMilli: UInt32? = nil,
        windows: [RouteWindowState]
    ) -> RouteAllowanceState {
        RouteAllowanceState(
            allowance: id,
            consumers: consumers,
            runningWorkers: runningWorkers,
            band: band,
            sustainableWorkersMilli: sustainableWorkersMilli,
            windows: windows
        )
    }

    static func driver(
        _ slug: String,
        enabled: Bool = true,
        health: String = "healthy",
        holds: [RouteHold] = [],
        concurrency: RouteConcurrencyCap? = nil,
        creditCoverage: RouteCreditCoverage? = nil,
        runningWorkers: UInt32 = 0,
        band: String = "open",
        sustainableWorkersMilli: UInt32? = nil,
        allowances: [RouteAllowanceState] = []
    ) -> RouteDriverState {
        RouteDriverState(
            driver: slug,
            enabled: enabled,
            health: health,
            holds: holds,
            concurrency: concurrency,
            creditCoverage: creditCoverage,
            runningWorkers: runningWorkers,
            band: band,
            sustainableWorkersMilli: sustainableWorkersMilli,
            allowances: allowances
        )
    }

    static func populated() -> RouterStateReport {
        let claude = driver(
            "claude",
            creditCoverage: RouteCreditCoverage(enabled: true, available: true),
            runningWorkers: 2,
            band: "open",
            sustainableWorkersMilli: 2_500,
            allowances: [allowance(
                "claude",
                consumers: ["claude"],
                runningWorkers: 2,
                band: "open",
                sustainableWorkersMilli: 2_500,
                windows: [
                    window(id: "Current session", usedBps: 2_000,
                           resetsAtEpochS: now + 3_600,
                           burnBpsPerWorkerHour: 815, burnSource: "prior"),
                    window(id: "Current week", role: "dispatch_limit", usedBps: 6_200,
                           resetsAtEpochS: now + 86_400,
                           burnBpsPerWorkerHour: 400, burnSource: "measured"),
                ]
            )]
        )
        let codex = driver(
            "codex",
            creditCoverage: RouteCreditCoverage(enabled: false, available: false),
            runningWorkers: 0,
            band: "open",
            sustainableWorkersMilli: 4_000,
            allowances: [allowance(
                "codex",
                consumers: ["codex"],
                band: "open",
                sustainableWorkersMilli: 4_000,
                windows: [
                    window(id: "codex:primary", windowMinutes: 300, usedBps: 2_000),
                    window(id: "codex:secondary", windowMinutes: 10_080, role: "dispatch_limit", usedBps: 8_000,
                           resetsAtEpochS: now + 2 * 86_400,
                           burnBpsPerWorkerHour: 120, burnSource: "measured"),
                ]
            )]
        )
        let grok = driver(
            "grok",
            enabled: false,
            sustainableWorkersMilli: nil,
            allowances: [allowance(
                "grok",
                consumers: ["grok"],
                sustainableWorkersMilli: nil,
                windows: [
                    window(id: "weekly", status: "unavailable", includedBudget: "unknown",
                           observedAtEpochS: 0, usedBps: 0, resetsAtEpochS: nil),
                ]
            )]
        )
        let agy = driver(
            "agy",
            creditCoverage: RouteCreditCoverage(enabled: true, available: true),
            runningWorkers: 1,
            band: "open",
            sustainableWorkersMilli: 1_800,
            allowances: [allowance(
                "gemini",
                consumers: ["agy", "agy-3p"],
                runningWorkers: 2,
                band: "open",
                sustainableWorkersMilli: 1_800,
                windows: [
                    window(id: "gemini-weekly", role: "dispatch_limit", usedBps: 4_000,
                           resetsAtEpochS: now + 3 * 86_400,
                           burnBpsPerWorkerHour: 300, burnSource: "prior"),
                ]
            )]
        )
        let agyThirdParty = driver(
            "agy-3p",
            health: "held",
            holds: [RouteHold(reason: "Third-party quota exhausted", nextEligibleAt: now + 1_800)],
            runningWorkers: 1,
            band: "held",
            sustainableWorkersMilli: nil,
            allowances: [
                allowance(
                    "third_party",
                    consumers: ["agy-3p"],
                    runningWorkers: 1,
                    band: "held",
                    sustainableWorkersMilli: nil,
                    windows: [
                        window(id: "3p-weekly", status: "unavailable", includedBudget: "used_up",
                               observedAtEpochS: 0, usedBps: 10_000, resetsAtEpochS: nil),
                    ]
                ),
                allowance(
                    "gemini",
                    consumers: ["agy", "agy-3p"],
                    runningWorkers: 2,
                    band: "open",
                    sustainableWorkersMilli: 1_800,
                    windows: [
                        window(id: "gemini-weekly", role: "dispatch_limit", usedBps: 4_000,
                               resetsAtEpochS: now + 3 * 86_400,
                               burnBpsPerWorkerHour: 300, burnSource: "prior"),
                    ]
                ),
            ]
        )
        let kiro = driver(
            "kiro",
            concurrency: RouteConcurrencyCap(
                limit: 3, occupancy: 1, nextEligibleAt: nil, reason: nil
            ),
            runningWorkers: 1,
            band: "open",
            sustainableWorkersMilli: 3_000,
            allowances: [allowance(
                "kiro_plan",
                consumers: ["kiro"],
                runningWorkers: 1,
                band: "open",
                sustainableWorkersMilli: 3_000,
                windows: [
                    window(id: "plan-credits", status: "fresh", includedBudget: "available",
                           observedAtEpochS: now - 600, usedBps: 22,
                           creditsUsedMilli: 20_280, creditsTotalMilli: 9_326_000,
                           resetsAtEpochS: nil, resetsAtDate: "2027-01-01", resetIsBound: true,
                           creditBurnMilliPerWorkerHour: 1_800, burnSource: "measured"),
                ]
            )]
        )
        let bedrock = driver(
            "bedrock",
            health: "held",
            holds: [RouteHold(reason: "Adaptive concurrency cap reached", nextEligibleAt: now + 300)],
            concurrency: RouteConcurrencyCap(
                limit: 1, occupancy: 1, nextEligibleAt: now + 300,
                reason: "1-worker cap"
            ),
            runningWorkers: 1,
            band: "held",
            sustainableWorkersMilli: 1_000,
            allowances: [allowance(
                "bedrock_pay_per_token",
                consumers: ["bedrock"],
                runningWorkers: 1,
                band: "open",
                sustainableWorkersMilli: 1_000,
                windows: []
            )]
        )
        let openRouter = driver(
            "openrouter",
            enabled: false,
            concurrency: RouteConcurrencyCap(
                limit: 2, occupancy: 0, nextEligibleAt: nil, reason: nil
            ),
            runningWorkers: 0,
            band: "open",
            sustainableWorkersMilli: nil,
            allowances: []
        )
        return RouterStateReport(
            generatedAtEpochS: now,
            policyDigest: "v1:3f9c2a71",
            drivers: [claude, codex, grok, agy, agyThirdParty, kiro, bedrock, openRouter],
            singleDriverClasses: [
                RouteSingleDriverClass(workClass: "review_solo", driver: "claude"),
                RouteSingleDriverClass(workClass: "review_supervisor", driver: "claude"),
                RouteSingleDriverClass(workClass: "review_post_merge", driver: "claude"),
                RouteSingleDriverClass(workClass: "review_guide", driver: "codex"),
                RouteSingleDriverClass(workClass: "answer_agent", driver: "claude"),
            ]
        )
    }

    static func empty() -> RouterStateReport {
        RouterStateReport(
            generatedAtEpochS: now,
            policyDigest: "v1:empty",
            drivers: [],
            singleDriverClasses: []
        )
    }
}