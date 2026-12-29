//! Cross-product creation for the background coordinator.
//!
//! Work the coordinator accepts or creates can belong to a repository that
//! another product owns. This module resolves the target the coordinator
//! *names* (a product, or a repository) to exactly one active product, records
//! the repository an item was declared for, and refuses to dispatch an item
//! whose declared repository is not the one its product works in.
//!
//! The target is never inferred: a caller that names neither a repository nor
//! a different product stays in the asking product, as before. Turning the
//! `bg_cross_product_creation` flag off restores the earlier refusal.

use super::*;
use crate::gatekeeper_guard::refuse;
use boss_protocol::GatekeeperRefusal as Refusal;

/// Migration id for the table recording the repository an item was declared for.
pub(crate) const MIGRATION_ID: &str = "20261219_1400_work_item_target_repo";

/// `metadata` key mirroring the engine's `bg_cross_product_creation` flag.
const ENABLED_METADATA_KEY: &str = "bg_cross_product_creation";

/// `tasks.blocked_reason` when an item's declared repository is not the
/// one its product works in. Dispatch holds the item instead of leaving a
/// ready row that is rejected on every pass.
pub(crate) const BLOCKED_REASON_REPO_MISMATCH: &str = "repo_mismatch";

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS work_item_target_repo (
             work_item_id        TEXT PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE ON UPDATE CASCADE,
             repo_remote_url     TEXT NOT NULL,
             declared_by         TEXT NOT NULL,
             gatekeeper_event_id TEXT,
             declared_at         TEXT NOT NULL
         );",
    )?;
    Ok(())
}

/// Whether the coordinator may create in another product. A database that was
/// never told otherwise allows it.
pub(crate) fn creation_allowed(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT COALESCE((SELECT value != 'false' FROM metadata WHERE key = ?1), 1)",
        [ENABLED_METADATA_KEY],
        |row| row.get(0),
    )?)
}

/// The key two spellings of one repository share: `owner/name` for GitHub
/// remotes (SSH, HTTPS, bare slug), the trimmed lower-cased URL otherwise.
pub(crate) fn repo_key(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(slug) = git_utils::repo_slug::parse_github_slug(trimmed) {
        return slug.to_ascii_lowercase();
    }
    trimmed
        .trim_end_matches('/')
        .trim_end_matches(".git")
        .to_ascii_lowercase()
}

/// A product the coordinator may create into.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TargetProduct {
    pub id: String,
    pub slug: String,
    pub repo_remote_url: Option<String>,
}

/// How a creation request named its destination, resolved to one product.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedTarget {
    pub product: TargetProduct,
    /// The repository the caller named, when it named one.
    pub named_repo: Option<String>,
    /// The product is not the asking product.
    pub cross_product: bool,
}

/// Why a named destination could not be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TargetError {
    /// The flag is off: creation must stay in the asking product.
    Disabled,
    UnknownProduct(String),
    ArchivedProduct(String),
    NoProductForRepo(String),
    AmbiguousRepo {
        repo: String,
        products: Vec<String>,
    },
    ProductDoesNotOwnRepo {
        product: String,
        repo: String,
    },
}

impl TargetError {
    pub(crate) fn into_error(self) -> anyhow::Error {
        let message = match self {
            Self::Disabled => "Creation must stay in the asking product.".to_owned(),
            Self::UnknownProduct(product) => {
                format!("No product `{product}` exists, so nothing was created. Name the product by id or slug.")
            }
            Self::ArchivedProduct(product) => format!(
                "Product `{product}` is archived and cannot receive new work, so nothing was created. \
                 Forward this to the owner and say that product is archived."
            ),
            Self::NoProductForRepo(repo) => format!(
                "No active product owns repository `{repo}`, so nothing was created. \
                 Forward this to the owner as a decision card that says repository `{repo}` has no product."
            ),
            Self::AmbiguousRepo { repo, products } => format!(
                "Repository `{repo}` is owned by more than one active product ({}), so nothing was created. \
                 Name the product explicitly, or forward this to the owner and say which products share `{repo}`.",
                products.join(", ")
            ),
            Self::ProductDoesNotOwnRepo { product, repo } => format!(
                "Product `{product}` does not own repository `{repo}`, so nothing was created. \
                 Name the product that owns the repository, or only one of the two."
            ),
        };
        refuse(Refusal::Scope, message)
    }
}

