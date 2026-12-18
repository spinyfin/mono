//! `ClaudeDriver` — the reference implementation of [`AgentDriver`] for
//! Claude Code. The `Spawn`, `WorkspaceProvisioning`, and `PromptComposition`
//! capabilities are live; remaining behavioural methods are `unimplemented!()`
//! pending their per-capability extraction tasks (Depth 1–2 in the design).

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context as _;
use async_trait::async_trait;
use boss_engine_structured_output::StructuredOutputKind;
use boss_engine_structured_output::fallback::FallbackCandidate;
use boss_engine_transient_error::ErrorClass;
use boss_protocol::{
    DRIVER_SLUG_CLAUDE, EffortLevel, NormalizeError, PaneMonitorSpec, ReasoningMode, ReviewModelTier, WorkerEvent,
    normalize_hook_event,
};
use boss_ssh_transport::shell_quote;

pub use super::InvestigationRouting;
use super::{
    AgentDriver, Capability, CapabilitySet, DriverDescriptor, EnvDirective, HookWiringDestination, InterruptDelivery,
    InterruptGesture, InterruptPlan, LaunchOptions, MidTurnPaneInput, ModelMenu, PermissionArtifacts, PermissionInput,
    ProbeDelivery, ProgressFidelity, ProgressIngress, ProgressObservationConfig, ProgressObservationWiring,
    ReapDelivery, SpawnPlan, SpawnRequest, StopDelivery, StructuredOutputArtifacts, StructuredOutputRequest,
    ToolUseInterceptionConfig, ToolUseInterceptionWiring, TurnEnd, TurnEndEvidence, WorkerErrorClass,
    default_structured_output_wiring,
};

mod exploration_subagent;
mod lean;
pub mod structured_output;
pub use exploration_subagent::{
    EXPLORATION_SUBAGENT_AGENTS_SUBDIR, EXPLORATION_SUBAGENT_FILENAME, EXPLORATION_SUBAGENT_MODEL,
    EXPLORATION_SUBAGENT_NAME, EXPLORATION_SUBAGENT_TOOLS, render_exploration_subagent_definition,
};
pub use lean::{
    CLAUDE_BASE_DISALLOWED_TOOLS, CLAUDE_LEAN_EXTRA_DISALLOWED_TOOLS, CLAUDE_LEAN_PERMISSION_ACKNOWLEDGEMENTS,
    CLAUDE_LEAN_SETTING_SOURCES,
};

// ---------------------------------------------------------------------------
// Claude model / effort menu (design §1.4 / §Mix-and-match)
// ---------------------------------------------------------------------------
//
// These are the per-driver table functions referenced from CLAUDE_DESCRIPTOR.model_menu.
// The same tables lived in `effort.rs` as global functions prior to this move.
// All callers now route through the driver's ModelMenu rather than calling
// these functions directly.

fn claude_effort_value_for_level(level: EffortLevel) -> Option<&'static str> {
    Some(match level {
        EffortLevel::Trivial => "low",
        EffortLevel::Small => "medium",
        EffortLevel::Medium => "high",
        EffortLevel::Large => "xhigh",
        EffortLevel::Max => "max",
    })
}

/// Model slug for a given [`ReasoningMode`] — the capability lever.
///
/// The tier table that distinction resolves against for the Claude driver.
/// Neither arm consults [`EffortLevel`], which is the entire point — a small
/// investigate-and-fix chore gets Opus without its effort level being inflated
/// to `large`, and a big-but-mechanical `large` row gets Sonnet.
///
/// Family aliases, not pinned snapshots, for the same reason as
/// [`claude_default_model_for_level`]. Fable is deliberately absent: it is the
/// most expensive model in the menu. The dedicated design/investigation
/// menu selects it for large, max or unset effort; explicit pins can also
/// select it at any level.
fn claude_model_for_reasoning(reasoning: ReasoningMode) -> &'static str {
    match reasoning {
        ReasoningMode::Standard => "sonnet",
        ReasoningMode::Investigation => "opus",
    }
}

/// The routing the `investigation_routing` treatment applies at `level` on
/// Claude: `large` effort at the `medium` level's value (`high`), and `small` or
/// `medium` effort on the investigation reasoning model (Opus). `trivial`,
/// `max` and a row with no level are not routed: the first two are the
/// extremes the experiment does not test, and a row with no level launches
/// without an effort flag.
///
/// Both values come from this driver's own tables, so the experiment cannot
/// name a model or an effort the Claude CLI does not accept.
pub fn investigation_routing_for_level(level: Option<EffortLevel>) -> InvestigationRouting {
    match level {
        Some(EffortLevel::Large) => InvestigationRouting {
            model: None,
            effort_value: claude_effort_value_for_level(EffortLevel::Medium),
        },
        Some(EffortLevel::Small | EffortLevel::Medium) => InvestigationRouting {
            model: Some(claude_model_for_reasoning(ReasoningMode::Investigation)),
            effort_value: None,
        },
        Some(EffortLevel::Trivial | EffortLevel::Max) | None => InvestigationRouting {
            model: None,
            effort_value: None,
        },
    }
}

/// Concrete model mapping for metadata-derived review tiers. This is kept
/// distinct from the task reasoning menu: reviews are sized from the PR,
/// never from the work item's classification.
fn claude_review_model_for_tier(tier: ReviewModelTier) -> &'static str {
    match tier {
        ReviewModelTier::Fast | ReviewModelTier::Balanced => "sonnet",
        ReviewModelTier::Strong => "opus",
    }
}

/// Default model slug for a given effort level.
///
/// **Legacy fall-through only.** Since the `reasoning` column landed, this
/// table is consulted exclusively for rows that carry no [`ReasoningMode`] —
/// rows created before the column existed, and insert paths that do not seed
/// it. Classified rows resolve through [`claude_model_for_reasoning`] instead.
/// Do not extend this table to express capability: effort is a size signal,
/// and deriving the model from it is precisely the conflation the reasoning
/// column exists to undo. It stays because clearing a row's reasoning must
/// restore exactly the dispatch behaviour that row had before.
///
/// Family aliases (`"sonnet"`, `"opus"`, `"fable"`) are used so the engine
/// auto-tracks the latest snapshot per family without requiring a code
/// change on each model release.
///
/// `Trivial` maps to `sonnet`, NOT `haiku`. Per issue #746 ("don't use haiku")
/// Boss must never dispatch a worker on Haiku: on the user's work machine Haiku
/// supports neither auto mode nor `--dangerously-skip-permissions`, so it prompts
/// for every edit. Trivial work still runs at `--effort low`; only the model floor
/// is raised to Sonnet. Do not lower it back to Haiku.
///
/// The table tops out at Opus for every level, including `Max` — Fable is
/// the most expensive model in the menu, so it is never a *default* for any
/// row regardless of kind or effort. Fable is still a valid model slug, but
/// only via an explicit, hand-set `--model fable` / `model_override` on the
/// row (`resolve_spawn_config` precedence step 1), never a table default.
///
/// Tier ordering, highest to lowest:
/// Fable (`fable`, opt-in only) > Opus (`opus`) > Sonnet (`sonnet`) > Haiku.
fn claude_default_model_for_level(level: EffortLevel) -> &'static str {
    match level {
        EffortLevel::Trivial | EffortLevel::Small | EffortLevel::Medium => "sonnet",
        EffortLevel::Large | EffortLevel::Max => "opus",
    }
}

/// Optional per-level worker-prompt addendum prepended to `.claude/initial-prompt.txt`.
/// `None` for levels where the existing task-implementation framing is already correct.
fn claude_prompt_addendum_for_level(level: EffortLevel) -> Option<&'static str> {
    match level {
        EffortLevel::Trivial | EffortLevel::Small => None,
        EffortLevel::Medium => Some("Sketch a brief plan before you start editing."),
        EffortLevel::Large | EffortLevel::Max => Some(crate::LARGE_EFFORT_PROMPT_ADDENDUM),
    }
}

/// Returns `true` iff the model slug belongs to the Opus or Fable tier (both require
/// `--permission-mode auto` instead of `--dangerously-skip-permissions`).
/// Matching is case-insensitive substring search.
fn claude_model_requires_auto_permissions(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    lower.contains("opus") || lower.contains("fable")
}

/// Returns `true` iff `model` names a Claude model: either a dated slug
/// (contains `"claude"`, e.g. `"claude-opus-4-7"`) or one of the bare family
/// aliases the effort/reasoning tables above hand out (`"opus"`, `"sonnet"`,
/// `"haiku"`, `"fable"`). Case-insensitive.
fn claude_model_belongs_to_driver(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    lower.contains("claude") || matches!(lower.as_str(), "opus" | "sonnet" | "haiku" | "fable")
}

static CLAUDE_DESCRIPTOR: DriverDescriptor = DriverDescriptor {
    name: DRIVER_SLUG_CLAUDE,
    harness: crate::HARNESS_CLAUDE,
    label: "Claude Code",
    binary: "claude",
    config_dir: ".claude",
    agent_rules_filename: "CLAUDE.md",
    initial_prompt_filename: "initial-prompt.txt",
    model_menu: ModelMenu {
        resolve_model_effort: None,
        work_type_policy: None,
        // Intentionally stays "opus", not "fable": this is only the step-5
        // fallback in resolve_spawn_config for a row with no model_override,
        // no pool override, no effort_level, and no product default — a
        // conservative mid-tier fallback for untagged/misconfigured rows,
        // not the effort=max dispatch tier. It was introduced post-suspension
        // by the ModelMenu refactor and was never "fable" pre-suspension.
        engine_default: "opus",
        effort_value_for_level: claude_effort_value_for_level,
        default_model_for_level: claude_default_model_for_level,
        model_for_reasoning: claude_model_for_reasoning,
        review_model_for_tier: claude_review_model_for_tier,
        design_investigation_model: Some(|reasoning, level| match (reasoning, level) {
            (
                Some(ReasoningMode::Investigation),
                Some(EffortLevel::Trivial | EffortLevel::Small | EffortLevel::Medium),
            ) => "opus",
            _ => "fable",
        }),
        investigation_routing: Some(investigation_routing_for_level),
        prompt_addendum_for_level: claude_prompt_addendum_for_level,
        model_requires_auto_permissions: claude_model_requires_auto_permissions,
        model_belongs_to_driver: claude_model_belongs_to_driver,
    },
};

/// Claude hook events wired to the `boss-event` forwarder for rich-tier
/// ProgressObservation, in lifecycle order. `PostToolUseFailure` closes a
/// call the provider started but never completed. Output key order is
/// independent of this list (the settings file serialises a sorted map); the
/// order here is purely for readers.
const CLAUDE_HOOK_EVENTS: &[&str] = &[
    "SessionStart",
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "PostToolUseFailure",
    "PermissionDenied",
    "PostToolBatch",
    "Stop",
    "Notification",
    "SessionEnd",
];

/// Python preamble shared by every inline command-inspecting decision hook.
///
/// Establishes two things every guard body below relies on:
///
/// 1. `cmd` — the shell command string, guaranteed to be a `str`.
/// 2. `_block(msg)` / `_approve()` — the decision emitters.
///
/// **It fails closed.** A payload the guard cannot parse into a command
/// string is *blocked*, not approved: an unrecognised payload shape means the
/// guard cannot prove the call is safe, and a guardrail that approves what it
/// cannot read is worse than no guardrail, because the worker prompt asserts
/// the protection is real. This matters specifically for drivers whose tool
/// vocabulary is not Claude's — Codex reaches these same scripts through its
/// own `PreToolUse` wire (see
/// [`crate::codex::write_hooks_and_attest`]), and a future payload change
/// there must surface as a loud block rather than as silent approval. The
/// empirical basis for the shapes handled here is
/// `tools/boss/docs/investigations/codex-pretooluse-guard-coverage-2026-07-29.md`.
///
/// Emitted as a `macro_rules!` expansion rather than a `const` because the
/// guard bodies are `concat!`-built string literals, which cannot interpolate
/// a `const`. Every line avoids `"`, `$` and backticks: the whole command is
/// itself embedded in a double-quoted `sh -c` string.
macro_rules! python_command_guard {
    ($($body:expr),+ $(,)?) => {
        concat!(
            "python3 -c \"\n",
            "import json,os,sys,re,shlex\n",
            // Proven `"$BOSS_BIN" propose review-guide --body '<literal>'` submissions
            // carry Markdown that may quote launch commands or the Boss data
            // dir. Mask only that exact shape so later checks see a placeholder
            // body; anything else is inspected unchanged.
            crate::render_review_guide_guard!("", ""),
            "def _emit(d):\n",
            "    print(json.dumps(d))\n",
            "    sys.exit(0)\n",
            "def _approve():\n",
            "    _emit({'decision':'approve'})\n",
            "def _block(msg):\n",
            "    _emit({'decision':'block','reason':msg})\n",
            "_SHAPE=('Blocked (fail-closed): a Boss PreToolUse guard could not read this tool ",
            "call as a shell command, so it cannot prove the call is allowed. Guards deny what ",
            "they cannot parse rather than approving by default. Re-issue the work as an ordinary ",
            "shell command, and report this payload shape to the operator -- it means Boss guard ",
            "wiring needs updating for this agent driver. Detail: ')\n",
            "try:\n",
            "    inp=json.load(sys.stdin)\n",
            "except Exception as _e:\n",
            "    _block(_SHAPE+'hook stdin was not JSON ('+str(_e)+')')\n",
            "if not isinstance(inp,dict):\n",
            "    _block(_SHAPE+'hook payload was not a JSON object')\n",
            "_ti=inp.get('tool_input')\n",
            "if not isinstance(_ti,dict):\n",
            "    _block(_SHAPE+'tool_input was '+type(_ti).__name__+', not an object')\n",
            "cmd=_ti.get('command')\n",
            "if not isinstance(cmd,str):\n",
            "    _block(_SHAPE+'tool_input.command was '+type(cmd).__name__+', not a string')\n",
            // Mask a proven literal effort request so later checks see a
            // placeholder reason. Non-matching forms fall through unchanged.
            // Deny-by-default kinds keep the literal-shape check in their
            // own guards (Grok's variable-program guard and the review-guide
            // command allowlist).
            "_effort=effort_escalation_masked_command(cmd)\n",
            "if _effort is not None:\n",
            "    cmd=_effort\n",
            "_masked=review_guide_masked_command(cmd)\n",
            "if _masked is not None:\n",
            "    cmd=_masked\n",
            $($body),+,
            "\""
        )
    };
}

/// Tokenizer fragment shared by [`REVIEWER_STATIC_ANALYSIS_GUARD_COMMAND`]
/// and [`BOSS_LAUNCH_GUARD_COMMAND`]: splits a (possibly multi-line) shell
/// command string into independent argv groups at shell delimiters, and
/// strips leading env-assignment / launcher-wrapper / `timeout <n>` tokens to
/// reach the real program.
///
/// `shlex.split` does not tokenize a shell operator written without
/// surrounding spaces (`cd x&&bazel test //y` is a single token), so this
/// uses the shared logical-line tokenizer from `guard_python`. Parentheses
/// delimit commands, heredoc data stays attached to its receiving command,
/// and launcher prefixes use the same vocabulary across drivers.
///
/// A plain string-literal macro (not a `const`) for the same reason
/// [`python_command_guard!`] is one: it is spliced into other `concat!`
/// invocations, which require every argument to be a literal.
macro_rules! shell_command_tokenizer_fragment {
    () => {
        crate::render_command_tokenizer!("", "")
    };
}

