//! Network and infrastructure failures: the durable half of verifying one
//! before anything is done about it (design 2.10 of
//! `tools/boss/docs/designs/task-persistence-parking-and-autonomous-progression.md`).
//!
//! A stuck item whose work failed with a connection timeout, a DNS error, a
//! reset, a remote-execution `UNAVAILABLE` or an unreachable GitHub or model
//! API is not handed to a progression agent to guess at. The progression
//! sweep's network gate (`boss_progression_network_gate`)
//! probes live conditions from the host the work ran on and acts on the
//! result itself. This module is what that gate reads and writes:
//!
//! - **What to verify.** [`WorkDb::progression_network_candidates`] lists the
//!   progression candidates with the recorded text of each one's latest
//!   failure and the host it ran on. Recognising a network failure in that
//!   text is the gate's job (it only triggers a probe); nothing here matches
//!   error strings.
//! - **One probe per host and endpoint.** `network_probe_results` keeps the
//!   latest probe of each endpoint from each host, so every item waiting on an
//!   endpoint shares one result, and the count of consecutive failures the
//!   gate spaces its re-probes by.
//! - **What was decided, per item.** `progression_network_items` holds one row
//!   per item: the failure, the verdict, the probe evidence, and the retries
//!   spent. It is the evidence "recorded on the item", the retry budget's
//!   counter, and (grouped by host and endpoint) the source of the two
//!   signals the engine raises: one per degraded host, one per unreachable
//!   endpoint, however many items each holds.
//!
//! ## The three outcomes
//!
//! - **Transient** ([`WorkDb::retry_transient_network_failure`]): the item is
//!   restarted the way a progression `redispatch` restarts it, within a
//!   per-item budget and a backoff, and the evidence is written into the
//!   brief the next worker reads. No repair work is filed.
//! - **Host network degraded** and **endpoint outage**
//!   ([`WorkDb::hold_for_network`]): the item is held. Nothing is retried and
//!   nothing is filed for it; the row keeps it out of the agent pool and
//!   feeds the signal. A later pass that finds the endpoint reachable turns
//!   the hold into a retry.
//! - **Budget spent** ([`WorkDb::escalate_network_failure`]): the engine asks
//!   the owner one question on the item, with the evidence, through the
//!   escalation ladder (`progression_ladder`). "Keep trying" hands the
//!   retries back.
//!
//! The budget counts retries since work on the item last **completed**, the
//! same reset the redispatch bound and the ladder's episode use.

use crate::*;
use boss_protocol::ProposalKind;

pub(crate) const MIGRATION_ID: &str = "20261130_2100_progression_network_verification";

/// `created_via` of work the engine starts to retry a failure it verified as
/// transient. It carries the progression prefix so the churn guard's window,
/// the create budget and the usage report all count it as progression's.
pub const CREATED_VIA_NETWORK_RETRY: &str = "progression:network_retry";

/// The stuck kinds whose evidence is a failed run of the item's own work on a
/// Boss host, which is what a probe from that host can verify: a dispatch
/// failure, a failed worker (including a failed revision on a green PR), a
/// retired spawning attempt, and a failed execution or worker recovery. A red
/// required check (`S6`) failed on a CI machine and a conflict or dependency
/// is not a network failure at all, so those never reach the gate.
const GATED_STUCK_KINDS: &[&str] = &[
    "S1_dispatch_failure",
    "S2_churn_guard",
    "S3_deliberate_park",
    "S7_worker_failed",
    "S9_execution_recovery",
    "S10_retired_attempt",
    "S13_revision_chain",
    "S14_worker_recovery",
];

/// Heading of the note a retry leaves in the item's description, so the next
/// worker knows the earlier failure was checked and has passed.
const RETRY_NOTE_HEADING: &str = "## Progression note (network verification)";

/// Create `network_probe_results` and `progression_network_items`.
pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS network_probe_results (
            host_id TEXT NOT NULL,
            endpoint TEXT NOT NULL,
            probed_at INTEGER NOT NULL,
            reachable INTEGER NOT NULL,
            consecutive_failures INTEGER NOT NULL DEFAULT 0,
            evidence_json TEXT NOT NULL,
            PRIMARY KEY (host_id, endpoint)
         );
         CREATE TABLE IF NOT EXISTS progression_network_items (
            work_item_id TEXT PRIMARY KEY,
            execution_id TEXT NOT NULL,
            host_id TEXT NOT NULL,
            endpoint TEXT NOT NULL DEFAULT '',
            failure_class TEXT NOT NULL,
            failure_excerpt TEXT NOT NULL,
            verdict TEXT NOT NULL,
            active INTEGER NOT NULL DEFAULT 1,
            evidence TEXT NOT NULL DEFAULT '',
            retries_used INTEGER NOT NULL DEFAULT 0,
            last_retry_at INTEGER,
            next_retry_at INTEGER,
            held_since INTEGER NOT NULL,
            first_seen_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS progression_network_items_active
            ON progression_network_items(active, verdict, host_id, endpoint);",
    )?;
    Ok(())
}

/// What the engine concluded about one item's network failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NetworkVerdict {
    /// The failing endpoint answered: the failure has passed.
    Transient,
    /// Nothing is reachable from the host: its network is the problem.
    HostNetworkDegraded,
    /// The endpoint is unreachable while the host reaches everything else.
    EndpointOutage,
    /// No probe could be run from the host the work ran on.
    Unverified,
    /// The retry budget is spent and the owner has been asked.
    Escalated,
}

impl NetworkVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            NetworkVerdict::Transient => "transient",
            NetworkVerdict::HostNetworkDegraded => "host_network_degraded",
            NetworkVerdict::EndpointOutage => "endpoint_outage",
            NetworkVerdict::Unverified => "unverified",
            NetworkVerdict::Escalated => "escalated",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        [
            NetworkVerdict::Transient,
            NetworkVerdict::HostNetworkDegraded,
            NetworkVerdict::EndpointOutage,
            NetworkVerdict::Unverified,
            NetworkVerdict::Escalated,
        ]
        .into_iter()
        .find(|verdict| verdict.as_str() == value)
    }
}

/// The recorded text of a candidate's latest failure, and where it ran.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct NetworkFailureEvidence {
    /// The latest finished work execution of the item: the run that failed.
    /// Empty when the failure is a dispatch that never produced an execution.
    pub execution_id: String,
    /// `work_runs.host_id` of that execution's latest run (`local` for the
    /// engine's own machine).
    pub host_id: String,
    /// The workspace that run built in, when it recorded one: where the Bazel
    /// configuration the failed build used can be read.
    pub workspace_path: Option<String>,
    /// `work_executions.driver` of a launched execution (`model` set): which
    /// agent runtime ran it, and so which model API a failure that names no
    /// host was talking to. Allocated-but-unlaunched rows keep this empty;
    /// they never talked to a model API.
    pub driver: Option<String>,
    /// Everything recorded about why it failed: the execution's error, the
    /// item's block and dispatch-failure detail, and what the worker declared.
    pub text: String,
}

