use boss_protocol::{WorkItemHistoryLink, WorkItemHistoryLinkKind, WorkProvenance, WorkProvenanceSource};

pub(crate) fn provenance_history_links(provenance: &WorkProvenance) -> Vec<WorkItemHistoryLink> {
    let mut links = Vec::new();
    let mut push = |link: WorkItemHistoryLink| {
        if !links.contains(&link) {
            links.push(link);
        }
    };
    for source in &provenance.sources {
        match source {
            WorkProvenanceSource::WorkItem {
                id,
                short_id,
                name,
                unavailable,
                ..
            } => {
                if !unavailable {
                    push(WorkItemHistoryLink {
                        kind: WorkItemHistoryLinkKind::WorkItem,
                        label: name
                            .clone()
                            .filter(|name| !name.trim().is_empty())
                            .or_else(|| boss_protocol::short_id_label(*short_id))
                            .unwrap_or_else(|| "Work item".to_owned()),
                        target: id.clone(),
                    });
                }
            }
            WorkProvenanceSource::Project { id, name, .. } => {
                push(WorkItemHistoryLink {
                    kind: WorkItemHistoryLinkKind::Origin,
                    label: name.clone().unwrap_or_else(|| "Project".to_owned()),
                    target: id.clone(),
                });
            }
            WorkProvenanceSource::PullRequest { url, number, repo } => {
                let target = url.clone().or_else(|| {
                    let repo = repo.as_deref()?;
                    let number = (*number)?;
                    Some(format!("https://github.com/{repo}/pull/{number}"))
                });
                if let Some(target) = target {
                    push(WorkItemHistoryLink {
                        kind: WorkItemHistoryLinkKind::PullRequest,
                        label: number.map_or_else(|| "Pull request".to_owned(), |n| format!("PR #{n}")),
                        target,
                    });
                }
            }
            WorkProvenanceSource::PrComment { url, .. } => {
                push(WorkItemHistoryLink {
                    kind: WorkItemHistoryLinkKind::Origin,
                    label: "PR comment".to_owned(),
                    target: url.clone(),
                });
            }
            WorkProvenanceSource::DigestEvent {
                handled_work_item_id: Some(id),
                handled_work_item_name,
                handled_work_item_unavailable,
                ..
            } if !handled_work_item_unavailable => {
                push(WorkItemHistoryLink {
                    kind: WorkItemHistoryLinkKind::WorkItem,
                    label: handled_work_item_name
                        .clone()
                        .filter(|name| !name.trim().is_empty())
                        .unwrap_or_else(|| "Handled work item".to_owned()),
                    target: id.clone(),
                });
            }
            WorkProvenanceSource::SplitFollowup {
                origin_work_item_id: Some(id),
                origin_name,
                unavailable,
                ..
            } if !unavailable => {
                push(WorkItemHistoryLink {
                    kind: WorkItemHistoryLinkKind::WorkItem,
                    label: origin_name
                        .clone()
                        .filter(|name| !name.trim().is_empty())
                        .unwrap_or_else(|| "Origin work item".to_owned()),
                    target: id.clone(),
                });
            }
            WorkProvenanceSource::CoordinatorChat {
                session_id,
                generation_id,
                message_id,
                sent_at,
                transport,
            } => {
                let target = serde_json::json!({
                    "session_id": session_id,
                    "generation_id": generation_id,
                    "message_id": message_id,
                    "sent_at": sent_at,
                    "transport": transport,
                })
                .to_string();
                push(WorkItemHistoryLink {
                    kind: WorkItemHistoryLinkKind::CoordinatorChat,
                    label: "Coordinator chat".to_owned(),
                    target,
                });
            }
            WorkProvenanceSource::WorkerExecution {
                execution_id,
                work_item_id,
            } => {
                let target = if let Some(id) = work_item_id {
                    serde_json::json!({
                        "execution_id": execution_id,
                        "work_item_id": id,
                    })
                    .to_string()
                } else {
                    execution_id.clone()
                };
                push(WorkItemHistoryLink {
                    kind: WorkItemHistoryLinkKind::Transcript,
                    label: "Agent run".to_owned(),
                    target,
                });
                if let Some(id) = work_item_id {
                    push(WorkItemHistoryLink {
                        kind: WorkItemHistoryLinkKind::WorkItem,
                        label: "Agent task".to_owned(),
                        target: id.clone(),
                    });
                }
            }
            WorkProvenanceSource::ExternalTracker {
                canonical_id,
                web_url: Some(url),
                ..
            } => {
                push(WorkItemHistoryLink {
                    kind: WorkItemHistoryLinkKind::Origin,
                    label: canonical_id.clone(),
                    target: url.clone(),
                });
            }
            WorkProvenanceSource::DesignDoc {
                path,
                repo_remote_url,
                git_ref,
                web_url,
            } => {
                if let Some(url) = web_url {
                    push(WorkItemHistoryLink {
                        kind: WorkItemHistoryLinkKind::Origin,
                        label: path.clone(),
                        target: url.clone(),
                    });
                } else {
                    let target = if repo_remote_url.is_some() || git_ref.is_some() {
                        serde_json::json!({
                            "path": path,
                            "repo_remote_url": repo_remote_url,
                            "git_ref": git_ref,
                        })
                        .to_string()
                    } else {
                        path.clone()
                    };
                    push(WorkItemHistoryLink {
                        kind: WorkItemHistoryLinkKind::Document,
                        label: path.clone(),
                        target,
                    });
                }
            }
            WorkProvenanceSource::CiBuild { number, url: Some(url) } => {
                push(WorkItemHistoryLink {
                    kind: WorkItemHistoryLinkKind::Origin,
                    label: number.map_or_else(|| "CI build".to_owned(), |n| format!("Build {n}")),
                    target: url.clone(),
                });
            }
            WorkProvenanceSource::Thread {
                thread_id,
                message_id,
                label,
            } => {
                let target = serde_json::json!({
                    "thread_id": thread_id,
                    "message_id": message_id,
                })
                .to_string();
                push(WorkItemHistoryLink {
                    kind: WorkItemHistoryLinkKind::Thread,
                    label: label.clone().unwrap_or_else(|| "Thread".to_owned()),
                    target,
                });
            }
            _ => {}
        }
    }
    links
}
