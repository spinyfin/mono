use super::*;
use boss_engine_coordinator_chat::history_import::extract_turn_references;
use boss_protocol::{CoordinatorChatItemKind as ItemKind, CoordinatorChatMessageRole as Role, WorkItem};

pub(super) struct Entity {
    pub link: Link,
    pub name: String,
    pub project: Option<String>,
    pub short_id: Option<String>,
    pub product: String,
}

impl Entity {
    pub fn seed(&self, id: &str, trigger: Trigger, now: i64, owner: &str) -> Thread {
        let (title, title_source) = super::topic::named(owner, &self.name);
        Thread::builder()
            .id(id)
            .primary_product_id(&self.product)
            .product_source("work_item")
            .title(title)
            .title_source(title_source)
            .creation_trigger(trigger)
            .maybe_primary_project_id(self.project.clone())
            .links(vec![self.link.clone()])
            .created_at(now)
            .updated_at(now)
            .last_activity_at(now)
            .build()
    }
}

pub(super) fn contains_token(text: &str, token: &str) -> bool {
    text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        .any(|part| part == token)
}

fn from_task(task: boss_protocol::Task) -> Entity {
    Entity {
        link: Link {
            target_kind: LinkKind::WorkItem,
            target_id: task.id,
            product_id: Some(task.product_id.clone()),
        },
        name: task.name,
        project: task.project_id,
        short_id: task.short_id.map(|id| format!("T{id}")),
        product: task.product_id,
    }
}

pub(super) fn entity(db: &WorkDb, selector: &str) -> Result<Option<Entity>> {
    if let Some(item) = db.get_work_item_resolving_short_id(selector)? {
        return Ok(match item {
            WorkItem::Task(task) | WorkItem::Chore(task) => {
                let root = db.try_owning_work_item_id(&task.id)?;
                let task = match db.get_work_item(&root)? {
                    WorkItem::Task(task) | WorkItem::Chore(task) => task,
                    _ => return Ok(None),
                };
                Some(from_task(task))
            }
            WorkItem::Project(project) => Some(Entity {
                link: Link {
                    target_kind: LinkKind::Project,
                    target_id: project.id.clone(),
                    product_id: Some(project.product_id.clone()),
                },
                name: project.name,
                project: Some(project.id),
                short_id: project.short_id.map(|id| format!("P{id}")),
                product: project.product_id,
            }),
            _ => None,
        });
    }
    // Soft-deleted, non-archived tasks are hidden from get_work_item. Thread
    // links still point at the tombstone and must emit a terminal notice.
    let Some(mut task) = db
        .get_task_including_deleted(selector)?
        .filter(|task| task.deleted_at.is_some())
    else {
        return Ok(None);
    };
    // A deleted revision belongs to its chain root, as a live one does.
    for _ in 0..32 {
        let Some(parent) = task
            .parent_task_id
            .clone()
            .filter(|_| task.kind == boss_protocol::TaskKind::Revision)
        else {
            break;
        };
        match db.get_task_including_deleted(&parent)? {
            Some(next) => task = next,
            None => break,
        }
    }
    Ok(Some(from_task(task)))
}

pub(super) fn owner_mentions(db: &WorkDb, turn: &ImportedHistoryTurn) -> Result<Vec<Entity>> {
    let items = turn
        .items
        .iter()
        .filter(|i| matches!(&i.item.kind,ItemKind::Message(m) if m.role == Role::Operator))
        .cloned()
        .collect::<Vec<_>>();
    let refs = extract_turn_references(&items);
    let mut selectors = refs.canonical_task_ids;
    selectors.extend(refs.canonical_project_ids);
    selectors.extend(
        refs.qualified_short_ids
            .into_iter()
            .map(|(slug, prefix, id)| format!("{slug}/{prefix}{id}")),
    );
    selectors.extend(
        refs.bare_short_ids
            .into_iter()
            .map(|(prefix, id)| format!("{prefix}{id}")),
    );
    for number in refs.pr_numbers {
        let matches = db.find_work_items_by_pr(i64::try_from(number)?)?;
        let products = matches.iter().map(|m| &m.owner.product_id).collect::<BTreeSet<_>>();
        if products.len() == 1 {
            selectors.extend(matches.into_iter().map(|m| m.owner.id));
        }
    }
    if !refs.design_doc_paths.is_empty() {
        for product in db.list_products()? {
            for project in db.list_projects(&product.id, None)? {
                if project
                    .design_doc_path
                    .as_ref()
                    .is_some_and(|p| refs.design_doc_paths.contains(p))
                {
                    selectors.push(project.id);
                }
            }
        }
    }
    let mut entities = BTreeMap::new();
    for selector in selectors {
        // Ambiguous bare short ids are intentionally left untagged.
        if let Ok(Some(entity)) = entity(db, &selector) {
            entities.insert(entity.link.target_id.clone(), entity);
        }
    }
    Ok(entities.into_values().collect())
}
