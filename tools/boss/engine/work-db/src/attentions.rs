//! Attention store — the engine core for the Attentions feature
//! (design: `tools/boss/docs/designs/attentions.md`).
//!
//! An *attention* is an agent-authored, human-actionable notification
//! (a `question` or a `followup`). Attentions never stand alone: each is a
//! member of an [`AttentionGroup`], the unit the human reads and acts on.
//! This module owns creation + reconciliation, the answer/dismiss state
//! transitions, and — via [`WorkDb::action_attention_group`] — producing the
//! single downstream artifact when the human actions a group: a revision (or
//! a fresh design task) for a question group, or a batch task-create for a
//! followup group.
//!
//! Reconciliation is an upsert on the `(grouping_key, generation)` unique
//! index: re-running a source that emits the same questions/followups joins
//! the open group of the current generation rather than spawning a second
//! one. Once a group is `actioned`/`dismissed` (terminal), a re-run bumps
//! `generation` and starts a fresh group — this is what keeps "one group ⇒
//! one revision" true across iteration.

pub(crate) mod lifecycle;
pub(super) mod reads;
pub(super) mod worker_questions;

use super::proposals::mark_followup_proposal_decided_in_tx;
use super::*;
use std::collections::HashSet;

/// Canonical column order for `attention_groups` SELECTs. Must stay in
/// lockstep with [`map_attention_group`].
const GROUP_COLS: &str = "id, product_id, short_id, kind, \
     association_project_id, association_task_id, source_kind, source_task_id, \
     source_run_id, source_doc_path, source_doc_repo_remote_url, source_doc_branch, \
     grouping_key, generation, state, produced_artifact_kind, produced_artifact_ref, \
     created_at, actioned_at, dismissed_at, dismissed_reason";

/// Canonical column order for `attentions` SELECTs. Must stay in lockstep
/// with [`map_attention`].
const ATTN_COLS: &str = "id, group_id, ordinal, source_anchor, answer_state, \
     created_at, answered_at, question_type, prompt_text, choice_options, answer, \
     proposed_name, proposed_description, proposed_effort, proposed_work_kind, \
     rationale, confidence_source, score, linked_work_item_id, source_proposal_id, \
     proposed_depends_on_origin";

/// A group in `actioned`/`dismissed` is terminal: members can no longer be
/// changed and new attentions for the same key form a fresh generation.
fn group_is_terminal(state: &str) -> bool {
    matches!(state, "actioned" | "dismissed")
}

/// Distinctive substrings of terminal-group refusal `work_error`s. Coupled
/// with `ChatViewModel.attentionTerminalRefusalMarkers` in the macOS app:
/// a replacement group shows friendly copy when the refusal contains one of
/// these, and keeps unrelated failures (storage, member not found) as the
/// raw message. Rewording a `bail!` below must keep the matching substring.
const TERMINAL_GROUP_REFUSAL_MARKER: &str = "(terminal)";
const DISMISSED_GROUP_CANNOT_BE_ACTIONED: &str = "a dismissed group cannot be actioned";

/// Stable content key used by [`WorkDb::reconcile_attentions`] for
/// member-level dedup. Two members with the same key are "the same
/// question / followup re-emitted" and the second is skipped, so a
/// re-detected PR or a re-read structured-output artifact never appends
/// duplicate members within a generation. The unit separator (`\u{1f}`)
/// keeps the joined fields unambiguous.
///
/// - **question** → `question_type` + `prompt_text` + `source_anchor`
///   (a worker may legitimately ask the same prompt about two different
///   doc sections, so the anchor is part of the identity).
/// - **followup** → `proposed_name` (the title is the human-meaningful
///   identity; re-phrased descriptions of the same proposal collapse).
fn content_key(
    kind: &str,
    question_type: Option<&str>,
    prompt_text: Option<&str>,
    source_anchor: Option<&str>,
    proposed_name: Option<&str>,
) -> String {
    match kind {
        "question" => format!(
            "q\u{1f}{}\u{1f}{}\u{1f}{}",
            question_type.unwrap_or_default(),
            prompt_text.unwrap_or_default(),
            source_anchor.unwrap_or_default(),
        ),
        "followup" => format!("f\u{1f}{}", proposed_name.unwrap_or_default()),
        other => format!("{other}\u{1f}{}", prompt_text.unwrap_or_default()),
    }
}

fn query_attention_group(conn: &Connection, id: &str) -> Result<Option<AttentionGroup>> {
    conn.query_row(
        &format!("SELECT {GROUP_COLS} FROM attention_groups WHERE id = ?1"),
        [id],
        map_attention_group,
    )
    .optional()
    .map_err(Into::into)
}

fn query_attention(conn: &Connection, id: &str) -> Result<Option<Attention>> {
    conn.query_row(
        &format!("SELECT {ATTN_COLS} FROM attentions WHERE id = ?1"),
        [id],
        map_attention,
    )
    .optional()
    .map_err(Into::into)
}

/// Resolve a group reference to its row. Accepts the canonical `atg_…` id
/// or an `A<n>` per-product short id. Because the lookup wire request
/// carries no product, an `A<n>` is resolved across all products and is an
/// error when it is ambiguous (the caller should use the `atg_…` id).
fn resolve_group(conn: &Connection, id: &str) -> Result<Option<AttentionGroup>> {
    if let Some(rest) = id.strip_prefix('A')
        && let Ok(short_id) = rest.parse::<i64>()
    {
        let mut stmt = conn.prepare(&format!(
            "SELECT {GROUP_COLS} FROM attention_groups WHERE short_id = ?1"
        ))?;
        let mut groups = collect_rows(stmt.query_map([short_id], map_attention_group)?)?;
        return match groups.len() {
            0 => Ok(None),
            1 => Ok(Some(groups.remove(0))),
            _ => bail!(
                "attention short id A{short_id} is ambiguous across products; \
                     use the atg_… id"
            ),
        };
    }
    query_attention_group(conn, id)
}

/// Derive the stable grouping key per the design's two concrete shapes:
/// `question|{project_id}|doc:{path}` and `followup|{task_id}`. Used only
/// when the caller passes neither an explicit `group_id` nor a `group_key`.
fn derive_grouping_key(input: &CreateAttentionInput) -> Result<String> {
    match input.kind.as_str() {
        "question" => {
            let project_id = input
                .association_project_id
                .as_deref()
                .filter(|s| !s.is_empty())
                .context(
                    "question attention needs association_project_id to derive a grouping key \
                     (or pass group_id / group_key)",
                )?;
            let doc_path = input.source_doc_path.as_deref().filter(|s| !s.is_empty()).context(
                "question attention needs source_doc_path to derive a grouping key \
                     (or pass group_id / group_key)",
            )?;
            Ok(format!("question|{project_id}|doc:{doc_path}"))
        }
        "followup" => {
            let task_id = input
                .source_task_id
                .as_deref()
                .filter(|s| !s.is_empty())
                .or_else(|| input.association_task_id.as_deref().filter(|s| !s.is_empty()))
                .context(
                    "followup attention needs source_task_id or association_task_id to derive \
                     a grouping key (or pass group_id / group_key)",
                )?;
            Ok(format!("followup|{task_id}"))
        }
        other => bail!("unknown attention kind {other:?}; expected \"question\" or \"followup\""),
    }
}

/// Per-kind sanity checks on the member content before it is inserted.
fn validate_member_input(input: &CreateAttentionInput) -> Result<()> {
    match input.kind.as_str() {
        "question" => {
            let question_type = input
                .question_type
                .as_deref()
                .filter(|s| !s.is_empty())
                .context("question attention needs question_type (yes_no|multiple_choice|prompt)")?;
            if !matches!(question_type, "yes_no" | "multiple_choice" | "prompt") {
                bail!(
                    "invalid question_type {question_type:?}; \
                     expected yes_no|multiple_choice|prompt"
                );
            }
            if input.prompt_text.as_deref().filter(|s| !s.is_empty()).is_none() {
                bail!("question attention needs a non-empty prompt_text");
            }
            if question_type == "multiple_choice" && input.choice_options.as_deref().filter(|s| !s.is_empty()).is_none()
            {
                bail!("multiple_choice question needs choice_options (a JSON array of strings)");
            }
        }
        "followup" => {
            if input.proposed_name.as_deref().filter(|s| !s.is_empty()).is_none() {
                bail!("followup attention needs a non-empty proposed_name");
            }
            if let Some(work_kind) = input.proposed_work_kind.as_deref().filter(|s| !s.is_empty())
                && !matches!(work_kind, "task" | "chore" | "project")
            {
                bail!("invalid proposed_work_kind {work_kind:?}; expected task|chore|project");
            }
        }
        other => bail!("unknown attention kind {other:?}; expected \"question\" or \"followup\""),
    }
    Ok(())
}

/// Resolve the group the new member belongs to: an explicit `group_id`
/// wins; otherwise reconcile on the grouping key, joining the latest-
/// generation open group or bumping `generation` past a terminal one.
fn resolve_or_create_group(conn: &Connection, input: &CreateAttentionInput) -> Result<AttentionGroup> {
    if let Some(group_id) = input.group_id.as_deref().filter(|s| !s.is_empty()) {
        return resolve_group(conn, group_id).require("attention group", group_id);
    }

    let grouping_key = match input.group_key.as_deref().filter(|s| !s.is_empty()) {
        Some(key) => key.to_owned(),
        None => derive_grouping_key(input)?,
    };

    let latest = conn
        .query_row(
            &format!(
                "SELECT {GROUP_COLS} FROM attention_groups \
                 WHERE grouping_key = ?1 ORDER BY generation DESC LIMIT 1"
            ),
            [&grouping_key],
            map_attention_group,
        )
        .optional()?;

    match latest {
        // An open / partially-answered group of the current generation is
        // the reconciliation target.
        Some(group) if !group_is_terminal(&group.state) => Ok(group),
        // The prior group is closed — start the next generation so members
        // never reopen a closed group.
        Some(group) => create_group(conn, input, &grouping_key, group.generation + 1),
        None => create_group(conn, input, &grouping_key, 0),
    }
}

/// Insert a fresh `attention_groups` row (product + short id derived from
/// the association) at the requested generation and return it.
fn create_group(
    conn: &Connection,
    input: &CreateAttentionInput,
    grouping_key: &str,
    generation: i64,
) -> Result<AttentionGroup> {
    let assoc_project = input.association_project_id.as_deref().filter(|s| !s.is_empty());
    let assoc_task = input.association_task_id.as_deref().filter(|s| !s.is_empty());

    // The schema's XOR CHECK requires exactly one association; enforce it
    // here with a clear message rather than surfacing a raw SQLite error.
    let product_id = match (assoc_project, assoc_task) {
        (Some(project_id), None) => product_id_for_work_item(conn, project_id)?,
        (None, Some(task_id)) => product_id_for_work_item(conn, task_id)?,
        (Some(_), Some(_)) => bail!(
            "attention association is exclusive: set association_project_id OR \
             association_task_id, not both"
        ),
        (None, None) => bail!("attention needs an association: set association_project_id or association_task_id"),
    };

    let id = next_id("atg");
    let now = now_string();
    let short_id = allocate_attention_group_short_id(conn, &product_id)?;
    let source_kind = input
        .source_kind
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("manual");

    conn.execute(
        "INSERT INTO attention_groups (
             id, product_id, short_id, kind, association_project_id, association_task_id,
             source_kind, source_task_id, source_run_id, source_doc_path,
             source_doc_repo_remote_url, source_doc_branch, grouping_key, generation, state,
             produced_artifact_kind, produced_artifact_ref, created_at, actioned_at, dismissed_at
         ) VALUES (
             ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
             'open', NULL, NULL, ?15, NULL, NULL
         )",
        params![
            id,
            product_id,
            short_id,
            input.kind,
            assoc_project,
            assoc_task,
            source_kind,
            input.source_task_id,
            input.source_run_id,
            input.source_doc_path,
            input.source_doc_repo_remote_url,
            input.source_doc_branch,
            grouping_key,
            generation,
            now,
        ],
    )?;

    query_attention_group(conn, &id)?.with_context(|| format!("missing attention group after insert: {id}"))
}

/// Next ordinal for a group: one past the current maximum (1-based).
fn next_member_ordinal(conn: &Connection, group_id: &str) -> Result<i64> {
    conn.query_row(
        "SELECT COALESCE(MAX(ordinal), 0) + 1 FROM attentions WHERE group_id = ?1",
        [group_id],
        |row| row.get(0),
    )
    .map_err(Into::into)
}

/// Insert one member row into `group_id` at `ordinal` and return it.
/// Shared by [`WorkDb::create_attention`] (single append) and
/// [`WorkDb::reconcile_attentions`] (idempotent batch upsert). Callers are
/// responsible for validating the member and for confirming the group is
/// non-terminal before calling.
fn insert_member(conn: &Connection, group_id: &str, ordinal: i64, input: &CreateAttentionInput) -> Result<Attention> {
    let id = next_id("atn");
    let now = now_string();
    let confidence_source = input
        .confidence_source
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("structured");

    conn.execute(
        "INSERT INTO attentions (
             id, group_id, ordinal, source_anchor, answer_state, created_at, answered_at,
             question_type, prompt_text, choice_options, answer,
             proposed_name, proposed_description, proposed_effort, proposed_work_kind,
             rationale, confidence_source, source_proposal_id, proposed_depends_on_origin
         ) VALUES (
             ?1, ?2, ?3, ?4, 'open', ?5, NULL,
             ?6, ?7, ?8, NULL,
             ?9, ?10, ?11, ?12,
             ?13, ?14, ?15, ?16
         )",
        params![
            id,
            group_id,
            ordinal,
            input.source_anchor,
            now,
            input.question_type,
            input.prompt_text,
            input.choice_options,
            input.proposed_name,
            input.proposed_description,
            input.proposed_effort,
            input.proposed_work_kind,
            input.rationale,
            confidence_source,
            input.source_proposal_id,
            input.proposed_depends_on_origin.map(i64::from),
        ],
    )?;

    query_attention(conn, &id)?.with_context(|| format!("missing attention after insert: {id}"))
}

