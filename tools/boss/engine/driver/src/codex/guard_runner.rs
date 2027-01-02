use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::Context;
use boss_engine_codex_hook_trust::sha256_hex_prefixed;
use boss_ssh_transport::shell_quote;
use serde_json::json;

use super::decision::block_response;
use super::{MaterializedGuard, write_executable};

pub(super) const GUARD_CHAIN_FILENAME: &str = "boss_guard_chain.sh";
pub(super) const GUARD_CHAIN_MANIFEST_FILENAME: &str = "boss_guard_chain.json";
#[cfg(test)]
pub(super) const GUARD_CHAIN_SUCCESS_EXIT_CODE: i32 = 86;

/// Codex's default command-hook timeout when `timeout` is omitted from
/// `config.toml`.
const DEFAULT_CODEX_HOOK_TIMEOUT_SECS: u64 = 600;

/// Safety margin kept below Codex's hook timeout so the chain runner emits a
/// fail-closed block (or the first refusal) before Codex times out and fails open.
const CODEX_HOOK_DEADLINE_MARGIN_SECS: u64 = 60;

static GUARD_RUNNER_SOURCE: LazyLock<String> = LazyLock::new(|| {
    include_str!("guard_runner.py").replace(
        "# GUARD_DECISION_SHARED_FRAGMENT",
        include_str!("guard_decision_shared.py"),
    )
});

pub(super) fn guard_runner_source() -> &'static str {
    &GUARD_RUNNER_SOURCE
}

pub(super) struct ChainGuard {
    pub name: String,
    pub path: PathBuf,
    pub matcher: &'static str,
    pub extra_env: Vec<(&'static str, String)>,
}

pub(super) fn materialize_guard_chain(
    guards_dir: &Path,
    trace_path: &Path,
    guards: &[ChainGuard],
    timeout_sec: Option<u64>,
) -> anyhow::Result<MaterializedGuard> {
    let mut entries = Vec::new();
    for guard in guards {
        let bytes = fs::read(&guard.path).with_context(|| format!("reading guard {}", guard.path.display()))?;
        let env = guard
            .extra_env
            .iter()
            .map(|(key, value)| (key.to_string(), json!(value)))
            .collect::<serde_json::Map<_, _>>();
        entries.push(json!({
            "name": guard.name,
            "path": guard.path,
            "matcher": guard.matcher,
            "env": env,
            "sha256": sha256_hex_prefixed(&bytes),
        }));
    }
    let hook_timeout_secs = timeout_sec.unwrap_or(DEFAULT_CODEX_HOOK_TIMEOUT_SECS);
    let chain_timeout_seconds = hook_timeout_secs.saturating_sub(CODEX_HOOK_DEADLINE_MARGIN_SECS).max(1);
    let manifest = json!({
        "version": 1,
        "trace": trace_path,
        "chain_timeout_seconds": chain_timeout_seconds,
        "guards": entries,
    });
    let manifest_bytes = serde_json::to_vec(&manifest)?;
    let manifest_path = guards_dir.join(GUARD_CHAIN_MANIFEST_FILENAME);
    fs::write(&manifest_path, &manifest_bytes).with_context(|| format!("writing {}", manifest_path.display()))?;

    let failure_message = "Blocked (fail-closed): the Boss guard chain did not complete, so Boss cannot confirm \
         this tool call was guarded. A guard chain that cannot answer is treated as a refusal, \
         never as approval. Report this to the operator.";
    let failure = block_response(failure_message);
    let failure_record = json!({
        "guard": "boss_guard_chain",
        "decision": "guard_error",
        "reason": failure_message,
        "detail": "guard chain runner exited with an unexpected status",
    })
    .to_string();
    let trace_display = trace_path.display().to_string();
    let body = format!(
        "#!/bin/sh\n\
         success=$(( $$ % 51 + 200 ))\n\
         BOSS_GUARD_CHAIN_SUCCESS_EXIT_CODE=$success python3 -c {runner} {manifest} {manifest_sha} {trace}\n\
         status=$?\n\
         if [ \"$status\" -ne \"$success\" ]; then\n\
         \x20 printf '%s\\n' {failure_record} >> {trace} 2>/dev/null || true\n\
         \x20 printf '%s' {failure}\n\
         fi\n\
         exit 0\n",
        runner = shell_quote(guard_runner_source()),
        manifest = shell_quote(&manifest_path.display().to_string()),
        manifest_sha = shell_quote(&sha256_hex_prefixed(&manifest_bytes)),
        trace = shell_quote(&trace_display),
        failure_record = shell_quote(&failure_record),
        failure = shell_quote(&failure),
    );
    let wrapper = guards_dir.join(GUARD_CHAIN_FILENAME);
    write_executable(&wrapper, &body)?;
    Ok(MaterializedGuard {
        command_path: fs::canonicalize(&wrapper).unwrap_or(wrapper),
        matcher: Some(".*"),
        timeout_sec,
    })
}
