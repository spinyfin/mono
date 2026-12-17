use super::*;

/// Collect main's changes from the approved merge base, pinned to one metadata read.
/// Keep only PR paths before validating text patches, so unrelated binary files do
/// not prevent a comparison. Inventory truncation and relevant missing patches still fail closed.
pub(crate) async fn load_main_snapshot(
    fetcher: &dyn SourceFetcher,
    pr_url: &str,
    comparison: &mut RangeDiff,
    recover: bool,
) -> Result<(), SourceError> {
    let metadata = fetcher.metadata(pr_url).await?;
    let (repository, base, _) = comparison_endpoints(&metadata, &comparison.before.head, &comparison.after.head)?;
    // Compare only main that the engine actually incorporated. A later main tip
    // can contain changes that are absent from this PR and cannot justify it.
    let base = if recover {
        comparison.after.merge_base.as_str()
    } else {
        base
    };
    let value = fetcher.compare(repository, &comparison.before.merge_base, base).await?;
    if value.pointer("/merge_base_commit/sha").and_then(Value::as_str) != Some(&comparison.before.merge_base) {
        return Err(SourceError::incomplete(
            "main no longer descends from the approved merge base",
        ));
    }
    let paths: BTreeSet<&str> = comparison
        .before
        .files
        .iter()
        .chain(&comparison.after.files)
        .flat_map(|file| std::iter::once(file.path.as_str()).chain(file.previous_path.as_deref()))
        .collect();
    if recover
        && value
            .get("files")
            .and_then(Value::as_array)
            .is_some_and(|files| files.len() >= 300)
    {
        comparison.current_main =
            Some(load_uncapped_main(fetcher, repository, &value, &comparison.before.merge_base, base, &paths).await?);
        return Ok(());
    }
    let mut raw = parse_raw_diff(&value, base)?;
    raw.entries.retain(|entry| {
        paths.contains(entry.file.filename.as_str())
            || entry
                .file
                .previous_filename
                .as_deref()
                .is_some_and(|path| paths.contains(path))
    });
    let missing = collect_missing_text_patch_paths(&raw, &raw);
    if !missing.is_empty() {
        populate_missing_patches_from_diff(fetcher, repository, &mut raw, &missing).await?;
    }
    comparison.current_main = Some(finalize_raw_diff(raw)?);
    Ok(())
}

/// The JSON compare inventory is capped at 300 files even with pagination.
/// Its diff media type supplies the full range. Parse and validate that response
/// before selecting paths, including renames into or out of the approved scope.
/// Never interpret the capped JSON's absent paths as unchanged.
async fn load_uncapped_main(
    fetcher: &dyn SourceFetcher,
    repository: &str,
    inventory: &Value,
    base: &str,
    head: &str,
    paths: &BTreeSet<&str>,
) -> Result<PrDiff, SourceError> {
    let text = fetcher.compare_diff(repository, base, head).await?;
    let parsed = crate::diff_text::parse_unified_diff(&text)?;
    // Also reject a response cut off at a file boundary within the known JSON
    // prefix. The HTTP transport must succeed before any response gets here.
    for file in inventory["files"].as_array().expect("checked capped inventory") {
        let path = file["filename"]
            .as_str()
            .ok_or_else(|| SourceError::incomplete("main inventory has no filename"))?;
        if !parsed.contains_key(path) {
            return Err(SourceError::incomplete(format!(
                "main unified diff omits known file {path}"
            )));
        }
    }
    let mut files = Vec::new();
    let mut positioned_patches = BTreeMap::new();
    for (path, file) in parsed {
        if !paths.contains(path.as_str())
            && !file
                .identity
                .previous_path
                .as_deref()
                .is_some_and(|old| paths.contains(old))
        {
            continue;
        }
        if file.is_binary || file.mode_changed {
            return Err(SourceError::incomplete(format!(
                "main snapshot requires content or mode evidence for {path}"
            )));
        }
        let pure_rename = matches!(file.identity.status, "renamed" | "copied") && file.similarity == Some(100);
        let patch = match file.patch {
            Some(patch) => patch,
            None if pure_rename => String::new(),
            None => {
                return Err(SourceError::incomplete(format!(
                    "main snapshot has no complete patch for {path}"
                )));
            }
        };
        let normalized = if patch.is_empty() {
            String::new()
        } else {
            boss_engine_unified_patch::normalize(&patch, None).map_err(SourceError::incomplete)?
        };
        positioned_patches.insert(path.clone(), patch);
        files.push(FilePatch {
            path,
            previous_path: file.identity.previous_path,
            status: file.identity.status.into(),
            patch: normalized,
            evidence: FileEvidence {
                pure_rename_verified: pure_rename,
                ..FileEvidence::default()
            },
        });
    }
    if files.len() >= 300 {
        return Err(SourceError::incomplete(
            "main snapshot reaches the 300 relevant-file comparison limit",
        ));
    }
    Ok(PrDiff {
        merge_base: base.into(),
        head: head.into(),
        files,
        positioned_patches,
    })
}