/// Recompute and persist a non-terminal group's `state` from its members:
/// - `open` while every member is untouched (or there are no members yet),
/// - `dismissed` once [`lifecycle::members_auto_dismiss_group`] is true
///   (zero `open` and zero `answered` members, and not purely `skipped`),
/// - `partially_answered` once any member has been touched while either open
///   members remain or answered/skipped members await [`WorkDb::action_attention_group`].
///
/// Fully answered groups stage as `partially_answered` until automatic
/// submission consumes the answers and terminals the group as `actioned`. Terminal groups
/// (`actioned`/`dismissed`) are left untouched.
fn recompute_group_state(conn: &Connection, group_id: &str, dismiss_reason: Option<&str>, actor: &str) -> Result<()> {
    let state: String = conn.query_row("SELECT state FROM attention_groups WHERE id = ?1", [group_id], |row| {
        row.get(0)
    })?;
    if group_is_terminal(&state) {
        return Ok(());
    }
    let members = members_in_tx(conn, group_id)?;
    if members.is_empty() {
        conn.execute("UPDATE attention_groups SET state = 'open' WHERE id = ?1", [group_id])?;
        return Ok(());
    }
    let open_count = members.iter().filter(|m| m.answer_state == "open").count();

    if open_count == members.len() {
        conn.execute("UPDATE attention_groups SET state = 'open' WHERE id = ?1", [group_id])?;
        return Ok(());
    }

    if lifecycle::members_auto_dismiss_group(&members) {
        let now = now_string();
        let reason = dismiss_reason
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| lifecycle::resolved_members_reason(&members));
        lifecycle::dismiss_group_as_actor_in_tx(conn, group_id, reason, &now, actor)?;
        return Ok(());
    }

    conn.execute(
        "UPDATE attention_groups SET state = 'partially_answered' WHERE id = ?1",
        [group_id],
    )?;
    Ok(())
}

/// Create a new attention member within an already-open transaction,
/// reconciling (or creating) its owning group. Shared by
/// [`WorkDb::create_attention`] and callers that need the attention filed
/// atomically alongside other writes in their own transaction (e.g. the
/// automation pre-file dedup gate, which files a suppression attention item
/// in the same `Immediate` transaction as the create-path gate check it
/// lost to — see `WorkDb::create_automation_task`).
pub(crate) fn create_attention_in_tx(
    conn: &Connection,
    input: CreateAttentionInput,
) -> Result<(Attention, AttentionGroup)> {
    let group = resolve_or_create_group(conn, &input)?;
    if group.kind != input.kind {
        bail!(
            "attention kind {:?} does not match group {} kind {:?}",
            input.kind,
            group.id,
            group.kind
        );
    }
    if group_is_terminal(&group.state) {
        bail!(
            "attention group {} is {} {}; new attentions form a new generation, \
             they cannot join a closed group",
            group.id,
            group.state,
            TERMINAL_GROUP_REFUSAL_MARKER
        );
    }
    validate_member_input(&input)?;

    let ordinal = next_member_ordinal(conn, &group.id)?;
    let attention = insert_member(conn, &group.id, ordinal, &input)?;
    // A brand-new member is always `open`, so it cannot change the
    // group's `open`/`partially_answered` state; re-fetch only to return
    // a canonical group row.
    let group = query_attention_group(conn, &group.id)?
        .with_context(|| format!("missing attention group after insert: {}", group.id))?;
    Ok((attention, group))
}

pub(super) const ANSWER_ACTOR_MIGRATION_ID: &str = "20261202_1300_attention_answer_actor";

pub(super) fn migrate_answer_actor(conn: &Connection) -> Result<()> {
    if !crate::schema_init::table_has_column(conn, "attentions", "answer_actor")? {
        conn.execute_batch("ALTER TABLE attentions ADD COLUMN answer_actor TEXT NOT NULL DEFAULT 'human'")?;
    }
    Ok(())
}

pub(super) const PROPOSED_DEPENDS_ON_ORIGIN_MIGRATION_ID: &str = "20261214_0415_attention_proposed_depends_on_origin";

pub(super) fn migrate_proposed_depends_on_origin(conn: &Connection) -> Result<()> {
    if !crate::schema_init::table_has_column(conn, "attentions", "proposed_depends_on_origin")? {
        conn.execute_batch("ALTER TABLE attentions ADD COLUMN proposed_depends_on_origin INTEGER")?;
    }
    Ok(())
}

struct SubmissionPrSnapshot(Option<(String, std::result::Result<crate::PrOpenState, String>)>);

impl PrStateChecker for SubmissionPrSnapshot {
    fn check(&self, url: &str) -> Result<crate::PrOpenState> {
        match &self.0 {
            Some((observed_url, result)) if observed_url == url => result.clone().map_err(anyhow::Error::msg),
            _ => bail!("question source PR changed before submission; retry"),
        }
    }
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Submit durable question answers left by a restart or a transient failure.
    /// Each action rechecks terminal state inside its transaction, so concurrent
    /// submission cannot produce duplicate work. Failures retain the answers.
    pub fn submit_resolved_question_groups(
        &self,
        checker: &dyn PrStateChecker,
    ) -> Result<Vec<Result<ActionedAttentionGroup>>> {
        Ok(self
            .resolved_question_group_ids()?
            .into_iter()
            .map(|id| {
                let actor = self.attention_submission_actor(&id)?;
                self.action_attention_group_as_actor_with_provenance(
                    &id,
                    false,
                    &Default::default(),
                    checker,
                    &actor,
                    Some("recovery:attention_answers"),
                )
            })
            .collect())
    }

    /// Read candidates without acquiring a database write lock.
    pub fn resolved_question_group_ids(&self) -> Result<Vec<String>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT g.id FROM attention_groups g
             WHERE g.kind = 'question' AND g.state IN ('open', 'partially_answered')
             AND EXISTS (SELECT 1 FROM attentions a WHERE a.group_id = g.id AND a.answer_state = 'answered')
             AND NOT EXISTS (SELECT 1 FROM attentions a WHERE a.group_id = g.id AND a.answer_state = 'open')",
        )?;
        collect_rows(stmt.query_map([], |row| row.get(0))?)
    }

    /// Recovery may exercise owner authority only when every answer came from the owner.
    pub fn attention_submission_actor(&self, id: &str) -> Result<String> {
        let conn = self.connect()?;
        let non_owner: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM attentions WHERE group_id = ?1
             AND answer_state = 'answered' AND answer_actor != 'human')",
            [id],
            |row| row.get(0),
        )?;
        Ok(if non_owner {
            boss_protocol::LAST_STATUS_ACTOR_ENGINE
        } else {
            LAST_STATUS_ACTOR_HUMAN
        }
        .into())
    }

    /// Create a new attention member, reconciling (or creating) its owning
    /// group. Returns the member plus its group so the caller can push an
    /// [`boss_protocol::FrontendEvent::AttentionCreated`].
    ///
    /// Each call appends exactly one member — a bare create is a one-shot,
    /// not content-idempotent. The `(grouping_key, generation)` unique index
    /// makes the *group* idempotent; the structured manifest/sentinel
    /// reconcilers (task 3) layer content-dedup on top of this.
    pub fn create_attention(&self, input: CreateAttentionInput) -> Result<(Attention, AttentionGroup)> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let result = create_attention_in_tx(&tx, input)?;
        tx.commit()?;
        Ok(result)
    }

    /// Reconcile a batch of structured attentions — a design-doc question
    /// manifest or a follow-ups structured-output artifact — into a single group.
    ///
    /// This is the content-idempotent counterpart to [`Self::create_attention`]
    /// that the creation-pipeline detectors (design `<slug>.attentions.json`,
    /// the follow-ups structured-output artifact) call. Group reconciliation is identical: the
    /// batch joins the latest open / partially-answered group for its grouping
    /// key, or — if that group is already `actioned`/`dismissed` (terminal) —
    /// starts a fresh generation. On top of the group's
    /// `(grouping_key, generation)` idempotency, member-level dedup keys on
    /// [`content_key`] so re-running the same source (a re-detected PR, a
    /// re-read artifact) does **not** append duplicate members.
    ///
    /// All `inputs` must share the same grouping identity
    /// (kind + association + source); the group is resolved from the first
    /// input. Returns the group plus the members **newly inserted on this call**
    /// (an empty `Vec` when every member already existed), or `Ok(None)` for an
    /// empty batch so callers can skip event publishing without a special case.
    pub fn reconcile_attentions(
        &self,
        inputs: Vec<CreateAttentionInput>,
    ) -> Result<Option<(AttentionGroup, Vec<Attention>)>> {
        let Some(first) = inputs.first() else {
            return Ok(None);
        };

        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        let group = resolve_or_create_group(&tx, first)?;
        // `resolve_or_create_group` always returns a non-terminal group (it
        // bumps past a closed one), so members can be appended safely.
        debug_assert!(!group_is_terminal(&group.state));

        // Seed the dedup set + ordinal counter from the group's existing
        // members so re-runs are no-ops and ordinals stay monotonic.
        let existing = {
            let mut stmt = tx.prepare(&format!("SELECT {ATTN_COLS} FROM attentions WHERE group_id = ?1"))?;
            collect_rows(stmt.query_map([group.id.as_str()], map_attention)?)?
        };
        let mut seen: HashSet<String> = existing
            .iter()
            .map(|a| {
                content_key(
                    &group.kind,
                    a.question_type.as_deref(),
                    a.prompt_text.as_deref(),
                    a.source_anchor.as_deref(),
                    a.proposed_name.as_deref(),
                )
            })
            .collect();
        let mut ordinal = existing.iter().map(|a| a.ordinal).max().unwrap_or(0);

        let mut created = Vec::new();
        for input in &inputs {
            if input.kind != group.kind {
                bail!(
                    "attention kind {:?} does not match group {} kind {:?}",
                    input.kind,
                    group.id,
                    group.kind
                );
            }
            validate_member_input(input)?;
            let key = content_key(
                &group.kind,
                input.question_type.as_deref(),
                input.prompt_text.as_deref(),
                input.source_anchor.as_deref(),
                input.proposed_name.as_deref(),
            );
            // Skips both members already in the group and intra-batch dupes.
            if !seen.insert(key) {
                continue;
            }
            ordinal += 1;
            created.push(insert_member(&tx, &group.id, ordinal, input)?);
        }

        recompute_group_state(&tx, &group.id, None, boss_protocol::LAST_STATUS_ACTOR_ENGINE)?;
        let group = query_attention_group(&tx, &group.id)?
            .with_context(|| format!("missing attention group after reconcile: {}", group.id))?;
        tx.commit()?;
        Ok(Some((group, created)))
    }

    /// List groups for `product_id`, newest first. Optional filters narrow
    /// by association (project/task), `kind`, and `state`. With no `state`
    /// filter the default is the actionable set: `open` + `partially_answered`.
    pub fn list_attention_groups(
        &self,
        product_id: &str,
        project_id: Option<&str>,
        task_id: Option<&str>,
        kind: Option<&str>,
        state: Option<&str>,
    ) -> Result<Vec<AttentionGroup>> {
        let conn = self.connect()?;
        reads::list_groups(&conn, product_id, project_id, task_id, kind, state)
    }

    /// Fetch one group by `atg_…` id or `A<n>` short id.
    pub fn get_attention_group(&self, id: &str) -> Result<AttentionGroup> {
        let conn = self.connect()?;
        resolve_group(&conn, id).require("attention group", id)
    }

    /// List the members of a group in display order. Validates the group id
    /// (rejecting a typo with an error rather than an empty list).
    pub fn list_attentions_for_group(&self, group_id: &str) -> Result<Vec<Attention>> {
        let conn = self.connect()?;
        let group = resolve_group(&conn, group_id).require("attention group", group_id)?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {ATTN_COLS} FROM attentions \
             WHERE group_id = ?1 ORDER BY ordinal ASC, id ASC"
        ))?;
        let rows = stmt.query_map([group.id.as_str()], map_attention)?;
        collect_rows(rows)
    }

    /// Record the human's resolution of one member (`atn_…`) and return the
    /// owning group with its recomputed `state`.
    ///
    /// Precedence mirrors the wire: `dismiss` ⇒ `skip` ⇒ answer. A `dismiss`
    /// or `skip` clears any captured answer; answering a *question* requires
    /// a value, while answering a *followup* (an "accept") does not.
    pub fn answer_attention(
        &self,
        id: &str,
        answer: Option<String>,
        skip: bool,
        dismiss: bool,
    ) -> Result<AttentionGroup> {
        self.answer_attention_as_actor(id, answer, skip, dismiss, LAST_STATUS_ACTOR_HUMAN)
    }

    /// Persist the caller's authority with the answer for restart recovery.
    pub fn answer_attention_as_actor(
        &self,
        id: &str,
        answer: Option<String>,
        skip: bool,
        dismiss: bool,
        actor: &str,
    ) -> Result<AttentionGroup> {
        let new_state = if dismiss {
            "dismissed"
        } else if skip {
            "skipped"
        } else {
            "answered"
        };
        // Only an `answered` transition carries an answer value.
        let answer = if new_state == "answered" {
            answer.filter(|s| !s.is_empty())
        } else {
            None
        };
        self.set_member_answer_state(id, new_state, answer, actor, None)
    }

    /// Mark one attention member (`atn_…`) as `withdrawn` and recompute its
    /// group's state (closing the group once every member is withdrawn or
    /// dismissed).
    pub fn withdraw_attention(&self, id: &str, reason: Option<String>) -> Result<AttentionGroup> {
        self.set_member_answer_state(
            id,
            "withdrawn",
            None,
            boss_protocol::LAST_STATUS_ACTOR_ENGINE,
            reason.as_deref(),
        )
    }

    /// Dismiss without producing anything. `atg_…` / `A<n>` dismisses the
    /// whole group (terminal) and persists `reason` in `dismissed_reason`;
    /// `atn_…` dismisses a single member (and closes the group with `reason`
    /// if that was the last open member).
    pub fn dismiss_attention(&self, id: &str, reason: Option<String>) -> Result<AttentionGroup> {
        self.dismiss_attention_as_actor(id, reason, LAST_STATUS_ACTOR_HUMAN)
    }

    /// Like [`Self::dismiss_attention`] but attributes the dismissal to
    /// `actor`, auditing it as a `boothby_actions` row when that actor is
    /// Boothby — this is the path Boothby's attention-tidying takes, and
    /// the pre-image is what lets a human put a wrongly-dismissed group
    /// (or member) back.
    ///
    /// Both the group path and the `atn_…` member path (via
    /// [`Self::set_member_answer_state`], journalled under
    /// [`boss_protocol::BOOTHBY_TARGET_ATTENTION_ITEM`]) are audited.
    pub fn dismiss_attention_as_actor(&self, id: &str, reason: Option<String>, actor: &str) -> Result<AttentionGroup> {
        let normalized_reason = reason.as_deref().map(str::trim).filter(|s| !s.is_empty());
        if id.starts_with("atn_") {
            return self.set_member_answer_state(id, "dismissed", None, actor, normalized_reason);
        }

        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let group = resolve_group(&tx, id).require("attention group", id)?;
        let before = group.clone();
        match group.state.as_str() {
            // Idempotent: dismissing an already-dismissed group is a no-op.
            "dismissed" => {
                tx.commit()?;
                return Ok(group);
            }
            "actioned" => bail!(
                "attention group {} is already actioned; an actioned group cannot be dismissed",
                group.id
            ),
            _ => {}
        }
        // A group dismissed outright (never actioned) never runs
        // `action_followup_group`'s write-back loop, so any member staged
        // from a `worker_proposals` row (e.g. the common "reject every
        // followup" outcome) would otherwise sit `proposed` forever. Stamp
        // them `rejected` here instead.
        let members = members_in_tx(&tx, &group.id)?;
        mark_followup_group_proposals_rejected_in_tx(
            &tx,
            &members,
            boss_protocol::ProposalDecider::Human,
            &format!("human dismissed attention group {} without actioning", group.id),
        )?;
        let now = now_string();
        tx.execute(
            "UPDATE attention_groups
                SET state = 'dismissed',
                    dismissed_at = ?2,
                    dismissed_reason = COALESCE(?3, dismissed_reason)
              WHERE id = ?1",
            params![group.id, now, normalized_reason],
        )?;
        let group = query_attention_group(&tx, &group.id)?
            .with_context(|| format!("missing attention group after dismiss: {}", group.id))?;
        // Audit inside `tx`. Inert unless `actor` is Boothby. Note the
        // idempotent already-dismissed arm above returns before reaching
        // here, so a re-dismiss appends no second action row.
        boothby::capture_attention_group_update(&tx, self, actor, &before, &group, &now)?;
        tx.commit()?;
        Ok(group)
    }

    /// Shared member-state transition for `answer_attention` /
    /// `dismiss_attention` / `withdraw_attention`. Refuses to mutate a member
    /// whose group is terminal, then recomputes and returns the group. Audits
    /// the member mutation in-transaction when `actor` is Boothby (inert
    /// otherwise) — see [`boothby::capture_attention_member_update`].
    fn set_member_answer_state(
        &self,
        member_id: &str,
        new_state: &str,
        answer: Option<String>,
        actor: &str,
        reason: Option<&str>,
    ) -> Result<AttentionGroup> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let before = query_attention(&tx, member_id).require("attention", member_id)?;
        let group = query_attention_group(&tx, &before.group_id)?
            .with_context(|| format!("attention {member_id} references a missing group"))?;
        if group_is_terminal(&group.state) {
            bail!(
                "attention group {} is {} {}; its members can no longer be changed",
                group.id,
                group.state,
                TERMINAL_GROUP_REFUSAL_MARKER
            );
        }
        if new_state == "answered" && group.kind == "question" && answer.is_none() {
            bail!("answering a question attention requires an answer value");
        }
        // A yes/no question that names its two options is answered by the
        // option's name or by the canonical tag; store only the canonical tag
        // so downstream consumers (prerequisite creation, file-count bypass)
        // see `yes` / `no`, and a typo fails instead of silently applying
        // neither path.
        let answer = match (new_state, answer) {
            ("answered", Some(value)) if before.question_type.as_deref() == Some("yes_no") => {
                let labels = before
                    .choice_options
                    .as_deref()
                    .and_then(|raw| serde_json::from_str::<boss_protocol::AnswerOptionLabels>(raw).ok());
                match labels {
                    Some(labels) if value == labels.yes => Some("yes".to_owned()),
                    Some(labels) if value == labels.no => Some("no".to_owned()),
                    Some(labels) if value != "yes" && value != "no" => bail!(
                        "answer {value:?} is not one of this question's options: {:?}, {:?} (or yes / no)",
                        labels.yes,
                        labels.no
                    ),
                    _ => Some(value),
                }
            }
            (_, answer) => answer,
        };
        let answered_at = if new_state == "answered" {
            Some(now_string())
        } else {
            None
        };
        let now = answered_at.clone().unwrap_or_else(now_string);
        tx.execute(
            "UPDATE attentions
                SET answer_state = ?2, answer = ?3, answered_at = ?4, answer_actor = ?5
              WHERE id = ?1",
            params![member_id, new_state, answer, answered_at, actor],
        )?;
        let after = query_attention(&tx, member_id)
            .require("attention", member_id)
            .with_context(|| format!("missing attention after update: {member_id}"))?;
        // Audit inside `tx`. Inert unless `actor` is Boothby.
        boothby::capture_attention_member_update(&tx, self, actor, &before, &after, &now)?;
        recompute_group_state(&tx, &group.id, reason, actor)?;
        let group = query_attention_group(&tx, &group.id)?
            .with_context(|| format!("missing attention group after update: {}", group.id))?;
        tx.commit()?;
        Ok(group)
    }
}

