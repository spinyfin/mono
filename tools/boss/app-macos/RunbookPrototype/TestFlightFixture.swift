import Foundation

enum TestFlightFixture {
    static let runbookID = "boss-ios-testflight"

    static let definition = RunbookDefinition(
        id: runbookID,
        shortPickerTitle: "TestFlight setup (10 steps)",
        title: "Release Boss iOS to TestFlight",
        project: "Boss iOS TestFlight",
        sourcePath: "tools/boss/docs/runbooks/boss-ios-testflight-release.md",
        intro: "Ships inert until Apple portal provisioning, Buildkite cluster secrets, and the release pipeline are verified. Setting BOSS_IOS_TESTFLIGHT_ENABLED=1 enables manual and hourly main releases.",
        steps: [
            RunbookStepDefinition(
                id: "agreements",
                code: "S1",
                section: "Apple portal provisioning",
                title: "Accept pending Apple Developer agreements",
                actor: .owner(whereLabel: "in browser"),
                prerequisiteIDs: [],
                instructions: [
                    "Sign in as the Apple Developer Account Holder for team 6ZYE3S7J62 and accept any pending Program License Agreement.",
                    "Any pending license agreement blocks App Store Connect profile queries and TestFlight uploads across the whole team."
                ],
                links: [
                    StepLink(label: "Open Apple Developer Account", url: "https://developer.apple.com/account")
                ],
                snippets: [],
                checkSpec: .automatic(
                    source: "App Store Connect GET /v1/profiles?limit=1",
                    whatItChecks: "Confirms App Store Connect allows provisioning queries without a missing-agreements 403 error.",
                    passingObservation: "HTTP 200 on /v1/profiles — no pending Program License Agreement blocks provisioning for team 6ZYE3S7J62.",
                    sampleFailureReason: "App Store Connect returned 403 (Required agreements missing or expired). Accept the updated Program License Agreement at developer.apple.com/account."
                ),
                agentSpec: nil,
                externalCompletionHint: "Simulate accepting agreement in browser",
                sampleQuestions: [
                    StepQuestionSample(
                        question: "Does this also check Paid Applications tax forms?",
                        answer: "No. Apple's REST API only reports Program License Agreements that block provisioning and TestFlight uploads (/v1/profiles). Free internal TestFlight builds do not require Paid Applications tax schedules."
                    ),
                    StepQuestionSample(
                        question: "Which Apple role is needed here?",
                        answer: "Only the Account Holder for team 6ZYE3S7J62 can accept a Program License Agreement; Admin accounts can complete provisioning once agreements are accepted."
                    )
                ]
            ),
            RunbookStepDefinition(
                id: "app-id",
                code: "S2",
                section: "Apple portal provisioning",
                title: "Confirm explicit App ID dev.spinyfin.bossios",
                actor: .owner(whereLabel: "in browser"),
                prerequisiteIDs: ["agreements"],
                instructions: [
                    "Confirm that explicit App ID dev.spinyfin.bossios is registered under team 6ZYE3S7J62 (not a wildcard identifier).",
                    "If cable installs already registered this bundle identifier during local iPhone development, this step passes automatically."
                ],
                links: [
                    StepLink(label: "Open Apple Identifiers", url: "https://developer.apple.com/account/resources/identifiers/list")
                ],
                snippets: [
                    StepSnippet(label: "Explicit Bundle ID", code: "dev.spinyfin.bossios", isShellCommand: false)
                ],
                checkSpec: .automatic(
                    source: "App Store Connect GET /v1/bundleIds?filter[identifier]=dev.spinyfin.bossios",
                    whatItChecks: "Checks that explicit identifier dev.spinyfin.bossios exists under team seed 6ZYE3S7J62.",
                    passingObservation: "Found explicit App ID 6ZYE3S7J62.dev.spinyfin.bossios (bundle record 8X92K1L).",
                    sampleFailureReason: "No explicit bundle identifier matching dev.spinyfin.bossios was found under team 6ZYE3S7J62."
                ),
                agentSpec: nil,
                externalCompletionHint: "Simulate registering App ID in browser",
                sampleQuestions: [
                    StepQuestionSample(
                        question: "Why did this step pass before I touched TestFlight?",
                        answer: "Earlier local iPhone builds registered dev.spinyfin.bossios under team 6ZYE3S7J62, and App Store Connect reuses the same explicit App ID for TestFlight distribution."
                    )
                ]
            ),
            RunbookStepDefinition(
                id: "signing-files",
                code: "S3",
                section: "Apple portal provisioning",
                title: "Export Apple Distribution .p12 and App Store profile",
                actor: .owner(whereLabel: "on Mac"),
                prerequisiteIDs: ["app-id"],
                instructions: [
                    "Export team 6ZYE3S7J62's Apple Distribution certificate and private key as a password-protected .p12 without revoking flunge's active certificate.",
                    "Create and download an App Store Connect provisioning profile for dev.spinyfin.bossios matching that certificate, with no device list.",
                    "Local verification inspects only public certificate dates, team ID, SHA-1 match, and profile entitlements in memory — private key bytes are never saved."
                ],
                links: [
                    StepLink(label: "Open Certificates", url: "https://developer.apple.com/account/resources/certificates/list"),
                    StepLink(label: "Open Provisioning Profiles", url: "https://developer.apple.com/account/resources/profiles/list")
                ],
                snippets: [
                    StepSnippet(label: "List local code-signing identities in Keychain", code: "security find-identity -v -p codesigning"),
                    StepSnippet(label: "Expected signing identity prefix", code: "Apple Distribution: Brian Duff (6ZYE3S7J62)", isShellCommand: false)
                ],
                checkSpec: .automatic(
                    source: "Local Security.framework certificate & profile check",
                    whatItChecks: "Confirms team 6ZYE3S7J62, bundle ID dev.spinyfin.bossios, get-task-allow=false, 0 devices, matching certificate SHA-1, and future expiry.",
                    passingObservation: "Apple Distribution: Brian Duff (6ZYE3S7J62) matches Boss_iOS_App_Store.mobileprovision (0 devices, get-task-allow=false, valid until Feb 23, 2027).",
                    sampleFailureReason: "Profile \"Boss iOS Dev\" is a Development profile with 2 devices and get-task-allow=true. Download an App Store Connect distribution profile for dev.spinyfin.bossios with no device list."
                ),
                agentSpec: nil,
                externalCompletionHint: "Simulate choosing valid .p12 and App Store profile",
                sampleQuestions: [
                    StepQuestionSample(
                        question: "Why must I not revoke the existing certificate?",
                        answer: "The CI Mac workers share Apple Distribution: Brian Duff (6ZYE3S7J62) for flunge iOS jobs. Revoking it would break flunge signing immediately; export the existing identity from Keychain instead."
                    ),
                    StepQuestionSample(
                        question: "What happens after I delete the .p12 from disk?",
                        answer: "Later checks reuse the non-secret certificate and profile expiry dates recorded during verification, so deleting the local .p12 after uploading to Buildkite will not undo this check."
                    )
                ]
            ),
            RunbookStepDefinition(
                id: "api-key-role",
                code: "S4",
                section: "Apple portal provisioning",
                title: "Confirm team API key can upload builds and edit beta notes",
                actor: .owner(whereLabel: "in browser"),
                prerequisiteIDs: ["app-id"],
                instructions: [
                    "In App Store Connect › Users and Access › Integrations, confirm the team App Store Connect API key has App Manager or Admin access and Full Access to all apps.",
                    "A read-only key still passes app lookup checks, then fails partway through uploading the first IPA or writing en-US beta release notes."
                ],
                links: [
                    StepLink(label: "Open App Store Connect API Keys", url: "https://appstoreconnect.apple.com/access/integrations/api")
                ],
                snippets: [],
                checkSpec: .notCheckable(
                    reason: "Apple's REST API provides no endpoint to inspect an API key's own role permissions without performing a live build upload."
                ),
                agentSpec: nil,
                externalCompletionHint: nil,
                sampleQuestions: [
                    StepQuestionSample(
                        question: "Why can't Boss check the API key role automatically?",
                        answer: "App Store Connect API v1 omits /v1/apiKeys; a key can query apps and profiles yet still be refused when uploading a binary or editing betaBuildLocalizations."
                    )
                ]
            ),
            RunbookStepDefinition(
                id: "app-record",
                code: "S5",
                section: "App Store Connect setup",
                title: "Create Boss app record (SKU boss-ios) in App Store Connect",
                actor: .owner(whereLabel: "in browser"),
                prerequisiteIDs: ["app-id"],
                instructions: [
                    "Create the iOS app record in App Store Connect choosing explicit bundle ID dev.spinyfin.bossios, SKU boss-ios, and Full Access.",
                    "Apple does not allow creating a new app record over REST, so this one-time creation happens in the browser before an agent configures TestFlight groups."
                ],
                links: [
                    StepLink(label: "Open App Store Connect Apps", url: "https://appstoreconnect.apple.com/apps")
                ],
                snippets: [
                    StepSnippet(label: "SKU", code: "boss-ios", isShellCommand: false)
                ],
                checkSpec: .automatic(
                    source: "App Store Connect GET /v1/apps?filter[bundleId]=dev.spinyfin.bossios",
                    whatItChecks: "Confirms an App Store Connect app record exists for dev.spinyfin.bossios with SKU boss-ios.",
                    passingObservation: "Found App Store Connect app \"Boss\" (bundleId dev.spinyfin.bossios, SKU boss-ios, id 6739412804).",
                    sampleFailureReason: "No App Store Connect app record found for bundleId dev.spinyfin.bossios."
                ),
                agentSpec: nil,
                externalCompletionHint: "Simulate creating app record in App Store Connect",
                sampleQuestions: [
                    StepQuestionSample(
                        question: "Can an agent create the app record via the API?",
                        answer: "No — App Store Connect REST API v1 has GET/PATCH /v1/apps but no POST /v1/apps. Once you create the shell app record in Safari, the agent can create the Boss Internal group in S6."
                    )
                ]
            ),
            RunbookStepDefinition(
                id: "internal-group",
                code: "S6",
                section: "App Store Connect setup",
                title: "Create internal group Boss Internal with automatic distribution",
                actor: .either(whereLabel: "App Store Connect"),
                prerequisiteIDs: ["app-record"],
                instructions: [
                    "Create internal TestFlight group \"Boss Internal\" on the Boss app record, enable automatic build distribution, and add team testers.",
                    "An agent can prepare and apply this change over the App Store Connect API once you approve."
                ],
                links: [
                    StepLink(label: "Open TestFlight Groups", url: "https://appstoreconnect.apple.com/apps")
                ],
                snippets: [
                    StepSnippet(label: "Internal group name", code: "Boss Internal", isShellCommand: false)
                ],
                checkSpec: .automatic(
                    source: "App Store Connect GET /v1/apps/{id}/betaGroups",
                    whatItChecks: "Checks that internal group \"Boss Internal\" exists with hasAccessToAllBuilds=true and at least one team tester.",
                    passingObservation: "Internal group \"Boss Internal\" active with automatic distribution enabled (2 App Store Connect team testers).",
                    sampleFailureReason: "Internal group \"Boss Internal\" was not found on Boss (dev.spinyfin.bossios)."
                ),
                agentSpec: AgentActionSpec(
                    buttonTitle: "Do this for me",
                    prepDescription: "Checking existing TestFlight groups on Boss (dev.spinyfin.bossios)…",
                    progressStages: [
                        "Creating internal group \"Boss Internal\" in App Store Connect…",
                        "Enabling automatic distribution and adding team testers…",
                        "Verifying group settings against App Store Connect…"
                    ],
                    approvalIfExternal: ApprovalProposal(
                        summaryTitle: "Create internal TestFlight group \"Boss Internal\"",
                        serviceWhere: "App Store Connect · app Boss (dev.spinyfin.bossios)",
                        changesInPlainWords: [
                            "Create internal beta group \"Boss Internal\" on Boss (dev.spinyfin.bossios).",
                            "Turn on automatic distribution so every valid uploaded build is available to internal testers immediately.",
                            "Add existing App Store Connect team users as internal testers."
                        ],
                        safetyAndUndo: "Internal-only group — does not submit anything to external Beta App Review, and can be edited or removed in App Store Connect at any time.",
                        exactRequests: [
                            "POST https://api.appstoreconnect.apple.com/v1/betaGroups (name: \"Boss Internal\", isInternalGroup: true, hasAccessToAllBuilds: true)",
                            "POST https://api.appstoreconnect.apple.com/v1/betaGroups/{id}/relationships/betaTesters"
                        ]
                    ),
                    stuckSampleDoneSoFar: "Created internal group \"Boss Internal\" with automatic build distribution turned on.",
                    stuckSampleWhatIsLeft: "One invited tester has not accepted their App Store Connect team invitation yet. Ask them to accept the email invite or add another active team user, then click Check now."
                ),
                externalCompletionHint: "Simulate creating Boss Internal group in browser",
                sampleQuestions: [
                    StepQuestionSample(
                        question: "Does an internal group trigger Apple Beta App Review?",
                        answer: "No. Internal groups are restricted to up to 100 App Store Connect team members and distribute builds as soon as Apple finishes automated binary processing (VALID)."
                    )
                ]
            ),
            RunbookStepDefinition(
                id: "cluster-secrets",
                code: "S7",
                section: "Buildkite pipeline & secrets",
                title: "Store 8 Buildkite cluster secrets for mono-boss-ios-release",
                actor: .owner(whereLabel: "Buildkite"),
                prerequisiteIDs: ["signing-files", "api-key-role"],
                instructions: [
                    "Store the 8 signing and App Store Connect secrets in Buildkite's flunge Default cluster and grant access to pipeline mono-boss-ios-release.",
                    "No Mac CI worker needs a certificate, provisioning profile, or persistent keychain entry installed — temporary keychains are deleted on job exit.",
                    "Checks inspect only secret key names in the cluster; secret values are write-only and never read or logged."
                ],
                links: [
                    StepLink(label: "Open Buildkite Cluster Secrets", url: "https://buildkite.com/organizations/flunge/clusters")
                ],
                snippets: [
                    StepSnippet(
                        label: "Copy base64 of exported .p12 to clipboard without printing it",
                        code: "base64 -i <path-to-exported-cert.p12> | pbcopy"
                    ),
                    StepSnippet(
                        label: "Required secret names in flunge Default cluster (never paste values into chat)",
                        code: """
                        BOSS_DEVELOPER_TEAM_ID
                        BOSS_IOS_DISTRIBUTION_IDENTITY
                        BOSS_IOS_DISTRIBUTION_P12_BASE64
                        BOSS_IOS_DISTRIBUTION_P12_PASSWORD
                        BOSS_IOS_PROVISIONING_PROFILE_BASE64
                        APP_STORE_CONNECT_KEY_ID
                        APP_STORE_CONNECT_ISSUER_ID
                        APP_STORE_CONNECT_PRIVATE_KEY
                        """,
                        isShellCommand: false
                    )
                ],
                checkSpec: .automatic(
                    source: "Buildkite GraphQL clusterSecrets (key names only)",
                    whatItChecks: "Confirms all 8 required secret names exist in flunge Default cluster without reading any secret values.",
                    passingObservation: "All 8 required secret names present in flunge Default cluster (4 shared Apple/team keys + 4 iOS distribution keys).",
                    sampleFailureReason: "6 of 8 secret names found in flunge Default cluster; still missing BOSS_IOS_DISTRIBUTION_P12_BASE64 and BOSS_IOS_PROVISIONING_PROFILE_BASE64."
                ),
                agentSpec: nil,
                externalCompletionHint: "Simulate uploading remaining secrets to Buildkite",
                sampleQuestions: [
                    StepQuestionSample(
                        question: "Are any of these 8 secrets already in the cluster?",
                        answer: "Usually 4 already exist from Mac signing and tools/testflight (BOSS_DEVELOPER_TEAM_ID and the three APP_STORE_CONNECT_* keys). Check now shows which exact names are still missing."
                    ),
                    StepQuestionSample(
                        question: "Where do secret values go when uploaded?",
                        answer: "Straight from your browser or Keychain-authenticated uploader to Buildkite's cluster secret store — never into chat, logs, or the Boss database."
                    )
                ]
            ),
            RunbookStepDefinition(
                id: "register-pipeline",
                code: "S8",
                section: "Buildkite pipeline & secrets",
                title: "Register mono-boss-ios-release pipeline (inert) and hourly UTC schedule",
                actor: .agent,
                prerequisiteIDs: [],
                instructions: [
                    "Register pipeline mono-boss-ios-release against spinyfin/mono (default branch main) using .buildkite/pipeline-boss-ios-release.yml.",
                    "Keep push builds, pull-request builds, and job retries disabled; set concurrency group mono-boss-ios-release to limit 1 on macos-arm64; add hourly schedule 0 * * * * UTC.",
                    "Leave BOSS_IOS_TESTFLIGHT_ENABLED=0 while provisioning finishes so scheduled runs stay inert."
                ],
                links: [
                    StepLink(label: "Open Buildkite Pipelines", url: "https://buildkite.com/flunge")
                ],
                snippets: [
                    StepSnippet(
                        label: "Bootstrap command",
                        code: "buildkite-agent pipeline upload .buildkite/pipeline-boss-ios-release.yml"
                    ),
                    StepSnippet(
                        label: "Hourly schedule (UTC)",
                        code: "0 * * * *",
                        isShellCommand: false
                    )
                ],
                checkSpec: .automatic(
                    source: "Buildkite GET /v2/organizations/flunge/pipelines/mono-boss-ios-release",
                    whatItChecks: "Checks repo spinyfin/mono, branch main, bootstrap command, push/PR builds disabled, retries off, and cron 0 * * * * UTC.",
                    passingObservation: "Pipeline flunge/mono-boss-ios-release registered on spinyfin/mono (main), push/PR off, retries off, hourly schedule 0 * * * * UTC active.",
                    sampleFailureReason: "Pipeline mono-boss-ios-release exists, but checkout tag-push permission or the 0 * * * * UTC schedule is missing."
                ),
                agentSpec: AgentActionSpec(
                    buttonTitle: "Do this for me",
                    prepDescription: "Inspecting flunge Buildkite pipelines for mono-boss-ios-release…",
                    progressStages: [
                        "Creating pipeline mono-boss-ios-release on spinyfin/mono (inert)…",
                        "Adding hourly schedule 0 * * * * UTC on main…",
                        "Checking pipeline settings and schedule…"
                    ],
                    approvalIfExternal: ApprovalProposal(
                        summaryTitle: "Create inert Buildkite pipeline and hourly schedule",
                        serviceWhere: "Buildkite · organization flunge (mono-boss-ios-release)",
                        changesInPlainWords: [
                            "Create pipeline mono-boss-ios-release for spinyfin/mono (branch main) running .buildkite/pipeline-boss-ios-release.yml.",
                            "Disable push builds, pull-request builds, and job retries, and set BOSS_IOS_TESTFLIGHT_ENABLED=0 so nothing releases yet.",
                            "Create an hourly schedule (0 * * * * UTC) on main."
                        ],
                        safetyAndUndo: "Completely inert while BOSS_IOS_TESTFLIGHT_ENABLED=0 — scheduled jobs exit before fetching tags, loading secrets, or running Bazel.",
                        exactRequests: [
                            "POST https://api.buildkite.com/v2/organizations/flunge/pipelines (name: \"mono-boss-ios-release\", env: { BOSS_IOS_TESTFLIGHT_ENABLED: \"0\" })",
                            "POST https://graphql.buildkite.com/v1 (pipelineScheduleCreate cronline: \"0 * * * *\", branch: \"main\")"
                        ]
                    ),
                    stuckSampleDoneSoFar: "Created pipeline mono-boss-ios-release (inert) and configured hourly schedule 0 * * * * UTC.",
                    stuckSampleWhatIsLeft: "The Buildkite repository deploy key on spinyfin/mono is read-only, and releases need tag-push permission for boss-ios-v* tags. Grant write/tag permission on GitHub, then click Check now."
                ),
                externalCompletionHint: nil,
                sampleQuestions: [
                    StepQuestionSample(
                        question: "Why can this step run before Apple setup is done?",
                        answer: "With BOSS_IOS_TESTFLIGHT_ENABLED=0, the pipeline exits cleanly on line 1 before loading any Apple or Buildkite secrets, so it is safe to register early."
                    )
                ]
            ),
            RunbookStepDefinition(
                id: "enable-and-build",
                code: "S9",
                section: "First release & phone check",
                title: "Set BOSS_IOS_TESTFLIGHT_ENABLED=1 and run first main build",
                actor: .agent,
                prerequisiteIDs: ["agreements", "signing-files", "api-key-role", "internal-group", "cluster-secrets", "register-pipeline"],
                instructions: [
                    "After Apple portal and cluster secret checks pass, set BOSS_IOS_TESTFLIGHT_ENABLED=1 in the pipeline environment and start a new build on main (never retry an old job).",
                    "The build runs iOS tests, signs Boss 1.0.0 with BUILDKITE_BUILD_NUMBER, uploads with Apple validation, waits for App Store Connect VALID, and pushes tag boss-ios-v1.0.0-b<build>."
                ],
                links: [
                    StepLink(label: "Open mono-boss-ios-release", url: "https://buildkite.com/flunge/mono-boss-ios-release")
                ],
                snippets: [
                    StepSnippet(
                        label: "Inspect existing Boss iOS release tags on origin",
                        code: "git fetch origin 'refs/tags/boss-ios-v*:refs/tags/boss-ios-v*' && git tag -l 'boss-ios-v*'"
                    ),
                    StepSnippet(label: "Enable variable", code: "BOSS_IOS_TESTFLIGHT_ENABLED=1", isShellCommand: false)
                ],
                checkSpec: .automatic(
                    source: "Buildkite builds + App Store Connect /v1/builds",
                    whatItChecks: "Confirms BOSS_IOS_TESTFLIGHT_ENABLED=1 and at least one passed main build matches a VALID App Store Connect build.",
                    passingObservation: "BOSS_IOS_TESTFLIGHT_ENABLED=1 · Buildkite main build #42 passed · App Store Connect build 1.0.0 (42) is VALID · tag boss-ios-v1.0.0-b42 pushed.",
                    sampleFailureReason: "Buildkite build #42 failed during upload --validate: App Store Connect rejected provisioning profile entitlement mismatch."
                ),
                agentSpec: AgentActionSpec(
                    buttonTitle: "Do this for me",
                    prepDescription: "Verifying prerequisites and reading mono-boss-ios-release environment…",
                    progressStages: [
                        "Setting BOSS_IOS_TESTFLIGHT_ENABLED=1 and starting main build #42…",
                        "Build #42 passed signing & upload; waiting for App Store Connect VALID…",
                        "Confirming VALID build 1.0.0 (42) and tag boss-ios-v1.0.0-b42…"
                    ],
                    approvalIfExternal: ApprovalProposal(
                        summaryTitle: "Enable TestFlight releases and start the first main build",
                        serviceWhere: "Buildkite (flunge/mono-boss-ios-release) → App Store Connect (Boss Internal) & GitHub (spinyfin/mono)",
                        changesInPlainWords: [
                            "Set BOSS_IOS_TESTFLIGHT_ENABLED from 0 to 1 on Buildkite pipeline flunge/mono-boss-ios-release.",
                            "Start a new build on main (commit 28299b23), which compiles, signs, and uploads Boss iOS 1.0.0 (build 42) to App Store Connect and distributes it to Boss Internal.",
                            "Once Apple marks the build VALID, push tag boss-ios-v1.0.0-b42 to spinyfin/mono."
                        ],
                        safetyAndUndo: "To pause releases at any time, set BOSS_IOS_TESTFLIGHT_ENABLED back to 0 in Buildkite, or expire build 1.0.0 (42) in App Store Connect.",
                        exactRequests: [
                            "PATCH https://api.buildkite.com/v2/organizations/flunge/pipelines/mono-boss-ios-release (env.BOSS_IOS_TESTFLIGHT_ENABLED: \"0\" -> \"1\")",
                            "POST https://api.buildkite.com/v2/organizations/flunge/pipelines/mono-boss-ios-release/builds (branch: \"main\", commit: \"HEAD\")"
                        ]
                    ),
                    stuckSampleDoneSoFar: "Set BOSS_IOS_TESTFLIGHT_ENABLED=1 and uploaded build 1.0.0 (42) to App Store Connect (processingState=VALID).",
                    stuckSampleWhatIsLeft: "Tag push boss-ios-v1.0.0-b42 failed after VALID because main branch tag protection blocked the agent key. Confirm commit 28299b23 and push the tag or start a fresh build."
                ),
                externalCompletionHint: "Simulate starting and passing build #42 in Buildkite",
                sampleQuestions: [
                    StepQuestionSample(
                        question: "Will the next hourly no-op build make this step fail?",
                        answer: "No. Hourly scheduled runs with no iOS changes exit passed in under 30 seconds without uploading to Apple; the check keeps matching passed main build #42 against VALID build 1.0.0 (42)."
                    ),
                    StepQuestionSample(
                        question: "Why must we never retry a failed release job?",
                        answer: "BUILDKITE_BUILD_NUMBER is baked into CFBundleVersion. Apple rejects duplicate build numbers, so every attempt after upload must start a brand-new build."
                    )
                ]
            ),
            RunbookStepDefinition(
                id: "iphone-testflight",
                code: "S10",
                section: "First release & phone check",
                title: "Install from TestFlight on iPhone and connect to Boss",
                actor: .owner(whereLabel: "on iPhone"),
                prerequisiteIDs: ["enable-and-build"],
                instructions: [
                    "Install Boss from TestFlight on your iPhone (remove an old cable-installed development copy first if prompted), pair if needed, and connect to this Mac.",
                    "This step ticks itself automatically the moment an iPhone connects reporting TestFlight version 1.0.0 (42) — cable development builds do not count."
                ],
                links: [],
                snippets: [
                    StepSnippet(label: "Expected session version string", code: "1.0.0 (42)", isShellCommand: false)
                ],
                checkSpec: .automatic(
                    source: "Boss paired devices (Handshake client_version)",
                    whatItChecks: "Checks that an unrevoked iOS device connected after S9 reporting BossFullVersion 1.0.0 (42) or newer.",
                    passingObservation: "Brian's iPhone connected over Tailscale running Boss iOS 1.0.0 (42) — verified TestFlight build.",
                    sampleFailureReason: "Brian's iPhone connected with cable-installed version 0.0.0-dev-unstamped instead of TestFlight build 1.0.0 (42)."
                ),
                agentSpec: nil,
                externalCompletionHint: "Simulate iPhone connecting from TestFlight 1.0.0 (42)",
                sampleQuestions: [
                    StepQuestionSample(
                        question: "Does installing over a cable build require re-pairing?",
                        answer: "Switching from a local development certificate to TestFlight can require deleting the development app and pairing once. Future TestFlight updates preserve pairing."
                    )
                ]
            )
        ]
    )