/// One progression candidate as the network gate sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkCandidate {
    pub work_item_id: String,
    pub stuck_kind: String,
    /// `None` when the item's stuck kind is not a failed run of its own work,
    /// or it has no finished execution: nothing a probe could verify.
    pub evidence: Option<NetworkFailureEvidence>,
}

/// The latest probe of one endpoint from one host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredNetworkProbe {
    pub probed_at: i64,
    pub reachable: bool,
    /// Probes in a row that found it unreachable, this one included.
    pub consecutive_failures: u32,
    pub evidence_json: String,
}

/// What the gate observed about one item on one pass.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct NetworkObservation {
    pub work_item_id: String,
    /// The failed execution whose failure was verified.
    pub execution_id: String,
    pub host_id: String,
    /// The endpoint the failure named; empty when it named none.
    #[builder(default)]
    pub endpoint: String,
    pub failure_class: String,
    pub failure_excerpt: String,
    /// The probe results, in words a reader can check the verdict against.
    pub evidence: String,
    /// Epoch seconds of the pass.
    pub now: i64,
}

/// What became of a verified-transient failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkRetryOutcome {
    /// The item was restarted; `attempt` of `budget` retries are now spent.
    Retried {
        execution_id: String,
        attempt: u32,
        budget: u32,
    },
    /// The backoff since the last retry has not elapsed.
    Waiting { until_epoch_s: i64 },
    /// Every retry is spent: escalate rather than retry again.
    BudgetExhausted { retries_used: u32 },
    /// The item cannot be restarted by the engine (the owner holds it, work is
    /// already live, its PR is closed): the reason, for the agent that takes it.
    NotRestartable { reason: String },
}

/// Which signal the engine raises, once, for everything held behind it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NetworkSignalKind {
    HostNetworkDegraded,
    EndpointOutage,
}

/// One raised signal: a degraded host, or an endpoint that is down while the
/// host's network is healthy. Derived by grouping the held items, so there is
/// exactly one per host, or per host and endpoint, however many items wait.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct NetworkSignal {
    pub kind: NetworkSignalKind,
    pub host_id: String,
    /// The endpoint that is down; empty for a degraded host.
    pub endpoint: String,
    /// Items held behind this signal.
    pub waiting_items: usize,
    /// Epoch seconds the first of them was held.
    pub since_epoch_s: i64,
    /// The latest probe evidence among them.
    pub evidence: String,
}

/// The engine's record of one item's network failure, for the progression
/// brief and for anyone reading the item's history.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct NetworkItemRecord {
    pub verdict: NetworkVerdict,
    /// The item's current stuck evidence is this failure. `false` once the
    /// item moved on (it was retried, or failed some other way since).
    pub active: bool,
    pub host_id: String,
    pub endpoint: String,
    pub failure_class: String,
    pub failure_excerpt: String,
    pub evidence: String,
    #[builder(default)]
    pub retries_used: u32,
    pub next_retry_at: Option<i64>,
    pub updated_at: i64,
}

fn upsert_item(conn: &Connection, observation: &NetworkObservation, verdict: NetworkVerdict) -> Result<()> {
    conn.execute(
        "INSERT INTO progression_network_items
             (work_item_id, execution_id, host_id, endpoint, failure_class, failure_excerpt, verdict, active,
              evidence, held_since, first_seen_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8, ?9, ?9, ?9)
         ON CONFLICT(work_item_id) DO UPDATE SET
             held_since = CASE WHEN progression_network_items.active = 1
                                AND progression_network_items.verdict = excluded.verdict
                                AND progression_network_items.host_id = excluded.host_id
                                AND progression_network_items.endpoint = excluded.endpoint
                               THEN progression_network_items.held_since ELSE excluded.held_since END,
             execution_id = excluded.execution_id, host_id = excluded.host_id, endpoint = excluded.endpoint,
             failure_class = excluded.failure_class, failure_excerpt = excluded.failure_excerpt,
             verdict = excluded.verdict, active = 1, evidence = excluded.evidence,
             updated_at = excluded.updated_at",
        params![
            observation.work_item_id,
            observation.execution_id,
            observation.host_id,
            observation.endpoint,
            observation.failure_class,
            observation.failure_excerpt,
            verdict.as_str(),
            observation.evidence,
            observation.now,
        ],
    )?;
    Ok(())
}

/// Hand back the retries an item had spent. Called when the owner answers
/// "keep trying" to the question the spent budget produced.
pub(crate) fn reset_retries(conn: &Connection, work_item_id: &str) -> Result<()> {
    conn.execute(
        "UPDATE progression_network_items
         SET retries_used = 0, last_retry_at = NULL, next_retry_at = NULL
         WHERE work_item_id = ?1",
        [work_item_id],
    )?;
    Ok(())
}

/// The item's record while its current stuck evidence is a network failure.
pub(crate) fn active_record(conn: &Connection, work_item_id: &str) -> Result<Option<NetworkItemRecord>> {
    Ok(read_record(conn, work_item_id)?.filter(|record| record.active))
}

fn read_record(conn: &Connection, work_item_id: &str) -> Result<Option<NetworkItemRecord>> {
    let row = conn
        .query_row(
            "SELECT verdict, active, host_id, endpoint, failure_class, failure_excerpt, evidence, retries_used,
                    next_retry_at, updated_at
             FROM progression_network_items WHERE work_item_id = ?1",
            [work_item_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    NetworkItemRecord {
                        verdict: NetworkVerdict::Unverified,
                        active: row.get(1)?,
                        host_id: row.get(2)?,
                        endpoint: row.get(3)?,
                        failure_class: row.get(4)?,
                        failure_excerpt: row.get(5)?,
                        evidence: row.get(6)?,
                        retries_used: row.get(7)?,
                        next_retry_at: row.get(8)?,
                        updated_at: row.get(9)?,
                    },
                ))
            },
        )
        .optional()?;
    row.map(|(verdict, record)| {
        Ok(NetworkItemRecord {
            verdict: NetworkVerdict::parse(&verdict)
                .with_context(|| format!("unknown network verdict `{verdict}` on {work_item_id}"))?,
            ..record
        })
    })
    .transpose()
}

/// Whether work on `item` completed after `since`: the event that starts a
/// fresh retry budget.
fn work_completed_since(conn: &Connection, item: &str, since: i64) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM work_executions x
                       WHERE x.work_item_id = ?1 AND x.kind <> 'progression' AND x.status = 'completed'
                         AND CAST(COALESCE(x.finished_at, x.created_at) AS INTEGER) >= ?2)",
        params![item, since],
        |row| row.get(0),
    )?)
}