// ===========================================================================
// ActionAttentionGroup — the single terminal producer (design §"Engine
// behaviour and take action per kind"). One entry point so the Notifications
// window and the inline doc surface produce identical effects.
// ===========================================================================

/// Outcome of [`WorkDb::action_attention_group`]: the now-`actioned` group
/// plus the ids of the work items the action produced. The RPC handler emits
/// [`boss_protocol::FrontendEvent::AttentionGroupActioned`] with the group and
/// publishes a work-tree invalidation for the produced ids so the kanban
/// reflects the new revision / tasks without a manual reload.
#[derive(Debug, Clone)]
pub struct ActionedAttentionGroup {
    pub group: AttentionGroup,
    pub produced_work_item_ids: Vec<String>,
}

/// Load a group's members in display order within an open transaction.
fn members_in_tx(conn: &Connection, group_id: &str) -> Result<Vec<Attention>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {ATTN_COLS} FROM attentions WHERE group_id = ?1 ORDER BY ordinal ASC, id ASC"
    ))?;
    collect_rows(stmt.query_map([group_id], map_attention)?)
}

/// Stamp every member's staged proposal (if any) `rejected` when a whole
/// group is dismissed outright — the path a followup group takes when every
/// member is skipped/dismissed and it never reaches
/// [`action_followup_group`]'s own write-back loop. Members with no
/// `source_proposal_id` are untouched (nothing to mark); calling this on a
/// non-followup group is inert for the same reason.
fn mark_followup_group_proposals_rejected_in_tx(
    conn: &Connection,
    members: &[Attention],
    decided_by: boss_protocol::ProposalDecider,
    decision_reason: &str,
) -> Result<()> {
    for m in members {
        mark_followup_proposal_decided_in_tx(conn, m.source_proposal_id.as_deref(), None, decision_reason, decided_by)?;
    }
    Ok(())
}

/// Map a `proposed_effort` hint (`"trivial"`…`"max"`) to an [`EffortLevel`].
/// Unrecognised / empty values yield `None`, letting the dispatcher fall
/// through to the product / engine default.
fn parse_effort(raw: Option<&str>) -> Option<EffortLevel> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some("trivial") => Some(EffortLevel::Trivial),
        Some("small") => Some(EffortLevel::Small),
        Some("medium") => Some(EffortLevel::Medium),
        Some("large") => Some(EffortLevel::Large),
        Some("max") => Some(EffortLevel::Max),
        _ => None,
    }
}

/// A concise card title for the revision / design task produced from a
/// question group — derived from the source doc's basename when known.
fn question_artifact_name(group: &AttentionGroup) -> String {
    if group.grouping_key.starts_with("worker_question|") {
        return "Apply answered worker questions".to_owned();
    }
    match group.source_doc_path.as_deref().filter(|s| !s.is_empty()) {
        Some(path) => {
            let base = path.rsplit('/').next().unwrap_or(path);
            format!("Apply answered questions to {base}")
        }
        None => "Apply answered design questions".to_owned(),
    }
}

/// Render the `answered` question/answer pairs into a markdown brief handed
/// to the revision / design worker. Skipped and dismissed members contribute
/// nothing (the design: "produces one downstream artifact from the answered
/// set").
fn build_qa_brief(group: &AttentionGroup, answered: &[&Attention], file_count_bypass_no: bool) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    match group.source_doc_path.as_deref().filter(|s| !s.is_empty()) {
        Some(path) => {
            let _ = writeln!(
                out,
                "The operator answered open questions about the design doc `{path}`. \
                 Incorporate every answer below into the doc."
            );
        }
        None if group.grouping_key.starts_with("worker_question|") => {
            let disclaimer = if file_count_bypass_no {
                ""
            } else {
                " A No answer does not authorize the proposed action."
            };
            let _ = writeln!(
                out,
                "The operator answered a worker's questions. Apply the recorded decisions to the work below.{disclaimer}"
            );
        }
        None => {
            let _ = writeln!(
                out,
                "The operator answered open questions about this design. \
                 Incorporate every answer below into the doc."
            );
        }
    }
    out.push_str("\n## Answered questions\n");
    for m in answered {
        let prompt = m.prompt_text.as_deref().unwrap_or("(question)");
        let _ = write!(out, "\n### {prompt}\n");
        if let Some(anchor) = m.source_anchor.as_deref().filter(|s| !s.is_empty()) {
            let _ = writeln!(out, "_Section: {anchor}_");
        }
        let _ = writeln!(out, "\n**Answer:** {}", m.answer.as_deref().unwrap_or(""));
    }
    out
}

/// Insert a fresh `kind = 'design'` task seeded with the answered-questions
/// brief. Used when a question group's source doc has already merged, so a
/// revision (which needs an open PR) is impossible: a new design task opens a
/// new PR instead. Mirrors [`insert_design_task_for_project_in_tx`] but
/// carries a real description, a normal ordinal (the project's original
/// design task occupies ordinal 0), and `created_via = attention`.
fn insert_seeded_design_task_in_tx(
    conn: &Connection,
    product_id: &str,
    project_id: &str,
    name: &str,
    description: &str,
    actor: &str,
    provenance: Option<&str>,
) -> Result<Task> {
    let id = next_id("task");
    let now = now_string();
    let ordinal = next_task_ordinal(conn, project_id)?;
    let short_id = allocate_short_id(conn, product_id)?;
    crate::task_insert::insert_task_row(
        conn,
        &crate::task_insert::TaskInsert::builder()
            .id(&id)
            .product_id(product_id)
            .project_id(project_id)
            .kind("design")
            .name(name)
            .description(description)
            .ordinal(ordinal)
            .created_at(&now)
            .created_via(CREATED_VIA_ATTENTION)
            .short_id(short_id)
            .build(),
        crate::task_status_audit::WriteAttribution { actor, provenance },
        "insert_seeded_design_task_in_tx",
    )?;
    query_task(conn, &id)?.with_context(|| format!("missing seeded design task after insert: {id}"))
}

