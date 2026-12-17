//! Cube's public JSON contract, always in the explicitly owned pool.
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde_json::Value;

use crate::NativeHost;
use crate::command::Spec;
use crate::overlay;
use crate::ownership::{Journal, Lease, Record};

impl NativeHost {
    fn cube_json(&self, journal: &Journal, record: &mut Record, args: &[&str]) -> Result<Value> {
        let mut spec = Spec::new(&self.cube, &journal.root, args);
        spec.args.push("--json".into());
        spec.env
            .insert("CUBE_DATA_DIR".into(), record.pool.to_string_lossy().into_owned());
        serde_json::from_str(&self.command(journal, record, spec)?).context("invalid Cube JSON response")
    }

    pub(crate) fn owner_leases(&self, journal: &Journal, record: &mut Record) -> Result<Vec<Lease>> {
        let repo = record.repo.clone();
        let response = self.cube_json(journal, record, &["workspace", "list", "--repo", &repo])?;
        let rows = response["workspaces"]
            .as_array()
            .context("Cube response missing workspaces")?;
        let mut leases = Vec::new();
        for row in rows {
            if let Some(lease) = &record.lease {
                ensure!(
                    row["lease_id"].as_str() != Some(&lease.id) || row["task"].as_str() == Some(&record.owner),
                    "lease owner changed"
                );
            }
            let owned = row["task"].as_str() == Some(&record.owner);
            let previous = row["last_task"].as_str() == Some(&record.owner);
            if !owned && !previous {
                continue;
            }
            let path = PathBuf::from(row["workspace_path"].as_str().context("workspace path missing")?);
            let path = std::fs::canonicalize(path)?;
            ensure!(
                path.starts_with(record.pool.join("workspaces")),
                "workspace outside service pool"
            );
            // Setup failure can release before returning the workspace. Retain
            // its path for survivor verification even with no current lease.
            if previous && !owned {
                ensure!(
                    row["lease_id"].is_null(),
                    "workspace re-leased before cleanup verification"
                );
            }
            if !record.output_roots.contains(&path) {
                record.output_roots.push(path.clone());
            }
            if owned {
                let id = row["lease_id"].as_str().context("owned workspace missing lease id")?;
                leases.push(Lease {
                    id: id.into(),
                    workspace: path,
                });
            }
        }
        journal.save(record)?;
        Ok(leases)
    }

    pub(crate) fn acquire_lease(&self, journal: &Journal, record: &mut Record) -> Result<Lease> {
        let repo = record.repo.clone();
        let owner = record.owner.clone();
        let response = self.cube_json(
            journal,
            record,
            &[
                "workspace",
                "lease",
                &repo,
                "--task",
                &owner,
                "--release-on-setup-failure",
            ],
        )?;
        let row = &response["workspace"];
        let workspace = std::fs::canonicalize(row["workspace_path"].as_str().context("lease path missing")?)?;
        ensure!(
            workspace.starts_with(record.pool.join("workspaces")),
            "lease escaped service pool"
        );
        Ok(Lease {
            id: row["lease_id"].as_str().context("lease id missing")?.into(),
            workspace,
        })
    }

    pub(crate) fn position_source(&self, journal: &Journal, record: &mut Record) -> Result<()> {
        let lease = record.lease.clone().context("missing lease")?;
        let revision = record.revision.clone();
        self.cube_json(
            journal,
            record,
            &[
                "workspace",
                "goto",
                "--workspace",
                lease.workspace.to_str().context("non-UTF8 workspace")?,
                "--revision",
                &revision,
            ],
        )?;
        // Cube creates an empty working-copy child of the requested revision.
        let expression = format!("@ & ({} | children({}))", revision, revision);
        let found = self.command(
            journal,
            record,
            Spec::new(
                &self.jj,
                &lease.workspace,
                &[
                    "log",
                    "--no-graph",
                    "-r",
                    &expression,
                    "-T",
                    "if(empty && !conflict, commit_id, \"\")",
                ],
            ),
        )?;
        ensure!(
            !found.trim().is_empty(),
            "Cube did not position a clean pinned working copy"
        );
        let diff = self.command(
            journal,
            record,
            Spec::new(
                &self.jj,
                &lease.workspace,
                &["diff", "--from", &revision, "--to", "@", "--summary"],
            ),
        )?;
        ensure!(diff.trim().is_empty(), "workspace tree differs from pinned source");
        self.apply_overlay(journal, record, &lease.workspace)?;
        // Only a live supervisor calls heartbeat. Its finite TTL outlasts this
        // job's absolute deadline; watchdog recovery never extends a lease.
        let ttl = ((record.deadline_ms.saturating_sub(crate::ownership::now_ms()) / 1000) + 120).to_string();
        self.cube_json(
            journal,
            record,
            &["workspace", "heartbeat", "--lease", &lease.id, "--ttl-seconds", &ttl],
        )?;
        Ok(())
    }