fn active_products(conn: &Connection) -> Result<Vec<(TargetProduct, bool)>> {
    let mut stmt = conn
        .prepare("SELECT id, slug, repo_remote_url, status = 'active' FROM products ORDER BY created_at ASC, id ASC")?;
    let rows = stmt.query_map([], |row| {
        Ok((
            TargetProduct {
                id: row.get(0)?,
                slug: row.get(1)?,
                repo_remote_url: row.get::<_, Option<String>>(2)?.filter(|url| !url.trim().is_empty()),
            },
            row.get::<_, bool>(3)?,
        ))
    })?;
    collect_rows(rows)
}

/// The active products whose repository is `key` (a [`repo_key`]), oldest first.
fn active_owners(products: &[(TargetProduct, bool)], key: &str) -> Vec<TargetProduct> {
    products
        .iter()
        .filter(|(product, active)| *active && product.repo_remote_url.as_deref().map(repo_key).as_deref() == Some(key))
        .map(|(product, _)| product.clone())
        .collect()
}

/// Resolve a plan entry's repository declaration without choosing between
/// duplicate owners. Plan failures name the repository and the ownership
/// rule instead of the coordinator-facing routing advice.
pub(crate) fn require_unique_repo_owner(conn: &Connection, repo: &str) -> Result<TargetProduct> {
    let key = repo_key(repo);
    anyhow::ensure!(!key.is_empty(), "Target repository must not be blank");
    let owners = active_owners(&active_products(conn)?, &key);
    match owners.as_slice() {
        [] => anyhow::bail!(
            "No active product owns repository `{repo}`, so no tasks were created. \
             Exactly one active product must own the repository of a plan entry."
        ),
        [only] => Ok(only.clone()),
        many => anyhow::bail!(
            "Repository `{repo}` is owned by more than one active product ({}), so no tasks were created. \
             Exactly one active product must own the repository of a plan entry.",
            many.iter()
                .map(|product| product.slug.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// Resolve the destination a creation request names.
///
/// `named_product` is the product the request carries (the asking product when
/// the caller did not choose one); `named_repo` is a repository the caller
/// named, if any. Returns `Ok(None)` when the request stays in the asking
/// product without naming a repository, so ordinary creation applies.
pub(crate) fn resolve_creation_target(
    conn: &Connection,
    asking_product_id: &str,
    named_product: &str,
    named_repo: Option<&str>,
) -> Result<Option<ResolvedTarget>> {
    let named_repo = named_repo.map(str::trim).filter(|repo| !repo.is_empty());
    let names_other_product = named_product != asking_product_id;
    if !names_other_product && named_repo.is_none() {
        return Ok(None);
    }
    if !creation_allowed(conn)? {
        // Flag off: only today's refusal applies. A named repository is left
        // for the caller's own field checks to refuse.
        return if names_other_product {
            Err(TargetError::Disabled.into_error())
        } else {
            Ok(None)
        };
    }
    let products = active_products(conn)?;
    let chosen = if names_other_product {
        let Some((product, active)) = products
            .iter()
            .find(|(product, _)| product.id == named_product || product.slug == named_product)
        else {
            return Err(TargetError::UnknownProduct(named_product.to_owned()).into_error());
        };
        if !active {
            return Err(TargetError::ArchivedProduct(product.slug.clone()).into_error());
        }
        if let Some(repo) = named_repo
            && product.repo_remote_url.as_deref().map(repo_key) != Some(repo_key(repo))
        {
            return Err(TargetError::ProductDoesNotOwnRepo {
                product: product.slug.clone(),
                repo: repo.to_owned(),
            }
            .into_error());
        }
        product.clone()
    } else {
        let repo = named_repo.expect("a request that stays home names a repository here");
        let key = repo_key(repo);
        let owners = active_owners(&products, &key);
        match owners.as_slice() {
            [] => return Err(TargetError::NoProductForRepo(repo.to_owned()).into_error()),
            [only] => only.clone(),
            many => {
                // Naming a shared repository from a product that already owns
                // it stays home. Only refuse when the asking product is not
                // among the owners, so a coordinator must name the product.
                if let Some(home) = many.iter().find(|product| product.id == asking_product_id) {
                    home.clone()
                } else {
                    return Err(TargetError::AmbiguousRepo {
                        repo: repo.to_owned(),
                        products: many.iter().map(|product| product.slug.clone()).collect(),
                    }
                    .into_error());
                }
            }
        }
    };
    Ok(Some(ResolvedTarget {
        cross_product: chosen.id != asking_product_id,
        product: chosen,
        named_repo: named_repo.map(str::to_owned),
    }))
}

/// Resolve where an accepted follow-up lands and rewrite `overrides` so the
/// shared creation helper files it there. The product comes from
/// `overrides.product_id` and the repository from
/// `overrides.target_repo_remote_url`; neither set means the event's product.
/// With the flag off an override naming another product is refused as before.
pub(crate) fn route_followup_acceptance(
    conn: &Connection,
    event_product_id: &str,
    overrides: &mut boss_protocol::FollowupMemberOverride,
) -> Result<Option<ResolvedTarget>> {
    let named_product = overrides
        .product_id
        .clone()
        .unwrap_or_else(|| event_product_id.to_owned());
    if !creation_allowed(conn)? {
        let names_other_product = named_product != event_product_id;
        let names_repo = overrides
            .target_repo_remote_url
            .as_deref()
            .is_some_and(|repo| !repo.trim().is_empty());
        if names_other_product || names_repo {
            return Err(refuse(
                Refusal::Scope,
                "Follow-up acceptance must stay in the event's product.",
            ));
        }
        return Ok(None);
    }
    let target = resolve_creation_target(
        conn,
        event_product_id,
        &named_product,
        overrides.target_repo_remote_url.as_deref(),
    )?;
    overrides.target_repo_remote_url = None;
    match &target {
        // A same-product acceptance keeps the originating item's placement.
        Some(target) if !target.cross_product => overrides.product_id = None,
        Some(target) => overrides.product_id = Some(target.product.id.clone()),
        None => {}
    }
    Ok(target)
}

/// Record the declared repository of a routed creation and describe the
/// routing in the audited action detail. Shared by follow-up acceptance and
/// the create-chore / create-task verbs so the `routed_target` shape cannot
/// drift.
pub(crate) fn record_routed_target(
    conn: &Connection,
    event_id: &str,
    originating_item_id: &str,
    target: &ResolvedTarget,
    created_task_id: &str,
    detail: &mut serde_json::Value,
) -> Result<()> {
    let declared = target
        .named_repo
        .as_deref()
        .or(target.product.repo_remote_url.as_deref());
    if let Some(repo) = declared {
        declare_target_repo_in_tx(
            conn,
            created_task_id,
            repo,
            crate::gatekeeper_guard::ACTOR,
            Some(event_id),
        )?;
    }
    detail["routed_target"] = serde_json::json!({
        "product_id": target.product.id,
        "product_slug": target.product.slug,
        "repository": declared,
        "cross_product": target.cross_product,
        "originating_item": originating_item_id,
    });
    Ok(())
}

/// Record the repository an item was declared for.
pub(crate) fn declare_target_repo_in_tx(
    conn: &Connection,
    work_item_id: &str,
    repo_remote_url: &str,
    declared_by: &str,
    gatekeeper_event_id: Option<&str>,
) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO work_item_target_repo
             (work_item_id, repo_remote_url, declared_by, gatekeeper_event_id, declared_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            work_item_id,
            repo_remote_url,
            declared_by,
            gatekeeper_event_id,
            now_string()
        ],
    )?;
    Ok(())
}

/// An item whose declared repository is not the one its product works in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoMismatch {
    pub work_item_id: String,
    pub declared: String,
    pub effective: Option<String>,
    pub product_slug: String,
}

impl std::fmt::Display for RepoMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "work item is declared for repository `{}` but product `{}` works in {}; it is not dispatched",
            self.declared,
            self.product_slug,
            self.effective
                .as_deref()
                .map_or_else(|| "no repository".to_owned(), |repo| format!("`{repo}`")),
        )
    }
}