/// Produce the downstream artifact for a **question** group. Returns
/// `(produced_artifact_kind, produced_artifact_ref_json, produced_ids, successor)`.
///
/// Prefer a revision against the source doc's still-open PR. The revision
/// gate (parent PR open and unmerged) is the exact condition the design forks
/// on, so we attempt the revision and fall back to a fresh design task
/// (or a product-level chore when there is no project)
/// *precisely* when the gate refuses (no PR / merged / closed). Any other
/// failure (e.g. a `gh` probe error) is a real error and propagates.
fn action_question_group(
    pending: &mut PendingEvents,
    conn: &Connection,
    group: &AttentionGroup,
    members: &[Attention],
    pr_checker: &dyn PrStateChecker,
    actor: &str,
    provenance: Option<&str>,
) -> Result<(String, String, Vec<String>, worker_questions::QuestionSuccessor)> {
    let answered: Vec<&Attention> = members.iter().filter(|m| m.answer_state == "answered").collect();
    if answered.is_empty() {
        bail!(
            "attention group {} has no answered questions to act on; \
             dismiss it instead of actioning",
            group.id
        );
    }
    let file_count_bypass_no = worker_questions::file_count_bypass_no_spec(conn, group, members)?.is_some();
    let option_addendum = if group.grouping_key.starts_with("worker_question|") {
        answered
            .first()
            .and_then(|m| m.answer.as_deref())
            .map(|choice| worker_questions::choice_addendum(conn, group, choice))
            .transpose()?
            .flatten()
    } else {
        None
    };
    let mut brief = build_qa_brief(group, &answered, file_count_bypass_no);
    if let Some(addendum) = &option_addendum {
        brief.push_str(&format!("\n**Option addendum:** {addendum}\n"));
    }
    let source = group
        .source_task_id
        .as_deref()
        .map(|id| query_task(conn, id))
        .transpose()?
        .flatten();
    if group.grouping_key.starts_with("worker_question|")
        && let Some(task) = &source
    {
        brief.push_str(&format!("\n## Original work: {}\n\n{}\n", task.name, task.description));
    }
    let recovery_source = source.as_ref().filter(|task| {
        group.grouping_key.starts_with("worker_question|")
            && task.kind == TaskKind::Revision
            && task.status == TaskStatus::Blocked
    });
    let name = question_artifact_name(group);

    let mut successor = worker_questions::QuestionSuccessor::NoPr;
    if let Some(parent_task_id) = group.source_task_id.as_deref().filter(|s| !s.is_empty()) {
        let input = CreateRevisionInput::builder()
            .parent_task_id(parent_task_id)
            .description(brief.clone())
            .autostart(recovery_source.is_none())
            .name(name.clone())
            .created_via(CREATED_VIA_ATTENTION)
            // Deliberately left on the inherit side (unlike the
            // PR-review/CI/conflict producers, which pin `standard`): this
            // fires from an operator-answered question group. The source
            // may be design or implementation work, so the chain root's
            // reasoning mode should be inherited.
            .build();
        match assert_parent_revisable_and_insert_as_actor_with_provenance(
            pending, conn, input, pr_checker, actor, provenance,
        ) {
            Ok(revision) => {
                if let Some(source) = recovery_source {
                    worker_questions::order_recovery_in_tx(pending, conn, source, &revision, actor, provenance)?;
                }
                let reference = serde_json::json!({
                    "task_id": revision.id,
                    "short_id": revision.short_id,
                })
                .to_string();
                return Ok((
                    "revision".to_owned(),
                    reference,
                    vec![revision.id],
                    worker_questions::QuestionSuccessor::Revision,
                ));
            }
            Err(err) => {
                // Fall back to a fresh design task only when the gate refused
                // (the source doc has no open PR to revise). The gate's checks
                // run before it inserts anything, so the transaction is still
                // clean here.
                successor = match err.downcast_ref::<RevisionGateError>() {
                    Some(RevisionGateError::NoPr { .. }) => worker_questions::QuestionSuccessor::NoPr,
                    Some(RevisionGateError::Merged { .. } | RevisionGateError::ClosedUnmerged { .. }) => {
                        worker_questions::QuestionSuccessor::FinishedPr
                    }
                    None => return Err(err),
                };
                brief = build_qa_brief(group, &answered, false);
                if let Some(addendum) = &option_addendum {
                    brief.push_str(&format!("\n**Option addendum:** {addendum}\n"));
                }
                if let Some(task) = &source {
                    brief.push_str(&format!("\n## Original work: {}\n\n{}\n", task.name, task.description));
                }
            }
        }
    }

    // No revisable PR: seed new work with the Q&A, retaining the project
    // association when present and supporting standalone work otherwise.
    let (task, artifact_kind) = if let Some(project_id) = source
        .as_ref()
        .map(|task| task.project_id.as_deref())
        .unwrap_or(group.association_project_id.as_deref())
    {
        (
            insert_seeded_design_task_in_tx(conn, &group.product_id, project_id, &name, &brief, actor, provenance)?,
            "design_task",
        )
    } else {
        (
            insert_chore_in_tx_as_actor_with_provenance(
                conn,
                CreateChoreInput::builder()
                    .product_id(&group.product_id)
                    .name(&name)
                    .description(&brief)
                    .maybe_repo_remote_url(source.as_ref().and_then(|task| task.repo_remote_url.clone()))
                    .created_via(CREATED_VIA_ATTENTION)
                    .force_duplicate(true)
                    .build(),
                actor,
                provenance,
            )?,
            "chore",
        )
    };
    let reference = serde_json::json!({
        "task_id": task.id,
        "short_id": task.short_id,
    })
    .to_string();
    Ok((artifact_kind.to_owned(), reference, vec![task.id], successor))
}

/// Describe what a [`FollowupMemberOverride`] changed relative to a
/// member's stored `proposed_*` values, for `decision_reason`. `None` when
/// the override is empty (every field `None`) — the caller substitutes its
/// own "accepted as proposed" text in that case. `origin` is the followup
/// group's originating task, i.e. the product/project a member re-parents
/// *from*: an override that merely echoes it back (a UI pre-filling the
/// override form with current values, say) is not a re-parent and must not
/// be reported as one.
fn describe_followup_override(
    member: &Attention,
    effective_name: &str,
    override_: &FollowupMemberOverride,
    origin: &Task,
    actor_label: &str,
) -> Option<String> {
    let mut changes = Vec::new();
    if let Some(name) = override_.name.as_deref().filter(|s| !s.is_empty())
        && name != member.proposed_name.as_deref().unwrap_or_default()
    {
        changes.push(format!("name -> {effective_name:?}"));
    }
    if override_.description.is_some() && override_.description.as_deref() != member.proposed_description.as_deref() {
        changes.push("description edited".to_owned());
    }
    if let Some(effort) = override_.effort.as_deref()
        && Some(effort) != member.proposed_effort.as_deref()
    {
        changes.push(format!("effort -> {effort}"));
    }
    if let Some(work_kind) = override_.work_kind.as_deref()
        && Some(work_kind) != member.proposed_work_kind.as_deref()
    {
        changes.push(format!("work_kind -> {work_kind}"));
    }
    if let Some(product_id) = override_.product_id.as_deref()
        && product_id != origin.product_id
    {
        changes.push(format!("re-parented to product {product_id}"));
    }
    if let Some(project_id) = override_.project_id.as_deref()
        && Some(project_id) != origin.project_id.as_deref()
    {
        changes.push(format!("re-parented to project {project_id}"));
    }
    if let Some(depends_on_origin) = override_.depends_on_origin
        && Some(depends_on_origin) != member.proposed_depends_on_origin
    {
        changes.push(format!("depends_on_origin -> {depends_on_origin}"));
    }
    if changes.is_empty() {
        None
    } else {
        Some(format!("{actor_label} edited before creation: {}", changes.join(", ")))
    }
}

/// Unfinished source work item an actioned follow-up must wait for before
/// dispatching; `pr_url` is set when the item has an open (or unknown-state)
/// PR.
pub(crate) struct UnfinishedSource {
    pub(crate) prerequisite_task_id: String,
    pub(crate) product_id: String,
    pub(crate) task_name: String,
    /// `None` when the source item has no PR yet but is not finished either.
    pub(crate) pr_url: Option<String>,
    pub(crate) can_block_same_product: bool,
}

/// Caller mode for [`create_followup_task_for_member_in_tx`]. Both the human
/// batch-accept gesture (`action_followup_group`) and background-coordinator
/// follow-up triage call the exact same creation helper, differing only in
/// duplicate enforcement, autostart policy, `created_via` provenance, and
/// `worker_proposals` decision attribution.
pub(crate) enum FollowupAcceptMode<'a> {
    Human,
    BackgroundCoordinator { reason: Option<&'a str> },
    BackgroundCoordinatorForwardCard,
}

/// Load a group's members in display order within an open transaction.
pub(crate) fn load_group_members_in_tx(conn: &Connection, group_id: &str) -> Result<Vec<Attention>> {
    members_in_tx(conn, group_id)
}

/// Load an attention group by id within an open transaction.
pub(crate) fn load_attention_group_in_tx(conn: &Connection, group_id: &str) -> Result<Option<AttentionGroup>> {
    query_attention_group(conn, group_id)
}

/// Resolve whether `origin` is unfinished and should gate same-product
/// follow-ups. Exposed crate-wide so background-coordinator triage shares the
/// exact gating logic used by human batch-accept.
pub(crate) fn resolve_unfinished_source_in_tx(
    conn: &Connection,
    origin: &Task,
    pr_checker: &dyn PrStateChecker,
) -> Result<Option<UnfinishedSource>> {
    resolve_unfinished_source(conn, origin, pr_checker)
}

fn origin_provenance_in_tx(conn: &Connection, origin: &Task) -> Result<(Option<i64>, Option<i64>)> {
    let pr_owner = if origin.kind == TaskKind::Revision {
        let root_id = chain_root(conn, &origin.id)?;
        match query_task(conn, &root_id)? {
            Some(root) => root,
            None => origin.clone(),
        }
    } else {
        origin.clone()
    };
    let origin_short_id = pr_owner.short_id.or(origin.short_id);
    let origin_pr_number = pr_owner
        .pr_url
        .as_deref()
        .and_then(boss_github::pr_url::pr_number_from_url)
        .map(|n| n as i64);
    Ok((origin_short_id, origin_pr_number))
}

/// Check whether an active (non-deleted, non-archived) work item in `product_id`
/// already duplicates `member` — either via an existing `linked_work_item_id`
/// or an exact case-insensitive trimmed title match. Used by automated
/// background-coordinator triage alongside `insert_*`'s recent-duplicate guard.
fn find_duplicate_followup_target_in_tx(
    conn: &Connection,
    product_id: &str,
    effective_name: &str,
    linked_work_item_id: Option<&str>,
) -> Result<Option<(String, Option<i64>)>> {
    if let Some(linked_id) = linked_work_item_id.map(str::trim).filter(|s| !s.is_empty()) {
        let resolved = resolve_friendly_work_item_id(conn, linked_id)?.unwrap_or_else(|| linked_id.to_owned());
        if let Some(existing) = query_task(conn, &resolved)?
            && existing.deleted_at.is_none()
            && existing.status != TaskStatus::Archived
        {
            return Ok(Some((existing.id, existing.short_id)));
        }
    }
    let row: Option<(String, Option<i64>)> = conn
        .query_row(
            "SELECT id, short_id
             FROM (SELECT id, short_id, product_id, name, deleted_at, status, created_at FROM tasks
                   UNION ALL SELECT id, short_id, product_id, name, NULL AS deleted_at, status, created_at FROM projects)
             WHERE product_id = ?1
               AND LOWER(TRIM(name)) = LOWER(TRIM(?2))
               AND deleted_at IS NULL
               AND status != 'archived'
             ORDER BY CAST(created_at AS INTEGER) DESC, id DESC
             LIMIT 1",
            params![product_id, effective_name],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(row)
}

/// Basis and `reason_code` recorded in `task_status_audit`
/// (`property = "reconciliation"`) when follow-up acceptance skips a `blocks`
/// dependency edge onto its originating item because adding that edge would
/// form a cycle in the blocking chain with an existing CI-fix or blocker
/// relationship.
pub const FOLLOWUP_ORIGIN_CYCLE_SKIPPED_BASIS: &str = "followup_origin_cycle_skipped";

/// Origin, dependency, and write attribution shared by follow-up creation modes.
pub(crate) struct FollowupCreationContext<'a> {
    pub origin: &'a Task,
    pub unfinished_source: Option<&'a UnfinishedSource>,
    pub actor: &'a str,
    pub provenance: Option<&'a str>,
    pub selective_origin_gating: bool,
}

pub(crate) struct CreatedFollowupTask {
    pub task: Task,
    pub decision_reason: String,
    pub skipped_origin_dependency_reason: Option<String>,
}