    static func initialSession(for situation: RunbookSituation) -> PersistedRunbookSession {
        var states: [String: StepRunState] = [:]
        for step in definition.steps {
            states[step.id] = .pending(note: nil)
        }

        let s1Pass = StepRunState.checked(
            whenLabel: "Checked 14 minutes ago",
            exactTime: "Today at 4:10 PM",
            observed: "HTTP 200 on /v1/profiles — no pending Program License Agreement blocks team 6ZYE3S7J62.",
            source: "App Store Connect GET /v1/profiles?limit=1"
        )
        let s2Pass = StepRunState.checked(
            whenLabel: "Checked 14 minutes ago",
            exactTime: "Today at 4:10 PM",
            observed: "Found explicit App ID 6ZYE3S7J62.dev.spinyfin.bossios (bundle record 8X92K1L).",
            source: "App Store Connect GET /v1/bundleIds"
        )
        let s3Pass = StepRunState.checked(
            whenLabel: "Checked 9 minutes ago",
            exactTime: "Today at 4:15 PM",
            observed: "Apple Distribution: Brian Duff (6ZYE3S7J62) matches Boss_iOS_App_Store.mobileprovision (0 devices, valid until Feb 23, 2027).",
            source: "Local Security.framework certificate & profile check"
        )
        let s4Done = StepRunState.markedDoneByOwner(
            whenLabel: "Marked done 8 minutes ago",
            exactTime: "Today at 4:16 PM"
        )
        let s5Pass = StepRunState.checked(
            whenLabel: "Checked 6 minutes ago",
            exactTime: "Today at 4:18 PM",
            observed: "Found App Store Connect app \"Boss\" (dev.spinyfin.bossios, SKU boss-ios, id 6739412804).",
            source: "App Store Connect GET /v1/apps"
        )
        let s6Pass = StepRunState.checked(
            whenLabel: "Checked 4 minutes ago",
            exactTime: "Today at 4:20 PM",
            observed: "Internal group \"Boss Internal\" active with automatic distribution enabled (2 team testers).",
            source: "App Store Connect GET /v1/apps/{id}/betaGroups"
        )
        let s7Pass = StepRunState.checked(
            whenLabel: "Checked 3 minutes ago",
            exactTime: "Today at 4:21 PM",
            observed: "All 8 required secret names present in flunge Default cluster with mono-boss-ios-release access.",
            source: "Buildkite GraphQL clusterSecrets (key names only)"
        )
        let s8Pass = StepRunState.checked(
            whenLabel: "Checked 2 minutes ago",
            exactTime: "Today at 4:22 PM",
            observed: "Pipeline flunge/mono-boss-ios-release registered on spinyfin/mono (main), push/PR off, cron 0 * * * * UTC.",
            source: "Buildkite GET /v2/organizations/flunge/pipelines/mono-boss-ios-release"
        )

        switch situation {
        case .justOpened:
            // Starts unchecked; opening check pass ticks S1 and S2 automatically.
            return PersistedRunbookSession(
                situation: situation,
                selectedStepID: "signing-files",
                stepStates: states,
                questionsByStep: [:],
                expandedEvidenceStepIDs: []
            )

        case .halfDone:
            states["agreements"] = s1Pass
            states["app-id"] = s2Pass
            states["signing-files"] = s3Pass
            states["api-key-role"] = s4Done
            states["app-record"] = s5Pass
            states["internal-group"] = s6Pass
            states["cluster-secrets"] = .pending(
                note: "Checked 2 minutes ago: 6 of 8 secret names found in flunge Default cluster; still missing BOSS_IOS_DISTRIBUTION_P12_BASE64 and BOSS_IOS_PROVISIONING_PROFILE_BASE64."
            )
            states["register-pipeline"] = .agentWorking(
                stageText: "Adding hourly schedule 0 * * * * UTC on mono-boss-ios-release…",
                fraction: 0.65,
                finishedActionAwaitingCheck: false
            )
            return PersistedRunbookSession(
                situation: situation,
                selectedStepID: "cluster-secrets",
                stepStates: states,
                questionsByStep: [:],
                expandedEvidenceStepIDs: []
            )

        case .failedAndRegressed:
            states["agreements"] = .regressed(
                wasTrueWhen: "Checked yesterday at 3:40 PM",
                failedWhen: "Failed 3 minutes ago",
                exactTime: "Today at 4:21 PM",
                reason: "Apple posted a new Program License Agreement. App Store Connect returned 403 (Required agreements missing or expired) on /v1/profiles — accept it at developer.apple.com/account.",
                source: "App Store Connect GET /v1/profiles?limit=1"
            )
            states["app-id"] = s2Pass
            states["signing-files"] = .checkFailed(
                whenLabel: "Failed 2 minutes ago",
                exactTime: "Today at 4:22 PM",
                reason: "Profile \"Boss iOS Dev\" is a Development profile (2 devices, get-task-allow=true). Export an App Store Connect distribution profile for dev.spinyfin.bossios with no device list.",
                source: "Local Security.framework certificate & profile check"
            )
            states["api-key-role"] = s4Done
            states["app-record"] = s5Pass
            states["internal-group"] = s6Pass
            states["register-pipeline"] = s8Pass
            return PersistedRunbookSession(
                situation: situation,
                selectedStepID: "signing-files",
                stepStates: states,
                questionsByStep: [:],
                expandedEvidenceStepIDs: ["agreements", "signing-files"]
            )

        case .needsApproval:
            states["agreements"] = s1Pass
            states["app-id"] = s2Pass
            states["signing-files"] = s3Pass
            states["api-key-role"] = s4Done
            states["app-record"] = s5Pass
            states["internal-group"] = s6Pass
            states["cluster-secrets"] = s7Pass
            states["register-pipeline"] = s8Pass
            if let proposal = definition.steps.first(where: { $0.id == "enable-and-build" })?.agentSpec?.approvalIfExternal {
                states["enable-and-build"] = .needsApproval(
                    proposal: proposal,
                    preparedWhen: "Prepared 1 minute ago"
                )
            }
            return PersistedRunbookSession(
                situation: situation,
                selectedStepID: "enable-and-build",
                stepStates: states,
                questionsByStep: [:],
                expandedEvidenceStepIDs: []
            )

        case .everythingDone:
            states["agreements"] = s1Pass
            states["app-id"] = s2Pass
            states["signing-files"] = s3Pass
            states["api-key-role"] = s4Done
            states["app-record"] = s5Pass
            states["internal-group"] = s6Pass
            states["cluster-secrets"] = s7Pass
            states["register-pipeline"] = s8Pass
            states["enable-and-build"] = .checked(
                whenLabel: "Checked 2 minutes ago",
                exactTime: "Today at 4:22 PM",
                observed: "BOSS_IOS_TESTFLIGHT_ENABLED=1 · Buildkite main build #42 passed · App Store Connect build 1.0.0 (42) VALID · tag boss-ios-v1.0.0-b42.",
                source: "Buildkite builds + App Store Connect /v1/builds"
            )
            states["iphone-testflight"] = .checked(
                whenLabel: "Checked just now",
                exactTime: "Today at 4:24 PM",
                observed: "Brian's iPhone connected over Tailscale running Boss iOS 1.0.0 (42) — verified TestFlight build.",
                source: "Boss paired devices (Handshake client_version)"
            )
            return PersistedRunbookSession(
                situation: situation,
                selectedStepID: "iphone-testflight",
                stepStates: states,
                questionsByStep: [:],
                expandedEvidenceStepIDs: ["iphone-testflight"]
            )
        }
    }

    static let alreadyTrueOnOpenStepIDs: Set<String> = ["agreements", "app-id"]
}
