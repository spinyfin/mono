//! Proof that the root turn itself issued the command behind an observed RPC.
//! Peer ancestry cannot tell root filings from background ones, so the turn's
//! own tool calls have to say so.
use super::selectors::{self, Entity};
use super::*;
use boss_engine_coordinator_chat::RootExecution;
use boss_engine_coordinator_chat::history_import::extract_text_references;

/// Whether `tool` ran the command for `operation` and it, or its result,
/// names `target_id`.
pub(super) fn proves(
    db: &WorkDb,
    tool: &RootExecution,
    operation: &str,
    target_id: &str,
    entity: &Entity,
) -> Result<bool> {
    let Some(input) = tool.input.as_deref() else {
        return Ok(false);
    };
    let command = serde_json::from_str::<serde_json::Value>(input)
        .ok()
        .and_then(|value| value.get("command")?.as_str().map(str::to_owned))
        .unwrap_or_else(|| input.to_owned());
    if !issues(&command, operation) {
        return Ok(false);
    }
    for text in std::iter::once(command.as_str()).chain(tool.output.as_deref()) {
        if names(db, text, target_id, entity)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether some segment of `command` invokes the Boss CLI with the verb that
/// sends `operation`.
fn issues(command: &str, operation: &str) -> bool {
    command
        .replace("\\\n", " ")
        .split([';', '&', '|', '\n'])
        .any(|segment| {
            let mut words = segment.split(|c: char| c.is_whitespace() || c == '"' || c == '\'');
            words.any(|word| {
                let name = word.rsplit('/').next().unwrap_or(word);
                let name = name.trim_start_matches('$').trim_matches(['{', '}']);
                matches!(name, "boss" | "bossctl" | "BOSS_BIN")
            }) && words.any(|word| match operation {
                "start" => matches!(word, "start" | "launch"),
                _ => word == "create" || word.starts_with("create-"),
            })
        })
}

/// Whether `text` refers to exactly this work item. Short ids are allocated per
/// product, so a bare one counts only when it can mean nothing else.
fn names(db: &WorkDb, text: &str, target_id: &str, entity: &Entity) -> Result<bool> {
    if selectors::contains_token(text, target_id) || selectors::contains_token(text, &entity.link.target_id) {
        return Ok(true);
    }
    let same = |selector: String| {
        // An ambiguous selector identifies nothing.
        matches!(selectors::entity(db, &selector), Ok(Some(found)) if found.link.target_id == entity.link.target_id)
    };
    let refs = extract_text_references(text);
    if refs
        .qualified_short_ids
        .into_iter()
        .any(|(slug, prefix, id)| same(format!("{slug}/{prefix}{id}")))
    {
        return Ok(true);
    }
    // Human-readable create output states the product beside the bare id.
    let states_product = text.lines().any(|line| {
        line.trim()
            .strip_prefix("Product ID:")
            .is_some_and(|id| id.trim() == entity.product)
    });
    Ok(refs.bare_short_ids.into_iter().any(|(prefix, id)| {
        let short = format!("{prefix}{id}");
        (states_product && entity.short_id.as_ref() == Some(&short)) || same(short)
    }))
}