fn non_terminal_revisions_of_in_tx(conn: &Connection, root_id: &str) -> Result<Vec<(String, String, bool)>> {
    let mut stmt = conn.prepare(
        "WITH RECURSIVE chain(id) AS (
             SELECT id FROM tasks WHERE kind = 'revision' AND parent_task_id = ?1 AND deleted_at IS NULL
             UNION
             SELECT t.id FROM tasks t JOIN chain c ON t.parent_task_id = c.id
             WHERE t.kind = 'revision' AND t.deleted_at IS NULL
         )
         SELECT id, created_via, status NOT IN ('done', 'archived')
           FROM tasks WHERE id IN (SELECT id FROM chain)",
    )?;
    let rows = stmt
        .query_map([root_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Detect whether adding a `blocks` dependency edge from a follow-up being
/// accepted (`effective_name`, `target_project_id`, `linked_work_item_id`) onto
/// `source_prerequisite_id` would form a cycle in the blocking chain with an
/// existing CI-fix or blocker relationship.
fn detect_origin_dependency_cycle_in_tx(
    conn: &Connection,
    origin: &Task,
    source_prerequisite_id: &str,
    product_id: &str,
    effective_name: &str,
    target_project_id: Option<&str>,
    linked_work_item_id: Option<&str>,
) -> Result<Option<String>> {
    use std::collections::VecDeque;

    let linked_target_id = match linked_work_item_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => Some(resolve_friendly_work_item_id(conn, raw)?.unwrap_or_else(|| raw.to_owned())),
        None => None,
    };

    let mut origin_chain_ids = HashSet::from([source_prerequisite_id.to_owned(), origin.id.clone()]);
    let mut cursor = origin.parent_task_id.clone();
    for _ in 0..crate::MAX_CHAIN_DEPTH {
        let Some(parent_id) = cursor else { break };
        if !origin_chain_ids.insert(parent_id.clone()) {
            break;
        }
        cursor = query_task(conn, &parent_id)?.and_then(|t| t.parent_task_id);
    }

    let mut queue = VecDeque::from([(
        source_prerequisite_id.to_owned(),
        format!("originating item {source_prerequisite_id}"),
    )]);
    if origin.id != source_prerequisite_id {
        queue.push_back((origin.id.clone(), format!("proposing item {}", origin.id)));
    }
    let mut expanded_roots = HashSet::from([source_prerequisite_id.to_owned()]);
    for (rev_id, rev_via, active) in non_terminal_revisions_of_in_tx(conn, source_prerequisite_id)? {
        origin_chain_ids.insert(rev_id.clone());
        if active {
            queue.push_back((
                rev_id.clone(),
                format!("revision {rev_id} ({rev_via}) on {source_prerequisite_id}"),
            ));
        }
    }

    if let Some(ref linked_id) = linked_target_id
        && origin_chain_ids.contains(linked_id)
    {
        return Ok(Some(format!(
            "follow-up links to {linked_id}, which belongs to originating chain {source_prerequisite_id}"
        )));
    }

    let mut visited = HashSet::new();
    while let Some((cur_id, via)) = queue.pop_front() {
        if !visited.insert(cur_id.clone()) {
            continue;
        }
        if let Some(target_proj) = target_project_id
            && cur_id == target_proj
            && Some(target_proj) != origin.project_id.as_deref()
        {
            return Ok(Some(format!(
                "target project {target_proj} is already in the blocking chain of {source_prerequisite_id} ({via})"
            )));
        }
        if let Some(ref linked_id) = linked_target_id
            && cur_id == *linked_id
        {
            return Ok(Some(format!(
                "linked work item {linked_id} is already in the blocking chain of {source_prerequisite_id} ({via})"
            )));
        }
        let cur_task = if cur_id.starts_with("task_") {
            query_task(conn, &cur_id)?
        } else {
            None
        };
        if !origin_chain_ids.contains(&cur_id)
            && let Some(ref task) = cur_task
            && task.deleted_at.is_none()
            && !matches!(task.status, TaskStatus::Done | TaskStatus::Archived)
            && task.product_id == product_id
            && task.name.trim().eq_ignore_ascii_case(effective_name.trim())
        {
            return Ok(Some(format!(
                "existing blocker {} ({:?}) in the blocking chain of {source_prerequisite_id} ({via}) already tracks this fix",
                task.id, task.name
            )));
        }

        if cur_id.starts_with("task_") {
            let mut q_stmt = conn.prepare(
                "SELECT question_json FROM operator_questions
                  WHERE work_item_id = ?1 AND status IN ('open', 'pending_gatekeeper')
                 UNION ALL
                 SELECT COALESCE(l.question_json, q.question_json)
                   FROM operator_question_links l
                   JOIN operator_questions q ON q.id = l.canonical_question_id
                  WHERE l.work_item_id = ?1 AND l.status = 'open' AND q.status IN ('open', 'pending_gatekeeper')",
            )?;
            let jsons: Vec<String> = q_stmt
                .query_map([&cur_id], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            for raw_json in jsons {
                let Ok(question) = serde_json::from_str::<boss_protocol::OperatorQuestion>(&raw_json) else {
                    continue;
                };
                match &question.answer_type {
                    boss_protocol::OperatorAnswerType::CreatePrerequisiteTask { name: prereq_name, .. } => {
                        if prereq_name.trim().eq_ignore_ascii_case(effective_name.trim()) {
                            return Ok(Some(format!(
                                "{cur_id} ({via}) is blocked waiting to create prerequisite {prereq_name:?}"
                            )));
                        }
                        if let Some(ref task) = cur_task
                            && let Some(owner) = crate::prerequisite_link::explicit_owner_if_resolvable(
                                conn,
                                task,
                                &question.answer_type,
                            )?
                        {
                            if Some(owner.id.as_str()) == linked_target_id.as_deref()
                                || (owner.deleted_at.is_none()
                                    && !matches!(owner.status, TaskStatus::Done | TaskStatus::Archived)
                                    && owner.name.trim().eq_ignore_ascii_case(effective_name.trim()))
                            {
                                return Ok(Some(format!(
                                    "{cur_id} ({via}) is blocked waiting on prerequisite {} ({:?})",
                                    owner.id, owner.name
                                )));
                            }
                            if !visited.contains(&owner.id) {
                                queue.push_back((owner.id, format!("pending prerequisite of {cur_id}")));
                            }
                        }
                    }
                    boss_protocol::OperatorAnswerType::LinkPrerequisiteTask { work_item_id, .. } => {
                        if Some(work_item_id.as_str()) == linked_target_id.as_deref() {
                            return Ok(Some(format!(
                                "{cur_id} ({via}) is blocked waiting to link prerequisite {work_item_id}"
                            )));
                        }
                        if let Some(target_task) = query_task(conn, work_item_id)?
                            && target_task.deleted_at.is_none()
                            && !matches!(target_task.status, TaskStatus::Done | TaskStatus::Archived)
                            && target_task.name.trim().eq_ignore_ascii_case(effective_name.trim())
                        {
                            return Ok(Some(format!(
                                "{cur_id} ({via}) is blocked waiting to link prerequisite {} ({:?})",
                                target_task.id, target_task.name
                            )));
                        }
                        if !visited.contains(work_item_id) {
                            queue.push_back((work_item_id.clone(), format!("pending link-prerequisite of {cur_id}")));
                        }
                    }
                    _ => {}
                }
            }
        }

        for edge in
            crate::work_dependencies::prerequisites_of(conn, &cur_id, Some(crate::work_dependencies::RELATION_BLOCKS))?
        {
            let prereq_active = if edge.prerequisite_id.starts_with("task_") {
                query_task(conn, &edge.prerequisite_id)?.is_some_and(|t| {
                    t.deleted_at.is_none() && !matches!(t.status, TaskStatus::Done | TaskStatus::Archived)
                })
            } else if edge.prerequisite_id.starts_with("proj_") {
                query_project(conn, &edge.prerequisite_id)?
                    .is_some_and(|p| !matches!(p.status, ProjectStatus::Done | ProjectStatus::Archived))
            } else {
                false
            };
            if prereq_active && !visited.contains(&edge.prerequisite_id) {
                queue.push_back((edge.prerequisite_id, format!("blocks prerequisite of {cur_id}")));
            }
        }

        if let Some(ref task) = cur_task {
            if task.kind == TaskKind::Revision
                && let Some(ref parent_id) = task.parent_task_id
                && !visited.contains(parent_id)
            {
                queue.push_back((parent_id.clone(), format!("revision parent of {cur_id}")));
            }
            let root_id = chain_root(conn, &cur_id)?;
            if expanded_roots.insert(root_id.clone()) {
                for (rev_id, rev_via, active) in non_terminal_revisions_of_in_tx(conn, &root_id)? {
                    if active && !visited.contains(&rev_id) {
                        queue.push_back((rev_id.clone(), format!("revision {rev_id} ({rev_via}) on {root_id}")));
                    }
                }
            }
        }
    }

    Ok(None)
}

/// Shared single-member task/chore creation path for follow-up proposals.
/// Called by both [`action_followup_group`] (human batch-accept) and
/// [`WorkDb::triage_followup_proposal`] (background coordinator accept and
/// forward-as-card).
pub(crate) fn create_followup_task_for_member_in_tx(
    conn: &Connection,
    context: FollowupCreationContext<'_>,
    m: &Attention,
    override_: &FollowupMemberOverride,
    mode: FollowupAcceptMode<'_>,
) -> Result<CreatedFollowupTask> {
    let FollowupCreationContext {
        origin,
        unfinished_source,
        actor,
        provenance,
        selective_origin_gating,
    } = context;
    let name = override_
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| m.proposed_name.as_deref().map(str::trim).filter(|s| !s.is_empty()))
        .with_context(|| format!("accepted followup {} has no proposed_name and no override name", m.id))?
        .to_owned();
    let mut description = override_.description.clone().or_else(|| m.proposed_description.clone());
    let effort = parse_effort(override_.effort.as_deref().or(m.proposed_effort.as_deref()));
    let work_kind = override_.work_kind.as_deref().or(m.proposed_work_kind.as_deref());

    // Re-parenting: an explicit override product wins outright; an
    // explicit override project must belong to the effective product.
    // Without an override, both default to the originating task's own.
    let product_id = override_
        .product_id
        .clone()
        .unwrap_or_else(|| origin.product_id.clone());
    let project_id = match override_.project_id.clone() {
        Some(project_id) => {
            let project = query_project(conn, &project_id)?
                .with_context(|| format!("re-parent target project {project_id} does not exist"))?;
            if project.product_id != product_id {
                bail!(
                    "re-parent target project {project_id} belongs to product {}, not {product_id}",
                    project.product_id
                );
            }
            Some(project_id)
        }
        // Re-parenting to a different product with no explicit project
        // files a product-level chore there, mirroring the no-override
        // "task has no project" case below — unless the caller explicitly
        // asked for a `task`, in which case silently downgrading to a
        // chore would contradict their gesture; refuse instead.
        None if override_.product_id.is_some() => {
            if work_kind == Some("task") {
                bail!("re-parenting to product {product_id} as a task requires an explicit project_id");
            }
            None
        }
        None => origin.project_id.clone(),
    };

    let (origin_task_short_id, origin_pr_number) = if matches!(mode, FollowupAcceptMode::Human) {
        (None, None)
    } else {
        let (short_id, pr_number) = origin_provenance_in_tx(conn, origin)?;
        (short_id.filter(|_| product_id == origin.product_id), pr_number)
    };

    if matches!(mode, FollowupAcceptMode::BackgroundCoordinator { .. })
        && let Some((existing_id, existing_short_id)) =
            find_duplicate_followup_target_in_tx(conn, &product_id, &name, m.linked_work_item_id.as_deref())?
    {
        let label = existing_short_id
            .map(|n| format!("T{n} ({existing_id})"))
            .unwrap_or(existing_id);
        bail!("duplicate follow-up proposal: work item {label} already exists with title {name:?}");
    }

    let wants_origin_dependency = if selective_origin_gating {
        override_
            .depends_on_origin
            .or(m.proposed_depends_on_origin)
            .unwrap_or(false)
    } else {
        true
    };

    let mut depends_on = Vec::new();
    let mut skipped_origin_dependency_reason = None;
    let mut autostart = matches!(mode, FollowupAcceptMode::Human);
    if wants_origin_dependency && let Some(source) = unfinished_source {
        if product_id == source.product_id {
            if source.can_block_same_product {
                if !selective_origin_gating {
                    // Kill switch off restores the legacy unconditional
                    // insertion path: no cycle traversal, no edge suppression,
                    // no audit row.
                    depends_on.push(source.prerequisite_task_id.clone());
                } else if let Some(cycle_reason) = detect_origin_dependency_cycle_in_tx(
                    conn,
                    origin,
                    &source.prerequisite_task_id,
                    &product_id,
                    &name,
                    project_id.as_deref(),
                    m.linked_work_item_id.as_deref(),
                )? {
                    let note = format!(
                        "Skipped blocks dependency edge onto originating item {}: {cycle_reason}",
                        source.prerequisite_task_id
                    );
                    tracing::info!(
                        followup_name = %name,
                        origin_id = %origin.id,
                        prerequisite_id = %source.prerequisite_task_id,
                        reason = %cycle_reason,
                        "skipped follow-up origin dependency edge to avoid blocking-chain cycle"
                    );
                    skipped_origin_dependency_reason = Some(note);
                } else {
                    depends_on.push(source.prerequisite_task_id.clone());
                }
            }
        } else {
            autostart = false;
            let note = format_cross_product_wait_note(&source.task_name, source.pr_url.as_deref());
            description = Some(append_description_note(description, &note));
        }
    }

    let proposal_key = m.source_proposal_id.as_deref().unwrap_or(&m.id);
    let created_via = match mode {
        FollowupAcceptMode::Human => CREATED_VIA_ATTENTION.to_owned(),
        FollowupAcceptMode::BackgroundCoordinator { .. } => {
            let proposal_label = m
                .source_proposal_id
                .as_deref()
                .map(|id| format!("proposal {id}"))
                .unwrap_or_else(|| format!("attention {}", m.id));
            let origin_label = origin_task_short_id
                .map(|n| format!("T{n}"))
                .unwrap_or_else(|| origin.id.clone());
            let provenance_note = format!(
                "_Automatically accepted from worker follow-up {proposal_label} (origin: {origin_label}) \
                 by the background coordinator; created with autostart off._"
            );
            description = Some(append_description_note(description, &provenance_note));
            format!(
                "{}{proposal_key}",
                boss_protocol::CREATED_VIA_BG_FOLLOWUP_PROPOSAL_PREFIX
            )
        }
        FollowupAcceptMode::BackgroundCoordinatorForwardCard => {
            format!("{}{proposal_key}", boss_protocol::CREATED_VIA_BG_FOLLOWUP_CARD_PREFIX)
        }
    };

    let force_duplicate = matches!(
        mode,
        FollowupAcceptMode::Human | FollowupAcceptMode::BackgroundCoordinatorForwardCard
    );

    // Preserve inherited project placement when no kind was specified.
    let as_chore = work_kind == Some("chore") || project_id.is_none();

    let created = if work_kind == Some("project") {
        crate::followup_shape::create_project_seed(
            conn,
            CreateChoreInput::builder()
                .product_id(product_id.clone())
                .name(name.as_str())
                .maybe_description(description)
                .maybe_effort_level(effort)
                .autostart(autostart)
                .depends_on(depends_on)
                .created_via(created_via)
                .maybe_origin_task_short_id(origin_task_short_id)
                .maybe_origin_pr_number(origin_pr_number)
                .build(),
            actor,
            provenance,
        )?
    } else if as_chore {
        insert_chore_in_tx_as_actor_with_provenance(
            conn,
            CreateChoreInput::builder()
                .product_id(product_id.clone())
                .name(name.as_str())
                .maybe_description(description)
                .maybe_effort_level(effort)
                .autostart(autostart)
                .depends_on(depends_on)
                .created_via(created_via)
                .maybe_origin_task_short_id(origin_task_short_id)
                .maybe_origin_pr_number(origin_pr_number)
                .force_duplicate(force_duplicate)
                .build(),
            actor,
            provenance,
        )?
    } else {
        let project_id = project_id
            .clone()
            .expect("project_id is present when as_chore is false");
        let task = insert_task_in_tx_as_actor_with_provenance(
            conn,
            CreateTaskInput::builder()
                .product_id(product_id.clone())
                .project_id(project_id)
                .name(name.as_str())
                .maybe_description(description)
                .maybe_effort_level(effort)
                .autostart(autostart)
                .depends_on(depends_on)
                .created_via(created_via)
                .force_duplicate(force_duplicate)
                .build(),
            actor,
            provenance,
        )?;
        if origin_task_short_id.is_some() || origin_pr_number.is_some() {
            conn.execute(
                "UPDATE tasks SET origin_task_short_id = ?2, origin_pr_number = ?3 WHERE id = ?1",
                params![task.id, origin_task_short_id, origin_pr_number],
            )?;
            query_task(conn, &task.id)?
                .with_context(|| format!("missing followup task after provenance stamp: {}", task.id))?
        } else {
            task
        }
    };

    if let Some(ref audit_detail) = skipped_origin_dependency_reason {
        conn.execute(
            "INSERT INTO task_status_audit
                (work_item_id, property, actor, changed_at, basis, reason_code, detail)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                created.id,
                crate::task_status_audit::RECONCILIATION_PROPERTY,
                actor,
                now_string(),
                FOLLOWUP_ORIGIN_CYCLE_SKIPPED_BASIS,
                FOLLOWUP_ORIGIN_CYCLE_SKIPPED_BASIS,
                audit_detail,
            ],
        )?;
    }

    let decision_reason = match mode {
        FollowupAcceptMode::Human => {
            let mut reason = describe_followup_override(m, &name, override_, origin, "human")
                .unwrap_or_else(|| "accepted as proposed".to_owned());
            if let Some(ref skipped) = skipped_origin_dependency_reason {
                reason.push_str(&format!("; {skipped}"));
            }
            mark_followup_proposal_decided_in_tx(
                conn,
                m.source_proposal_id.as_deref(),
                Some(created.id.as_str()),
                &reason,
                boss_protocol::ProposalDecider::Human,
            )?;
            reason
        }
        FollowupAcceptMode::BackgroundCoordinator { reason: note } => {
            let mut reason = describe_followup_override(m, &name, override_, origin, "background coordinator")
                .unwrap_or_else(|| "accepted by background coordinator (autostart off)".to_owned());
            if let Some(note) = note.map(str::trim).filter(|s| !s.is_empty()) {
                reason.push_str(&format!("; {note}"));
            }
            if let Some(ref skipped) = skipped_origin_dependency_reason {
                reason.push_str(&format!("; {skipped}"));
            }
            mark_followup_proposal_decided_in_tx(
                conn,
                m.source_proposal_id.as_deref(),
                Some(created.id.as_str()),
                &reason,
                boss_protocol::ProposalDecider::Coordinator,
            )?;
            reason
        }
        FollowupAcceptMode::BackgroundCoordinatorForwardCard => {
            // Leave `worker_proposals` in `proposed` until the human answers the card.
            let mut reason = "forwarded to human as decision card".to_owned();
            if let Some(ref skipped) = skipped_origin_dependency_reason {
                reason.push_str(&format!("; {skipped}"));
            }
            reason
        }
    };

    conn.execute(
        "INSERT INTO followup_materializations (attention_id, task_id) VALUES (?1, ?2)",
        params![m.id, created.id],
    )?;
    Ok(CreatedFollowupTask {
        task: created,
        decision_reason,
        skipped_origin_dependency_reason,
    })
}