impl std::error::Error for RepoMismatch {}

/// True when this event created `item_id` in another product through the
/// routed creation path, with the flag on. Used to let the coordinator
/// link, update, and start that item.
pub(crate) fn created_in_this_event(
    tx: &Connection,
    event: &boss_protocol::GatekeeperEvent,
    item_id: &str,
) -> Result<bool> {
    if !creation_allowed(tx)? {
        return Ok(false);
    }
    Ok(tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM gatekeeper_actions
          WHERE gatekeeper_event_id = ?1 AND target_id = ?2
            AND action_kind IN ('create_followup', 'create_prerequisite')
            AND json_extract(detail_json, '$.routed_target.cross_product') = 1)",
        params![event.id, item_id],
        |row| row.get(0),
    )?)
}

/// Hold an item whose declared repository no longer matches its product:
/// block it with a visible reason and cancel pre-run executions so dispatch
/// does not reject the same ready row on every pass.
pub(crate) fn hold_for_repo_mismatch(
    conn: &Connection,
    pending: &mut PendingEvents,
    work_item_id: &str,
    mismatch: &RepoMismatch,
) -> Result<()> {
    let now = now_string();
    conn.execute(
        "UPDATE tasks SET status = 'blocked', blocked_reason = ?2, blocked_detail = ?3,
             autostart = 0, updated_at = ?4
         WHERE id = ?1 AND deleted_at IS NULL",
        params![work_item_id, BLOCKED_REASON_REPO_MISMATCH, mismatch.to_string(), now],
    )?;
    stage_task_board_change(pending, conn, work_item_id)?;
    let execution_ids: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT id FROM work_executions
             WHERE work_item_id = ?1 AND status IN ('queued', 'ready', 'waiting_dependency')",
        )?;
        let rows = stmt.query_map([work_item_id], |row| row.get(0))?;
        collect_rows(rows)?
    };
    for execution_id in execution_ids {
        crate::executions_runs::cancel_execution_in_tx(
            conn,
            pending,
            &execution_id,
            CancelExecutionOpts {
                reason: Some(mismatch.to_string()),
                queued_only: true,
                ..Default::default()
            },
        )?;
    }
    Ok(())
}

