use anyhow::{Context, Result, ensure};
use boss_engine::work::WorkDb;
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
};

pub fn assert_model_request(state: &Path) -> Result<()> {
    let peer: Value = serde_json::from_slice(&fs::read(state)?)?;
    ensure!(peer["errors"] == serde_json::json!([]), "{peer}");
    ensure!(
        peer["paths"].as_array().context("requests")?.iter().any(|path| path
            .as_str()
            .is_some_and(|p| p.contains("global.amazon.ergo-1.0") && p.ends_with("/converse-stream"))),
        "intended model not requested: {peer}"
    );
    ensure!(
        peer["requests"]
            .as_array()
            .context("request bodies")?
            .iter()
            .any(|request| request["messages"]
                .as_array()
                .is_some_and(|messages| messages.iter().any(|message| message["role"] == "user"
                    && message["content"]
                        .as_array()
                        .is_some_and(|content| content.iter().any(|block| block["text"]
                            .as_str()
                            .is_some_and(|text| text.contains("Reply with contract complete"))))))),
        "dispatched brief did not reach the model: {peer}"
    );
    Ok(())
}

/// Match the actual prompt's reply, rather than text that could occur in the brief.
pub fn assert_successful_prompt(journal: &Path) -> Result<()> {
    let contents = fs::read_to_string(journal)?;
    let mut prompt_id = None;
    for line in contents.lines() {
        let record: Value = serde_json::from_str(line)?;
        ensure!(record["invalid"].is_null(), "invalid wire record: {record}");
        let frame: Value = serde_json::from_str(record["line"].as_str().context("wire frame")?)?;
        if record["dir"] == "to_agent" && frame["method"] == "session/prompt" {
            prompt_id = Some(frame["id"].clone());
        } else if record["dir"] == "from_agent" && prompt_id.as_ref() == Some(&frame["id"]) {
            ensure!(frame.get("error").is_none(), "prompt failed: {frame}");
            ensure!(
                frame["result"]["stopReason"] == "end_turn",
                "prompt did not finish successfully: {frame}"
            );
            return Ok(());
        }
    }
    anyhow::bail!("no successful reply to the initial prompt in {}", journal.display())
}

pub fn assert_openrouter_request(state: &Path, home: &Path) -> Result<()> {
    let peer: Value = serde_json::from_slice(&fs::read(state)?)?;
    // The peer records an error for a wrong path, key, model or provider invariant.
    ensure!(peer["errors"] == serde_json::json!([]), "{peer}");
    let policy: Value =
        serde_json::from_slice(&fs::read(home.join("openrouter-policy.json")).context("openrouter-policy.json")?)?;
    let expected = policy
        .get("provider")
        .context("driver-written provider policy")?
        .as_object()
        .context("provider object")?;
    let requests = peer["requests"].as_array().context("request bodies")?;
    ensure!(!requests.is_empty(), "no requests sent: {peer}");
    ensure!(
        requests.iter().all(|request| {
            let Some(provider) = request.get("provider").and_then(Value::as_object) else {
                return false;
            };
            provider.get("zdr") == expected.get("zdr")
                && provider.get("data_collection") == expected.get("data_collection")
                && provider.get("only") == expected.get("only")
                && provider.get("allow_fallbacks") == expected.get("allow_fallbacks")
                && provider.get("quantizations") == expected.get("quantizations")
                && provider.get("order").is_none_or(|order| {
                    let mut ranked = order.as_array().cloned().unwrap_or_default();
                    let mut only = provider
                        .get("only")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    ranked.sort_by_key(|tag| tag.to_string());
                    only.sort_by_key(|tag| tag.to_string());
                    ranked == only
                })
        }),
        "request did not match the driver-written policy {policy}: {peer}"
    );
    ensure!(
        requests.iter().any(|request| request["messages"]
            .as_array()
            .is_some_and(|messages| messages.iter().any(|message| message["role"] == "user"
                && message["content"].to_string().contains("Reply with contract complete")))),
        "dispatched brief did not reach the model: {peer}"
    );
    Ok(())
}

/// The recorded telemetry and token columns must agree with what the peer served:
/// one rate limit, then successes that each report the mock's default usage.
pub fn assert_recorded_openrouter_run(
    db: &WorkDb,
    execution_id: &str,
    state: &Path,
    expected_provider: &str,
    cost_nanos_per_request: i64,
) -> Result<()> {
    let peer: Value = serde_json::from_slice(&fs::read(state)?)?;
    let served = i64::try_from(peer["requests"].as_array().context("request bodies")?.len())?;
    let succeeded = served - 1;
    ensure!(succeeded >= 1, "no successful request: {peer}");

    let rows = db.provider_requests_for_execution(execution_id)?;
    let recorded: Vec<_> = rows
        .iter()
        .map(|(_, row)| {
            (
                row.serving_provider.as_str(),
                [row.requests, row.throttled, row.failed, row.uncosted],
                [
                    row.prompt_tokens,
                    row.cached_tokens,
                    row.cache_write_tokens,
                    row.completion_tokens,
                ],
                row.reported_cost_nanos,
            )
        })
        .collect();
    let expected = vec![
        ("", [1, 1, 1, 0], [0, 0, 0, 0], 0),
        (
            expected_provider,
            [succeeded, 0, 0, 0],
            [100 * succeeded, 60 * succeeded, 0, 20 * succeeded],
            cost_nanos_per_request * succeeded,
        ),
    ];
    ensure!(recorded == expected, "provider requests {recorded:?} != {expected:?}");
    ensure!(rows.iter().all(|(_, row)| row.gateway == "openrouter"), "{rows:?}");

    let runs = db.cost_records_for_window(0, i64::MAX)?;
    let run = runs
        .iter()
        .find(|run| run.execution_id == execution_id)
        .context("recorded run")?;
    // Stored input is gross (it includes the cache read) and output includes reasoning.
    let tokens = [
        run.input_tokens,
        run.cache_read_tokens,
        run.cache_creation_tokens,
        run.output_tokens,
    ];
    let expected = [100, 60, 0, 20].map(|per_request| Some(per_request * succeeded));
    ensure!(tokens == expected, "run tokens {tokens:?} != {expected:?}");
    Ok(())
}

/// Fail when the key appears in any file under `root` other than the allowed ones.
pub fn assert_secret_only_in(root: &Path, secret: &str, allowed: &[PathBuf]) -> Result<()> {
    let mut pending = vec![root.to_path_buf()];
    let mut searched = 0;
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let path = entry.path();
            if kind.is_dir() {
                pending.push(path);
            } else if kind.is_file() && !allowed.contains(&path) {
                let contents = fs::read(&path)?;
                ensure!(
                    !contents.windows(secret.len()).any(|window| window == secret.as_bytes()),
                    "the key leaked into {}",
                    path.display()
                );
                searched += 1;
            }
        }
    }
    ensure!(searched > 0, "nothing searched under {}", root.display());
    Ok(())
}