/// Reconcile a `followup` attention group's state and `produced_artifact_ref`
/// after the background coordinator accepts, rejects, or forwards one member.
/// Preserves per-member `worker_proposals` decisions (never overwrites an
/// already-recorded rejection reason or a forwarded proposal waiting on a human
/// card).
pub(crate) fn sync_followup_group_after_triage_in_tx(
    conn: &Connection,
    group_id: &str,
    newly_created_task: Option<&Task>,
    dismissed_reason_hint: Option<&str>,
    now: &str,
) -> Result<AttentionGroup> {
    let group = query_attention_group(conn, group_id)?.with_context(|| format!("missing followup group {group_id}"))?;
    let mut created_refs: Vec<serde_json::Value> = group
        .produced_artifact_ref
        .as_deref()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
        .and_then(|val| val.get("tasks").and_then(serde_json::Value::as_array).cloned())
        .unwrap_or_default();
    if let Some(task) = newly_created_task {
        created_refs.push(serde_json::json!({
            "task_id": task.id,
            "short_id": task.short_id,
            "kind": task.kind,
        }));
    }
    let artifact_ref = if created_refs.is_empty() {
        None
    } else {
        Some(serde_json::json!({ "tasks": created_refs }).to_string())
    };
    let members = members_in_tx(conn, group_id)?;
    let open_count = members.iter().filter(|m| m.answer_state == "open").count();
    if open_count > 0 {
        conn.execute(
            "UPDATE attention_groups
             SET state = 'partially_answered',
                 produced_artifact_kind = CASE WHEN ?2 IS NOT NULL THEN 'tasks' ELSE produced_artifact_kind END,
                 produced_artifact_ref = COALESCE(?2, produced_artifact_ref)
             WHERE id = ?1 AND state NOT IN ('actioned', 'dismissed')",
            params![group_id, artifact_ref],
        )?;
    } else if members.iter().any(|m| m.answer_state == "answered") {
        let reference = artifact_ref.unwrap_or_else(|| r#"{"tasks":[]}"#.to_owned());
        conn.execute(
            "UPDATE attention_groups
             SET state = 'actioned',
                 produced_artifact_kind = 'tasks',
                 produced_artifact_ref = ?2,
                 actioned_at = COALESCE(actioned_at, ?3)
             WHERE id = ?1 AND state NOT IN ('actioned', 'dismissed')",
            params![group_id, reference, now],
        )?;
    } else {
        let reason = dismissed_reason_hint
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| lifecycle::resolved_members_reason(&members));
        conn.execute(
            "UPDATE attention_groups
             SET state = 'dismissed',
                 dismissed_at = COALESCE(dismissed_at, ?2),
                 dismissed_reason = COALESCE(dismissed_reason, ?3)
             WHERE id = ?1 AND state NOT IN ('actioned', 'dismissed')",
            params![group_id, now, reason],
        )?;
    }
    query_attention_group(conn, group_id)?
        .with_context(|| format!("missing followup group after triage sync: {group_id}"))
}

/// Inspect the originating work item (walking to the chain root when it is a
/// revision, since only the chain root carries `pr_url` and transitions to
/// `done` on merge) and return the item when it is not yet satisfied: not
/// `done` or deleted, and either has no PR yet or its PR is not merged.
///
/// Returns `None` when:
/// - the source item is deleted, `done` (merged), or `archived` without a
///   `pr_url`, or
/// - the live `pr_checker` confirms `PrOpenState::Merged`.
///
/// An `archived` source still has its `pr_url` probed because archiving does
/// not establish that the PR merged, but `can_block_same_product` is `false`
/// because archived tasks are refused as `blocks` prerequisites.
///
/// If `pr_checker.check` fails while the local row still carries a non-empty
/// `pr_url` in a non-`done` status, falls back conservatively to treating the
/// PR as unmerged so a transient GitHub failure never lets a follow-up
/// dispatch ahead of unmerged code.
fn resolve_unfinished_source(
    conn: &Connection,
    origin: &Task,
    pr_checker: &dyn PrStateChecker,
) -> Result<Option<UnfinishedSource>> {
    let pr_owner = if origin.kind == TaskKind::Revision {
        let root_id = chain_root(conn, &origin.id)?;
        match query_task(conn, &root_id)? {
            Some(root) => root,
            None => origin.clone(),
        }
    } else {
        origin.clone()
    };
    if pr_owner.deleted_at.is_some() || pr_owner.status == TaskStatus::Done {
        return Ok(None);
    }
    let Some(pr_url) = pr_owner.pr_url.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        // No PR recorded on the row, but the item is still in flight (not
        // `done`): its work may be in review under a binding the row does not
        // carry, so a follow-up must still wait for it to finish. An archived
        // item with no PR was abandoned, not delivered, and gates nothing.
        if pr_owner.status == TaskStatus::Archived {
            return Ok(None);
        }
        return Ok(Some(UnfinishedSource {
            can_block_same_product: true,
            prerequisite_task_id: pr_owner.id,
            product_id: pr_owner.product_id,
            task_name: pr_owner.name,
            pr_url: None,
        }));
    };
    match pr_checker.check(pr_url) {
        Ok(PrOpenState::Merged) => return Ok(None),
        Ok(PrOpenState::Open | PrOpenState::ClosedUnmerged) => {}
        Err(err) => {
            tracing::warn!(
                source_task_id = %pr_owner.id,
                source_status = ?pr_owner.status,
                pr_url,
                "failed to check source PR state while actioning followup group; \
                 treating source PR as unmerged conservatively: {err}"
            );
        }
    }
    Ok(Some(UnfinishedSource {
        can_block_same_product: pr_owner.status != TaskStatus::Archived,
        prerequisite_task_id: pr_owner.id,
        product_id: pr_owner.product_id,
        task_name: pr_owner.name,
        pr_url: Some(pr_url.to_owned()),
    }))
}

/// Note appended to a cross-product follow-up's description when its source PR
/// is unmerged. Cross-product `blocks` edges are rejected, so the follow-up is
/// created with `autostart = false` and this explicit hold note.
fn format_cross_product_wait_note(source_task_name: &str, pr_url: Option<&str>) -> String {
    let pr_url = pr_url.unwrap_or("its pull request");
    format!(
        "**Wait for source PR:** Autostart is disabled because this follow-up belongs \
         to a different product than its source work item (\"{source_task_name}\") and \
         cannot carry a cross-product dependency edge. Wait for {pr_url} to merge before \
         starting this work."
    )
}

fn append_description_note(existing: Option<String>, note: &str) -> String {
    match existing.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(body) => format!("{body}\n\n{note}"),
        None => note.to_owned(),
    }
}

/// Options for [`WorkDb::action_attention_group_with_options`].
#[derive(Debug, Clone, Copy)]
pub struct ActionAttentionGroupOptions<'a> {
    pub skip_unanswered: bool,
    pub actor: &'a str,
    pub provenance: Option<&'a str>,
    pub selective_origin_gating: bool,
}