    fn apply_overlay(&self, journal: &Journal, record: &mut Record, workspace: &Path) -> Result<()> {
        let source = journal.root.join(crate::job::SOURCE_DIR);
        if !source.try_exists()? {
            return Ok(());
        }
        let manifest = overlay::read_manifest(&source)?;
        ensure!(
            manifest
                .base
                .as_ref()
                .is_some_and(|base| base.commit_sha == record.revision),
            "overlay was built against another revision"
        );
        record.overlay_applied = true;
        journal.before(record, "apply uploaded source")?;
        let applied = overlay::apply(&source, workspace, &manifest)?;
        let revision = record.revision.clone();
        // Uploaded files may exceed jj's default size for tracking new files.
        let differing = self.command(
            journal,
            record,
            Spec::new(
                &self.jj,
                workspace,
                &[
                    "--config",
                    "snapshot.max-new-file-size=1073741824",
                    "diff",
                    "--from",
                    &revision,
                    "--to",
                    "@",
                    "--name-only",
                ],
            ),
        )?;
        overlay::reconcile(&applied, &differing, workspace)
    }

    fn discard_overlay(&self, journal: &Journal, record: &mut Record, workspace: &Path) -> Result<()> {
        if !record.overlay_applied {
            return Ok(());
        }
        let source = journal.root.join(crate::job::SOURCE_DIR);
        ensure!(source.try_exists()?, "uploaded source missing during cleanup");
        let manifest = overlay::read_manifest(&source)?;
        journal.before(record, "discard uploaded source")?;
        // Remove applied paths first so ignored files (invisible to jj) and
        // files that replaced directories are gone before restoring.
        overlay::discard_paths(workspace, &manifest)?;
        let revision = record.revision.clone();
        self.command(
            journal,
            record,
            Spec::new(&self.jj, workspace, &["restore", "--from", &revision]),
        )?;
        let diff = self.command(
            journal,
            record,
            Spec::new(
                &self.jj,
                workspace,
                &["diff", "--from", &revision, "--to", "@", "--summary"],
            ),
        )?;
        ensure!(
            diff.trim().is_empty(),
            "workspace still differs from pinned source after discarding overlay: {diff}"
        );
        Ok(())
    }

    pub(crate) fn release_lease(&self, journal: &Journal, record: &mut Record, lease: &Lease) -> Result<()> {
        self.discard_overlay(journal, record, &lease.workspace)?;
        let response = self.cube_json(
            journal,
            record,
            &[
                "workspace",
                "release",
                "--lease",
                &lease.id,
                "--force-reset",
                "--reason",
                "capture-cleanup",
            ],
        )?;
        let report = &response["processes"];
        ensure!(
            report.is_object() && report["error"].is_null(),
            "Cube cleanup report missing or failed: {report}"
        );
        for field in ["survivors", "unknown_cwd"] {
            ensure!(
                report[field].as_array().is_some_and(Vec::is_empty),
                "Cube cleanup {field}: {}",
                report[field]
            );
        }
        ensure!(
            response["workspace"]["lease_id"].is_null(),
            "Cube release retained lease"
        );
        ensure!(
            response["preserved_unpushed_work"].as_bool() == Some(false),
            "Cube release preserved unpushed work: {response}"
        );
        ensure!(
            response["reset_failed"].as_bool() == Some(false),
            "Cube release failed to reset workspace: {response}"
        );
        Ok(())
    }
}