/// Inline Python decision hook that blocks workers from launching the Boss
/// macOS app or a Boss engine, or signalling processes by name, pattern,
/// process group, or dynamically selected PID. Applied with matcher `Bash`
/// by Claude and Codex (including remote and reviewer workers) and ordinary
/// Grok workers. Restricted Grok kinds (AnswerAgent, ReviewGuide, Progression)
/// omit this guard because it refuses their bare `boss` spelling; they rely on
/// the deny-by-default allowlist plus `VARIABLE_BOSS_PROGRAM_GUARD_COMMAND`.
///
/// For app launches, this is the advisory layer; signal restrictions are
/// enforced here before the worker shell runs. It fails in-session, with
/// a message the worker can act on immediately, which the engine-side gate
/// (`boss_engine::app::agent_launch_guard`) cannot do — by the time that gate
/// fires the worker has already spent a build. But a text matcher only
/// recognises spellings, and the previous revision of this guard was defeated
/// twice in four hours by ordinary shell idiom: an engine invoked as
/// `./bazel-bin/tools/boss/engine/core/engine` (no bundle shape in the path),
/// and a bundle path assigned to a variable on one line with `open "$APP"` on
/// the next (no single line carrying both). The binary-side gate is what
/// actually holds; treat this as a fast, friendly first failure.
///
/// The matcher works on `shlex`-tokenised commands rather than raw text, so:
///
/// - Single-assignment shell variables are resolved before matching, which
///   catches the `APP=…/Boss.app` + `open "$APP"` split.
/// - Launcher prefixes (`nohup`, `env`, `sudo`, `exec`, `timeout <n>`, …) are
///   skipped so they cannot hide the program being run.
/// - A phrase inside a quoted argument (a commit message, a `--body`) is one
///   token and never matches.
///
/// Blocked: any program whose basename is `Boss`, `engine`, `boss-engine`,
/// or `bossctl` (bossctl is coordinator-only, never worker-facing, even by
/// absolute bundled path), any program path containing `Boss.app` *except*
/// CLI tools under `Contents/Resources/bin/`, `open` of a Boss bundle /
/// `-a Boss` / the bundle id, `bazel run` of an `app-macos` target without
/// an isolating `BOSS_SOCKET_PATH` + `BOSS_ENGINE_AUTOSTART=0`, `bazel run`
/// of an engine target without an isolating `--socket-path`, a `boss engine
/// start` / `boss engine stop` invocation of any `boss` binary (PATH or
/// bundled path — these bounce the engine out from under the worker), and
/// `swift run`.
///
/// Allowed: `bazel build`, `bazel test`, unpacking or inspecting a bundle,
/// absolute paths to bundled CLI tools that are not Boss-tier
/// (`…/Boss.app/Contents/Resources/bin/boss`, `boss-event`, `cube`, … —
/// these are command-line tools that start no GUI; the basename rule above
/// still blocks `bossctl` and the engine binary living in that same
/// directory), the headless component-screenshot harness (`bazel run
/// //tools/boss/app-macos:component_capture -- ...`, which builds and runs a
/// plain CLI binary with no Boss.app bundle or engine), `bazel run
/// //tools/boss/engine/core:engine -- --socket-path <non-production>`, and
/// isolated capture launches of the full app
/// (`BOSS_SOCKET_PATH=/tmp/boss-shot-<id>.sock BOSS_ENGINE_AUTOSTART=0 bazel
/// run //tools/boss/app-macos:Boss -- --capture-to <path>.png`).
///
/// Distinguishing CLI-under-bundle from app launch is load-bearing: workers
/// must be able to invoke the version-matched `boss` that ships inside the
/// running app (including by absolute path); `bossctl` stays off the worker
/// surface entirely, per the coordinator-only invariant pinned by
/// `boss_engine_worker_bin::launcher_names`. Conflating CLI-under-bundle
/// with app launch would have forbidden the only correct binary while still
/// letting a stale `PATH` copy
/// win if the launcher ever slipped.
pub const BOSS_LAUNCH_GUARD_COMMAND: &str = python_command_guard!(
    shell_command_tokenizer_fragment!(),
    include_str!("signal_guard.py"),
    "PROD='/tmp/boss-engine.sock'\n",
    "ASSIGN=re.compile(r'^([A-Za-z_][A-Za-z0-9_]*)=(.*)$', re.S)\n",
    // Resolve single-level shell variables. Assignments are collected as the
    // token stream is walked, so a value defined earlier in the command is
    // substituted into later tokens -- the `APP=...` / `open $APP` split.
    // This is a separate pass over the groups `command_groups` (from the
    // shared tokenizer fragment) already produced, so it applies uniformly
    // whether a group came from before or after a delimiter, and whether it
    // spans one line or several -- `vars` carries across both.
    "vars={}\n",
    "for k in ('BOSS_BIN','CUBE_BIN','CHECKLEFT_BIN','BOSS_BIN_DIR','BOSS_WORKER_BIN_DIR','BOSS_REFUSE_BARE_RUST'):\n",
    "    v=os.environ.get(k)\n",
    "    if v:\n",
    "        vars[k]=v\n",
    "def expand(t):\n",
    "    keys=sorted(vars, key=len, reverse=True)\n",
    "    for k in keys:\n",
    "        t=t.replace('$'+'{'+k+'}',vars[k]).replace('$'+k,vars[k])\n",
    "    return t\n",
    "groups=[]\n",
    "for g in command_groups(cmd):\n",
    "    resolved=[]\n",
    "    for t in g:\n",
    "        m=ASSIGN.match(t)\n",
    "        if m:\n",
    "            vars[m.group(1)]=expand(m.group(2))\n",
    "        resolved.append(expand(t))\n",
    "    groups.append(resolved)\n",
    "def socket_arg(g):\n",
    "    for j,t in enumerate(g):\n",
    "        if t=='--socket-path' and j+1<len(g):\n",
    "            return g[j+1]\n",
    "        if t.startswith('--socket-path='):\n",
    "            return t.split('=',1)[1]\n",
    "    return None\n",
    // CLI tools ship inside the .app at Contents/Resources/bin/. Executing
    // those is not launching the app (Contents/MacOS/<AppName> / open -a).
    // Basename Boss/engine/boss-engine/bossctl is still blocked above this
    // helper. Require the *normalized* parent directory to be exactly
    // Contents/Resources/bin -- a plain substring test on the raw path
    // would let a traversal like '.../Contents/Resources/bin/../MacOS/x'
    // through even though it resolves outside bin/.
    "def is_bundle_cli(p):\n",
    "    d=os.path.dirname(os.path.normpath(p))\n",
    "    return d.endswith('/Contents/Resources/bin')\n",
    "def guard_handoff(rest):\n",
    "    if rest and os.path.basename(rest[0])=='boss':\n",
    "        j=1\n",
    "        while j<len(rest) and rest[j].startswith('-'):\n",
    "            j += 2 if rest[j] in ('--socket-path','--engine-max-wait') else 1\n",
    "        if j<len(rest) and rest[j]=='handoff':\n",
    "            _block('Blocked: boss handoff is coordinator-only; workers cannot read or mutate the coordinator handoff. If this blocks your task, use '+chr(34)+chr(36)+'BOSS_BIN'+chr(34)+' propose blocked --reason '+chr(34)+'<specific question>'+chr(34)+'.')\n",
    "matched=None\n",
    "for g in groups:\n",
    "    rest=strip_prefixes(g)\n",
    "    if not rest:\n",
    "        continue\n",
    "    prog=rest[0]\n",
    "    base=os.path.basename(prog)\n",
    "    guard_handoff(rest)\n",
    "    if base in ('Boss','engine','boss-engine','bossctl'):\n",
    "        matched=prog\n",
    "        break\n",
    "    if 'Boss.app' in prog and not is_bundle_cli(prog):\n",
    "        matched=prog\n",
    "        break\n",
    // `boss engine start|stop` bounces the engine out from under the
    // worker regardless of whether `boss` was resolved via PATH or an
    // absolute bundled path -- the bare-name deny rules in
    // `worker_setup::deny_rules` only match the literal PATH-invocation
    // text, so the guard closes the absolute-path gap here.
    "    if base=='boss' and len(rest)>=3 and rest[1]=='engine' and rest[2] in ('start','stop'):\n",
    "        matched=prog+' engine '+rest[2]\n",
    "        break\n",
    "    if base=='open':\n",
    "        joined=' '.join(rest)\n",
    "        if 'Boss.app' in joined or 'dev.spinyfin.bossmacapp' in joined or re.search(r'(^| )-a +Boss( |$)',joined):\n",
    "            matched=joined[:120]\n",
    "            break\n",
    "    if base in ('bazel','bazelisk') and len(rest)>1 and rest[1]=='run':\n",
    // rustfmt/rustc wrappers take source paths after `--`; those paths can
    // sit under tools/boss/engine without launching the engine. cargo can
    // `run` a binary, so keep scanning the full argv. Locate the wrapper
    // label anywhere in the argv so space-separated Bazel flags do not
    // hide it.
    "        joined=' '.join(rest)\n",
    "        wrapper=next((t for t in rest if re.fullmatch('@rules_rust//tools/upstream_wrapper:(rustfmt|rustc)',t)),None)\n",
    "        if wrapper and '--' in rest: joined=' '.join(rest[:rest.index('--')])\n",
    "        if 'tools/boss/app-macos' in joined:\n",
    "            pre_dash=rest[:rest.index('--')] if '--' in rest else rest\n",
    "            app_targets=[t for t in pre_dash if 'tools/boss/app-macos' in t]\n",
    "            component_only=(bool(app_targets) and all(re.fullmatch(r'(?:@+)?//tools/boss/app-macos:component_capture',t) for t in app_targets))\n",
    "            sock=vars.get('BOSS_SOCKET_PATH')\n",
    "            auto=vars.get('BOSS_ENGINE_AUTOSTART')\n",
    "            if (not component_only and (sock is None or os.path.normpath(sock)==PROD\n",
    "                    or 'Library/Application Support/Boss' in sock or auto!='0')):\n",
    "                matched='bazel run of an app-macos target without an isolating BOSS_SOCKET_PATH and BOSS_ENGINE_AUTOSTART=0'\n",
    "                break\n",
    "        if 'tools/boss/engine' in joined:\n",
    "            sp=socket_arg(rest)\n",
    "            if sp is None or os.path.normpath(sp)==PROD or 'Library/Application Support/Boss' in sp:\n",
    "                matched='bazel run of an engine target without an isolating --socket-path'\n",
    "                break\n",
    "    if base=='swift' and len(rest)>1 and rest[1]=='run':\n",
    "        matched='swift run'\n",
    "        break\n",
    "if matched:\n",
    "    msg=('Blocked: this would start Boss itself (matched: '+matched+'). Workers must not launch ",
    "the installed /Applications/Boss.app or an engine that can reach production state on this ",
    "machine -- the live app seizes the running engine, and an unisolated launch puts a window ",
    "on the operator screen. To exercise a real engine, start an isolated one: env -u ",
    "BOSS_EVENTS_SOCKET ",
    env!("BOSS_ENGINE_BAZEL_RUN_COMMAND"),
    " -- --socket-path /tmp/boss-test-<id>.sock. ",
    "Any --socket-path other than /tmp/boss-engine.sock derives its own db, events socket, pid file ",
    "and control token; unsetting BOSS_EVENTS_SOCKET matters because every worker pane inherits one ",
    "pointing at production. To screenshot Boss UI components by default without building or ",
    "launching Boss.app, run the headless component harness: bazel run ",
    "//tools/boss/app-macos:component_capture -- --plan <file>.json. Only when a change requires ",
    "app-level layout or window chrome, launch an isolated capture instance: ",
    "BOSS_SOCKET_PATH=/tmp/boss-shot-<id>.sock BOSS_ENGINE_AUTOSTART=0 bazel run ",
    "//tools/boss/app-macos:Boss -- --capture-to <path>.png. The instance renders itself in-process ",
    "via cacheDisplay and exits; it never shows a window, never takes focus, and needs no ",
    "screen-recording permission. Read the PNG back and state in the PR what you verified. ",
    "For multiple variants, put them all in a --capture-plan <file> and launch once per build ",
    "so each image does not trigger its own Gatekeeper prompt. ",
    "Building and testing are unaffected (bazel build, bazel test).')\n",
    "    _block(msg)\n",
    // Fail closed on a PATH lookup of `boss`/`cube`, and on any invocation
    // that resolves to a repobin multiplexer. Naming `"$BOSS_BIN"` is the
    // worker-facing contract; a Codex shell snapshot demotes the launcher
    // dir, so a bare name is not a trustworthy resolution even when this
    // hook's own PATH still has the launcher first.
    "WATCH={'boss','cube'}\n",
    // Checkleft is pinned only for workspaces whose worker-bin setup wrote a
    // launcher. Repositories that do not declare it in REPOBIN.toml retain
    // their existing PATH-based checkleft behaviour.
    "WATCH_CHECKLEFT=bool(vars.get('CHECKLEFT_BIN') or os.environ.get('CHECKLEFT_BIN'))\n",
    "WATCH_BARE_RUST=bool(vars.get('BOSS_REFUSE_BARE_RUST') or os.environ.get('BOSS_REFUSE_BARE_RUST'))\n",
    "REPOBIN='repobin'\n",
    "DOL=chr(36)\n",
    "def which(name):\n",
    "    if os.sep in name:\n",
    "        return name if os.path.isfile(name) else None\n",
    "    for d in os.environ.get('PATH','').split(':'):\n",
    "        if not d: continue\n",
    "        p=os.path.join(d,name)\n",
    "        if os.path.isfile(p) and os.access(p,os.X_OK):\n",
    "            return p\n",
    "    return None\n",
    "def is_shim(p):\n",
    "    if not p: return False\n",
    "    if os.path.basename(p) in (REPOBIN,'repobin-shim.sh'): return True\n",
    "    try:\n",
    "        return os.path.basename(os.path.realpath(p)) in (REPOBIN,'repobin-shim.sh')\n",
    "    except Exception:\n",
    "        return False\n",
    // `bin/checkleft` is the repository-owned entry point documented to
    // workers. It is intentionally a repobin shim, unlike engine-owned
    // launchers: permit only the current workspace's lexical bin path, not
    // an arbitrary path that happens to end in bin/checkleft.
    //
    // Resolved against the hook payload's own `cwd` field, not this guard
    // process's os.getcwd(): the Codex driver materialises this same Python
    // as a standalone script run by its own hook adapter, and Grok runs it
    // through a Grok-owned adapter, so this process starting in the
    // workspace root is not guaranteed the way it is for Claude's own hook
    // runner. Falls back to os.getcwd() only when the payload omits `cwd`.
    "hook_cwd=inp.get('cwd') or os.getcwd()\n",
    "def is_workspace_checkleft(p):\n",
    "    if os.path.basename(p)!='checkleft' or os.sep not in p: return False\n",
    "    base=os.path.abspath(hook_cwd)\n",
    "    workspace_bin=os.path.join(base,'bin')\n",
    "    candidate=p if os.path.isabs(p) else os.path.join(base,p)\n",
    "    try:\n",
    "        return os.path.commonpath((os.path.normpath(candidate),workspace_bin))==workspace_bin\n",
    "    except ValueError:\n",
    "        return False\n",
    "shim=None\n",
    "bare=None\n",
    "named_unset=None\n",
    // Peel a `sh -c` / `bash -lc` / `zsh -lc` shell envelope before the WATCH
    // check below: the Codex driver wraps every tool call as `/bin/zsh -lc
    // '<payload>'`, so without this the guard's own program token is the
    // shell binary, never the bare `cube`/`boss` it exists to catch.
    "def peel_shell_c(rest):\n",
    "    if not rest: return rest\n",
    "    base=os.path.basename(rest[0])\n",
    "    if base not in ('sh','bash','zsh'): return rest\n",
    "    j=1\n",
    "    payload=None\n",
    "    while j<len(rest):\n",
    "        t=rest[j]\n",
    "        if t.startswith('-') and 'c' in t[1:]:\n",
    "            if j+1<len(rest):\n",
    "                payload=rest[j+1]\n",
    "            break\n",
    "        j+=1\n",
    "    if payload is None: return rest\n",
    "    try:\n",
    "        toks=shlex.split(payload,posix=True)\n",
    "    except Exception:\n",
    "        toks=payload.split()\n",
    "    return strip_prefixes(toks) if toks else rest\n",
    "for g in groups:\n",
    "    rest=peel_shell_c(strip_prefixes(g))\n",
    "    guard_handoff(rest)\n",
    "    if not rest: continue\n",
    "    orig=rest[0]\n",
    "    if WATCH_BARE_RUST and orig in ('rustfmt','rustc','cargo','rustup'):\n",
    "        _block(orig+': '+ '",
    boss_engine_worker_bin::rust_tool_refusal_message!(),
    "')\n",
    "    if orig in (DOL+'BOSS_BIN', DOL+'{BOSS_BIN}', DOL+'CUBE_BIN', DOL+'{CUBE_BIN}', DOL+'CHECKLEFT_BIN', DOL+'{CHECKLEFT_BIN}'):\n",
    "        key=orig.strip(DOL+'{}')\n",
    "        target=vars.get(key) or os.environ.get(key) or ''\n",
    "        if not target:\n",
    "            named_unset=key\n",
    "            break\n",
    "        if is_shim(target):\n",
    "            shim=target\n",
    "            break\n",
    "        continue\n",
    "    base=os.path.basename(orig)\n",
    "    if orig in WATCH or (orig=='checkleft' and WATCH_CHECKLEFT):\n",
    "        resolved=which(orig)\n",
    "        if resolved and is_shim(resolved):\n",
    "            shim=resolved\n",
    "        else:\n",
    "            bare=orig\n",
    "        break\n",
    "    if base=='checkleft' and WATCH_CHECKLEFT and is_workspace_checkleft(orig):\n",
    "        continue\n",
    "    if base in WATCH or (base=='checkleft' and WATCH_CHECKLEFT):\n",
    "        candidate=orig if os.path.isfile(orig) else (which(orig) or orig)\n",
    "        if is_shim(candidate):\n",
    "            shim=candidate\n",
    "            break\n",
    "if named_unset:\n",
    "    _block('Blocked: '+named_unset+' is unset in this worker session, so the named-binary invocation cannot run. Report this as a finding: the engine should have exported '+named_unset+' to the launcher under BOSS_WORKER_BIN_DIR.')\n",
    "if shim or bare:\n",
    "    name=bare or os.path.basename(shim or '')\n",
    "    where=('repobin shim at '+shim) if shim else ('bare PATH lookup of '+name)\n",
    "    q=chr(34)\n",
    "    _block('Blocked: this command would run '+name+' via '+where+'. That is a build-from-source multiplexer (repobin) or an untrusted PATH lookup: a driver shell snapshot can demote the launcher directory and silently bazel-build the CLI from a checkout for ~30s. Workers must name the pinned binary, not a PATH entry: '+q+DOL+'BOSS_BIN'+q+' / '+q+DOL+'CUBE_BIN'+q+' / '+q+DOL+'CHECKLEFT_BIN'+q+'. Re-issue quoting the env var, e.g. '+q+DOL+'CHECKLEFT_BIN'+q+' run. Do not work around this gate and do not suppress bazel output.')\n",
    "_approve()\n",
);

