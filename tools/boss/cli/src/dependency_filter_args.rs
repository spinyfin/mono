//! Shared dependency-graph filter flags for list verbs.

use crate::*;

/// The four dependency-graph filter flags from design Q6. They are
/// mutually exclusive — clap enforces this so the engine never sees
/// an over-constrained request. Flattened into each
/// `*ListArgs` so every list verb gets the same surface.
#[derive(Debug, Clone, Args)]
#[group(multiple = false)]
pub(crate) struct DependencyFilterArgs {
    /// Items that the named work item depends on (its incoming edges).
    #[arg(long = "prerequisites-of", value_name = boss_protocol::WORK_ITEM_ID_VALUE_NAME)]
    pub(crate) prerequisites_of: Option<String>,

    /// Items that depend on the named work item (its outgoing edges).
    #[arg(long = "dependents-of", value_name = boss_protocol::WORK_ITEM_ID_VALUE_NAME)]
    pub(crate) dependents_of: Option<String>,

    /// Items in `todo` with no gating prerequisite — i.e. what the
    /// dispatcher could pick up next.
    #[arg(long = "unblocked")]
    pub(crate) unblocked: bool,

    /// Items currently gated by at least one incomplete prereq.
    #[arg(long = "blocked-by-deps")]
    pub(crate) blocked_by_deps: bool,
}

impl DependencyFilterArgs {
    pub(crate) async fn resolve(
        self,
        client: &mut BossClient,
        product_id: &str,
    ) -> Result<Option<DependencyFilter>, CliError> {
        self.resolve_in_scope(client, Some(product_id)).await
    }

    pub(crate) async fn resolve_in_scope(
        self,
        client: &mut BossClient,
        product_id: Option<&str>,
    ) -> Result<Option<DependencyFilter>, CliError> {
        if let Some(id) = self.prerequisites_of {
            let id = match product_id {
                Some(product_id) => crate::selector_scope::resolve_filter_id(client, &id, product_id).await?,
                None => get_work_item(client, &id).await?.primary_id().to_owned(),
            };
            return Ok(Some(DependencyFilter::PrerequisitesOf { id }));
        }
        if let Some(id) = self.dependents_of {
            let id = match product_id {
                Some(product_id) => crate::selector_scope::resolve_filter_id(client, &id, product_id).await?,
                None => get_work_item(client, &id).await?.primary_id().to_owned(),
            };
            return Ok(Some(DependencyFilter::DependentsOf { id }));
        }
        if self.unblocked {
            return Ok(Some(DependencyFilter::Unblocked));
        }
        if self.blocked_by_deps {
            return Ok(Some(DependencyFilter::BlockedByDeps));
        }
        Ok(None)
    }
}

/// Slug of the product owning `work_item_id`. Display-only, so a row the
/// engine no longer serves yields `None` rather than failing the command.
pub(crate) async fn product_slug_of(client: &mut BossClient, work_item_id: &str) -> Option<String> {
    let product_id = match get_work_item(client, work_item_id).await.ok()? {
        WorkItem::Product(product) => product.id,
        WorkItem::Project(project) => project.product_id,
        WorkItem::Task(task) | WorkItem::Chore(task) => task.product_id,
    };
    let products = list_products(client).await.ok()?;
    products
        .into_iter()
        .find(|product| product.id == product_id)
        .map(|product| product.slug)
}

/// Products a list verb must read to answer `filter`: `home` first, then every
/// other product owning a peer of the filter's anchor. Only the anchor's own
/// listing widens this way; listing some other product stays a filter down to
/// that product's rows.
pub(crate) async fn listing_products(
    client: &mut BossClient,
    filter: Option<&DependencyFilter>,
    home: Option<&Product>,
) -> Result<Vec<Product>, CliError> {
    let mut listed: Vec<Product> = home.into_iter().cloned().collect();
    let (anchor, direction) = match filter {
        Some(DependencyFilter::PrerequisitesOf { id }) => (id, DependencyDirection::Prereqs),
        Some(DependencyFilter::DependentsOf { id }) => (id, DependencyDirection::Dependents),
        _ => return Ok(listed),
    };
    let input = ListDependenciesInput {
        work_item: anchor.clone(),
        direction: Some(direction),
    };
    let detail = list_dependencies_detailed(client, input).await?;
    let peer_slugs: std::collections::HashSet<_> = detail
        .prerequisites
        .iter()
        .chain(&detail.dependents)
        .filter_map(|edge| edge.product_slug.as_deref())
        .collect();
    if let Some(home) = home
        && (peer_slugs.iter().all(|slug| *slug == home.slug)
            || product_slug_of(client, anchor).await.as_deref() != Some(home.slug.as_str()))
    {
        return Ok(listed);
    }
    for product in list_products(client).await? {
        if peer_slugs.contains(product.slug.as_str()) && listed.iter().all(|seen| seen.id != product.id) {
            listed.push(product);
        }
    }
    Ok(listed)
}

/// Product-id to slug map for a table, only once the listing spans products.
pub(crate) fn product_column(products: &[Product]) -> Option<HashMap<&str, &str>> {
    (products.len() > 1).then(|| products.iter().map(|p| (p.id.as_str(), p.slug.as_str())).collect())
}

/// Rows as JSON, each tagged with `product_slug` once the listing spans
/// products.
pub(crate) fn rows_json<T: Serialize>(
    rows: &[T],
    products: &[Product],
    product_id: impl Fn(&T) -> &str,
) -> Result<serde_json::Value, CliError> {
    let slugs = product_column(products);
    let rows = rows
        .iter()
        .map(|row| {
            let mut value = serde_json::to_value(row).map_err(CliError::internal)?;
            if let Some(slug) = slugs.as_ref().and_then(|slugs| slugs.get(product_id(row))) {
                value["product_slug"] = serde_json::json!(slug);
            }
            Ok(value)
        })
        .collect::<Result<Vec<_>, CliError>>()?;
    Ok(serde_json::Value::Array(rows))
}