/// Produce the downstream artifact for a **followup** group: one task/chore
/// per accepted (answered) member, created in the originating task's
/// product/project unless `overrides` re-parents it elsewhere. Skipped/
/// dismissed members contribute nothing to the artifact, but every member
/// with a `source_proposal_id` (staged via `boss propose followup-task`)
/// gets its `worker_proposals` row stamped with the human's decision —
/// `applied` (with the created task's id) for an accepted member, `rejected`
/// for a skipped/dismissed one — so the proposal never sits `proposed`
/// forever after a human has already decided it (design's per-proposal
/// disposition vocabulary: `filed-as-proposed` / `filed-with-modifications`
/// / rejected). Returns `(produced_artifact_kind, produced_artifact_ref_json,
/// produced_ids)`.
///
/// An explicit chore kind from the proposal or human override creates a
/// standalone product-level chore. Otherwise, the followup becomes a task in
/// the effective project, or a chore when there is no project.
///
/// When the source work item has an unmerged PR, same-product follow-ups gain
/// an atomic `blocks` edge onto the PR-owning task only when the member or its
/// override sets `depends_on_origin`; with the `selective_followup_origin_gating`
/// kill switch off, the legacy unconditional edge is restored. The edge is
/// skipped with a durable audit row when the blocking-chain cycle guard finds
/// it would close a cycle through a CI-fix revision or an existing blocker.
/// Cross-product follow-ups (where dependency edges are forbidden) are created
/// with `autostart = false` and a description note stating that work must wait
/// for the source PR to merge.
fn action_followup_group(
    conn: &Connection,
    group: &AttentionGroup,
    members: &[Attention],
    overrides: &std::collections::HashMap<String, FollowupMemberOverride>,
    pr_checker: &dyn PrStateChecker,
    attribution: crate::task_status_audit::WriteAttribution<'_>,
    selective_origin_gating: bool,
) -> Result<(String, String, Vec<String>)> {
    let empty_override = FollowupMemberOverride::default();
    let accepted: Vec<&Attention> = members.iter().filter(|m| m.answer_state == "answered").collect();
    if accepted.is_empty() {
        bail!(
            "attention group {} has no accepted followups to create; \
             dismiss it instead of actioning",
            group.id
        );
    }

    // New work items inherit the originating task's product + project,
    // unless a per-member override re-parents them elsewhere.
    let origin_id = group
        .association_task_id
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| group.source_task_id.as_deref().filter(|s| !s.is_empty()))
        .with_context(|| format!("followup group {} has no originating task", group.id))?;
    let origin = query_task(conn, origin_id)?
        .with_context(|| format!("followup group {} references a missing task {origin_id}", group.id))?;
    let any_needs_origin_source = !selective_origin_gating
        || accepted.iter().any(|m| {
            overrides
                .get(&m.id)
                .and_then(|o| o.depends_on_origin)
                .or(m.proposed_depends_on_origin)
                .unwrap_or(false)
        });
    let unfinished_source = if any_needs_origin_source {
        resolve_unfinished_source(conn, &origin, pr_checker)?
    } else {
        None
    };

    let mut created_ids = Vec::with_capacity(accepted.len());
    let mut created_refs: Vec<serde_json::Value> = group
        .produced_artifact_ref
        .as_deref()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
        .and_then(|value| value.get("tasks").and_then(serde_json::Value::as_array).cloned())
        .unwrap_or_default();
    for m in accepted {
        let materialized: Option<String> = conn
            .query_row(
                "SELECT task_id FROM followup_materializations WHERE attention_id = ?1",
                [&m.id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(id) = materialized {
            created_ids.push(id);
            continue;
        }
        let override_ = overrides.get(&m.id).unwrap_or(&empty_override);
        let outcome = create_followup_task_for_member_in_tx(
            conn,
            FollowupCreationContext {
                origin: &origin,
                unfinished_source: unfinished_source.as_ref(),
                actor: attribution.actor,
                provenance: attribution.provenance,
                selective_origin_gating,
            },
            m,
            override_,
            FollowupAcceptMode::Human,
        )?;
        let created = outcome.task;
        created_refs.push(serde_json::json!({
            "task_id": created.id,
            "short_id": created.short_id,
            "kind": created.kind,
        }));
        created_ids.push(created.id);
    }

    // Skipped/dismissed members produced nothing, but a proposal-staged one
    // must still be told the human decided against it — otherwise it stays
    // `proposed` forever even though the group it staged into is now
    // terminal.
    for m in members.iter().filter(|m| m.answer_state != "answered") {
        let materialized: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM followup_materializations WHERE attention_id = ?1)",
            [&m.id],
            |row| row.get(0),
        )?;
        if materialized {
            continue;
        }
        mark_followup_proposal_decided_in_tx(
            conn,
            m.source_proposal_id.as_deref(),
            None,
            &format!(
                "human {} this followup when actioning group {}",
                if m.answer_state == "skipped" {
                    "skipped"
                } else {
                    "dismissed"
                },
                group.id
            ),
            boss_protocol::ProposalDecider::Human,
        )?;
    }

    let reference = serde_json::json!({ "tasks": created_refs }).to_string();
    Ok(("tasks".to_owned(), reference, created_ids))
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Action an open / partially-answered attention group: produce the single
    /// downstream artifact and transition the group to `actioned` (terminal),
    /// recording `produced_artifact_kind` + `produced_artifact_ref`. All of it
    /// — the artifact insert and the group flip — happens in one transaction
    /// so a re-action can never spawn a second artifact.
    ///
    /// `skip_unanswered` marks every still-`open` member `skipped` first, so
    /// the caller does not have to touch every row. After that, *every* member
    /// must be in a terminal answer-state (`answered` / `skipped` / `dismissed`)
    /// — otherwise the action is refused.
    ///
    /// - **question** group → a revision on the source doc's open PR, or a
    ///   fresh `design` task when the doc has already merged.
    /// - **followup** group → a batch of tasks/chores from the accepted members.
    ///
    /// `pr_checker` supplies the live PR state for the question→revision gate;
    /// pass `&GhPrStateChecker` in production, `&FakePrStateChecker` in tests.
    pub fn action_attention_group(
        &self,
        id: &str,
        skip_unanswered: bool,
        member_overrides: &std::collections::HashMap<String, FollowupMemberOverride>,
        pr_checker: &dyn PrStateChecker,
    ) -> Result<ActionedAttentionGroup> {
        self.action_attention_group_as_actor(
            id,
            skip_unanswered,
            member_overrides,
            pr_checker,
            boss_protocol::LAST_STATUS_ACTOR_ENGINE,
        )
    }

    /// Like [`Self::action_attention_group`], but records `actor` on the
    /// ledger rows of the revision an answered question group produces.
    pub fn action_attention_group_as_actor(
        &self,
        id: &str,
        skip_unanswered: bool,
        member_overrides: &std::collections::HashMap<String, FollowupMemberOverride>,
        pr_checker: &dyn PrStateChecker,
        actor: &str,
    ) -> Result<ActionedAttentionGroup> {
        self.action_attention_group_as_actor_with_provenance(
            id,
            skip_unanswered,
            member_overrides,
            pr_checker,
            actor,
            None,
        )
    }

    /// [`Self::action_attention_group_as_actor`] with the socket caller
    /// identity so prerequisite autostart rows name who approved them.
    pub fn action_attention_group_as_actor_with_provenance(
        &self,
        id: &str,
        skip_unanswered: bool,
        member_overrides: &std::collections::HashMap<String, FollowupMemberOverride>,
        pr_checker: &dyn PrStateChecker,
        actor: &str,
        provenance: Option<&str>,
    ) -> Result<ActionedAttentionGroup> {
        self.action_attention_group_with_options(
            id,
            member_overrides,
            pr_checker,
            ActionAttentionGroupOptions {
                skip_unanswered,
                actor,
                provenance,
                selective_origin_gating: true,
            },
        )
    }

    pub fn action_attention_group_with_options(
        &self,
        id: &str,
        member_overrides: &std::collections::HashMap<String, FollowupMemberOverride>,
        pr_checker: &dyn PrStateChecker,
        options: ActionAttentionGroupOptions<'_>,
    ) -> Result<ActionedAttentionGroup> {
        let ActionAttentionGroupOptions {
            skip_unanswered,
            actor,
            provenance,
            selective_origin_gating,
        } = options;
        // Probe outside the write transaction. The transaction still rechecks the
        // group and chain; a changed PR URL requires a fresh submission.
        let question_submission;
        let probe_url = {
            let conn = self.connect()?;
            let group = resolve_group(&conn, id).require("attention group", id)?;
            question_submission = group.kind == "question";
            if question_submission && !group_is_terminal(&group.state) {
                group
                    .source_task_id
                    .as_deref()
                    .and_then(|source| crate::chain_helpers::chain_root(&conn, source).ok())
                    .and_then(|root| query_task(&conn, &root).ok().flatten())
                    .filter(|task| task.status != TaskStatus::Done)
                    .and_then(|task| task.pr_url)
            } else {
                None
            }
        };
        let snapshot = probe_url.map(|url| {
            let result = pr_checker.check(&url).map_err(|error| error.to_string());
            (url, result)
        });
        let snapshot_checker = SubmissionPrSnapshot(snapshot);
        let pr_checker: &dyn PrStateChecker = if question_submission {
            &snapshot_checker
        } else {
            pr_checker
        };
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let group = resolve_group(&tx, id).require("attention group", id)?;
        match group.state.as_str() {
            "actioned" => {
                tx.commit()?;
                return Ok(ActionedAttentionGroup {
                    group,
                    produced_work_item_ids: vec![],
                });
            }
            "dismissed" => bail!(
                "attention group {} is dismissed; {}",
                group.id,
                DISMISSED_GROUP_CANNOT_BE_ACTIONED
            ),
            _ => {}
        }

        if skip_unanswered {
            tx.execute(
                "UPDATE attentions SET answer_state = 'skipped' \
                 WHERE group_id = ?1 AND answer_state = 'open'",
                params![group.id],
            )?;
        }

        let members = members_in_tx(&tx, &group.id)?;
        if members.is_empty() {
            bail!("attention group {} has no members to action", group.id);
        }
        let unanswered = members.iter().filter(|m| m.answer_state == "open").count();
        if unanswered > 0 {
            bail!(
                "attention group {} has {unanswered} unanswered member(s); answer or skip them \
                 (or pass skip_unanswered) before actioning",
                group.id
            );
        }

        // A question group where every member was skipped (none answered) has
        // no content to produce a revision or design task from. Treat this as
        // "I don't want to act on any of these" and dismiss the group so the
        // card disappears — matching the existing auto-dismiss path for
        // followup groups where all members are rejected.
        if group.kind == "question" && members.iter().all(|m| m.answer_state != "answered") {
            let now = now_string();
            let reason = lifecycle::resolved_members_reason(&members);
            tx.execute(
                "UPDATE attention_groups
                    SET state = 'dismissed',
                        dismissed_at = ?2,
                        dismissed_reason = COALESCE(dismissed_reason, ?3)
                  WHERE id = ?1",
                params![group.id, now, reason],
            )?;
            let group = query_attention_group(&tx, &group.id)?
                .with_context(|| format!("missing attention group after auto-dismiss: {}", group.id))?;
            tx.commit()?;
            return Ok(ActionedAttentionGroup {
                group,
                produced_work_item_ids: vec![],
            });
        }

        let mut pending = PendingEvents::new();
        let (produced_kind, produced_ref, produced_work_item_ids, applied_owner_disposition, successor) =
            match group.kind.as_str() {
                "question" => {
                    if let Some((kind, reference, ids)) = worker_questions::apply_owner_disposition_in_tx(
                        self,
                        &mut pending,
                        &tx,
                        &group,
                        &members,
                        actor,
                        provenance,
                    )? {
                        (kind, reference, ids, true, worker_questions::QuestionSuccessor::NoPr)
                    } else {
                        let (kind, reference, ids, successor) =
                            action_question_group(&mut pending, &tx, &group, &members, pr_checker, actor, provenance)?;
                        (kind, reference, ids, false, successor)
                    }
                }
                "followup" => {
                    let (kind, reference, ids) = action_followup_group(
                        &tx,
                        &group,
                        &members,
                        member_overrides,
                        pr_checker,
                        crate::task_status_audit::WriteAttribution { actor, provenance },
                        selective_origin_gating,
                    )?;
                    (kind, reference, ids, false, worker_questions::QuestionSuccessor::NoPr)
                }
                other => bail!("cannot action attention group {} of kind {other:?}", group.id),
            };

        if !applied_owner_disposition {
            worker_questions::apply_typed_answer_in_tx(
                &mut pending,
                &tx,
                &group,
                &members,
                &produced_work_item_ids,
                successor,
                crate::task_status_audit::WriteAttribution { actor, provenance },
            )?;
        }

        let now = now_string();
        tx.execute(
            "UPDATE attention_groups \
                SET state = 'actioned', produced_artifact_kind = ?2, \
                    produced_artifact_ref = ?3, actioned_at = ?4 \
              WHERE id = ?1",
            params![group.id, produced_kind, produced_ref, now],
        )?;
        let group = query_attention_group(&tx, &group.id)?
            .with_context(|| format!("missing attention group after action: {}", group.id))?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(ActionedAttentionGroup {
            group,
            produced_work_item_ids,
        })
    }
}

// ===========================================================================
// attention_merges — provenance ledger. AttentionMerge lives in boss_protocol
// so the Notifications UI can read it through ListAttentionMerges.
// ===========================================================================

/// Input for inserting one `attention_merges` row.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct InsertAttentionMergeInput {
    pub canonical_attention_id: Option<String>,
    pub canonical_work_item_id: Option<String>,
    pub product_id: String,
    pub trigger: String,
    pub duplicate_attention_id: Option<String>,
    pub candidate_summary: String,
    pub candidate_source: Option<String>,
    pub model: String,
    pub decision_rationale: Option<String>,
    pub edits_applied: Option<String>,
}