/// Env var that switches [`PR_REDIRECT_GUARD_COMMAND`] onto the revision
/// rejection. Set to `1` on revision sessions so a blocked `gh pr create`
/// never recommends `cube pr create` (the next step the revision PR guard
/// then refuses). Ordinary Standard workers leave it unset.
pub const PR_REDIRECT_REVISION_ENV: &str = "BOSS_REVISION_WORKER";

/// Inline Python decision hook that blocks all Standard workers from pushing
/// branches or opening PRs via bare VCS commands (`gh pr create`, `jj git push`,
/// `git push`). Uses `shlex.split()` so push/PR-creation phrases inside quoted
/// arguments do NOT trigger the block.
///
/// Applies to ALL `WorkerKind::Standard` workers (local and remote). The
/// revision-specific guard ([`REVISION_PR_GUARD_COMMAND`]) stacks on top for
/// revision workers and adds additional blocks. When
/// [`PR_REDIRECT_REVISION_ENV`] is `1`, the block names `cube pr update` and
/// `"$BOSS_BIN" propose done --answer-type create-prerequisite-task` (blocking
/// work) and `"$BOSS_BIN" propose followup-task` (non-blocking work) instead of
/// `cube pr create`.
pub const PR_REDIRECT_GUARD_COMMAND: &str = python_command_guard!(
    "DELIMS={'&&','||',';','|','&'}\n",
    "try:\n",
    "    toks=shlex.split(cmd,posix=True)\n",
    "except Exception:\n",
    "    toks=cmd.split()\n",
    "groups=[]\n",
    "cur=[]\n",
    "for t in toks:\n",
    "    if t in DELIMS:\n",
    "        if cur:\n",
    "            groups.append(cur[:])\n",
    "        cur=[]\n",
    "    else:\n",
    "        cur.append(t)\n",
    "if cur:\n",
    "    groups.append(cur)\n",
    "matched=None\n",
    "for g in groups:\n",
    "    i=0\n",
    "    while i<len(g) and re.match(r'^[A-Za-z_][A-Za-z0-9_]*=',g[i]):\n",
    "        i+=1\n",
    "    rest=g[i:]\n",
    "    prog=os.path.basename(rest[0]) if rest else ''\n",
    "    if len(rest)>=3 and prog=='gh' and rest[1]=='pr' and rest[2]=='create':\n",
    "        matched='gh pr create'\n",
    "        break\n",
    "    if len(rest)>=3 and prog=='jj' and rest[1]=='git' and rest[2]=='push':\n",
    "        matched='jj git push'\n",
    "        break\n",
    "    if len(rest)>=2 and prog=='git' and rest[1]=='push':\n",
    "        matched='git push'\n",
    "        break\n",
    "if matched:\n",
    "    q=chr(34)\n",
    "    cub=q+chr(36)+'CUBE_BIN'+q\n",
    "    if os.environ.get('BOSS_REVISION_WORKER')=='1':\n",
    "        bos=q+chr(36)+'BOSS_BIN'+q\n",
    "        prereq=bos+' propose done --outcome blocked --summary '+q+'<blocker>'+q+' --answer-type create-prerequisite-task --prerequisite-name '+q+'<short task name>'+q+' --prerequisite-brief '+q+'<self-contained description>'+q+' --explanation-file /tmp/explanation.txt'\n",
    "        follow=bos+' propose followup-task --name '+q+'<short title>'+q+' --description '+q+'<one paragraph of scope>'+q+' --rationale '+q+'<why a separate PR>'+q\n",
    "        msg='Workers must not push branches or open PRs with bare VCS commands (blocked: '+matched+'). A revision never opens a new PR. Push in-scope commits to the existing parent PR with '+cub+' pr update --branch <branch>. If another PR must land before this revision can finish and your instructions enable completion declarations, run '+prereq+' (the revision waits for it and is redispatched once it is done). Otherwise report the dependency using the blocker channel in your instructions; '+follow+' is only for non-blocking work that can happen later; finish the in-scope work meanwhile. Never use jj git push, git push, or gh pr create directly. Do not declare you could not complete.'\n",
    "    else:\n",
    "        msg='Workers must not push branches or open PRs with bare VCS commands (blocked: '+matched+'). Use cube instead: '+cub+' pr create --branch <branch> (new PR: pushes the branch and opens the PR in one step, jj-aware, no GIT_DIR) or '+cub+' pr update --branch <branch> (existing PR: pushes new commits to it). Never use jj git push, git push, or gh pr create directly.'\n",
    "    _block(msg)\n",
    "_approve()\n",
);

/// Hook command for [`PR_REDIRECT_GUARD_COMMAND`]. Revision sessions prefix
/// [`PR_REDIRECT_REVISION_ENV`] so the rejection never recommends
/// `cube pr create`.
pub fn pr_redirect_guard_command(is_revision: bool) -> String {
    if is_revision {
        format!("{PR_REDIRECT_REVISION_ENV}=1 {PR_REDIRECT_GUARD_COMMAND}")
    } else {
        PR_REDIRECT_GUARD_COMMAND.to_owned()
    }
}

/// Inline Python decision hook that guards revision tasks from opening new PRs.
/// Uses `shlex.split()` to tokenise the Bash command so PR-creation phrases
/// inside quoted arguments do NOT trigger the block. Blocks `gh pr create`,
/// `cube pr create`, and the deprecated `cube pr ensure`; allows `cube pr update`.
/// A block names `cube pr update` for in-scope commits and
/// `"$BOSS_BIN" propose done --answer-type create-prerequisite-task` for a PR
/// that must land first, and `"$BOSS_BIN" propose followup-task` only for
/// non-blocking work.
pub const REVISION_PR_GUARD_COMMAND: &str = python_command_guard!(
    "DELIMS={'&&','||',';','|','&'}\n",
    "try:\n",
    "    toks=shlex.split(cmd,posix=True)\n",
    "except Exception:\n",
    "    toks=cmd.split()\n",
    "groups=[]\n",
    "cur=[]\n",
    "for t in toks:\n",
    "    if t in DELIMS:\n",
    "        if cur:\n",
    "            groups.append(cur[:])\n",
    "        cur=[]\n",
    "    else:\n",
    "        cur.append(t)\n",
    "if cur:\n",
    "    groups.append(cur)\n",
    "def branch_of(g):\n",
    "    for j,t in enumerate(g):\n",
    "        if t in ('--branch','--head') and j+1<len(g):\n",
    "            return g[j+1]\n",
    "        if t.startswith('--branch=') or t.startswith('--head='):\n",
    "            return t.split('=',1)[1]\n",
    "    return None\n",
    "matched=None\n",
    "br=None\n",
    "for g in groups:\n",
    "    i=0\n",
    "    while i<len(g) and re.match(r'^[A-Za-z_][A-Za-z0-9_]*=',g[i]):\n",
    "        i+=1\n",
    "    rest=g[i:]\n",
    "    prog=os.path.basename(rest[0]) if rest else ''\n",
    "    dol=chr(36)\n",
    "    is_cube=prog=='cube' or (rest and rest[0] in (dol+'CUBE_BIN', dol+'{CUBE_BIN}'))\n",
    "    if len(rest)>=3 and rest[0]=='gh' and rest[1]=='pr' and rest[2]=='create':\n",
    "        matched='gh pr create'\n",
    "        br=branch_of(rest)\n",
    "        break\n",
    "    if len(rest)>=3 and is_cube and rest[1]=='pr' and rest[2] in ('create','ensure'):\n",
    "        matched='cube pr '+rest[2]\n",
    "        br=branch_of(rest)\n",
    "        break\n",
    "if matched:\n",
    "    cub=chr(34)+chr(36)+'CUBE_BIN'+chr(34)\n",
    "    bos=chr(34)+chr(36)+'BOSS_BIN'+chr(34)\n",
    "    sug=cub+' pr update --branch '+br if br else cub+' pr update --branch <your-pr-bookmark>'\n",
    "    q=chr(34)\n",
    "    prereq=bos+' propose done --outcome blocked --summary '+q+'<blocker>'+q+' --answer-type create-prerequisite-task --prerequisite-name '+q+'<short task name>'+q+' --prerequisite-brief '+q+'<self-contained description>'+q+' --explanation-file /tmp/explanation.txt'\n",
    "    follow=bos+' propose followup-task --name '+q+'<short title>'+q+' --description '+q+'<one paragraph of scope>'+q+' --rationale '+q+'<why a separate PR>'+q\n",
    "    msg='Revision tasks push commits to the existing parent PR; they must not open a new PR (matched command: '+matched+'). Push in-scope commits to the existing PR with: '+sug+'. If another PR must land before this revision can finish and your instructions enable completion declarations, run '+prereq+' (the revision waits for it and is redispatched once it is done). Otherwise report the dependency using the blocker channel in your instructions; '+follow+' is only for non-blocking work that can happen later; finish the in-scope work on this parent PR. Do not declare you could not complete.'\n",
    "    _block(msg)\n",
    "_approve()\n",
);

/// Inline Python decision hook for static-analysis-only reviewer sessions.
///
/// Mutation and publication remain fenced by each driver's own reviewer
/// fence — Claude and Grok's declarative reviewer deny rules
/// (`reviewer_deny_rules`), Codex's `PreToolUse`-based equivalent
/// (`codex::reviewer_publish_guard`, since Codex reviewers carry no OS
/// sandbox and no declarative deny surface). This complementary guard closes
/// the command surface those controls intentionally leave open: builds, tests, formatters,
/// generators, language runners, shell interpreters, and direct execution of
/// checked-out artifacts. It is shared unchanged by Claude, Codex, and Grok.
pub const REVIEWER_STATIC_ANALYSIS_GUARD_COMMAND: &str = python_command_guard!(
    shell_command_tokenizer_fragment!(),
    crate::render_reviewer_blocked_programs!(),
    "matched=None\n",
    "for group in command_groups(cmd):\n",
    "    rest=strip_prefixes(group)\n",
    "    if not rest:\n",
    "        continue\n",
    "    prog=rest[0]\n",
    "    base=os.path.basename(prog)\n",
    "    subcommands=set(rest[1:])\n",
    "    if base in ('bash','sh','zsh','fish') or base in ('source','.'):\n",
    "        matched=base\n",
    "    elif base in ('bazel','bazelisk') and subcommands.intersection({'build','test','run','coverage'}):\n",
    "        matched=base+' execution subcommand'\n",
    "    elif base=='cargo' and subcommands.intersection({'build','test','run','bench','fmt','clippy','install'}):\n",
    "        matched='cargo execution subcommand'\n",
    "    elif base=='go' and subcommands.intersection({'build','test','run','generate','install'}):\n",
    "        matched='go execution subcommand'\n",
    "    elif base in REVIEWER_BLOCKED:\n",
    "        matched=base\n",
    "    elif prog.startswith('./') or prog.startswith('../') or '/bazel-bin/' in prog or '/target/' in prog:\n",
    "        matched=prog\n",
    "    if matched:\n",
    "        break\n",
    "if matched:\n",
    "    _block('Blocked: reviewers perform static analysis only (matched: '+matched+'). Do not run builds, tests, formatters, generators, language runners, shell interpreters, or checked-out executables. Read source, diffs, and metadata instead. If a claim depends on execution, record it with needs_runtime_verification: true in the review report.')\n",
    "_approve()\n",
);

/// The driver-specific preamble for the agent-rules file. Names the hook
/// mechanism ("claude hooks") and is injected at the top of `CLAUDE.md` by
/// `boss_engine::worker_setup::render_claude_md`.
///
/// `{checkleft}` is filled in from [`checkleft_preamble_sentence`]:
/// `bin/checkleft` only exists in a workspace whose `REPOBIN.toml` declares
/// checkleft, so a repo that doesn't must not be told to run it (see
/// [`crate::AgentDriver::agent_rules_preamble`]).
///
/// [`checkleft_preamble_sentence`]: crate::checkleft_preamble_sentence
const CLAUDE_AGENT_RULES_PREAMBLE_TEMPLATE: &str = agent_rules_preamble!("via claude hooks.", "");

/// The pane-shell environment a Claude worker launch runs under. Always
/// unsets `ANTHROPIC_API_KEY` (so the worker authenticates via OAuth
/// credentials, never a stray key from the user's shell profile; the engine
/// keeps the var in its own process for pane-summary LLM calls, so the unset
/// is scoped to the worker pane shell). A treated `ranged_reads` launch also
/// lowers the per-read output cap as a backstop to the ranged-read gate.
fn spawn_env(options: &LaunchOptions) -> Vec<EnvDirective> {
    let mut env = vec![EnvDirective::Unset("ANTHROPIC_API_KEY".to_owned())];
    if options.ranged_reads {
        env.push(EnvDirective::Set(
            crate::experiment_guards::READ_OUTPUT_CAP_ENV.to_owned(),
            crate::experiment_guards::RANGED_READS_OUTPUT_TOKEN_CAP.to_string(),
        ));
    }
    env
}