/// What the worker of `execution_id` declared when it stopped: the summary of
/// a `done --outcome blocked`, the reason of a `blocked` proposal.
fn declared_blocker_text(conn: &Connection, execution_id: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT kind, payload_json FROM worker_proposals
         WHERE execution_id = ?1 AND state = 'applied' AND kind IN (?2, ?3)
         ORDER BY created_at, id",
    )?;
    let rows = stmt
        .query_map(
            params![
                execution_id,
                ProposalKind::RunDone.as_str(),
                ProposalKind::Blocked.as_str()
            ],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut words = Vec::new();
    for (kind, payload) in rows {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&payload) else {
            continue;
        };
        if kind == ProposalKind::RunDone.as_str() && value["outcome"] != "blocked" {
            continue;
        }
        for field in ["summary", "reason"] {
            if let Some(text) = value[field].as_str().filter(|text| !text.trim().is_empty()) {
                words.push(text.to_owned());
            }
        }
    }
    Ok(words)
}

/// Gap, in seconds, within which a dispatch failure and an execution's finish
/// are the same failure rather than two in order.
const DISPATCH_ORDER_SLACK_SECS: i64 = 1;

/// `description` with the retry note replaced by `note` (or appended).
fn with_retry_note(description: &str, note: &str) -> String {
    let kept = match description.find(RETRY_NOTE_HEADING) {
        Some(start) => {
            let after = start + RETRY_NOTE_HEADING.len();
            let rest = description[after..]
                .find("\n## ")
                .map_or("", |next| &description[after + next..]);
            format!("{}{}", description[..start].trim_end(), rest)
        }
        None => description.trim_end().to_owned(),
    };
    format!("{kept}\n\n{RETRY_NOTE_HEADING}\n\n{}\n", note.trim())
}

