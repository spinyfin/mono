use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{fs, path::Path};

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
