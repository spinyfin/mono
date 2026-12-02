// Feature flag `codex_sandbox_enforced`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 200;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "codex_sandbox_enforced",
    description: "Run Codex Standard/Triage/AnswerAgent workers under the OS-enforced `--sandbox \
         workspace-write` seatbelt instead of `--sandbox danger-full-access` (design: \
         codex-as-a-first-class-agent-driver.md). Codex's seatbelt template hardcodes a mach-service \
         allowlist that excludes LaunchServices, so `xcode-locator` fails with \
         kLSExecutableIncorrectFormat and every bazel build using apple_support's crosstool breaks \
         under it — this blocks Codex workers from building anything in mono. DEFAULT OFF: \
         danger-full-access puts Codex workers at the same no-OS-sandbox posture Claude workers have \
         always run at (advisory PATH_GUARD_SCRIPT PreToolUse hook remains either way). Reviewers are \
         unaffected by this flag: they receive no `--sandbox` at all (see \
         codex::codex_sandbox_for_worker_kind), and their read-only/no-publish mandate is enforced by \
         the reviewer_publish_guard PreToolUse hook. Enable to put the kernel-enforced \
         workspace-write fence back once the LaunchServices allowlist gap is fixed upstream.",
    category: "codex",
    default_enabled: false,
    capability_id: None,
};