/// Build the argv passed to `claude` for a worker launch.
///
/// Shared between [`ClaudeDriver::spawn_invocation_with_options`] and the
/// conformance CLI flag-acceptance check so the exact production arguments are
/// validated against the installed Claude binary without drifting.
pub fn claude_spawn_args(request: SpawnRequest<'_>, options: &LaunchOptions) -> Vec<String> {
    let SpawnRequest {
        model,
        effort,
        settings_path,
        non_opus_auto_mode,
        permission_mode_override,
        run_id: _,
    } = request;
    let mut args = vec!["--model".to_owned(), model.to_owned()];
    if let Some(e) = effort {
        args.push("--effort".to_owned());
        args.push(e.to_owned());
    }
    // `AskUserQuestion` opens a mid-turn interactive prompt: the turn
    // never ends, so none of Boss's Stop-boundary machinery (the
    // `WaitingForInput` transition, `bossctl probe`) ever runs, and the
    // worker just sits holding its slot until a human happens to be
    // watching. It is not a permission-gated tool, so neither
    // `--permission-mode` nor the settings-file `deny` rules touch it —
    // this flag is the only lever that actually removes it from the
    // worker's tool surface. A worker that is genuinely blocked already
    // has the right channel: stop and summarize (a real Stop boundary).
    // Equals form (`--disallowedTools=...`), not the space-separated
    // variadic form: the CLI takes `<tools...>` until the next option,
    // so a space-separated value would swallow any positional argument
    // appended after it as a second tool name.
    let mut disallowed: Vec<&str> = CLAUDE_BASE_DISALLOWED_TOOLS.to_vec();
    if options.lean_environment {
        disallowed.extend_from_slice(CLAUDE_LEAN_EXTRA_DISALLOWED_TOOLS);
    }
    args.push(format!("--disallowedTools={}", disallowed.join(",")));
    if let Some(mode) = permission_mode_override {
        // Forced mode (e.g. `dontAsk` for the capability-restricted answer
        // agent). Suppresses BOTH the `auto` and `--dangerously-skip-permissions`
        // branches — the latter would bypass the settings allow/deny rules
        // entirely, defeating the allowlist. The CLI flag wins over the
        // settings-file `defaultMode`, so this is the authoritative mode.
        args.push("--permission-mode".to_owned());
        args.push(mode.to_owned());
    } else if claude_model_requires_auto_permissions(model) || non_opus_auto_mode {
        args.push("--permission-mode".to_owned());
        args.push("auto".to_owned());
    } else {
        args.push("--dangerously-skip-permissions".to_owned());
    }
    if let Some(settings) = settings_path {
        args.push("--settings".to_owned());
        args.push(settings.display().to_string());
    }
    if options.lean_environment {
        // `--bare` and `--safe-mode` are deliberately avoided: both skip
        // hooks or project CLAUDE.md discovery that Boss relies on.
        args.push("--disable-slash-commands".to_owned());
        args.push("--strict-mcp-config".to_owned());
        args.push("--setting-sources".to_owned());
        args.push(CLAUDE_LEAN_SETTING_SOURCES.to_owned());
    }
    args.push("--autocompact".to_owned());
    args.push(crate::CLAUDE_WORKER_AUTO_COMPACT_WINDOW.to_owned());
    args
}

/// Reference implementation of [`AgentDriver`] for Claude Code.
///
/// Declares all capabilities (Claude is the full-fidelity reference driver).
/// Behavioural methods are extracted from `boss_engine`'s `effort`,
/// `worker_setup`, and `runner` modules, and from
/// [`boss_engine_transient_error`].
pub struct ClaudeDriver;

fn extract_claude_provider_limit(text: &str, now_epoch_s: i64) -> Option<crate::ProviderLimitSignal> {
    use crate::provider_limit::{ProviderLimitKind, signal_from_text};
    use boss_engine_utils::claude_limit::{LimitKind, classify};
    let kind = match classify(text)? {
        LimitKind::QuotaExhausted => ProviderLimitKind::QuotaExhausted,
        LimitKind::RateLimit => ProviderLimitKind::RateLimit,
    };
    Some(signal_from_text(kind, text, now_epoch_s))
}

#[async_trait]
impl AgentDriver for ClaudeDriver {
    fn model_api_base_url(&self, env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
        Some(env("ANTHROPIC_BASE_URL").unwrap_or_else(|| "https://api.anthropic.com".into()))
    }
    fn descriptor(&self) -> &DriverDescriptor {
        &CLAUDE_DESCRIPTOR
    }

    fn capabilities(&self) -> CapabilitySet {
        // Claude provides all capabilities. ToolProvisioning is declared
        // provided even though it is unused in v1 — the driver could in
        // principle inject MCP servers; it currently does not.
        CapabilitySet::new([
            Capability::Spawn,
            Capability::WorkspaceProvisioning,
            Capability::PermissionPolicy,
            Capability::ModelAndEffortMenu,
            Capability::ProgressObservation,
            Capability::ToolUseInterception,
            Capability::TurnBoundary,
            Capability::StructuredOutput,
            Capability::TranscriptAccess,
            Capability::ControlVerbs,
            Capability::ToolProvisioning,
            Capability::PromptComposition,
            Capability::AwaitingInputSignal,
            Capability::CommandOutcomeObservation,
        ])
    }

    fn remote_spawn_host_independent(&self) -> bool {
        true
    }

    fn launcher_starting_markers(&self) -> Vec<String> {
        ["Choose the text style", "Sign in with", "Sign in to"]
            .map(String::from)
            .to_vec()
    }

    fn paste_landed_markers(&self) -> Vec<String> {
        // Recorded from Claude Code 2.1.322, which shows `[Pasted text #1 +N
        // lines]` in the composer once it has taken a large paste. It holds a
        // paste in which any line ends in an image extension (a diff header
        // naming a `.png` is enough) while it runs `osascript` to ask the
        // macOS clipboard for a file, showing only `Pasting…` meanwhile:
        // 0.08-3.3 s on a host at its normal load and up to 46 s under heavy
        // load. Return sent in that window reaches an empty composer and is
        // lost.
        vec!["[Pasted text #".into()]
    }

    fn pane_monitor_spec(&self) -> Option<PaneMonitorSpec> {
        // Exact reproduction of the pre-spec literals in
        // `GhosttyTerminalView.makeClaudeSnapshot` / the tracker's
        // two-poll idle debounce. Shipping them on the wire keeps the
        // app's Claude-default fallback and the engine-supplied path
        // behaviour-identical for Claude workers.
        Some(PaneMonitorSpec {
            blocking_dialog_markers: vec![
                "Do you want to proceed?".into(),
                "Do you want to make this edit".into(),
                "Do you want to create".into(),
                "Do you want to allow".into(),
                "Do you trust the files in this folder?".into(),
                "Yes, I trust this folder".into(),
                "Yes, I accept".into(),
            ],
            // "auto mode on" is the footer under `--permission-mode auto`;
            // "bypass permissions on" is its counterpart under
            // `--dangerously-skip-permissions`. Without it a bypass-mode
            // worker whose banner has scrolled off shows no marker at all.
            agent_markers: vec![
                "Claude Code".into(),
                "auto mode on".into(),
                "bypass permissions on".into(),
                // Footer under the default permission mode, which is what
                // `--permission-mode auto` degrades to for a model that does
                // not support auto mode. It can be the only Claude-specific
                // text on screen once the startup banner has scrolled away.
                "manual mode on".into(),
                // Footer under the forced dontAsk mode (answer agent).
                "don't ask on".into(),
                "/effort".into(),
            ],
            busy_markers: vec!["esc to interrupt".into()],
            starting_markers: vec!["Accessing workspace:".into(), "Quick safety check:".into()],
            prompt_prefixes: vec!["❯".into()],
            idle_debounce_polls: 2,
        })
    }

    fn spawn_invocation(&self, request: SpawnRequest<'_>) -> SpawnPlan {
        self.spawn_invocation_with_options(request, &LaunchOptions::default())
    }

    fn spawn_invocation_with_options(&self, request: SpawnRequest<'_>, options: &LaunchOptions) -> SpawnPlan {
        let args = claude_spawn_args(request, options);
        let mut cmd = String::from("claude");
        let mut quote_next = false;
        for arg in args {
            cmd.push(' ');
            if quote_next {
                // Single-quote the `--settings` path so a `$TMPDIR` with spaces
                // survives the pane's shell. Worker settings paths never contain
                // a single quote, so naive single-quoting is sufficient.
                cmd.push('\'');
                cmd.push_str(&arg);
                cmd.push('\'');
                quote_next = false;
            } else {
                quote_next = arg == "--settings";
                cmd.push_str(&arg);
            }
        }
        cmd.push('\n');
        let cmd = super::initial_prompt::launcher_command(CLAUDE_DESCRIPTOR.config_dir, &cmd);
        SpawnPlan {
            env: spawn_env(options),
            command: cmd,
        }
    }

    /// Write per-session workspace files and suppress the first-run trust
    /// prompt. Specifically:
    ///
    /// - Creates `<workspace>/<config_dir>/` (`.claude/`)
    /// - Writes the initial prompt into a private per-run input home (recorded
    ///   as `initial_prompt_home` runtime state for retention) and links
    ///   `<config_dir>/<initial_prompt_filename>` to it, with the PTY launcher
    ///   and its readiness config alongside
    /// - Writes a catch-all `.gitignore` so engine-injected files never appear
    ///   in `jj status` / `git status`
    /// - Pre-seeds `~/.claude.json` so the folder-trust dialog does not block
    ///   the headless worker session
    async fn provision_workspace(
        &self,
        workspace: &Path,
        prompt_text: &str,
        run_id: &str,
    ) -> anyhow::Result<Option<super::DriverRuntimeState>> {
        let config_dir = workspace.join(CLAUDE_DESCRIPTOR.config_dir);
        std::fs::create_dir_all(&config_dir).with_context(|| format!("creating {}", config_dir.display()))?;

        anyhow::ensure!(
            !run_id.is_empty()
                && run_id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "invalid worker run id"
        );
        let prompt_home = super::codex::codex_home_for_run(&format!("claude-{run_id}"))?;
        super::initial_prompt::warm_preflight().await?;
        super::initial_prompt::provision(&config_dir, &prompt_home, prompt_text, self)?;

        let gitignore_path = config_dir.join(".gitignore");
        std::fs::write(&gitignore_path, CLAUDE_DIR_GITIGNORE)
            .with_context(|| format!("writing gitignore to {}", gitignore_path.display()))?;

        // Pre-seed the Claude global config so the folder-trust dialog does
        // not block the headless worker. Best-effort: failure is logged and
        // swallowed by pre_trust_workspace.
        pre_trust_workspace(workspace);

        // Record the private input home for the existing restart-safe home
        // retention sweep; the workspace link does not own these bytes.
        Ok(Some(super::DriverRuntimeState::new(serde_json::json!({
            (crate::initial_prompt::INITIAL_PROMPT_HOME_KEY): prompt_home,
        }))))
    }

    /// The recorded private input home is reclaimed by per-run retention.
    async fn teardown_workspace(
        &self,
        _workspace: Option<&Path>,
        _run_id: &str,
        _runtime_state: Option<&super::DriverRuntimeState>,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    /// Override: Claude's trust record lives in the user-global
    /// `~/.claude.json`, not in any per-run home `provision_workspace`
    /// creates, so it needs this second pre-trust seam (see
    /// [`pre_trust_workspace`] for the full rationale).
    fn pre_trust_workspace(&self, workspace: &Path) {
        pre_trust_workspace(workspace);
    }

    /// Override: same value as the trait default, spelled out via the
    /// public [`CLAUDE_DIR_GITIGNORE`] constant so other call sites (and
    /// tests) that need this exact content have a single source of truth.
    fn config_dir_gitignore(&self) -> &'static str {
        CLAUDE_DIR_GITIGNORE
    }

    async fn write_permission_config(
        &self,
        _input: &PermissionInput,
        _dest_dir: &Path,
    ) -> anyhow::Result<PermissionArtifacts> {
        // Claude's permission/hooks rendering still lives in
        // `boss_engine::worker_setup` (settings.json + deny rules + hooks).
        // The spawn flow continues to use that path for Claude; this method
        // returns empty artifacts so call sites that invoke it generically
        // (Codex + Claude) do not panic. Porting the full settings renderer
        // into this crate remains follow-on work.
        Ok(PermissionArtifacts::default())
    }

    fn progress_fidelity(&self) -> ProgressFidelity {
        // Claude's hooks deliver per-tool PreToolUse/PostToolUse events — the
        // richest tier (design §Capabilities, ProgressObservation).
        ProgressFidelity::Rich
    }

    fn progress_ingress_kind(&self) -> crate::ProgressIngressKind {
        crate::ProgressIngressKind::HookCallback
    }

    fn progress_observation_wiring(&self, config: &ProgressObservationConfig) -> ProgressIngress {
        // Inline-prefixed env vars (see `forwarder_command`): setting them here
        // rather than relying on env inheritance from the worker pane through
        // Claude into the hook subprocess guarantees the shim sees them.
        let command = crate::hook_settings::forwarder_command(config);

        // Every hook event fires this same forwarder hook (matcher `*`). The
        // caller may extend the `PreToolUse` array with interception guards —
        // a separate capability — without disturbing the forwarder, which
        // stays the first entry.
        let forward_hook = serde_json::json!({
            "matcher": "*",
            "hooks": [
                {
                    "type": "command",
                    "command": command,
                }
            ],
        });

        let mut hooks = serde_json::Map::new();
        for event in CLAUDE_HOOK_EVENTS {
            hooks.insert((*event).to_owned(), serde_json::json!([forward_hook.clone()]));
        }
        ProgressIngress::HookCallback(ProgressObservationWiring {
            hooks,
            // Claude reads hooks from the engine-rendered `--settings` file;
            // the spawn flow merges this map (and interception guards) there.
            destination: HookWiringDestination::WorkerSettingsFile,
        })
    }

    fn normalize_progress_event(&self, raw: &serde_json::Value) -> Result<WorkerEvent, NormalizeError> {
        normalize_hook_event(raw)
    }

    fn turn_boundary(&self, event: &WorkerEvent) -> Option<TurnEnd> {
        // Claude's turn boundary is its `Stop` hook, and only that: every
        // other hook fires mid-turn. `stop_hook_active` is Claude's name for
        // "a stop hook pulled the agent back into another turn", which is
        // exactly `TurnEnd::continuation`; `stop_reason` is already the
        // sequencer-refined value.
        match event {
            WorkerEvent::Stop {
                session_id,
                stop_hook_active,
                stop_reason,
            } => Some(TurnEnd {
                session_id: session_id.clone(),
                reason: *stop_reason,
                continuation: *stop_hook_active,
            }),
            _ => None,
        }
    }

    fn tool_use_interception_wiring(&self, config: &ToolUseInterceptionConfig) -> ToolUseInterceptionWiring {
        let mut hooks: Vec<serde_json::Value> = Vec::new();

        // 1. Path guard (data-dir sandbox). Canonicalises every candidate path
        //    and blocks any tool call that resolves inside the Boss data dir.
        //    Matcher `*` covers all tools. Local workers only — the script is
        //    never shipped to remote hosts.
        if let (Some(data_dir), Some(guard_script)) = (&config.data_dir, &config.path_guard_script) {
            let guard_command = format!(
                "BOSS_DATA_DIR={dir} python3 {script}",
                dir = shell_quote(&data_dir.display().to_string()),
                script = shell_quote(&guard_script.display().to_string()),
            );
            hooks.push(serde_json::json!({
                "matcher": "*",
                "hooks": [{"type": "command", "command": guard_command}],
            }));
        }

        // 1b. Shared-source-store write gate (every local worker kind).
        //     Refuses raw git writes -- and any shallow fetch/pull/clone --
        //     against cube's shared jj/git store, whichever way git is pointed
        //     at it. Bash only: it judges shell commands. See
        //     `crate::git_store_guard`.
        if let Some(guard_script) = &config.git_store_guard_script {
            hooks.push(serde_json::json!({
                "matcher": "Bash",
                "hooks": [{"type": "command", "command": crate::git_store_guard::hook_command(guard_script, config.workspace_path.as_deref())}],
            }));
        }

        // 2. Boss-launch guard (always on, all workers). Blocks the worker from
        //    starting the Boss macOS app or its bundled engine binary.
        hooks.push(serde_json::json!({
            "matcher": "Bash",
            "hooks": [{"type": "command", "command": BOSS_LAUNCH_GUARD_COMMAND}],
        }));

        // 2b. GitHub repository settings & administration write guard (all
        //     workers, local and remote). Controlled at runtime by the
        //     `github_repo_admin_guard` feature flag (default ON).
        hooks.push(serde_json::json!({
            "matcher": "Bash",
            "hooks": [{"type": "command", "command": crate::github_repo_admin_guard::hook_command(config.feature_flags_path.as_deref())}],
        }));

        // 3. PR redirect guard (Standard workers only, local AND remote). Blocks
        //    bare VCS push and `gh pr create`; redirects to cube pr create/update.
        //    Reviewer and triage workers skip this — their deny rules already block
        //    push operations.
        if config.is_standard_worker {
            hooks.push(serde_json::json!({
                "matcher": "Bash",
                "hooks": [{"type": "command", "command": pr_redirect_guard_command(config.is_revision)}],
            }));
        }

        // 4. Checkleft push guard (local Standard workers only). Blocks jj/git push
        //    when the repo's checkleft reports errors. Remote workers skip it — the
        //    script is materialised locally and never shipped.
        if config.is_standard_worker
            && let Some(checkleft_script) = &config.checkleft_guard_script
        {
            let guard_command = format!(
                "python3 {script}",
                script = shell_quote(&checkleft_script.display().to_string()),
            );
            hooks.push(serde_json::json!({
                "matcher": "Bash",
                // Covers the guard's sequential probe + run budgets so Claude's
                // default 60s hook timeout does not cut the gate short.
                "hooks": [{"type": "command", "command": guard_command, "timeout": crate::CHECKLEFT_GUARD_HOOK_TIMEOUT_SECS}],
            }));
        }

        // 5. Static-analysis-only reviewer guard. Existing reviewer deny
        // rules continue to own mutation and publish fences; this adds the
        // independent no-execution restriction.
        if config.is_reviewer {
            hooks.push(serde_json::json!({
                "matcher": "Bash",
                "hooks": [{"type": "command", "command": REVIEWER_STATIC_ANALYSIS_GUARD_COMMAND}],
            }));
        }

        // 6. Revision PR guard. Blocks PR creation (`gh pr create`, `cube pr
        //    create`, `cube pr ensure`) for revision workers, which must push
        //    commits to the existing parent PR, never open a new one.
        if config.is_revision {
            hooks.push(serde_json::json!({
                "matcher": "Bash",
                "hooks": [{"type": "command", "command": REVISION_PR_GUARD_COMMAND}],
            }));
        }

        if config.is_review_guide {
            let command = format!(
                "python3 -c {}",
                shell_quote(&crate::codex::codex_review_guide_guard_script())
            );
            hooks.push(serde_json::json!({
                "matcher": ".*",
                "hooks": [{"type": "command", "command": command}],
            }));
        }

        ToolUseInterceptionWiring {
            pre_tool_use_hooks: hooks,
        }
    }