/// The repository the product works in, else the task's own non-blank override.
/// Dispatch and plan reapplication share this precedence so they agree on
/// whether a declared repository matches.
pub(crate) fn effective_repository(product_repo: Option<String>, task_repo: Option<String>) -> Option<String> {
    product_repo
        .filter(|repo| !repo.trim().is_empty())
        .or(task_repo.filter(|repo| !repo.trim().is_empty()))
}

/// The mismatch between an item's declared repository and the repository its
/// product (or its own override, for a product without a repository) names.
/// `None` when the flag is off (stored declarations stay so re-enabling
/// works), nothing was declared, or the two agree.
pub(crate) fn repo_mismatch(conn: &Connection, work_item_id: &str) -> Result<Option<RepoMismatch>> {
    let declared_by: Option<String> = conn
        .query_row(
            "SELECT declared_by FROM work_item_target_repo WHERE work_item_id = ?1",
            [work_item_id],
            |row| row.get(0),
        )
        .optional()?;
    let enabled = if declared_by.as_deref() == Some("project_plan") {
        crate::project_plans::repositories::enabled(conn)?
    } else {
        creation_allowed(conn)?
    };
    if !enabled {
        return Ok(None);
    }
    let row: Option<(String, Option<String>, Option<String>, String)> = conn
        .query_row(
            "SELECT d.repo_remote_url, t.repo_remote_url, p.repo_remote_url, p.slug
             FROM work_item_target_repo d
             JOIN tasks t ON t.id = d.work_item_id
             JOIN products p ON p.id = t.product_id
             WHERE d.work_item_id = ?1",
            [work_item_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let Some((declared, task_repo, product_repo, product_slug)) = row else {
        return Ok(None);
    };
    let effective = effective_repository(product_repo, task_repo);
    if effective.as_deref().map(repo_key) == Some(repo_key(&declared)) {
        return Ok(None);
    }
    Ok(Some(RepoMismatch {
        work_item_id: work_item_id.to_owned(),
        declared,
        effective,
        product_slug,
    }))
}

impl WorkDb {
    pub fn set_bg_cross_product_creation_enabled(&self, enabled: bool) -> Result<()> {
        self.set_metadata(ENABLED_METADATA_KEY, &enabled.to_string())
    }
}

#[cfg(test)]
#[path = "bg_cross_product_target_tests.rs"]
mod tests;