fn map_attention_merge(row: &Row<'_>) -> rusqlite::Result<AttentionMerge> {
    Ok(AttentionMerge {
        id: row.get(0)?,
        canonical_attention_id: row.get(1)?,
        canonical_work_item_id: row.get(2)?,
        product_id: row.get(3)?,
        trigger: row.get(4)?,
        duplicate_attention_id: row.get(5)?,
        candidate_summary: row.get(6)?,
        candidate_source: row.get(7)?,
        model: row.get(8)?,
        decision_rationale: row.get(9)?,
        edits_applied: row.get(10)?,
        created_at: row.get(11)?,
    })
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Append one row to the `attention_merges` provenance ledger. Returns the
    /// generated `id` of the new row.
    ///
    /// The pair-unique index on `(canonical_attention_id, duplicate_attention_id)`
    /// enforces sweep idempotency at the DB level: inserting the same
    /// (canonical, duplicate) pair a second time returns a constraint error
    /// rather than silently double-counting the score. Callers that need
    /// idempotent behaviour should use `INSERT OR IGNORE` semantics at the SQL
    /// level (task 5/7 will do this via a dedicated sweep helper).
    pub fn insert_attention_merge(&self, input: InsertAttentionMergeInput) -> Result<String> {
        let conn = self.connect()?;
        let id = next_id("merge");
        let now = now_string();
        conn.execute(
            "INSERT INTO attention_merges (
                 id, canonical_attention_id, canonical_work_item_id,
                 product_id, trigger, duplicate_attention_id,
                 candidate_summary, candidate_source, model,
                 decision_rationale, edits_applied, created_at
             ) VALUES (
                 ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12
             )",
            params![
                id,
                input.canonical_attention_id,
                input.canonical_work_item_id,
                input.product_id,
                input.trigger,
                input.duplicate_attention_id,
                input.candidate_summary,
                input.candidate_source,
                input.model,
                input.decision_rationale,
                input.edits_applied,
                now,
            ],
        )?;
        Ok(id)
    }

    /// List all `attention_merges` rows for a canonical `Attention` id,
    /// ordered chronologically. Used to render the merge-provenance affordance
    /// in the Notifications UI ("folded N duplicate reports").
    pub fn list_attention_merges_for_canonical(&self, canonical_attention_id: &str) -> Result<Vec<AttentionMerge>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT id, canonical_attention_id, canonical_work_item_id,
                    product_id, trigger, duplicate_attention_id,
                    candidate_summary, candidate_source, model,
                    decision_rationale, edits_applied, created_at
             FROM attention_merges
             WHERE canonical_attention_id = ?1
             ORDER BY created_at ASC",
        )?;
        collect_rows(stmt.query_map([canonical_attention_id], map_attention_merge)?)
    }

    /// Count `attention_merges` rows whose `canonical_work_item_id` matches
    /// the given work-item id. Provides the "N related attentions suppressed"
    /// signal for a work item (design §R11 — deferred count, available here
    /// for callers that want it).
    pub fn count_attention_merges_by_work_item(&self, work_item_id: &str) -> Result<i64> {
        let conn = self.connect()?;
        conn.query_row(
            "SELECT COUNT(*) FROM attention_merges WHERE canonical_work_item_id = ?1",
            [work_item_id],
            |row| row.get(0),
        )
        .map_err(Into::into)
    }

    /// Empty-card cleanup: if the group identified by `group_id` has no
    /// remaining open members (i.e. every member's `answer_state` is not
    /// `'open'`), retire the group by setting `state = 'dismissed'` and
    /// `dismissed_at = now()`. Returns `true` if the group was retired.
    ///
    /// Called inside the sweep fold transaction after retiring each loser
    /// `Attention` item. Only affects non-terminal groups — a group that is
    /// already `actioned` or `dismissed` is left unchanged (returns `false`).
    pub fn retire_group_if_empty(&self, group_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        self.retire_group_if_empty_in_tx(&conn, group_id)
    }

    /// Transaction-aware variant of [`Self::retire_group_if_empty`] for use
    /// inside an existing transaction.
    pub(crate) fn retire_group_if_empty_in_tx(&self, conn: &Connection, group_id: &str) -> Result<bool> {
        let group = match query_attention_group(conn, group_id)? {
            Some(g) => g,
            None => return Ok(false),
        };
        if group_is_terminal(&group.state) {
            return Ok(false);
        }
        let open_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM attentions WHERE group_id = ?1 AND answer_state = 'open'",
            [group_id],
            |row| row.get(0),
        )?;
        if open_count > 0 {
            return Ok(false);
        }
        let members = members_in_tx(conn, group_id)?;
        if !lifecycle::members_auto_dismiss_group(&members) {
            return Ok(false);
        }
        let reason = lifecycle::resolved_members_reason(&members);
        let now = now_string();
        lifecycle::dismiss_group_in_tx(conn, group_id, reason, &now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `CreateAttentionInput` with only `kind` set; all other fields default
    /// to `None`. Individual tests set just the fields they exercise.
    fn input(kind: &str) -> CreateAttentionInput {
        CreateAttentionInput {
            kind: kind.to_owned(),
            ..Default::default()
        }
    }

    /// A minimal question group. `source_doc_path` is the only content the
    /// pure producers (`question_artifact_name`, `build_qa_brief`) read.
    fn question_group(source_doc_path: Option<&str>) -> AttentionGroup {
        AttentionGroup::builder()
            .id("atg_q")
            .product_id("prod_1")
            .created_at("2026-01-01T00:00:00Z")
            .grouping_key("question|proj_1|doc:x")
            .kind("question")
            .source_kind("design_doc")
            .maybe_source_doc_path(source_doc_path.map(str::to_owned))
            .build()
    }

    /// A minimal answered question member carrying a prompt/answer/anchor.
    fn answered_member(prompt: &str, answer: &str, anchor: Option<&str>) -> Attention {
        Attention::builder()
            .id("atn_1")
            .group_id("atg_q")
            .ordinal(1)
            .answer_state("answered")
            .created_at("2026-01-01T00:00:00Z")
            .prompt_text(prompt)
            .answer(answer)
            .maybe_source_anchor(anchor.map(str::to_owned))
            .build()
    }

    // --- group_is_terminal ---------------------------------------------------

    #[test]
    fn group_is_terminal_only_for_actioned_and_dismissed() {
        assert!(group_is_terminal("actioned"));
        assert!(group_is_terminal("dismissed"));
        // Open / in-progress states are not terminal.
        assert!(!group_is_terminal("open"));
        assert!(!group_is_terminal("partially_answered"));
        assert!(!group_is_terminal("answered"));
        // Arbitrary / unknown strings are treated as non-terminal.
        assert!(!group_is_terminal(""));
        assert!(!group_is_terminal("Actioned"));
        assert!(!group_is_terminal("whatever"));
    }

    // --- content_key ---------------------------------------------------------

    #[test]
    fn content_key_question_keys_on_type_prompt_and_anchor() {
        let base = content_key("question", Some("prompt"), Some("Ship it?"), Some("§1"), None);
        // Same prompt asked about a different anchor is a *different* member.
        let other_anchor = content_key("question", Some("prompt"), Some("Ship it?"), Some("§2"), None);
        assert_ne!(base, other_anchor);
        // A different question_type also changes identity.
        let other_type = content_key("question", Some("yes_no"), Some("Ship it?"), Some("§1"), None);
        assert_ne!(base, other_type);
        // Same inputs collapse to the same key.
        assert_eq!(
            base,
            content_key("question", Some("prompt"), Some("Ship it?"), Some("§1"), None)
        );
        // `proposed_name` is irrelevant on the question branch.
        assert_eq!(
            base,
            content_key(
                "question",
                Some("prompt"),
                Some("Ship it?"),
                Some("§1"),
                Some("ignored")
            )
        );
    }

    #[test]
    fn content_key_followup_keys_only_on_proposed_name() {
        let base = content_key("followup", None, None, None, Some("Add retries"));
        // Re-phrased description / other fields don't matter — only the name.
        assert_eq!(
            base,
            content_key(
                "followup",
                Some("prompt"),
                Some("different"),
                Some("anchor"),
                Some("Add retries")
            )
        );
        // A different name is a different followup.
        assert_ne!(base, content_key("followup", None, None, None, Some("Add backoff")));
    }

    #[test]
    fn content_key_fallback_branch_keys_on_prompt_text() {
        // Unknown kinds fall through to the `{other}` + prompt_text branch.
        let a = content_key("weird", None, Some("hello"), None, None);
        assert_eq!(a, content_key("weird", Some("q"), Some("hello"), Some("x"), Some("y")));
        assert_ne!(a, content_key("weird", None, Some("world"), None, None));
        // The kind is part of the fallback key.
        assert_ne!(a, content_key("odd", None, Some("hello"), None, None));
    }

    #[test]
    fn content_key_none_fields_default_to_empty() {
        assert_eq!(content_key("question", None, None, None, None), "q\u{1f}\u{1f}\u{1f}");
        assert_eq!(content_key("followup", None, None, None, None), "f\u{1f}");
    }

    #[test]
    fn content_key_separator_keeps_field_boundaries_unambiguous() {
        // Without a separator, ("ab","c") and ("a","bc") would collide. The
        // unit separator between fields keeps them distinct.
        let split_a = content_key("question", Some("ab"), Some("c"), Some(""), None);
        let split_b = content_key("question", Some("a"), Some("bc"), Some(""), None);
        assert_ne!(split_a, split_b);
    }

    // --- derive_grouping_key -------------------------------------------------

    #[test]
    fn derive_grouping_key_question_shape() {
        let mut i = input("question");
        i.association_project_id = Some("proj_9".to_owned());
        i.source_doc_path = Some("docs/plan.md".to_owned());
        assert_eq!(derive_grouping_key(&i).unwrap(), "question|proj_9|doc:docs/plan.md");
    }

    #[test]
    fn derive_grouping_key_question_requires_project_and_doc_path() {
        // Missing project id.
        let mut i = input("question");
        i.source_doc_path = Some("docs/plan.md".to_owned());
        assert!(derive_grouping_key(&i).is_err());

        // Empty project id is treated as missing.
        let mut i = input("question");
        i.association_project_id = Some(String::new());
        i.source_doc_path = Some("docs/plan.md".to_owned());
        assert!(derive_grouping_key(&i).is_err());

        // Missing doc path.
        let mut i = input("question");
        i.association_project_id = Some("proj_9".to_owned());
        assert!(derive_grouping_key(&i).is_err());

        // Empty doc path is treated as missing.
        let mut i = input("question");
        i.association_project_id = Some("proj_9".to_owned());
        i.source_doc_path = Some(String::new());
        assert!(derive_grouping_key(&i).is_err());
    }

    #[test]
    fn derive_grouping_key_followup_prefers_source_task_then_association() {
        // Prefers source_task_id when both are present.
        let mut i = input("followup");
        i.source_task_id = Some("task_src".to_owned());
        i.association_task_id = Some("task_assoc".to_owned());
        assert_eq!(derive_grouping_key(&i).unwrap(), "followup|task_src");

        // Falls back to association_task_id when source is absent.
        let mut i = input("followup");
        i.association_task_id = Some("task_assoc".to_owned());
        assert_eq!(derive_grouping_key(&i).unwrap(), "followup|task_assoc");

        // An empty source_task_id falls through to association_task_id.
        let mut i = input("followup");
        i.source_task_id = Some(String::new());
        i.association_task_id = Some("task_assoc".to_owned());
        assert_eq!(derive_grouping_key(&i).unwrap(), "followup|task_assoc");
    }

    #[test]
    fn derive_grouping_key_followup_requires_a_task() {
        // Neither source nor association task id.
        assert!(derive_grouping_key(&input("followup")).is_err());

        // Both empty is still an error.
        let mut i = input("followup");
        i.source_task_id = Some(String::new());
        i.association_task_id = Some(String::new());
        assert!(derive_grouping_key(&i).is_err());
    }

    #[test]
    fn derive_grouping_key_unknown_kind_errors() {
        assert!(derive_grouping_key(&input("mystery")).is_err());
    }

    // --- validate_member_input -----------------------------------------------

    #[test]
    fn validate_question_accepts_each_valid_type() {
        for qt in ["yes_no", "prompt"] {
            let mut i = input("question");
            i.question_type = Some(qt.to_owned());
            i.prompt_text = Some("Proceed?".to_owned());
            assert!(validate_member_input(&i).is_ok(), "type {qt} should validate");
        }
        // multiple_choice needs choice_options too.
        let mut i = input("question");
        i.question_type = Some("multiple_choice".to_owned());
        i.prompt_text = Some("Pick one".to_owned());
        i.choice_options = Some("[\"a\",\"b\"]".to_owned());
        assert!(validate_member_input(&i).is_ok());
    }

    #[test]
    fn validate_question_rejects_bad_type_and_missing_prompt() {
        // Missing question_type.
        let mut i = input("question");
        i.prompt_text = Some("Proceed?".to_owned());
        assert!(validate_member_input(&i).is_err());

        // Invalid question_type.
        let mut i = input("question");
        i.question_type = Some("freeform".to_owned());
        i.prompt_text = Some("Proceed?".to_owned());
        assert!(validate_member_input(&i).is_err());

        // Valid type but empty prompt_text.
        let mut i = input("question");
        i.question_type = Some("prompt".to_owned());
        i.prompt_text = Some(String::new());
        assert!(validate_member_input(&i).is_err());

        // Missing prompt_text entirely.
        let mut i = input("question");
        i.question_type = Some("prompt".to_owned());
        assert!(validate_member_input(&i).is_err());
    }

    #[test]
    fn validate_multiple_choice_requires_choice_options() {
        let mut i = input("question");
        i.question_type = Some("multiple_choice".to_owned());
        i.prompt_text = Some("Pick one".to_owned());
        // No choice_options.
        assert!(validate_member_input(&i).is_err());

        // Empty choice_options is treated as missing.
        i.choice_options = Some(String::new());
        assert!(validate_member_input(&i).is_err());
    }

    #[test]
    fn validate_followup_accepts_valid_and_rejects_bad_work_kind() {
        // Bare name is enough (work kind is optional).
        let mut i = input("followup");
        i.proposed_name = Some("Add retries".to_owned());
        assert!(validate_member_input(&i).is_ok());

        // Each valid work kind is accepted.
        for wk in ["task", "chore", "project"] {
            let mut i = input("followup");
            i.proposed_name = Some("Add retries".to_owned());
            i.proposed_work_kind = Some(wk.to_owned());
            assert!(validate_member_input(&i).is_ok(), "work kind {wk} should validate");
        }

        // Missing / empty proposed_name is rejected.
        assert!(validate_member_input(&input("followup")).is_err());
        let mut i = input("followup");
        i.proposed_name = Some(String::new());
        assert!(validate_member_input(&i).is_err());

        // A name but an invalid work kind is rejected.
        let mut i = input("followup");
        i.proposed_name = Some("Add retries".to_owned());
        i.proposed_work_kind = Some("epic".to_owned());
        assert!(validate_member_input(&i).is_err());
    }

    #[test]
    fn validate_unknown_kind_errors() {
        assert!(validate_member_input(&input("mystery")).is_err());
    }

    // --- parse_effort --------------------------------------------------------

    #[test]
    fn parse_effort_maps_each_level() {
        assert_eq!(parse_effort(Some("trivial")), Some(EffortLevel::Trivial));
        assert_eq!(parse_effort(Some("small")), Some(EffortLevel::Small));
        assert_eq!(parse_effort(Some("medium")), Some(EffortLevel::Medium));
        assert_eq!(parse_effort(Some("large")), Some(EffortLevel::Large));
        assert_eq!(parse_effort(Some("max")), Some(EffortLevel::Max));
    }

    #[test]
    fn parse_effort_trims_whitespace() {
        assert_eq!(parse_effort(Some("  large  ")), Some(EffortLevel::Large));
    }

    #[test]
    fn parse_effort_none_for_empty_or_unknown() {
        assert_eq!(parse_effort(None), None);
        assert_eq!(parse_effort(Some("")), None);
        assert_eq!(parse_effort(Some("   ")), None);
        assert_eq!(parse_effort(Some("humongous")), None);
        // Case-sensitive: only lowercase variants match.
        assert_eq!(parse_effort(Some("Large")), None);
    }

    // --- question_artifact_name ---------------------------------------------

    #[test]
    fn question_artifact_name_uses_doc_basename() {
        let g = question_group(Some("docs/designs/plan.md"));
        assert_eq!(question_artifact_name(&g), "Apply answered questions to plan.md");
    }

    #[test]
    fn question_artifact_name_handles_path_without_slash() {
        let g = question_group(Some("plan.md"));
        assert_eq!(question_artifact_name(&g), "Apply answered questions to plan.md");
    }

    #[test]
    fn question_artifact_name_falls_back_without_doc_path() {
        assert_eq!(
            question_artifact_name(&question_group(None)),
            "Apply answered design questions"
        );
        // An empty path is treated as absent.
        assert_eq!(
            question_artifact_name(&question_group(Some(""))),
            "Apply answered design questions"
        );
    }

    // --- build_qa_brief ------------------------------------------------------

    #[test]
    fn build_qa_brief_with_no_answered_has_header_but_no_entries() {
        let g = question_group(Some("docs/plan.md"));
        let brief = build_qa_brief(&g, &[], false);
        assert!(brief.contains("docs/plan.md"));
        assert!(brief.contains("## Answered questions"));
        // No per-question entries.
        assert!(!brief.contains("### "));
        assert!(!brief.contains("**Answer:**"));
    }

    #[test]
    fn build_qa_brief_renders_each_answered_question() {
        let g = question_group(Some("docs/plan.md"));
        let m1 = answered_member("Ship on Friday?", "Yes", Some("Rollout"));
        let m2 = answered_member("Use feature flags?", "No", None);
        let answered = [&m1, &m2];
        let brief = build_qa_brief(&g, &answered, false);

        assert!(brief.contains("### Ship on Friday?"));
        assert!(brief.contains("**Answer:** Yes"));
        assert!(brief.contains("_Section: Rollout_"));
        assert!(brief.contains("### Use feature flags?"));
        assert!(brief.contains("**Answer:** No"));
    }

    #[test]
    fn build_qa_brief_intro_differs_when_doc_path_absent() {
        let with_path = build_qa_brief(&question_group(Some("docs/plan.md")), &[], false);
        assert!(with_path.contains("`docs/plan.md`"));

        let without_path = build_qa_brief(&question_group(None), &[], false);
        assert!(without_path.contains("about this design"));
        assert!(!without_path.contains('`'));
    }
}