    /// The Claude-specific preamble injected at the top of `CLAUDE.md`.
    /// Names "claude hooks" as the observability mechanism and is distinct
    /// from the driver-agnostic body that follows it.
    fn agent_rules_preamble(&self, checkleft_pinned: bool) -> String {
        self.agent_rules_preamble_with_options(checkleft_pinned, &LaunchOptions::default())
    }

    fn agent_rules_preamble_with_options(&self, checkleft_pinned: bool, options: &LaunchOptions) -> String {
        CLAUDE_AGENT_RULES_PREAMBLE_TEMPLATE.replace(
            "{checkleft}",
            crate::checkleft_preamble_sentence_for_options(checkleft_pinned, options.skip_prepush_checkleft_gate),
        )
    }

    fn transcript_path_for_session(&self, raw: &serde_json::Value) -> Option<String> {
        // Claude stamps the absolute path to the session's JSONL transcript
        // on every hook payload it emits —
        // `~/.claude/projects/<encoded-cwd>/<session-id>.jsonl`. Empty
        // strings are treated as missing so callers never end up trying to
        // open a path `tokio::fs::File::open` would reject anyway.
        let s = raw.get("transcript_path")?.as_str()?;
        if s.is_empty() { None } else { Some(s.to_owned()) }
    }

    fn normalize_transcript_entry(&self, raw: serde_json::Value) -> serde_json::Value {
        // Claude's transcript JSONL is already in the canonical redactable
        // field shape (tool_name / tool_input / tool_response at the top level,
        // content[].type == "tool_use" blocks with name + input sub-fields).
        // No remapping is needed; return the entry as-is (moved, not cloned —
        // this runs on every polled transcript line on the hot live-status
        // path).
        raw
    }

    fn extract_error_from_transcript(&self, lines: &[serde_json::Value]) -> Option<String> {
        boss_engine_transient_error::extract_worker_error(lines)
    }

    fn classify_error(&self, raw_output: &str) -> WorkerErrorClass {
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        if let Some(signal) = self.extract_provider_limit(raw_output, now) {
            return signal.worker_error_class(now);
        }
        match boss_engine_transient_error::classify_claude_error(raw_output) {
            ErrorClass::Transient => WorkerErrorClass::Transient,
            ErrorClass::Permanent => WorkerErrorClass::Permanent,
            ErrorClass::Indeterminate => WorkerErrorClass::Indeterminate,
        }
    }

    fn extract_provider_limit(&self, text: &str, now_epoch_s: i64) -> Option<crate::ProviderLimitSignal> {
        extract_claude_provider_limit(text, now_epoch_s)
    }

    /// Probe is typed pane input via tmux `send-keys` — Claude's interactive
    /// TUI reads stdin as the next user message.
    fn probe(&self) -> ProbeDelivery {
        ProbeDelivery::PaneText
    }

    /// Interrupt is Esc delivered into the tmux pane with `send-keys Escape`
    /// — cancels the in-flight turn; the process survives.
    fn interrupt(&self) -> InterruptDelivery {
        InterruptDelivery::PaneEsc
    }

    /// One Escape, and the cancelled turn still fires the `Stop` hook.
    ///
    /// Claude Code's TUI advertises the gesture itself — `"esc to interrupt"`
    /// is this driver's own [`Self::pane_monitor_spec`] busy marker, so the
    /// single press is the documented interactive contract, not an inference
    /// from another driver. Because the cancelled turn still reaches the
    /// ordinary `Stop` hook, the engine needs no recovery observer here
    /// ([`Self::prepare_interrupt_recovery`] stays at the trait default
    /// `None`) and the turn end arrives on the same channel a completed
    /// turn's does — [`TurnEndEvidence::TurnBoundarySignal`].
    ///
    /// A second press is deliberately *not* part of one attempt: in Claude
    /// Code a double Escape at the prompt opens the rewind/history picker,
    /// which would leave the pane in a modal state that swallows the text the
    /// engine is about to type. Retrying is therefore a whole attempt later
    /// (after the confirm window has proven the first press did not take),
    /// never two presses back to back.
    ///
    /// `confirm_window` is sized against the hook round trip rather than the
    /// model: cancelling unwinds the current tool call and fires `Stop`
    /// locally, so six seconds is generous. Two attempts, because the failure
    /// this guards against (a press swallowed by a transient modal) is not
    /// made likelier by repetition.
    fn interrupt_plan(&self) -> Option<InterruptPlan> {
        Some(InterruptPlan {
            gesture: Some(InterruptGesture {
                key: "Escape",
                presses: 1,
                press_interval: Duration::from_millis(120),
            }),
            confirm_window: Duration::from_secs(6),
            max_attempts: 2,
            turn_end_evidence: TurnEndEvidence::TurnBoundarySignal,
        })
    }

    /// Stop is process-level only: `agents stop` cancels the execution and
    /// reaps the pane without typing a quit command into Claude.
    fn stop(&self) -> StopDelivery {
        StopDelivery::ProcessOnly
    }

    /// Reap is the universal SIGTERM→SIGKILL process-group ladder.
    fn reap(&self) -> ReapDelivery {
        ReapDelivery::ProcessGroup
    }

    /// Claude Code runs as a long-lived interactive TUI that reads stdin for
    /// the whole session, including while a turn is in flight: text arriving
    /// mid-turn is held in its composer and submitted as the next prompt once
    /// the turn ends. That is precisely what a human gets by typing into a
    /// worker pane while the agent is working, and it is what makes
    /// `probe --urgent` deliverable at a `PostToolUse` boundary. Unlike
    /// `codex exec`, the process never exits between turns leaving unread
    /// bytes behind for the shell to execute.
    fn mid_turn_pane_input(&self) -> MidTurnPaneInput {
        MidTurnPaneInput::Buffers
    }

    fn structured_output_wiring(
        &self,
        request: &StructuredOutputRequest<'_>,
    ) -> anyhow::Result<StructuredOutputArtifacts> {
        // Env-file contract: export the designated path via the BOSS_* env
        // vars, point the engine's reader at the same path. Claude has no
        // native schema-enforcement flag (`--output-schema` is a Codex
        // mechanism), so `request.schema` is ignored — the prompt carries
        // the shape and the worker Write-tools to `result_path`. Behaviour
        // is identical to the pre-trait env-var export in the spawn flow.
        Ok(default_structured_output_wiring(request))
    }

    fn structured_output_fallback(&self, kind: StructuredOutputKind, text: &str) -> Vec<FallbackCandidate> {
        structured_output::fallback_candidates(kind, text)
    }
}

// ---------------------------------------------------------------------------
// WorkspaceProvisioning helpers (Claude-specific)
// ---------------------------------------------------------------------------
//
// These moved here from `boss_engine::worker_setup` when the driver became its
// own crate: they are all Claude-specific workspace provisioning (the `.claude`
// gitignore body and the `~/.claude.json` folder-trust pre-seed), which is
// exactly what the `WorkspaceProvisioning` capability owns. Leaving them in
// `worker_setup` would have made the engine -> driver edge circular, since
// `provision_workspace` below calls them.

/// Single-pattern gitignore body. `*` matches every entry in
/// the driver's config dir — including dotfiles and the `.gitignore`
/// itself, since gitignore globs apply to leading-dot names. Both git
/// and jj (with a git backend) honor this in-tree gitignore, so worker
/// setup files stop appearing in `jj status` / `git status`.
pub const CLAUDE_DIR_GITIGNORE: &str = "*\n";

/// Absolute path to Claude Code's user-global config file
/// (`~/.claude.json`). This is the store Claude consults for the
/// first-run folder-trust dialog (the per-project `hasTrustDialogAccepted`
/// flag); it is *separate* from the `--settings` file the engine passes.
///
/// Resolved from `$HOME` (the convention used elsewhere in the engine,
/// e.g. `boss_engine::config`). Returns `None` if `HOME` is unset, in which
/// case pre-trust is skipped and the worker falls back to today's
/// behaviour (it may block on the dialog).
///
/// Public so callers that assert on the pre-trust side effect (e.g.
/// `boss_engine::worker_setup`'s tests) resolve the config through this
/// single source of truth rather than re-deriving `$HOME/.claude.json`.
pub fn claude_global_config_path() -> Option<PathBuf> {
    crate::test_support::CLAUDE_CONFIG_PATH
        .with(|slot| slot.borrow().clone())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".claude.json")))
}

/// Pre-accept Claude Code's first-run folder-trust dialog for
/// `workspace_path` so a headless Boss worker never blocks on it.
///
/// Boss/cube materialises the workspace itself, specifically for the
/// agent to work in, so it is trusted by construction — there is no
/// untrusted third-party content. But the folder-trust dialog ("Is this
/// a project you created or one you trust?") is a *separate* first-run
/// gate that `--permission-mode auto` and the `--settings` file do not
/// cover: it is keyed off the per-project `hasTrustDialogAccepted` flag
/// in Claude's user-global `~/.claude.json`, and is evaluated before any
/// repo- or `--settings`-supplied config. A headless worker has no human
/// to press "1", so it wedges here. We carry the trust intent through by
/// seeding that flag for the workspace path before `claude` launches.
///
/// Best-effort: failure to pre-trust is logged and swallowed (it only
/// costs the worker today's behaviour, not correctness), so it never
/// aborts worker setup.
pub fn pre_trust_workspace(workspace_path: &Path) {
    let Some(config_path) = claude_global_config_path() else {
        tracing::warn!(
            workspace = %workspace_path.display(),
            "worker setup: HOME unset, cannot pre-trust workspace in ~/.claude.json; worker may block on the folder-trust dialog",
        );
        return;
    };
    if let Err(err) = pre_trust_workspace_in(&config_path, workspace_path) {
        tracing::warn!(
            config = %config_path.display(),
            workspace = %workspace_path.display(),
            ?err,
            "worker setup: failed to pre-trust workspace in ~/.claude.json; worker may block on the folder-trust dialog",
        );
    }
}

/// Set `projects[<workspace_path>].hasTrustDialogAccepted = true` in the
/// Claude config at `config_path`, preserving every other key.
///
/// - A missing or empty config file is treated as an empty object (fresh
///   install) and created.
/// - A config that already records this workspace as trusted is a no-op:
///   we do not rewrite the file. This matters because `~/.claude.json` is
///   a *shared* file that live `claude` sessions in other workspaces
///   rewrite frequently; cube re-uses a fixed pool of workspaces, so
///   after each is trusted once the engine never touches the file again,
///   keeping the read-modify-write race window to first-spawn-per-workspace.
/// - A config that exists but does not parse as JSON is left **untouched**
///   (we return the parse error rather than clobber the user's file).
/// - The write is atomic (temp file in the same dir + rename) so a
///   concurrent reader never observes a half-written config.
fn pre_trust_workspace_in(config_path: &Path, workspace_path: &Path) -> io::Result<()> {
    let key = workspace_path.display().to_string();

    let mut root: serde_json::Value = match std::fs::read_to_string(config_path) {
        Ok(s) if s.trim().is_empty() => serde_json::json!({}),
        Ok(s) => serde_json::from_str(&s).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => serde_json::json!({}),
        Err(e) => return Err(e),
    };

    let obj = root
        .as_object_mut()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "~/.claude.json is not a JSON object"))?;
    let projects = obj
        .entry("projects")
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()))
        .as_object_mut()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "~/.claude.json `projects` is not an object"))?;
    let entry = projects
        .entry(key)
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()))
        .as_object_mut()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "~/.claude.json project entry is not an object",
            )
        })?;

    // Already trusted → no-op. Don't rewrite the shared file.
    if entry.get("hasTrustDialogAccepted").and_then(serde_json::Value::as_bool) == Some(true) {
        return Ok(());
    }
    entry.insert("hasTrustDialogAccepted".to_owned(), serde_json::Value::Bool(true));
    // Claude pairs the trust flag with this counter; seed it if absent so
    // the onboarding flow doesn't re-prompt either. Leave any existing
    // value untouched.
    entry
        .entry("projectOnboardingSeenCount")
        .or_insert_with(|| serde_json::Value::from(0));

    let serialized = serde_json::to_string_pretty(&root).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    write_atomic(config_path, serialized.as_bytes())
}