/// Every current progression candidate with its latest failure evidence;
/// see [`WorkDb::progression_network_candidates`].
pub(crate) fn network_candidates_sql() -> String {
    let error = crate::progression_candidates::execution_error_sql("x");
    format!(
        "SELECT c.work_item_id, c.stuck_kind, COALESCE(t.blocked_detail, ''),
                COALESCE(t.dispatch_failed_error, ''), x.id, {error},
                COALESCE((SELECT r.host_id FROM work_runs r WHERE r.execution_id = x.id
                          ORDER BY r.created_at DESC, r.id DESC LIMIT 1), 'local'),
                CAST(COALESCE(x.finished_at, x.created_at, '0') AS INTEGER),
                CAST(COALESCE(NULLIF(t.dispatch_failed_at, ''), '0') AS INTEGER),
                NULLIF(x.workspace_path, ''),
                CASE WHEN x.model IS NOT NULL AND x.model != '' THEN NULLIF(x.driver, '') END
         FROM progression_candidates c
         JOIN tasks t ON t.id = c.work_item_id
         LEFT JOIN work_executions x ON x.id = (
             SELECT e.id FROM work_executions e
             WHERE e.work_item_id = c.work_item_id AND e.kind <> 'progression'
               AND e.status IN ('completed', 'failed', 'abandoned', 'cancelled', 'orphaned')
             ORDER BY CAST(e.created_at AS INTEGER) DESC, e.rowid DESC LIMIT 1)
         ORDER BY c.stuck_since ASC, c.work_item_id ASC"
    )
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Every current progression candidate, with the recorded text of its
    /// latest failure when its stuck kind is a failed run of its own work.
    ///
    /// The list is the gate's whole view of a pass: a candidate it returns
    /// with no evidence is one the gate has nothing to verify about, and a
    /// candidate that appears only after this read waits for the next pass
    /// rather than reaching an agent unexamined.
    pub fn progression_network_candidates(&self) -> Result<Vec<NetworkCandidate>> {
        // Evaluates the candidate predicate over every open task: read on an
        // independent connection so the shared one stays free for writers.
        let reader = self.reader()?;
        let conn = reader.connect()?;
        let mut stmt = conn.prepare(&network_candidates_sql())?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, i64>(7)?,
                    row.get::<_, i64>(8)?,
                    row.get::<_, Option<String>>(9)?,
                    row.get::<_, Option<String>>(10)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut candidates = Vec::with_capacity(rows.len());
        for (
            work_item_id,
            stuck_kind,
            blocked_detail,
            dispatch_error,
            execution_id,
            error,
            host_id,
            finished_at,
            dispatch_failed_at,
            workspace_path,
            driver,
        ) in rows
        {
            let gated = GATED_STUCK_KINDS.contains(&stuck_kind.as_str());
            // A dispatch that failed clearly after the latest finished
            // execution is the failure on record, and that execution's error
            // says nothing about it. An item bounced before any execution
            // finished has only the dispatch error to verify. Both stamps are
            // whole seconds and a pre-start failure writes them one after the
            // other, so a gap of one second or less is the same failure and
            // keeps the execution's own evidence.
            let dispatch_is_latest = !dispatch_error.trim().is_empty()
                && (execution_id.is_none()
                    || finished_at.saturating_add(DISPATCH_ORDER_SLACK_SECS) < dispatch_failed_at);
            let evidence = match execution_id {
                _ if !gated => None,
                _ if dispatch_is_latest => {
                    let mut parts = vec![blocked_detail, dispatch_error];
                    parts.retain(|part| !part.trim().is_empty());
                    Some(
                        NetworkFailureEvidence::builder()
                            .execution_id("")
                            // Where the latest execution ran when there is
                            // one; the engine's own machine only when nothing
                            // ran.
                            .host_id(if execution_id.is_some() {
                                host_id
                            } else {
                                "local".to_owned()
                            })
                            .maybe_driver(execution_id.is_some().then_some(driver).flatten())
                            .text(parts.join("\n"))
                            .build(),
                    )
                }
                Some(execution_id) => {
                    let mut parts = vec![error.unwrap_or_default(), blocked_detail, dispatch_error];
                    parts.extend(declared_blocker_text(&conn, &execution_id)?);
                    parts.retain(|part| !part.trim().is_empty());
                    Some(
                        NetworkFailureEvidence::builder()
                            .execution_id(execution_id)
                            .host_id(host_id)
                            .maybe_workspace_path(workspace_path)
                            .maybe_driver(driver)
                            .text(parts.join("\n"))
                            .build(),
                    )
                }
                None => None,
            };
            candidates.push(NetworkCandidate {
                work_item_id,
                stuck_kind,
                evidence,
            });
        }
        Ok(candidates)
    }

    /// The latest stored probe of `endpoint` from `host_id`, if any.
    pub fn network_probe_result(&self, host_id: &str, endpoint: &str) -> Result<Option<StoredNetworkProbe>> {
        let conn = self.connect()?;
        Ok(conn
            .query_row(
                "SELECT probed_at, reachable, consecutive_failures, evidence_json FROM network_probe_results
                 WHERE host_id = ?1 AND endpoint = ?2",
                params![host_id, endpoint],
                |row| {
                    Ok(StoredNetworkProbe {
                        probed_at: row.get(0)?,
                        reachable: row.get(1)?,
                        consecutive_failures: row.get(2)?,
                        evidence_json: row.get(3)?,
                    })
                },
            )
            .optional()?)
    }

    /// Store a fresh probe of `endpoint` from `host_id`, replacing the last
    /// one, and return it with its updated run of consecutive failures.
    pub fn record_network_probe(
        &self,
        host_id: &str,
        endpoint: &str,
        reachable: bool,
        evidence_json: &str,
        now: i64,
    ) -> Result<StoredNetworkProbe> {
        let conn = self.connect()?;
        let consecutive_failures: u32 = conn.query_row(
            "INSERT INTO network_probe_results (host_id, endpoint, probed_at, reachable, consecutive_failures,
                                                evidence_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(host_id, endpoint) DO UPDATE SET
                 probed_at = excluded.probed_at, reachable = excluded.reachable,
                 evidence_json = excluded.evidence_json,
                 consecutive_failures = CASE WHEN excluded.reachable = 1 THEN 0
                                             ELSE network_probe_results.consecutive_failures + 1 END
             RETURNING consecutive_failures",
            params![host_id, endpoint, now, reachable, u32::from(!reachable), evidence_json],
            |row| row.get(0),
        )?;
        Ok(StoredNetworkProbe {
            probed_at: now,
            reachable,
            consecutive_failures,
            evidence_json: evidence_json.to_owned(),
        })
    }

    /// Record that `observation`'s item is held behind `verdict`: a degraded
    /// host, an endpoint outage, or a failure no probe could verify. Nothing
    /// is started and nothing is filed; the row is the hold and the evidence.
    pub fn hold_for_network(&self, observation: &NetworkObservation, verdict: NetworkVerdict) -> Result<()> {
        let conn = self.connect()?;
        upsert_item(&conn, observation, verdict)
    }

    /// Retry an item whose failure was verified as transient: restart it the
    /// way a progression `redispatch` does, if its retry budget and backoff
    /// allow, and leave the evidence in the brief its next worker reads.
    ///
    /// `budget` retries are allowed since work on the item last completed;
    /// `delay_after(n)` is the wait, in seconds, before the retry that follows
    /// the `n`th. The checks, the restart and the count share one transaction,
    /// so two passes cannot both spend the same retry.
    pub fn retry_transient_network_failure(
        &self,
        observation: &NetworkObservation,
        budget: u32,
        delay_after: &dyn Fn(u32) -> i64,
        pr_checker: &dyn PrStateChecker,
    ) -> Result<NetworkRetryOutcome> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let item_id = observation.work_item_id.as_str();
        let now = observation.now;
        upsert_item(&tx, observation, NetworkVerdict::Transient)?;
        let (mut retries_used, last_retry_at, mut next_retry_at): (u32, Option<i64>, Option<i64>) = tx.query_row(
            "SELECT retries_used, last_retry_at, next_retry_at FROM progression_network_items
             WHERE work_item_id = ?1",
            [item_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        if let Some(last_retry_at) = last_retry_at
            && work_completed_since(&tx, item_id, last_retry_at)?
        {
            reset_retries(&tx, item_id)?;
            retries_used = 0;
            next_retry_at = None;
        }
        if retries_used >= budget {
            tx.commit()?;
            return Ok(NetworkRetryOutcome::BudgetExhausted { retries_used });
        }
        if let Some(until_epoch_s) = next_retry_at.filter(|until| now < *until) {
            tx.commit()?;
            return Ok(NetworkRetryOutcome::Waiting { until_epoch_s });
        }
        let task = match query_task(&tx, item_id)? {
            Some(task) if task.deleted_at.is_none() && !task.status.is_terminal() => task,
            _ => {
                tx.commit()?;
                return Ok(NetworkRetryOutcome::NotRestartable {
                    reason: format!("{item_id} is no longer an open task"),
                });
            }
        };

        let attempt = retries_used + 1;
        let verb = ProposalKind::Redispatch;
        let mut pending = PendingEvents::new();
        tx.execute_batch("SAVEPOINT network_retry")?;
        let restarted = (|| -> crate::progression_verbs::VerbResult<WorkExecution> {
            crate::progression_verbs::refuse_restart_holds(&tx, &task, verb)?;
            let note = format!(
                "The previous attempt at this work failed with a network or infrastructure error:\n\n\
                 > {excerpt}\n\n\
                 Boss checked current conditions from the host that attempt ran on, and the failure has passed:\n\n\
                 {evidence}\n\n\
                 This is automatic retry {attempt} of {budget}. Do not treat the earlier error as a standing \
                 blocker. If the same error happens again, stop and report it with its exact text and the \
                 endpoint it names.",
                excerpt = observation.failure_excerpt,
                evidence = observation.evidence,
            );
            let description = with_retry_note(&task.description, &note);
            // A description the guard will not take is left as it is: the
            // evidence is on the item's network record either way.
            if crate::description_guard::validate_description_update(&task.description, &description, false).is_ok() {
                tx.execute(
                    "UPDATE tasks SET description = ?2, updated_at = ?3 WHERE id = ?1",
                    params![item_id, description, now_string()],
                )?;
            }
            crate::progression_verbs::restart_item(
                &tx,
                &mut pending,
                &task,
                CREATED_VIA_NETWORK_RETRY,
                pr_checker,
                verb,
            )
        })();
        match restarted {
            Ok(execution) => {
                tx.execute_batch("RELEASE network_retry")?;
                tx.execute(
                    "UPDATE progression_network_items
                     SET retries_used = ?2, last_retry_at = ?3, next_retry_at = ?4, active = 0
                     WHERE work_item_id = ?1",
                    params![item_id, attempt, now, now.saturating_add(delay_after(attempt).max(0))],
                )?;
                commit_and_publish(tx, pending, self.event_bus())?;
                Ok(NetworkRetryOutcome::Retried {
                    execution_id: execution.id,
                    attempt,
                    budget,
                })
            }
            Err(crate::progression_verbs::VerbError::Refused(refusal)) => {
                tx.execute_batch("ROLLBACK TO network_retry; RELEASE network_retry")?;
                tx.commit()?;
                Ok(NetworkRetryOutcome::NotRestartable {
                    reason: refusal.to_string(),
                })
            }
            Err(crate::progression_verbs::VerbError::Internal(error)) => Err(error),
        }
    }

    /// Ask the owner about an item whose transient-failure retries are spent:
    /// one question on the item, through the escalation ladder, with the
    /// failure and the probe evidence as its details. The item waits on the
    /// answer like any other asked item, so no further retry or question
    /// follows until the owner chooses.
    pub fn escalate_network_failure(
        &self,
        observation: &NetworkObservation,
        retries_used: u32,
    ) -> Result<crate::progression_ladder::LadderQuestion> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();
        upsert_item(&tx, observation, NetworkVerdict::Escalated)?;
        let endpoint = match observation.endpoint.as_str() {
            "" => "no endpoint the failure named could be determined".to_owned(),
            endpoint => format!("endpoint `{endpoint}`"),
        };
        let execution = match observation.execution_id.as_str() {
            "" => "the failed dispatch".to_owned(),
            id => format!("execution {id}"),
        };
        let details = format!(
            "The failure, as recorded on {execution} (host `{host}`, {endpoint}):\n{excerpt}\n\
             Automatic retries spent: {retries_used}.\n\
             The latest check from that host:\n{evidence}",
            host = observation.host_id,
            excerpt = observation.failure_excerpt,
            evidence = observation.evidence,
        );
        let question = crate::progression_ladder::file_question_with_details(
            &tx,
            &mut pending,
            &observation.work_item_id,
            crate::progression_ladder::LadderReason::NetworkRetryBudget,
            Some(&details),
        )?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(question)
    }

    /// End a pass: every record whose item was not among this pass's network
    /// failures (`active_items`) stops counting as held, and records of items
    /// that are finished or gone are dropped. An item leaves the list when it
    /// was retried, parked, asked about, or failed some other way since.
    pub fn settle_network_items(&self, active_items: &HashSet<String>) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let held: Vec<String> = {
            let mut stmt = tx.prepare("SELECT work_item_id FROM progression_network_items WHERE active = 1")?;
            stmt.query_map([], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?
        };
        for item in held.iter().filter(|item| !active_items.contains(*item)) {
            // A progression agent minted for an item the gate cleared is still
            // assessing this failure. Its pass drops out of the candidates
            // while the agent runs, and the record must keep refusing the
            // repair and restart verbs until it is done.
            let assessed: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM work_executions x
                               WHERE x.work_item_id = ?1 AND x.kind = 'progression'
                                 AND x.status IN ('queued', 'ready', 'claimed', 'running', 'waiting_human',
                                                  'waiting_dependency'))",
                [item],
                |row| row.get(0),
            )?;
            if assessed {
                continue;
            }
            tx.execute(
                "UPDATE progression_network_items SET active = 0 WHERE work_item_id = ?1",
                [item],
            )?;
        }
        tx.execute(
            "DELETE FROM progression_network_items
             WHERE work_item_id NOT IN (SELECT id FROM tasks WHERE deleted_at IS NULL
                                                             AND status NOT IN ('done', 'archived'))",
            [],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// The signals to raise right now: one per host whose network is
    /// degraded, and one per endpoint that is down from a host whose network
    /// is healthy, each with the number of items held behind it.
    pub fn progression_network_signals(&self) -> Result<Vec<NetworkSignal>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT verdict, host_id, endpoint, held_since, evidence FROM progression_network_items
             WHERE active = 1 AND verdict IN (?1, ?2)
             ORDER BY updated_at ASC, work_item_id ASC",
        )?;
        let rows = stmt
            .query_map(
                params![
                    NetworkVerdict::HostNetworkDegraded.as_str(),
                    NetworkVerdict::EndpointOutage.as_str()
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut signals: Vec<NetworkSignal> = Vec::new();
        for (verdict, host_id, endpoint, held_since, evidence) in rows {
            // A degraded host is one signal whatever its items were reaching for.
            let (kind, endpoint) = if verdict == NetworkVerdict::HostNetworkDegraded.as_str() {
                (NetworkSignalKind::HostNetworkDegraded, String::new())
            } else {
                (NetworkSignalKind::EndpointOutage, endpoint)
            };
            match signals
                .iter_mut()
                .find(|signal| signal.kind == kind && signal.host_id == host_id && signal.endpoint == endpoint)
            {
                Some(signal) => {
                    signal.waiting_items += 1;
                    signal.since_epoch_s = signal.since_epoch_s.min(held_since);
                    signal.evidence = evidence;
                }
                None => signals.push(NetworkSignal {
                    kind,
                    host_id,
                    endpoint,
                    waiting_items: 1,
                    since_epoch_s: held_since,
                    evidence,
                }),
            }
        }
        signals.sort_by(|a, b| (a.kind as u8, &a.host_id, &a.endpoint).cmp(&(b.kind as u8, &b.host_id, &b.endpoint)));
        Ok(signals)
    }

    /// The engine's record of `work_item_id`'s network failure, if it has one.
    pub fn progression_network_record(&self, work_item_id: &str) -> Result<Option<NetworkItemRecord>> {
        let conn = self.connect()?;
        read_record(&conn, work_item_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{create_test_chore_manual, create_test_product, open_db};
    use boss_protocol::{CreateExecutionInput, ExecutionKind, ExecutionStatus, WorkItem};

    const ERROR: &str = "bazel test //... exited 34: Failed to query remote execution capabilities: connection \
                         timed out after 30000 ms";

    struct Fx {
        _dir: tempfile::TempDir,
        db: WorkDb,
        product: String,
        checker: FakePrStateChecker,
    }

    fn fx() -> Fx {
        let (dir, db) = open_db();
        let product = create_test_product(&db).id;
        Fx {
            _dir: dir,
            db,
            product,
            checker: FakePrStateChecker::always(PrOpenState::Open),
        }
    }

    impl Fx {
        fn sql(&self, sql: &str, params: impl rusqlite::Params) {
            self.db.connect().unwrap().execute(sql, params).unwrap();
        }

        /// A chore whose worker failed with `error` `hours` ago and that has
        /// sat `blocked: worker_failed` since.
        fn failed(&self, name: &str, error: &str, hours: i64) -> (String, String) {
            let id = create_test_chore_manual(&self.db, &self.product, name).id;
            let execution = self.fail_run(&id, error);
            self.sql(
                "UPDATE tasks SET status = 'blocked', blocked_reason = 'worker_failed' WHERE id = ?1",
                [&id],
            );
            self.sql(
                "UPDATE task_status_audit SET changed_at = CAST(changed_at AS INTEGER) - ?2 WHERE work_item_id = ?1",
                params![id, hours * 3600],
            );
            (id, execution)
        }

        fn fail_run(&self, item: &str, error: &str) -> String {
            let execution = self
                .db
                .create_execution(
                    CreateExecutionInput::builder()
                        .work_item_id(item)
                        .kind(ExecutionKind::ChoreImplementation)
                        .status(ExecutionStatus::Failed)
                        .build(),
                )
                .unwrap();
            self.sql(
                "UPDATE work_executions SET last_error = ?2, finished_at = created_at WHERE id = ?1",
                params![execution.id, error],
            );
            execution.id
        }

        fn task(&self, id: &str) -> Task {
            match self.db.get_work_item(id).unwrap() {
                WorkItem::Task(task) | WorkItem::Chore(task) => task,
                other => panic!("{id} is not a task: {other:?}"),
            }
        }

        fn observation(&self, item: &str, execution: &str, endpoint: &str, now: i64) -> NetworkObservation {
            NetworkObservation::builder()
                .work_item_id(item)
                .execution_id(execution)
                .host_id("local")
                .endpoint(endpoint)
                .failure_class("remote_execution")
                .failure_excerpt(ERROR)
                .evidence(format!("{endpoint} is reachable: TCP connect 3/3 succeeded"))
                .now(now)
                .build()
        }

        fn retry(&self, observation: &NetworkObservation) -> NetworkRetryOutcome {
            self.db
                .retry_transient_network_failure(observation, 2, &|used| i64::from(used) * 600, &self.checker)
                .unwrap()
        }
    }

    const ENDPOINT: &str = "grpc://hub.example.net:8980";

    #[test]
    fn candidates_carry_the_latest_failure_text_and_host_for_failed_work_only() {
        let fx = fx();
        let (failed, execution) = fx.failed("Failed on the network", ERROR, 3);
        let conflicted = create_test_chore_manual(&fx.db, &fx.product, "Conflicted").id;
        fx.fail_run(&conflicted, ERROR);
        fx.sql(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'merge_conflict' WHERE id = ?1",
            [&conflicted],
        );
        fx.sql(
            "UPDATE task_status_audit SET changed_at = CAST(changed_at AS INTEGER) - 10800 WHERE work_item_id = ?1",
            [&conflicted],
        );

        let candidates = fx.db.progression_network_candidates().unwrap();

        let of = |id: &str| candidates.iter().find(|c| c.work_item_id == id).expect("a candidate");
        let evidence = of(&failed).evidence.clone().expect("failed work has evidence");
        assert_eq!(evidence.execution_id, execution);
        assert_eq!(evidence.host_id, "local");
        assert!(evidence.text.contains("remote execution capabilities"), "{evidence:?}");
        // A conflict is not a failed run of the item's work: nothing to verify.
        assert_eq!(of(&conflicted).stuck_kind, "S5_merge_conflict");
        assert_eq!(of(&conflicted).evidence, None);
    }

    #[test]
    fn a_dispatch_that_failed_before_any_execution_finished_is_verified_from_its_own_error() {
        let fx = fx();
        let item = create_test_chore_manual(&fx.db, &fx.product, "Clone failed").id;
        fx.sql(
            "UPDATE tasks SET dispatch_failed_reason = 'clone_failed',
                    dispatch_failed_error = 'fatal: Could not resolve host: github.com',
                    dispatch_failed_at = '5000' WHERE id = ?1",
            [&item],
        );
        fx.sql(
            "UPDATE task_status_audit SET changed_at = CAST(changed_at AS INTEGER) - 10800 WHERE work_item_id = ?1",
            [&item],
        );

        let candidates = fx.db.progression_network_candidates().unwrap();

        let candidate = candidates.iter().find(|c| c.work_item_id == item).expect("a candidate");
        assert_eq!(candidate.stuck_kind, "S1_dispatch_failure");
        let evidence = candidate.evidence.clone().expect("the dispatch error is the evidence");
        assert!(
            evidence.text.contains("Could not resolve host: github.com"),
            "{evidence:?}"
        );
        assert_eq!(
            (evidence.execution_id.as_str(), evidence.host_id.as_str()),
            ("", "local")
        );
    }

    #[test]
    fn an_older_execution_does_not_supply_the_evidence_for_a_later_dispatch_failure() {
        let fx = fx();
        let (item, _) = fx.failed("Failed, then failed to dispatch", ERROR, 3);
        fx.sql(
            "UPDATE tasks SET status = 'todo', blocked_reason = NULL, dispatch_failed_reason = 'clone_failed',
                    dispatch_failed_error = 'fatal: Could not resolve host: github.com',
                    dispatch_failed_at = '99999999999' WHERE id = ?1",
            [&item],
        );
        fx.sql(
            "UPDATE task_status_audit SET changed_at = CAST(changed_at AS INTEGER) - 10800 WHERE work_item_id = ?1",
            [&item],
        );

        let candidates = fx.db.progression_network_candidates().unwrap();

        let evidence = candidates
            .iter()
            .find(|c| c.work_item_id == item)
            .and_then(|c| c.evidence.clone())
            .expect("evidence");
        assert!(evidence.text.contains("Could not resolve host"), "{evidence:?}");
        assert!(!evidence.text.contains("remote execution capabilities"), "{evidence:?}");
        assert_eq!(evidence.execution_id, "");
    }

    #[test]
    fn a_dispatch_failure_one_second_after_the_execution_finished_is_the_same_failure() {
        let fx = fx();
        let (item, execution) = fx.failed("Failed before it started", ERROR, 3);
        fx.sql(
            "UPDATE tasks SET status = 'todo', blocked_reason = NULL, dispatch_failed_reason = 'spawn_failed',
                    dispatch_failed_error = 'worker did not start',
                    dispatch_failed_at = (SELECT CAST(CAST(finished_at AS INTEGER) + 1 AS TEXT)
                                          FROM work_executions WHERE id = ?2) WHERE id = ?1",
            params![item, execution],
        );
        fx.sql(
            "UPDATE task_status_audit SET changed_at = CAST(changed_at AS INTEGER) - 10800 WHERE work_item_id = ?1",
            [&item],
        );

        let candidates = fx.db.progression_network_candidates().unwrap();

        let evidence = candidates
            .iter()
            .find(|c| c.work_item_id == item)
            .and_then(|c| c.evidence.clone())
            .expect("evidence");
        // The execution's own evidence is kept, and the dispatch error is appended to it.
        assert_eq!(evidence.execution_id, execution);
        assert!(evidence.text.contains("remote execution capabilities"), "{evidence:?}");
        assert!(evidence.text.contains("worker did not start"), "{evidence:?}");
    }

    #[test]
    fn a_failed_revision_on_a_green_pr_is_a_candidate_with_evidence() {
        let fx = fx();
        let parent = create_test_chore_manual(&fx.db, &fx.product, "Parent").id;
        fx.sql(
            "UPDATE tasks SET status = 'in_review', ci_required_state = 'success' WHERE id = ?1",
            [&parent],
        );
        let (revision, execution) = fx.failed("Revision", ERROR, 3);
        fx.sql(
            "UPDATE tasks SET kind = 'revision', parent_task_id = ?2 WHERE id = ?1",
            params![revision, parent],
        );

        let candidates = fx.db.progression_network_candidates().unwrap();

        let candidate = candidates.iter().find(|c| c.work_item_id == revision).unwrap();
        assert_eq!(candidate.stuck_kind, "S13_revision_chain");
        assert_eq!(candidate.evidence.as_ref().unwrap().execution_id, execution);
    }

    #[test]
    fn a_worker_declaration_is_part_of_the_failure_text() {
        let fx = fx();
        let (item, execution) = fx.failed("Declared blocked", "", 3);
        fx.sql(
            "INSERT INTO worker_proposals (id, execution_id, work_item_id, kind, payload_json, idempotency_key,
                                           state, created_at)
             VALUES ('prp_1', ?1, ?2, 'run_done', ?3, 'k1', 'applied', '1')",
            params![
                execution,
                item,
                r#"{"outcome":"blocked","summary":"getaddrinfo ENOTFOUND hub.example.net"}"#
            ],
        );
        fx.sql(
            "INSERT INTO worker_proposals (id, execution_id, work_item_id, kind, payload_json, idempotency_key,
                                           state, created_at)
             VALUES ('prp_2', ?1, ?2, 'run_done', ?3, 'k2', 'applied', '2')",
            params![execution, item, r#"{"outcome":"delivered","summary":"not a blocker"}"#],
        );

        let candidates = fx.db.progression_network_candidates().unwrap();

        let text = &candidates[0].evidence.as_ref().unwrap().text;
        assert!(text.contains("ENOTFOUND hub.example.net"), "{text}");
        assert!(!text.contains("not a blocker"), "{text}");
    }

    #[test]
    fn a_transient_failure_is_retried_within_its_budget_and_backoff_then_refused() {
        let fx = fx();
        let (item, execution) = fx.failed("Flaky uplink", ERROR, 3);
        let now = 1_000_000;

        // Retry 1 follows the verification at once and leaves the evidence
        // for the next worker.
        let first = fx.retry(&fx.observation(&item, &execution, ENDPOINT, now));
        let NetworkRetryOutcome::Retried {
            execution_id,
            attempt,
            budget,
        } = first
        else {
            panic!("expected a retry: {first:?}");
        };
        assert_eq!((attempt, budget), (1, 2));
        let task = fx.task(&item);
        assert_ne!(
            task.blocked_reason.as_deref(),
            Some("worker_failed"),
            "the block is lifted"
        );
        assert!(task.description.contains(RETRY_NOTE_HEADING), "{}", task.description);
        assert!(
            task.description.contains("automatic retry 1 of 2"),
            "{}",
            task.description
        );
        assert!(
            task.description.contains("TCP connect 3/3 succeeded"),
            "{}",
            task.description
        );
        let stamped: String = fx
            .db
            .connect()
            .unwrap()
            .query_row(
                "SELECT created_via FROM work_executions WHERE id = ?1",
                [&execution_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stamped, CREATED_VIA_NETWORK_RETRY);
        let record = fx.db.progression_network_record(&item).unwrap().unwrap();
        assert_eq!((record.verdict, record.retries_used), (NetworkVerdict::Transient, 1));
        assert!(!record.active, "a retried item is no longer held");

        // The retry fails the same way. Inside the backoff nothing is started.
        fx.sql(
            "UPDATE work_executions SET status = 'failed', last_error = ?2 WHERE id = ?1",
            params![execution_id, ERROR],
        );
        fx.sql(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'worker_failed' WHERE id = ?1",
            [&item],
        );
        let waiting = fx.retry(&fx.observation(&item, &execution_id, ENDPOINT, now + 599));
        assert_eq!(
            waiting,
            NetworkRetryOutcome::Waiting {
                until_epoch_s: now + 600
            }
        );

        // After it, retry 2; the note is replaced, not stacked.
        let second = fx.retry(&fx.observation(&item, &execution_id, ENDPOINT, now + 600));
        let NetworkRetryOutcome::Retried {
            execution_id: second_execution,
            attempt: 2,
            ..
        } = second
        else {
            panic!("expected the second retry: {second:?}");
        };
        let description = fx.task(&item).description;
        assert_eq!(description.matches(RETRY_NOTE_HEADING).count(), 1, "{description}");
        assert!(description.contains("automatic retry 2 of 2"), "{description}");

        // The budget is spent: a third verification retries nothing.
        fx.sql(
            "UPDATE work_executions SET status = 'failed', last_error = ?2 WHERE id = ?1",
            params![second_execution, ERROR],
        );
        fx.sql(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'worker_failed' WHERE id = ?1",
            [&item],
        );
        let spent = fx.retry(&fx.observation(&item, &second_execution, ENDPOINT, now + 100_000));
        assert_eq!(spent, NetworkRetryOutcome::BudgetExhausted { retries_used: 2 });
        assert_eq!(fx.task(&item).blocked_reason.as_deref(), Some("worker_failed"));
    }

    #[test]
    fn a_verified_retry_is_not_refused_as_an_unchanged_retry_of_a_declared_stop() {
        let fx = fx();
        let (item, execution) = fx.failed("Flaky uplink", ERROR, 3);
        fx.sql(
            "UPDATE work_executions SET run_done_outcome = 'blocked' WHERE id = ?1",
            [&execution],
        );
        let outcome = fx.retry(&fx.observation(&item, &execution, ENDPOINT, 1_000_000));
        assert!(matches!(outcome, NetworkRetryOutcome::Retried { .. }), "{outcome:?}");
    }

    #[test]
    fn completed_work_starts_a_fresh_retry_budget() {
        let fx = fx();
        let (item, execution) = fx.failed("Recovered in between", ERROR, 3);
        let now = 1_000_000;
        for at in [now, now + 600] {
            assert!(matches!(
                fx.retry(&fx.observation(&item, &execution, ENDPOINT, at)),
                NetworkRetryOutcome::Retried { .. }
            ));
            fx.sql(
                "UPDATE work_executions SET status = 'failed' WHERE work_item_id = ?1 AND status <> 'failed'",
                [&item],
            );
            fx.sql(
                "UPDATE tasks SET status = 'blocked', blocked_reason = 'worker_failed' WHERE id = ?1",
                [&item],
            );
        }
        assert!(matches!(
            fx.retry(&fx.observation(&item, &execution, ENDPOINT, now + 9_000)),
            NetworkRetryOutcome::BudgetExhausted { .. }
        ));

        // Work on the item completes after the last retry: the count restarts.
        let done = fx.fail_run(&item, "");
        fx.sql(
            "UPDATE work_executions SET status = 'completed', finished_at = ?2 WHERE id = ?1",
            params![done, now + 9_500],
        );
        let again = fx.retry(&fx.observation(&item, &execution, ENDPOINT, now + 10_000));
        assert!(
            matches!(again, NetworkRetryOutcome::Retried { attempt: 1, .. }),
            "{again:?}"
        );
    }

    #[test]
    fn an_item_the_owner_holds_is_not_restarted_and_nothing_is_changed() {
        let fx = fx();
        let item = create_test_chore_manual(&fx.db, &fx.product, "Refused by the owner").id;
        let execution = fx.fail_run(&item, ERROR);
        crate::task_status_audit::execute(
            &fx.db.connect().unwrap(),
            "operator_no",
            "human",
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'worker_failed' WHERE id = ?1",
            [&item],
        )
        .unwrap();
        let before = fx.task(&item).description;

        let outcome = fx.retry(&fx.observation(&item, &execution, ENDPOINT, 1_000_000));

        let NetworkRetryOutcome::NotRestartable { reason } = outcome else {
            panic!("expected a refusal: {outcome:?}");
        };
        assert!(reason.contains("the owner refused"), "{reason}");
        assert_eq!(
            fx.task(&item).description,
            before,
            "the note is rolled back with the restart"
        );
        let record = fx.db.progression_network_record(&item).unwrap().unwrap();
        assert_eq!(record.retries_used, 0, "a refused restart spends no retry");
    }

    #[test]
    fn many_items_behind_one_endpoint_raise_one_signal_and_a_degraded_host_raises_one() {
        let fx = fx();
        let now = 1_000_000;
        let mut held = HashSet::new();
        for (index, name) in ["A", "B", "C"].into_iter().enumerate() {
            let (item, execution) = fx.failed(name, ERROR, 3);
            let mut observation = fx.observation(&item, &execution, ENDPOINT, now + index as i64);
            observation.evidence = format!("{ENDPOINT} is NOT reachable (check {index})");
            fx.db
                .hold_for_network(&observation, NetworkVerdict::EndpointOutage)
                .unwrap();
            held.insert(item);
        }
        let (other, execution) = fx.failed("Other endpoint", ERROR, 3);
        fx.db
            .hold_for_network(
                &fx.observation(&other, &execution, "https://github.com:443", now),
                NetworkVerdict::EndpointOutage,
            )
            .unwrap();
        held.insert(other.clone());

        let signals = fx.db.progression_network_signals().unwrap();

        assert_eq!(signals.len(), 2, "one signal per endpoint, not per item: {signals:?}");
        let hub = signals.iter().find(|signal| signal.endpoint == ENDPOINT).unwrap();
        assert_eq!(
            (hub.kind, hub.waiting_items, hub.since_epoch_s),
            (NetworkSignalKind::EndpointOutage, 3, now)
        );
        assert!(
            hub.evidence.contains("check 2"),
            "the latest evidence: {}",
            hub.evidence
        );

        // The host's network goes down: every item is one host-level signal,
        // whatever endpoint each was reaching for.
        for item in &held {
            let execution = fx.db.progression_network_record(item).unwrap().unwrap();
            let observation = NetworkObservation::builder()
                .work_item_id(item)
                .execution_id("exec")
                .host_id("local")
                .endpoint(execution.endpoint)
                .failure_class("remote_execution")
                .failure_excerpt(ERROR)
                .evidence("nothing is reachable from this host")
                .now(now + 60)
                .build();
            fx.db
                .hold_for_network(&observation, NetworkVerdict::HostNetworkDegraded)
                .unwrap();
        }
        let signals = fx.db.progression_network_signals().unwrap();
        assert_eq!(signals.len(), 1, "{signals:?}");
        assert_eq!(
            (signals[0].kind, signals[0].waiting_items, signals[0].endpoint.as_str()),
            (NetworkSignalKind::HostNetworkDegraded, 4, "")
        );

        // Items that left the pass stop counting; finished ones are dropped.
        fx.sql("UPDATE tasks SET status = 'done' WHERE id = ?1", [&other]);
        fx.db.settle_network_items(&HashSet::new()).unwrap();
        assert!(fx.db.progression_network_signals().unwrap().is_empty());
        assert!(fx.db.progression_network_record(&other).unwrap().is_none());
        let still_open = held.iter().find(|item| **item != other).unwrap();
        assert!(!fx.db.progression_network_record(still_open).unwrap().unwrap().active);
    }

    #[test]
    fn probe_results_are_stored_per_host_and_endpoint_with_their_failure_streak() {
        let fx = fx();
        assert!(fx.db.network_probe_result("local", ENDPOINT).unwrap().is_none());
        for (at, reachable, streak) in [(10, false, 1), (20, false, 2), (30, true, 0), (40, false, 1)] {
            let stored = fx
                .db
                .record_network_probe("local", ENDPOINT, reachable, "{}", at)
                .unwrap();
            assert_eq!(stored.consecutive_failures, streak, "at {at}");
            assert_eq!(fx.db.network_probe_result("local", ENDPOINT).unwrap().unwrap(), stored);
        }
        assert!(fx.db.network_probe_result("spoke-1", ENDPOINT).unwrap().is_none());
    }

    #[test]
    fn a_spent_budget_asks_the_owner_once_with_the_evidence_and_keep_trying_hands_the_retries_back() {
        let fx = fx();
        let (item, execution) = fx.failed("Keeps failing", ERROR, 3);
        let now = 1_000_000;
        for at in [now, now + 600] {
            assert!(matches!(
                fx.retry(&fx.observation(&item, &execution, ENDPOINT, at)),
                NetworkRetryOutcome::Retried { .. }
            ));
            fx.sql(
                "UPDATE work_executions SET status = 'failed' WHERE work_item_id = ?1 AND status <> 'failed'",
                [&item],
            );
            fx.sql(
                "UPDATE tasks SET status = 'blocked', blocked_reason = 'worker_failed' WHERE id = ?1",
                [&item],
            );
        }
        let observation = fx.observation(&item, &execution, ENDPOINT, now + 9_000);

        let question = fx.db.escalate_network_failure(&observation, 2).unwrap();

        assert_eq!(
            question.reason,
            crate::progression_ladder::LadderReason::NetworkRetryBudget
        );
        assert_eq!(
            fx.task(&item).blocked_reason.as_deref(),
            Some("awaiting_operator_answer")
        );
        let questions = fx.db.list_operator_questions(&item).unwrap();
        assert_eq!(questions.len(), 1);
        let explanation = &questions[0].question.explanation;
        for expected in [
            "keeps failing with a network or infrastructure error",
            "I recommend Keep trying",
            "remote execution capabilities",
            ENDPOINT,
            "Automatic retries spent: 2",
            "TCP connect 3/3 succeeded",
        ] {
            assert!(explanation.contains(expected), "{expected}: {explanation}");
        }
        assert_eq!(
            fx.db.progression_network_record(&item).unwrap().unwrap().verdict,
            NetworkVerdict::Escalated
        );
        // The open question is the hold: the item is no candidate, so nothing
        // retries it or asks again.
        assert!(
            fx.db
                .progression_network_candidates()
                .unwrap()
                .iter()
                .all(|candidate| candidate.work_item_id != item)
        );

        fx.db
            .answer_operator_question_with(
                &questions[0].question.id,
                boss_protocol::OperatorAnswer::MultipleChoice {
                    value: crate::progression_ladder::KEEP_TRYING.to_owned(),
                },
                &fx.checker,
            )
            .unwrap();
        assert_eq!(
            fx.db.progression_network_record(&item).unwrap().unwrap().retries_used,
            0
        );
    }
}
