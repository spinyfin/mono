//! Preserve the same pinned comparison used by the repair gate for human review.

use crate::source::{FilePatch, RangeDiff};
use boss_protocol::{MergeRepairComparison, MergeRepairFileComparison, MergeRequestEndReason, MergeRequestEnded};

pub(super) fn outside_scope(comparison: &RangeDiff) -> Option<crate::Decision> {
    let files = crate::out_of_scope_repair_files(comparison);
    if files.is_empty() {
        return None;
    }
    let note = explanation(
        MergeRequestEndReason::OutsideScope,
        files,
        comparison,
        "The automatic fix made changes outside the approved PR's scope beyond conflict reconciliation. Review these changes before requesting the merge again.".into(),
    );
    Some(escalation(note))
}

pub(super) fn missing_main(comparison: &RangeDiff, renames: bool, main_aware: bool) -> Option<crate::Decision> {
    let files = crate::authored_file_changes_with(comparison, renames);
    if !main_aware
        || comparison.before.merge_base == comparison.after.merge_base
        || comparison.current_main.is_some()
        || files.is_empty()
    {
        return None;
    }
    let note = explanation(
        MergeRequestEndReason::MissingMainSnapshot,
        files,
        comparison,
        String::new(),
    );
    Some(escalation(note))
}

fn escalation(note: MergeRequestEnded) -> crate::Decision {
    crate::Decision::NeedsOwnerJudgement(crate::OwnerJudgementEscalation {
        summary: note.summary(),
        reason: note.detail.clone(),
        detail: note.detail.clone(),
        review: None,
        ending: Some(Box::new(note)),
    })
}

pub(super) fn explanation(
    reason: MergeRequestEndReason,
    files: Vec<String>,
    comparison: &RangeDiff,
    detail: String,
) -> MergeRequestEnded {
    let detail = if reason == MergeRequestEndReason::MissingMainSnapshot {
        "The automatic fix was rebased, but main's comparison snapshot was unavailable. Review the changed PR contributions before requesting the merge again.".to_owned()
    } else {
        detail
    };
    let files = files
        .into_iter()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    // Keep the complete contribution on both sides, including removed files,
    // renames, binary identity, and verified generated files. Neither side
    // includes changes inherited from its merge base.
    let paths: std::collections::BTreeSet<_> = comparison
        .before
        .files
        .iter()
        .chain(&comparison.after.files)
        .chain(&comparison.verified_patches.before)
        .chain(&comparison.verified_patches.after)
        .map(|file| file.path.clone())
        .collect();
    let diffs = paths
        .into_iter()
        .filter_map(|path| {
            let before = comparison
                .before
                .files
                .iter()
                .chain(&comparison.verified_patches.before)
                .find(|file| file.path == path);
            let after = comparison
                .after
                .files
                .iter()
                .chain(&comparison.verified_patches.after)
                .find(|file| file.path == path);
            let approved_patch = render_patch(before, comparison.before.positioned_patches.get(&path));
            let repaired_patch = render_patch(after, comparison.after.positioned_patches.get(&path));
            if approved_patch == repaired_patch {
                return None;
            }
            Some(MergeRepairFileComparison {
                file: path,
                approved_patch,
                repaired_patch,
            })
        })
        .collect();
    MergeRequestEnded::builder()
        .reason(reason)
        .files(files)
        .approved_head(&comparison.before.head)
        .repaired_head(&comparison.after.head)
        .detail(detail)
        .comparison(MergeRepairComparison {
            approved_base: comparison.before.merge_base.clone(),
            repaired_base: comparison.after.merge_base.clone(),
            files: diffs,
        })
        .build()
}

fn render_patch(file: Option<&FilePatch>, positioned: Option<&String>) -> String {
    let Some(file) = file else {
        return "No PR contribution in this file.\n".into();
    };
    let mut rendered = format!("{}: {}\n", file.status, file.path);
    if let Some(previous) = &file.previous_path {
        rendered.push_str(&format!("Previous path: {previous}\n"));
    }
    if file.patch.is_empty() {
        rendered.push_str(&format!(
            "Content identity: {}\n",
            file.evidence.blob_sha.as_deref().unwrap_or("not recorded")
        ));
        if let Some(binary) = &file.evidence.binary {
            rendered.push_str(&format!("Binary file (bytes: {:?})\n", binary.size_bytes));
        }
    } else {
        rendered.push_str(positioned.unwrap_or(&file.patch));
    }
    rendered
}