/// Write `contents` to `path` atomically: write a sibling temp file and
/// rename it over `path`. The rename is atomic on POSIX, so a concurrent
/// reader sees either the old or the new file, never a partial write.
fn write_atomic(path: &Path, contents: &[u8]) -> io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)?;
    // Tag the temp name with the pid so concurrent engine writes (should
    // not happen — one engine — but cheap insurance) don't collide.
    let tmp = dir.join(format!(".claude.json.boss-tmp-{}", std::process::id()));
    std::fs::write(&tmp, contents)?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod review_guide_recognizer_tests {
    // The recognizer must render identically in shell-embedded and standalone guards.
    use std::io::Write;

    #[test]
    fn review_guide_recognizers_agree_on_submission_corpus() {
        let embedded = python_command_guard!("_emit(_masked)\n");
        let shared = crate::codex::codex_review_guide_guard_script_for_test(
            "import re,json,sys\n# REVIEW_GUIDE_COMMAND_FRAGMENT\np=json.load(sys.stdin)\nprint(json.dumps(review_guide_masked_command(p['tool_input']['command'])))\n",
        );
        let shared = format!("python3 -c {}", super::shell_quote(&shared));
        let corpus = [
            (r#""$BOSS_BIN" propose review-guide --body 'guide'"#, true),
            (
                r#""${BOSS_BIN}" propose review-guide --body 'author'"'"'s guide'"#,
                true,
            ),
            (r#""$BOSS_BIN" propose review-guide --body 'author'\''s guide'"#, true),
            (
                "\"$BOSS_BIN\" propose review-guide --body '# Guide\nswift run\n$(literal)\n'",
                true,
            ),
            ("boss propose review-guide --body 'guide'", true),
            (r#"$BOSS_BIN propose review-guide --body 'guide'"#, false),
            (r#""$BOSS_BIN" propose review-guide --body "$(cat secret)""#, false),
            (r#""$BOSS_BIN" propose review-guide --body 'x'; touch /tmp/x"#, false),
            (r#""$BOSS_BIN" propose review-guide --body 'x' > /tmp/x"#, false),
            (r#""$BOSS_BIN" propose review-guide --body-file /tmp/x"#, false),
            (r#"env "$BOSS_BIN" propose review-guide --body 'x'"#, false),
            (r#"bash -c "\"$BOSS_BIN\" propose review-guide --body 'x'""#, false),
            (r#""$BOSS_BIN" propose review-guide --body 'x' && true"#, false),
            (r#""$BOSS_BIN" propose review-guide --body 'unfinished"#, false),
            (
                r#""$BOSS_BIN" propose review-guide --body 'x'$(touch /tmp/x)'y'"#,
                false,
            ),
        ];
        for (command, recognized) in corpus {
            let payload = serde_json::json!({"tool_input": {"command": command}});
            let mut results = Vec::new();
            for script in [embedded, shared.as_str()] {
                let mut child = std::process::Command::new("sh")
                    .args(["-c", script])
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .unwrap();
                child
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(payload.to_string().as_bytes())
                    .unwrap();
                let output = child.wait_with_output().unwrap();
                assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
                let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(!result.is_null(), recognized, "{command}: {result}");
                results.push(result);
            }
            assert_eq!(results[0], results[1], "{command}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Capability;
    use crate::test_support::claude_config_override;
    use boss_protocol::ReviewModelTier;
    use std::io::Write;
    use std::process::{Command, Stdio};
    use tempfile::TempDir;

    #[test]
    fn claude_model_belongs_to_driver_recognises_claude_vocabulary() {
        for model in [
            "opus",
            "sonnet",
            "haiku",
            "fable",
            "claude-opus-4-7",
            "claude-sonnet-4-6",
            "OPUS",
        ] {
            assert!(
                claude_model_belongs_to_driver(model),
                "{model:?} should be recognised as a Claude model"
            );
        }
    }

    #[test]
    fn claude_model_belongs_to_driver_rejects_other_drivers_models() {
        for model in ["gpt-6-astra", "gpt-5.6-terra", "grok-4.6", "codex-auto-review"] {
            assert!(
                !claude_model_belongs_to_driver(model),
                "{model:?} should not be recognised as a Claude model"
            );
        }
    }

    #[test]
    fn investigation_routing_steps_large_down_to_high_and_small_and_medium_to_opus() {
        use boss_protocol::EffortLevel::{Large, Max, Medium, Small, Trivial};
        let routed = |level| investigation_routing_for_level(level);
        assert_eq!(
            routed(Some(Large)),
            InvestigationRouting {
                model: None,
                effort_value: Some("high")
            }
        );
        for level in [Small, Medium] {
            assert_eq!(
                routed(Some(level)),
                InvestigationRouting {
                    model: Some("opus"),
                    effort_value: None
                },
                "{level:?}"
            );
        }
        for level in [Some(Trivial), Some(Max), None] {
            assert_eq!(
                routed(level),
                InvestigationRouting {
                    model: None,
                    effort_value: None
                },
                "{level:?}"
            );
        }
    }

    #[test]
    fn claude_review_model_tiers_use_sonnet_then_opus() {
        let menu = &ClaudeDriver.descriptor().model_menu;
        assert_eq!((menu.review_model_for_tier)(ReviewModelTier::Fast), "sonnet");
        assert_eq!((menu.review_model_for_tier)(ReviewModelTier::Balanced), "sonnet");
        assert_eq!((menu.review_model_for_tier)(ReviewModelTier::Strong), "opus");
    }

    #[test]
    fn claude_driver_provides_all_capabilities() {
        let driver = ClaudeDriver;
        let caps = driver.capabilities();

        for cap in [
            Capability::Spawn,
            Capability::WorkspaceProvisioning,
            Capability::PermissionPolicy,
            Capability::ModelAndEffortMenu,
            Capability::ProgressObservation,
            Capability::ToolUseInterception,
            Capability::TurnBoundary,
            Capability::StructuredOutput,
            Capability::TranscriptAccess,
            Capability::ControlVerbs,
            Capability::ToolProvisioning,
            Capability::PromptComposition,
            Capability::AwaitingInputSignal,
            Capability::CommandOutcomeObservation,
        ] {
            assert!(caps.provides(cap), "ClaudeDriver must provide {cap:?}",);
        }
    }

    #[test]
    fn claude_descriptor_slug_is_claude() {
        let driver = ClaudeDriver;
        assert_eq!(driver.descriptor().name, "claude");
        assert_eq!(driver.descriptor().config_dir, ".claude");
        assert_eq!(driver.descriptor().agent_rules_filename, "CLAUDE.md");
        assert_eq!(driver.descriptor().binary, "claude");
    }

    #[test]
    fn claude_pane_monitor_spec_reproduces_historical_literals() {
        let spec = ClaudeDriver
            .pane_monitor_spec()
            .expect("ClaudeDriver supplies pane-monitor markers");
        assert_eq!(
            spec.agent_markers,
            vec![
                "Claude Code",
                "auto mode on",
                "bypass permissions on",
                "manual mode on",
                "don't ask on",
                "/effort"
            ]
        );
        assert_eq!(spec.busy_markers, vec!["esc to interrupt"]);
        assert_eq!(
            spec.starting_markers,
            vec!["Accessing workspace:", "Quick safety check:"]
        );
        assert_eq!(spec.prompt_prefixes, vec!["❯"]);
        assert_eq!(spec.idle_debounce_polls, 2);
    }

    fn sample_config() -> ProgressObservationConfig {
        ProgressObservationConfig {
            events_socket_path: PathBuf::from("/Users/x/Library/Application Support/Boss/events.sock"),
            lease_id: "lease-uuid-abc".into(),
            run_id: "run-sample".into(),
            workspace_path: PathBuf::from("/ws/mono-agent-007"),
            forwarder_binary: PathBuf::from("/Users/x/Library/Application Support/Boss/bin/boss-event"),
        }
    }

    #[test]
    fn claude_progress_fidelity_is_rich() {
        assert_eq!(ClaudeDriver.progress_fidelity(), ProgressFidelity::Rich);
    }

    /// Unwrap a [`ProgressIngress`] as the [`ProgressIngress::HookCallback`]
    /// wiring it must be for `ClaudeDriver`, panicking with a clear message
    /// if the driver ever regresses to `StdoutJsonl`.
    fn expect_hook_callback(ingress: ProgressIngress) -> ProgressObservationWiring {
        match ingress {
            ProgressIngress::HookCallback(wiring) => wiring,
            ProgressIngress::StdoutJsonl | ProgressIngress::AgentJsonlFile(_) => {
                panic!("ClaudeDriver must produce HookCallback wiring")
            }
        }
    }

    #[test]
    fn observation_wiring_covers_all_seven_lifecycle_events() {
        let wiring = expect_hook_callback(ClaudeDriver.progress_observation_wiring(&sample_config()));
        for name in [
            "SessionStart",
            "UserPromptSubmit",
            "PreToolUse",
            "PostToolUse",
            "PostToolUseFailure",
            "Stop",
            "Notification",
            "SessionEnd",
        ] {
            let entries = wiring.hooks[name].as_array().unwrap();
            // Exactly the forwarder hook; interception guards are layered on
            // by the caller, not by the ProgressObservation producer.
            assert_eq!(entries.len(), 1, "{name} should wire only the forwarder");
            assert_eq!(entries[0]["matcher"], "*");
        }
    }

    #[test]
    fn observation_wiring_threads_socket_lease_run_and_workspace_into_command() {
        let wiring = expect_hook_callback(ClaudeDriver.progress_observation_wiring(&sample_config()));
        let command = wiring.hooks["Stop"][0]["hooks"][0]["command"].as_str().unwrap();
        // Single-quote escaping must survive the space in "Application Support".
        assert!(command.contains("BOSS_EVENTS_SOCKET='/Users/x/Library/Application Support/Boss/events.sock'"));
        assert!(command.contains("BOSS_LEASE_ID='lease-uuid-abc'"));
        assert!(command.contains("BOSS_RUN_ID='run-sample'"));
        assert!(command.contains("BOSS_WORKSPACE='/ws/mono-agent-007'"));
        assert!(command.starts_with("BOSS_EVENTS_SOCKET="));
        assert!(command.trim_end().ends_with("/boss-event'"));
    }

    #[test]
    fn normalize_progress_event_decodes_a_stop_hook() {
        let raw = serde_json::json!({
            "session_id": "sess-1",
            "hook_event_name": "Stop",
            "stop_hook_active": false,
        });
        let event = ClaudeDriver.normalize_progress_event(&raw).unwrap();
        assert!(matches!(event, WorkerEvent::Stop { .. }));
    }

    // ── TurnBoundary ─────────────────────────────────────────────────────────

    #[test]
    fn turn_boundary_reports_a_stop_event() {
        let end = ClaudeDriver
            .turn_boundary(&WorkerEvent::Stop {
                session_id: "sess-1".to_owned(),
                stop_hook_active: false,
                stop_reason: boss_protocol::StopReason::Completed,
            })
            .expect("Stop is Claude's turn boundary");
        assert_eq!(end.session_id, "sess-1");
        assert_eq!(end.reason, boss_protocol::StopReason::Completed);
        assert!(!end.continuation);
    }

    #[test]
    fn turn_boundary_carries_stop_hook_active_as_continuation() {
        // `stop_hook_active` is the only Claude-specific field in the boundary;
        // it must survive the mapping or a re-entrant stop reads as a fresh one.
        let end = ClaudeDriver
            .turn_boundary(&WorkerEvent::Stop {
                session_id: "sess-1".to_owned(),
                stop_hook_active: true,
                stop_reason: boss_protocol::StopReason::AwaitingInput,
            })
            .expect("Stop is Claude's turn boundary");
        assert!(end.continuation);
        assert_eq!(end.reason, boss_protocol::StopReason::AwaitingInput);
    }

    #[test]
    fn turn_boundary_rejects_every_non_stop_event() {
        // Mid-turn hooks must not be mistaken for a boundary — completion
        // detection and probe injection both fire off this predicate.
        let mid_turn = [
            WorkerEvent::SessionStart {
                session_id: "sess-1".to_owned(),
                source: boss_protocol::SessionStartSource::Startup,
                model: None,
            },
            WorkerEvent::UserPromptSubmit {
                session_id: "sess-1".to_owned(),
                prompt: "go".to_owned(),
            },
            WorkerEvent::PreToolUse {
                session_id: "sess-1".to_owned(),
                tool_name: "Bash".to_owned(),
                tool_input: serde_json::json!({}),
            },
            WorkerEvent::PostToolUse {
                session_id: "sess-1".to_owned(),
                tool_name: "Bash".to_owned(),
                tool_input: serde_json::json!({}),
                tool_response: serde_json::json!({}),
            },
            WorkerEvent::Notification {
                session_id: "sess-1".to_owned(),
                message: "permission?".to_owned(),
            },
            // SessionEnd is a *process* boundary, not a turn boundary: the
            // worker is gone, so there is no turn to complete or probe into.
            WorkerEvent::SessionEnd {
                session_id: "sess-1".to_owned(),
                reason: "exit".to_owned(),
            },
        ];
        for event in mid_turn {
            assert!(
                ClaudeDriver.turn_boundary(&event).is_none(),
                "{event:?} must not report a turn boundary",
            );
        }
    }

    #[test]
    fn normalize_progress_event_surfaces_unknown_hook_error() {
        let raw = serde_json::json!({
            "session_id": "sess-1",
            "hook_event_name": "WeirdNewHook",
        });
        assert!(ClaudeDriver.normalize_progress_event(&raw).is_err());
    }

    fn local_standard_config() -> ToolUseInterceptionConfig {
        ToolUseInterceptionConfig {
            feature_flags_path: None,
            data_dir: Some(PathBuf::from("/Library/Application Support/Boss")),
            path_guard_script: Some(PathBuf::from("/tmp/boss-settings/boss-path-guard.py")),
            checkleft_guard_script: Some(PathBuf::from("/tmp/boss-settings/boss-checkleft-push-guard.py")),
            git_store_guard_script: Some(PathBuf::from("/tmp/boss-settings/boss-git-store-guard.py")),
            is_revision: false,
            is_standard_worker: true,
            is_reviewer: false,
            is_review_guide: false,
            disable_ci_polling_guard: false,
            run_id: None,
            workspace_path: None,
        }
    }

    fn remote_standard_config() -> ToolUseInterceptionConfig {
        ToolUseInterceptionConfig {
            feature_flags_path: None,
            data_dir: None,
            path_guard_script: None,
            checkleft_guard_script: None,
            git_store_guard_script: None,
            is_revision: false,
            is_standard_worker: true,
            is_reviewer: false,
            is_review_guide: false,
            disable_ci_polling_guard: false,
            run_id: None,
            workspace_path: None,
        }
    }

    #[test]
    fn local_standard_worker_gets_all_five_guards() {
        let wiring = ClaudeDriver.tool_use_interception_wiring(&local_standard_config());
        // path guard + git store guard + boss-launch guard + github-repo-admin guard + PR redirect guard + checkleft guard = 6
        // (no revision guard since is_revision: false)
        assert_eq!(
            wiring.pre_tool_use_hooks.len(),
            6,
            "local standard non-revision worker must get exactly 6 guards: {:?}",
            wiring.pre_tool_use_hooks,
        );
    }

    #[test]
    fn checkleft_push_guard_gets_a_two_hour_hook_timeout() {
        let wiring = ClaudeDriver.tool_use_interception_wiring(&local_standard_config());
        let checkleft = wiring
            .pre_tool_use_hooks
            .iter()
            .find(|entry| {
                entry["hooks"][0]["command"]
                    .as_str()
                    .is_some_and(|c| c.contains("boss-checkleft-push-guard.py"))
            })
            .expect("local standard worker must arm the checkleft push guard");
        assert_eq!(
            checkleft["hooks"][0]["timeout"].as_u64(),
            Some(crate::CHECKLEFT_GUARD_HOOK_TIMEOUT_SECS),
            "Claude must not cut the checkleft gate at the 60s hook default: {checkleft}"
        );
    }

    #[test]
    fn local_revision_worker_gets_all_five_guards() {
        let mut config = local_standard_config();
        config.is_revision = true;
        let wiring = ClaudeDriver.tool_use_interception_wiring(&config);
        // path guard + git store guard + boss-launch guard + github-repo-admin guard + PR redirect guard + checkleft guard + revision guard = 7
        assert_eq!(
            wiring.pre_tool_use_hooks.len(),
            7,
            "local standard revision worker must get exactly 7 guards: {:?}",
            wiring.pre_tool_use_hooks,
        );
        let cmds: Vec<&str> = wiring
            .pre_tool_use_hooks
            .iter()
            .filter_map(|e| e["hooks"][0]["command"].as_str())
            .collect();
        assert!(
            cmds.iter().any(|c| c.contains("ensure")),
            "revision guard must block cube pr ensure: {cmds:?}",
        );
        assert!(
            cmds.iter().any(|c| c.contains("BOSS_REVISION_WORKER=1")),
            "revision PR-redirect must set BOSS_REVISION_WORKER: {cmds:?}",
        );
    }

    #[test]
    fn remote_worker_skips_path_guard_and_checkleft() {
        let wiring = ClaudeDriver.tool_use_interception_wiring(&remote_standard_config());
        // boss-launch guard + github-repo-admin guard + PR redirect guard = 3 (no path guard, no checkleft)
        assert_eq!(
            wiring.pre_tool_use_hooks.len(),
            3,
            "remote standard worker must get exactly 3 guards (boss-launch + github-repo-admin + PR redirect): {:?}",
            wiring.pre_tool_use_hooks,
        );
        let cmds: Vec<&str> = wiring
            .pre_tool_use_hooks
            .iter()
            .filter_map(|e| e["hooks"][0]["command"].as_str())
            .collect();
        assert!(
            !cmds.iter().any(|c| c.contains("BOSS_DATA_DIR")),
            "remote worker must not have the path guard: {cmds:?}",
        );
        assert!(
            !cmds.iter().any(|c| c.contains("boss-checkleft-push-guard.py")),
            "remote worker must not have the checkleft guard: {cmds:?}",
        );
    }

    #[test]
    fn path_guard_command_names_data_dir_and_script() {
        let config = local_standard_config();
        let wiring = ClaudeDriver.tool_use_interception_wiring(&config);
        let path_guard = wiring
            .pre_tool_use_hooks
            .iter()
            .find(|e| {
                e["hooks"][0]["command"]
                    .as_str()
                    .unwrap_or("")
                    .contains("BOSS_DATA_DIR")
            })
            .expect("path guard must be present for local workers");
        let cmd = path_guard["hooks"][0]["command"].as_str().unwrap();
        assert!(cmd.contains("BOSS_DATA_DIR="), "must set BOSS_DATA_DIR: {cmd}");
        assert!(cmd.contains("boss-path-guard.py"), "must reference script: {cmd}");
        assert_eq!(path_guard["matcher"], "*", "path guard matcher must be '*'");
    }

    #[test]
    fn git_store_guard_command_names_workspace_and_script() {
        let mut config = local_standard_config();
        config.workspace_path = Some(PathBuf::from("/tmp/ws"));
        let wiring = ClaudeDriver.tool_use_interception_wiring(&config);
        let entry = wiring
            .pre_tool_use_hooks
            .iter()
            .find(|e| {
                e["hooks"][0]["command"]
                    .as_str()
                    .unwrap_or("")
                    .contains(crate::git_store_guard::GIT_STORE_GUARD_SCRIPT_NAME)
            })
            .expect("shared-source-store guard must be present for local workers");
        let cmd = entry["hooks"][0]["command"].as_str().unwrap();
        assert!(
            cmd.contains("BOSS_WORKSPACE='/tmp/ws'"),
            "must name the workspace: {cmd}"
        );
        assert!(
            cmd.contains("python3 '/tmp/boss-settings/boss-git-store-guard.py'"),
            "must invoke the materialised script: {cmd}"
        );
        assert_eq!(entry["matcher"], "Bash", "it judges shell commands only");
        // Order: directly after the path guard, before the launch guard, so
        // the two boundary gates come first in every driver's chain.
        let position = wiring
            .pre_tool_use_hooks
            .iter()
            .position(|e| std::ptr::eq(e, entry))
            .unwrap();
        assert_eq!(position, 1, "{:?}", wiring.pre_tool_use_hooks);
    }

    /// Run the exact hook command Claude's settings file would carry, with
    /// a Claude-shaped PreToolUse payload, and return its decision.
    fn claude_git_store_guard_decision(
        layout: &crate::git_store_guard::tests::CubeLayout,
        command: &str,
    ) -> (String, String) {
        let config = ToolUseInterceptionConfig {
            git_store_guard_script: Some(layout.script.clone()),
            workspace_path: Some(layout.workspace.clone()),
            ..remote_standard_config()
        };
        let wiring = ClaudeDriver.tool_use_interception_wiring(&config);
        let hook = wiring
            .pre_tool_use_hooks
            .iter()
            .filter_map(|e| e["hooks"][0]["command"].as_str())
            .find(|c| c.contains(crate::git_store_guard::GIT_STORE_GUARD_SCRIPT_NAME))
            .expect("hook present")
            .to_owned();
        let payload = serde_json::json!({
            "tool_name": "Bash",
            "cwd": layout.workspace.display().to_string(),
            "tool_input": {"command": command},
        });
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(&hook)
            .env_remove("GIT_DIR")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start shared-source-store guard");
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(payload.to_string().as_bytes())
            .unwrap();
        drop(child.stdin.take());
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let value: serde_json::Value = serde_json::from_slice(&out.stdout).expect("decision JSON");
        (
            value["decision"].as_str().unwrap().to_owned(),
            value["reason"].as_str().unwrap_or_default().to_owned(),
        )
    }

    #[test]
    fn git_store_guard_refuses_store_writes_through_the_claude_hook_command() {
        // End-to-end through the Claude wiring: the incident shapes are
        // refused with the redirection, read-only git and the ordinary
        // workspace flow still pass.
        let layout = crate::git_store_guard::tests::cube_layout();
        let store = layout.store.display().to_string();
        for command in [
            format!("GIT_DIR={store}/.git git fetch --depth=200 origin main"),
            format!("cd {store} && git fetch --depth=200 origin main"),
            format!("git -C {store} push origin main"),
            format!("git --git-dir={store}/.git gc"),
        ]
        .into_iter()
        .chain(crate::git_store_guard::tests::bypass_commands(&layout))
        {
            let (decision, reason) = claude_git_store_guard_decision(&layout, &command);
            assert_eq!(decision, "block", "{command}: {reason}");
            assert!(reason.contains("jj"), "{command}: {reason}");
        }
        for command in [
            format!("GIT_DIR={store}/.git git log -1"),
            format!("git --git-dir {store}/.git show HEAD:README.md"),
            format!("git -C {store} diff --no-ext-diff abc def"),
            "jj git fetch && jj new main@origin".to_owned(),
            "git status".to_owned(),
        ]
        .into_iter()
        .chain(crate::git_store_guard::tests::approved_commands(&layout))
        {
            let (decision, reason) = claude_git_store_guard_decision(&layout, &command);
            assert_eq!(decision, "approve", "{command}: {reason}");
        }
    }

    #[test]
    fn boss_launch_guard_is_always_present() {
        for config in [local_standard_config(), remote_standard_config()] {
            let wiring = ClaudeDriver.tool_use_interception_wiring(&config);
            assert!(
                wiring.pre_tool_use_hooks.iter().any(|e| {
                    e["hooks"][0]["command"]
                        .as_str()
                        .unwrap_or("")
                        .contains("this would start Boss itself")
                }),
                "boss-launch guard must be present in every config",
            );
        }
    }

    #[test]
    fn reviewer_worker_skips_pr_redirect_and_checkleft() {
        let config = ToolUseInterceptionConfig {
            data_dir: Some(PathBuf::from("/Library/Boss")),
            is_standard_worker: false,
            is_reviewer: true,
            ..local_standard_config()
        };
        let wiring = ClaudeDriver.tool_use_interception_wiring(&config);
        // path guard + git store guard + boss-launch guard + github-repo-admin guard + static-analysis guard (no PR redirect, no checkleft)
        assert_eq!(
            wiring.pre_tool_use_hooks.len(),
            5,
            "reviewer worker must get exactly 5 guards: {:?}",
            wiring.pre_tool_use_hooks,
        );
        let cmds: Vec<&str> = wiring
            .pre_tool_use_hooks
            .iter()
            .filter_map(|e| e["hooks"][0]["command"].as_str())
            .collect();
        assert!(
            !cmds.iter().any(|c| c.contains("jj git push")),
            "non-standard worker must not have the PR redirect guard: {cmds:?}",
        );
        assert!(
            cmds.iter().any(|c| c.contains("static analysis only")),
            "reviewer must have the static-analysis guard: {cmds:?}",
        );
    }

    fn reviewer_static_guard_decision(command: &str) -> serde_json::Value {
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(REVIEWER_STATIC_ANALYSIS_GUARD_COMMAND)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start reviewer guard");
        let payload = serde_json::json!({"tool_input": {"command": command}}).to_string();
        child
            .stdin
            .as_mut()
            .expect("guard stdin")
            .write_all(payload.as_bytes())
            .expect("write hook payload");
        let output = child.wait_with_output().expect("wait for reviewer guard");
        assert!(output.status.success(), "guard process failed: {output:?}");
        serde_json::from_slice(&output.stdout).expect("guard decision JSON")
    }

    #[test]
    fn shared_guards_admit_literal_effort_requests() {
        for bin in ["boss", r#""$BOSS_BIN""#, r#""${BOSS_BIN}""#] {
            let command = format!("{bin} propose effort-escalation --level large --reason \"needs more analysis\"");
            assert_eq!(reviewer_static_guard_decision(&command)["decision"], "approve");
        }
    }

    #[test]
    fn reviewer_static_analysis_guard_blocks_execution_and_allows_reads() {
        for command in [
            "bazel test //tools/boss/engine/core:engine_lib_test",
            "bazel --color=no test //tools/boss/engine/core:engine_lib_test",
            "cargo fmt",
            "python3 scripts/check.py",
            "./bazel-bin/tools/boss/engine/core/engine",
            "checkleft fix",
            // Operators glued to the preceding word must still split the
            // group, so the blocked program after `&&` is seen.
            "cd tools/boss && bazel test //x",
            "cd tools/boss&&bazel test //x",
            // `#` inside a word or after a delimiter must not truncate the
            // command: the blocked program following it must still be seen.
            "echo a#b && bazel test //x",
            ": '()'; bazel test //x",
            // Arithmetic `<<` is a shift, not a heredoc that would hide the
            // following lines; a comment does not continue onto the next line.
            "(( 1 << 2 ))\nbazel test //x\n2",
            "true # x \\\nbazel test //x",
        ] {
            assert_eq!(
                reviewer_static_guard_decision(command)["decision"],
                "block",
                "reviewer guard must block {command}",
            );
        }
        assert_eq!(reviewer_static_guard_decision("jj diff --stat")["decision"], "approve");
    }

    // ── TranscriptAccess ─────────────────────────────────────────────────────

    #[test]
    fn transcript_path_for_session_reads_field_from_payload() {
        let raw = serde_json::json!({
            "session_id": "sess-1",
            "hook_event_name": "Stop",
            "transcript_path": "/home/u/.claude/projects/foo/sess-1.jsonl",
        });
        assert_eq!(
            ClaudeDriver.transcript_path_for_session(&raw).as_deref(),
            Some("/home/u/.claude/projects/foo/sess-1.jsonl"),
        );
    }

    #[test]
    fn transcript_path_for_session_is_none_when_missing_or_empty() {
        let missing = serde_json::json!({"session_id": "sess-1"});
        assert_eq!(ClaudeDriver.transcript_path_for_session(&missing), None);

        let empty = serde_json::json!({"transcript_path": ""});
        assert_eq!(ClaudeDriver.transcript_path_for_session(&empty), None);
    }

    #[test]
    fn normalize_transcript_entry_is_identity_for_claude_format() {
        // Claude's transcript is already in the canonical shape; the
        // normaliser must return the value unchanged.
        let raw = serde_json::json!({
            "type": "assistant",
            "tool_name": "Bash",
            "tool_input": {"command": "ls"},
            "tool_response": "file.txt\n",
        });
        assert_eq!(ClaudeDriver.normalize_transcript_entry(raw.clone()), raw);
    }

    #[test]
    fn normalize_transcript_entry_passes_through_non_tool_entries() {
        let raw = serde_json::json!({
            "type": "assistant",
            "message": {
                "role": "assistant",
                "content": [{"type": "text", "text": "working on it"}],
            }
        });
        assert_eq!(ClaudeDriver.normalize_transcript_entry(raw.clone()), raw);
    }

    #[test]
    fn extract_error_from_transcript_returns_trailing_api_error() {
        let lines = vec![
            serde_json::json!({
                "type": "assistant",
                "message": {"role": "assistant", "content": [{"type": "text", "text": "running"}]},
            }),
            serde_json::json!({
                "type": "assistant",
                "isApiErrorMessage": true,
                "message": {"role": "assistant", "content": [{"type": "text", "text": "API Error: overloaded_error"}]},
            }),
        ];
        assert_eq!(
            ClaudeDriver.extract_error_from_transcript(&lines).as_deref(),
            Some("API Error: overloaded_error"),
        );
    }

    #[test]
    fn extract_error_from_transcript_yields_none_when_worker_recovered() {
        let lines = vec![
            serde_json::json!({
                "type": "assistant",
                "isApiErrorMessage": true,
                "message": {"role": "assistant", "content": [{"type": "text", "text": "API Error: overloaded_error"}]},
            }),
            serde_json::json!({
                "type": "assistant",
                "message": {"role": "assistant", "content": [{"type": "text", "text": "retrying now"}]},
            }),
        ];
        assert_eq!(ClaudeDriver.extract_error_from_transcript(&lines), None);
    }

    #[test]
    fn extract_error_from_transcript_yields_none_for_clean_transcript() {
        let lines = vec![serde_json::json!({
            "type": "assistant",
            "message": {"role": "assistant", "content": [{"type": "text", "text": "done"}]},
        })];
        assert_eq!(ClaudeDriver.extract_error_from_transcript(&lines), None);
    }

    // ── ControlVerbs ─────────────────────────────────────────────────────────

    #[test]
    fn classify_error_maps_transient_errors() {
        use crate::WorkerErrorClass;
        assert_eq!(
            ClaudeDriver.classify_error("API Error: The socket connection was closed unexpectedly."),
            WorkerErrorClass::Transient,
        );
        assert_eq!(
            ClaudeDriver.classify_error("overloaded_error: Overloaded"),
            WorkerErrorClass::Transient,
        );
        assert_eq!(
            ClaudeDriver.classify_error("rate_limit_error: Too Many Requests"),
            WorkerErrorClass::Transient,
        );
        assert_eq!(
            ClaudeDriver.classify_error("Error code: 503 - service unavailable"),
            WorkerErrorClass::Transient,
        );
    }

    #[test]
    fn classify_error_maps_permanent_errors() {
        use crate::WorkerErrorClass;
        assert_eq!(
            ClaudeDriver.classify_error("authentication_error: invalid x-api-key"),
            WorkerErrorClass::Permanent,
        );
        assert_eq!(
            ClaudeDriver.classify_error("billing_error: credit balance too low"),
            WorkerErrorClass::Permanent,
        );
        assert_eq!(
            ClaudeDriver.classify_error("prompt is too long: 250000 tokens > 200000 maximum"),
            WorkerErrorClass::Permanent,
        );
    }

    #[test]
    fn classify_error_maps_unknown_errors_to_indeterminate() {
        use crate::WorkerErrorClass;
        assert_eq!(
            ClaudeDriver.classify_error("something we have never seen before"),
            WorkerErrorClass::Indeterminate,
        );
        assert_eq!(ClaudeDriver.classify_error(""), WorkerErrorClass::Indeterminate);
    }

    #[test]
    fn classify_error_permanent_wins_over_transient_on_overlap() {
        use crate::WorkerErrorClass;
        assert_eq!(
            ClaudeDriver.classify_error("authentication_error after request timed out"),
            WorkerErrorClass::Permanent,
        );
    }

    /// Template from Claude Code 2.1.333 (`Usage limit reached` / `resets
    /// <month> <day> at <time> (<zone>)`). Not a live capture.
    const CLAUDE_USAGE_LIMIT: &str = "Usage limit reached · resets Aug 25 at 7pm (America/Chicago)";

    #[test]
    fn usage_limit_reached_is_quota_exhausted_with_claude_reset() {
        use crate::{ProviderLimitKind, WorkerErrorClass};
        // 2026-08-01T00:00:00Z — same fixed "now" the Claude `/usage` parser uses
        // so year inference for "Aug 25 at 7pm (America/Chicago)" is deterministic.
        let now = 1_785_139_200;
        let signal = ClaudeDriver
            .extract_provider_limit(CLAUDE_USAGE_LIMIT, now)
            .expect("usage-limit template is a quota signal");
        assert_eq!(signal.kind, ProviderLimitKind::QuotaExhausted);
        assert_eq!(
            signal.reset_epoch_s,
            boss_engine_utils::reset_time::parse_claude_reset_epoch("Aug 25 at 7pm (America/Chicago)", now)
        );
        assert!(signal.reset_epoch_s.is_some());
        assert_eq!(
            ClaudeDriver.classify_error(CLAUDE_USAGE_LIMIT),
            WorkerErrorClass::QuotaExhausted
        );
    }

    #[test]
    fn agent_rules_preamble_names_claude_hooks() {
        let preamble = ClaudeDriver.agent_rules_preamble(true);
        assert!(
            preamble.contains("claude hooks"),
            "preamble must name 'claude hooks': {preamble}"
        );
        assert!(
            preamble.contains("managed worker session"),
            "preamble must describe the managed worker session: {preamble}"
        );
        assert!(
            preamble.contains("bin/checkleft run") && preamble.contains("bin/checkleft --all"),
            "preamble must direct ordinary validation to scoped checkleft: {preamble}"
        );
        assert!(
            preamble.contains("Do not wrap `bazel build`"),
            "preamble must forbid wrapping Bazel/checkleft in a shell timeout: {preamble}"
        );
    }

    #[test]
    fn agent_rules_preamble_unpinned_does_not_say_bin_checkleft() {
        let preamble = ClaudeDriver.agent_rules_preamble(false);
        assert!(
            !preamble.contains("bin/checkleft"),
            "a repo whose REPOBIN.toml does not declare checkleft has no bin/ dir, \
             so the preamble must not tell workers to run bin/checkleft: {preamble}"
        );
    }

    #[test]
    fn provision_workspace_writes_prompt_gitignore_and_pretrust() {
        // Redirect this thread's trust store without changing process HOME.
        let workspace = TempDir::new().unwrap();
        let fake_home = TempDir::new().unwrap();
        let _config = claude_config_override(&fake_home.path().join(".claude.json"));

        let _homes = crate::test_support::codex_homes_override(&fake_home.path().join("homes"));
        let runtime_state = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(ClaudeDriver.provision_workspace(workspace.path(), "hello prompt", "run-1"))
            .unwrap();
        assert!(
            runtime_state.is_some(),
            "Claude records its private input home for retention"
        );

        // Prompt file at the descriptor-derived path.
        let prompt_path = workspace.path().join(".claude").join("initial-prompt.txt");
        assert!(
            prompt_path.exists(),
            "prompt file must exist at {}",
            prompt_path.display()
        );
        assert_eq!(std::fs::read_to_string(&prompt_path).unwrap(), "hello prompt");

        // Gitignore must exist and catch all files.
        let gitignore_path = workspace.path().join(".claude").join(".gitignore");
        assert!(gitignore_path.exists(), ".gitignore must exist");
        assert_eq!(std::fs::read_to_string(&gitignore_path).unwrap(), "*\n");

        // Pre-trust must have seeded ~/.claude.json.
        let claude_json = fake_home.path().join(".claude.json");
        assert!(claude_json.exists(), "~/.claude.json must have been written");
        let val: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&claude_json).unwrap()).unwrap();
        let key = workspace.path().display().to_string();
        assert_eq!(val["projects"][&key]["hasTrustDialogAccepted"], true);
    }

    #[tokio::test]
    async fn teardown_workspace_is_a_no_op() {
        let workspace = TempDir::new().unwrap();
        std::fs::write(workspace.path().join("marker.txt"), "untouched").unwrap();

        ClaudeDriver
            .teardown_workspace(Some(workspace.path()), "run-1", None)
            .await
            .unwrap();

        // Bit-identical to before: nothing in the workspace changed.
        assert_eq!(
            std::fs::read_to_string(workspace.path().join("marker.txt")).unwrap(),
            "untouched",
        );
        assert_eq!(
            std::fs::read_dir(workspace.path()).unwrap().count(),
            1,
            "teardown must not create or remove any files in the workspace",
        );
    }

    #[tokio::test]
    async fn teardown_workspace_succeeds_with_no_workspace_path() {
        // Callers pass `None` when the workspace path was never recorded or
        // was already cleared by a racing teardown; the no-op impl must not
        // require a path to succeed.
        ClaudeDriver.teardown_workspace(None, "run-1", None).await.unwrap();
    }

    fn spawn_request(model: &str) -> SpawnRequest<'_> {
        SpawnRequest {
            model,
            effort: None,
            settings_path: None,
            non_opus_auto_mode: false,
            permission_mode_override: None,
            run_id: None,
        }
    }

    #[test]
    fn spawn_invocation_uses_descriptor_paths() {
        let plan = ClaudeDriver.spawn_invocation(spawn_request("sonnet"));
        let expected_cat = format!("python3 -I {}/initial-prompt.py", CLAUDE_DESCRIPTOR.config_dir);
        assert!(
            plan.command.contains(&expected_cat),
            "spawn invocation must read from descriptor paths; got: {}",
            plan.command,
        );
    }

    #[test]
    fn spawn_invocation_unsets_anthropic_api_key() {
        // Claude must authenticate via OAuth credentials, not a stray
        // ANTHROPIC_API_KEY inherited from the worker pane's shell profile.
        let plan = ClaudeDriver.spawn_invocation(spawn_request("sonnet"));
        assert_eq!(
            plan.env,
            vec![EnvDirective::Unset("ANTHROPIC_API_KEY".to_owned())],
            "spawn plan must unset ANTHROPIC_API_KEY; got: {:?}",
            plan.env,
        );
    }

    #[test]
    fn spawn_invocation_disallows_ask_user_question() {
        // `AskUserQuestion` opens a mid-turn interactive prompt with no Stop
        // boundary, so it is not gated by --permission-mode or the
        // settings-file deny rules (see the comment at the call site in
        // spawn_invocation). --disallowedTools is the only lever that
        // removes it from the worker's tool surface — verified present
        // regardless of which --permission-mode branch this spawn takes.
        // Equals form is required: the CLI flag is variadic and a
        // space-separated value would consume a following positional as
        // another tool name. The next token after the flag must still be
        // another option, not the prompt.
        const FLAG: &str = "--disallowedTools=AskUserQuestion";
        for model in ["sonnet", "opus"] {
            let cmd = ClaudeDriver.spawn_invocation(spawn_request(model)).command;
            let Some((_, rest)) = cmd.split_once(FLAG) else {
                panic!("worker spawn for model {model:?} must disallow AskUserQuestion; got: {cmd}");
            };
            let after = rest.trim_start();
            assert!(
                after.starts_with("--"),
                "disallowedTools must be followed by another option, not a positional; got: {cmd}",
            );
        }
    }

    #[test]
    fn spawn_invocation_always_passes_autocompact_with_no_flag() {
        let plan = ClaudeDriver.spawn_invocation(spawn_request("sonnet"));
        assert!(
            plan.command.contains("--autocompact 200k"),
            "Claude spawn must pass --autocompact 200k with no experiment flag; got: {}",
            plan.command
        );
        assert_eq!(
            ClaudeDriver
                .spawn_invocation_with_options(spawn_request("sonnet"), &LaunchOptions::default())
                .command,
            plan.command,
            "default launch options must match spawn_invocation, including auto-compact",
        );
        assert!(
            !plan.command.contains("worker_autocompact"),
            "spawn line must not mention the retired experiment key; got: {}",
            plan.command
        );
    }

    #[test]
    fn spawn_invocation_with_lean_environment_adds_lean_flags_and_preserves_settings() {
        let settings = PathBuf::from("/tmp/boss-worker-settings/worker-lean.json");
        let req = SpawnRequest {
            model: "sonnet",
            effort: Some("high"),
            settings_path: Some(settings.as_path()),
            non_opus_auto_mode: false,
            permission_mode_override: None,
            run_id: None,
        };
        let control = ClaudeDriver.spawn_invocation(req);
        assert!(!control.command.contains("--disable-slash-commands"));
        assert!(!control.command.contains("--strict-mcp-config"));
        assert!(!control.command.contains("--setting-sources"));

        let treated = ClaudeDriver.spawn_invocation_with_options(
            req,
            &LaunchOptions {
                lean_environment: true,
                ..LaunchOptions::default()
            },
        );
        assert!(
            treated.command.contains(
                "--disallowedTools=AskUserQuestion,Artifact,Workflow,ScheduleWakeup,SendFeedback,ReportFindings"
            ),
            "lean launch must disallow AskUserQuestion and unused built-in tools; got: {}",
            treated.command
        );
        assert!(treated.command.contains("--disable-slash-commands"));
        assert!(treated.command.contains("--strict-mcp-config"));
        assert!(treated.command.contains("--setting-sources project,local"));
        assert!(
            treated
                .command
                .contains("--settings '/tmp/boss-worker-settings/worker-lean.json'"),
            "lean launch must keep --settings for Boss hooks; got: {}",
            treated.command
        );
        assert!(!treated.command.contains("--bare"));
        assert!(!treated.command.contains("--safe-mode"));
        assert_eq!(treated.env, control.env);

        assert!(
            treated.command.contains("--autocompact 200k"),
            "lean Claude spawn still auto-compacts; got: {}",
            treated.command
        );
    }

    #[test]
    fn ranged_reads_lowers_the_read_output_cap_and_nothing_else() {
        let req = SpawnRequest {
            model: "sonnet",
            effort: Some("high"),
            settings_path: None,
            non_opus_auto_mode: false,
            permission_mode_override: None,
            run_id: None,
        };
        let control = ClaudeDriver.spawn_invocation(req);
        assert_eq!(control.env, vec![EnvDirective::Unset("ANTHROPIC_API_KEY".to_owned())]);

        let treated = ClaudeDriver.spawn_invocation_with_options(
            req,
            &LaunchOptions {
                ranged_reads: true,
                ..LaunchOptions::default()
            },
        );
        assert_eq!(treated.command, control.command, "the cap is an env var, not a flag");
        assert_eq!(
            treated.env,
            vec![
                EnvDirective::Unset("ANTHROPIC_API_KEY".to_owned()),
                EnvDirective::Set("CLAUDE_CODE_FILE_READ_MAX_OUTPUT_TOKENS".to_owned(), "10000".to_owned()),
            ],
        );
    }

    #[test]
    fn large_effort_addendum_has_no_human_confirmation_reading() {
        // Guards the three properties the addendum must hold: no phrasing
        // that reads as a request for human confirmation, the self-check
        // retained, and an explicit instruction for what to do when a
        // decision is genuinely open.
        let addendum = claude_prompt_addendum_for_level(EffortLevel::Large).expect("large effort carries an addendum");
        assert_eq!(
            claude_prompt_addendum_for_level(EffortLevel::Max),
            Some(addendum),
            "large and max must share the same addendum wording",
        );

        assert!(
            !addendum.contains("Confirm the approach"),
            "addendum must not use the ambiguous 'Confirm the approach' phrasing \
             that read as a request for human confirmation; got: {addendum}",
        );
        for banned in ["ask the human", "seek confirmation", "get approval"] {
            assert!(
                !addendum.to_ascii_lowercase().contains(banned),
                "addendum must not invite human confirmation via {banned:?}; got: {addendum}",
            );
        }
        // The self-check survives: the worker still checks its own plan
        // against the work item before writing code.
        assert!(
            addendum.contains("Check that plan against the task description yourself"),
            "addendum must keep the self-check; got: {addendum}",
        );
        // The correction is explicit, not merely an omission.
        assert!(
            addendum.contains("do not ask anyone to confirm scope"),
            "addendum must explicitly redirect the confirmation to the worker itself; got: {addendum}",
        );
        // Genuinely underspecified work still has an instruction: pick, say
        // why, and continue — this must not turn into silent guessing.
        assert!(
            addendum.contains("state which you picked and why") && addendum.contains("continue"),
            "addendum must tell the worker what to do when a decision is genuinely open; got: {addendum}",
        );
    }

    #[test]
    fn permission_mode_override_forces_mode_and_suppresses_skip_permissions() {
        // A non-auto model + non_opus_auto_mode=false would normally spawn with
        // `--dangerously-skip-permissions` (which bypasses the settings
        // allow/deny rules). The override must win and suppress that entirely,
        // so the capability-restricted answer agent always runs deny-by-default.
        let plan = ClaudeDriver.spawn_invocation(SpawnRequest {
            permission_mode_override: Some("dontAsk"),
            ..spawn_request("sonnet")
        });
        let cmd = plan.command;
        assert!(
            cmd.contains("--permission-mode dontAsk"),
            "expected forced dontAsk; got: {cmd}"
        );
        assert!(
            !cmd.contains("--dangerously-skip-permissions"),
            "override must suppress --dangerously-skip-permissions; got: {cmd}",
        );
        assert!(
            !cmd.contains("--permission-mode auto"),
            "override must suppress auto; got: {cmd}"
        );

        // Without an override, the default per-model behaviour is unchanged.
        let default_cmd = ClaudeDriver.spawn_invocation(spawn_request("sonnet")).command;
        assert!(
            default_cmd.contains("--dangerously-skip-permissions"),
            "got: {default_cmd}"
        );
    }

    // ── pre-trust (~/.claude.json folder-trust seeding) ────────────────────
    //
    // Moved here with `pre_trust_workspace_in` from `worker_setup_tests.rs`.

    #[test]
    fn pre_trust_creates_config_when_absent() {
        let dir = TempDir::new().unwrap();
        let config = dir.path().join(".claude.json");
        let workspace = PathBuf::from("/Users/x/.local/share/cube/workspaces/mono-agent-001");

        pre_trust_workspace_in(&config, &workspace).unwrap();

        let value: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        let key = workspace.display().to_string();
        assert_eq!(value["projects"][&key]["hasTrustDialogAccepted"], true);
        // The onboarding counter is seeded so onboarding doesn't re-prompt.
        assert_eq!(value["projects"][&key]["projectOnboardingSeenCount"], 0);
    }

    #[test]
    fn pre_trust_preserves_other_projects_and_top_level_keys() {
        let dir = TempDir::new().unwrap();
        let config = dir.path().join(".claude.json");
        // A realistic config: a top-level key plus another project with
        // its own state. Pre-trust must leave both untouched.
        let existing = serde_json::json!({
            "numStartups": 42,
            "projects": {
                "/some/other/project": {
                    "hasTrustDialogAccepted": true,
                    "lastCost": 1.23,
                },
            },
        });
        std::fs::write(&config, serde_json::to_string_pretty(&existing).unwrap()).unwrap();

        let workspace = PathBuf::from("/Users/x/.local/share/cube/workspaces/mono-agent-002");
        pre_trust_workspace_in(&config, &workspace).unwrap();

        let value: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        // Top-level key and the pre-existing project survive verbatim.
        assert_eq!(value["numStartups"], 42);
        assert_eq!(value["projects"]["/some/other/project"]["lastCost"], 1.23);
        assert_eq!(value["projects"]["/some/other/project"]["hasTrustDialogAccepted"], true);
        // The new workspace is now trusted.
        let key = workspace.display().to_string();
        assert_eq!(value["projects"][&key]["hasTrustDialogAccepted"], true);
    }

    #[test]
    fn pre_trust_is_a_noop_when_already_trusted() {
        let dir = TempDir::new().unwrap();
        let config = dir.path().join(".claude.json");
        let workspace = PathBuf::from("/Users/x/.local/share/cube/workspaces/mono-agent-003");
        let key = workspace.display().to_string();
        // Existing entry already trusted, with an extra field a live
        // claude session would have written.
        let existing = serde_json::json!({
            "projects": {
                &key: { "hasTrustDialogAccepted": true, "lastSessionId": "abc" },
            },
        });
        let serialized = serde_json::to_string_pretty(&existing).unwrap();
        std::fs::write(&config, &serialized).unwrap();

        pre_trust_workspace_in(&config, &workspace).unwrap();

        // The file is left byte-for-byte unchanged: no rewrite of the
        // shared config when the workspace is already trusted.
        assert_eq!(std::fs::read_to_string(&config).unwrap(), serialized);
    }

    #[test]
    fn pre_trust_leaves_corrupt_config_untouched() {
        let dir = TempDir::new().unwrap();
        let config = dir.path().join(".claude.json");
        let garbage = "{ this is not valid json";
        std::fs::write(&config, garbage).unwrap();

        let workspace = PathBuf::from("/Users/x/.local/share/cube/workspaces/mono-agent-004");
        let err = pre_trust_workspace_in(&config, &workspace).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        // The corrupt file must NOT be clobbered — we'd rather skip
        // pre-trust than destroy the user's config.
        assert_eq!(std::fs::read_to_string(&config).unwrap(), garbage);
    }

    #[test]
    fn pre_trust_treats_empty_config_as_fresh() {
        let dir = TempDir::new().unwrap();
        let config = dir.path().join(".claude.json");
        std::fs::write(&config, "   \n").unwrap();

        let workspace = PathBuf::from("/Users/x/.local/share/cube/workspaces/mono-agent-005");
        pre_trust_workspace_in(&config, &workspace).unwrap();

        let value: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        let key = workspace.display().to_string();
        assert_eq!(value["projects"][&key]["hasTrustDialogAccepted"], true);
    }

    /// Claude Code is a long-lived interactive TUI that reads stdin for the
    /// whole session, so mid-turn pane input lands in its composer and is
    /// submitted as the next prompt. This is what makes `probe --urgent`
    /// deliverable at a tool boundary; a regression here silently makes every
    /// urgent probe undeliverable again.
    #[test]
    fn claude_buffers_mid_turn_pane_input() {
        assert_eq!(ClaudeDriver.mid_turn_pane_input(), MidTurnPaneInput::Buffers);
        assert!(ClaudeDriver.mid_turn_pane_input().buffers());
    }

    #[test]
    fn claude_control_verbs_match_existing_pane_behaviour() {
        assert_eq!(ClaudeDriver.probe(), ProbeDelivery::PaneText);
        assert_eq!(ClaudeDriver.interrupt(), InterruptDelivery::PaneEsc);
        assert_eq!(ClaudeDriver.stop(), StopDelivery::ProcessOnly);
        assert_eq!(ClaudeDriver.reap(), ReapDelivery::ProcessGroup);
    }

    #[test]
    fn claude_hook_wiring_destination_is_worker_settings_file() {
        let wiring = expect_hook_callback(ClaudeDriver.progress_observation_wiring(&sample_config()));
        assert_eq!(wiring.destination, HookWiringDestination::WorkerSettingsFile);
    }

    /// Claude's process outlives every turn, so its exit is *always* a death
    /// and every process-liveness reaper must keep firing on it unchanged.
    /// Pinned here rather than left implicit in the trait default: the
    /// one-turn-per-process exemption exists for `codex exec`, and Claude must
    /// never drift into it.
    #[test]
    fn claude_worker_process_is_persistent() {
        use super::super::WorkerProcessLifetime;
        assert_eq!(
            ClaudeDriver.worker_process_lifetime(),
            WorkerProcessLifetime::Persistent
        );
    }
}
