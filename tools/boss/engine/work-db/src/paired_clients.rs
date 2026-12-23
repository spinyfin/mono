//! Durable storage for paired remote client devices and single-use pairing invites.
//!
//! Only SHA-256 digests (`[u8; 32]`) of pairing secrets and bearer tokens are
//! stored in `state.db`; plaintext secrets never enter the database, logs, or
//! backups. All mutations run inside `BEGIN IMMEDIATE` transactions so racing
//! invite redemptions and device revocations serialize cleanly.

use super::*;

/// Ledger id of the migration creating `paired_client_invites` and `paired_clients`.
pub(crate) const MIGRATION_ID: &str = "20261223_0735_paired_clients";

const INVITE_COLUMNS: &str = "invite_id, label, secret_sha256, created_at, expires_at, \
    redeemed_at, redeemed_device_id, failed_attempts, locked_out_at";

const CLIENT_COLUMNS: &str = "device_id, device_name, platform, token_sha256, created_at, \
    last_seen_at, last_client_version, revoked_at";

/// Idempotent schema migration creating pairing invite and paired-device tables.
pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS paired_client_invites (
             invite_id          TEXT    PRIMARY KEY NOT NULL,
             label              TEXT    NOT NULL,
             secret_sha256      BLOB    NOT NULL UNIQUE CHECK (length(secret_sha256) = 32),
             created_at         INTEGER NOT NULL,
             expires_at         INTEGER NOT NULL,
             redeemed_at        INTEGER,
             redeemed_device_id TEXT,
             failed_attempts    INTEGER NOT NULL DEFAULT 0 CHECK (failed_attempts >= 0),
             locked_out_at      INTEGER
         );
         CREATE INDEX IF NOT EXISTS idx_paired_client_invites_open
             ON paired_client_invites (expires_at)
             WHERE redeemed_at IS NULL AND locked_out_at IS NULL;

         CREATE TABLE IF NOT EXISTS paired_clients (
             device_id           TEXT    PRIMARY KEY NOT NULL,
             device_name         TEXT    NOT NULL,
             platform            TEXT    NOT NULL,
             token_sha256        BLOB    NOT NULL UNIQUE CHECK (length(token_sha256) = 32),
             created_at          INTEGER NOT NULL,
             last_seen_at        INTEGER,
             last_client_version TEXT,
             revoked_at          INTEGER
         );
         CREATE INDEX IF NOT EXISTS idx_paired_clients_active
             ON paired_clients (revoked_at, created_at DESC);",
    )?;
    Ok(())
}

/// Stored row for one single-use device pairing invite.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct PairedClientInvite {
    pub invite_id: String,
    pub label: String,
    pub secret_sha256: [u8; 32],
    pub created_at: i64,
    pub expires_at: i64,
    pub redeemed_at: Option<i64>,
    pub redeemed_device_id: Option<String>,
    pub failed_attempts: i64,
    pub locked_out_at: Option<i64>,
}

/// Stored row for one paired remote client device.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct PairedClient {
    pub device_id: String,
    pub device_name: String,
    pub platform: String,
    pub token_sha256: [u8; 32],
    pub created_at: i64,
    pub last_seen_at: Option<i64>,
    pub last_client_version: Option<String>,
    pub revoked_at: Option<i64>,
}

/// Input for [`WorkDb::create_paired_client_invite`].
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CreatePairedClientInviteInput {
    pub invite_id: String,
    pub label: String,
    pub secret_sha256: [u8; 32],
    pub created_at: i64,
    pub expires_at: i64,
}

/// Input for [`WorkDb::redeem_paired_client_invite`].
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct RedeemPairedClientInviteInput {
    pub secret_sha256: [u8; 32],
    pub device_id: String,
    pub device_name: String,
    pub platform: String,
    pub client_version: Option<String>,
    pub token_sha256: [u8; 32],
    pub now_epoch_s: i64,
}

/// Outcome of [`WorkDb::redeem_paired_client_invite`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RedeemPairedClientInviteOutcome {
    Redeemed(PairedClient),
    NotFound,
    AlreadyRedeemed { invite_id: String },
    LockedOut { invite_id: String },
    Expired { invite_id: String },
}

/// Outcome of [`WorkDb::record_paired_client_invite_failure`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InviteFailureOutcome {
    pub invite_id: String,
    pub failed_attempts: i64,
    pub newly_locked_out: bool,
}

/// Outcome of [`WorkDb::revoke_paired_client`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevokePairedClientOutcome {
    Revoked,
    AlreadyRevoked,
    NotFound,
}

fn read_digest_32(row: &Row<'_>, idx: usize) -> rusqlite::Result<[u8; 32]> {
    let bytes: Vec<u8> = row.get(idx)?;
    bytes.try_into().map_err(|_| {
        rusqlite::Error::FromSqlConversionFailure(
            idx,
            rusqlite::types::Type::Blob,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "expected 32-byte SHA-256 digest",
            )),
        )
    })
}

fn map_invite(row: &Row<'_>) -> rusqlite::Result<PairedClientInvite> {
    Ok(PairedClientInvite {
        invite_id: row.get(0)?,
        label: row.get(1)?,
        secret_sha256: read_digest_32(row, 2)?,
        created_at: row.get(3)?,
        expires_at: row.get(4)?,
        redeemed_at: row.get(5)?,
        redeemed_device_id: row.get(6)?,
        failed_attempts: row.get(7)?,
        locked_out_at: row.get(8)?,
    })
}

fn map_client(row: &Row<'_>) -> rusqlite::Result<PairedClient> {
    Ok(PairedClient {
        device_id: row.get(0)?,
        device_name: row.get(1)?,
        platform: row.get(2)?,
        token_sha256: read_digest_32(row, 3)?,
        created_at: row.get(4)?,
        last_seen_at: row.get(5)?,
        last_client_version: row.get(6)?,
        revoked_at: row.get(7)?,
    })
}

fn validate_non_empty(field: &str, value: &str) -> Result<()> {
    anyhow::ensure!(!value.trim().is_empty(), "paired client {field} must not be empty");
    Ok(())
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Insert a new single-use pairing invite storing only the SHA-256 digest
    /// of its secret.
    pub fn create_paired_client_invite(&self, input: &CreatePairedClientInviteInput) -> Result<PairedClientInvite> {
        validate_non_empty("invite_id", &input.invite_id)?;
        validate_non_empty("label", &input.label)?;
        anyhow::ensure!(
            input.expires_at > input.created_at,
            "paired client invite expires_at must be after created_at"
        );
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO paired_client_invites (
                 invite_id, label, secret_sha256, created_at, expires_at
             ) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                input.invite_id,
                input.label,
                input.secret_sha256.as_slice(),
                input.created_at,
                input.expires_at,
            ],
        )?;
        tx.commit()?;
        Ok(PairedClientInvite {
            invite_id: input.invite_id.clone(),
            label: input.label.clone(),
            secret_sha256: input.secret_sha256,
            created_at: input.created_at,
            expires_at: input.expires_at,
            redeemed_at: None,
            redeemed_device_id: None,
            failed_attempts: 0,
            locked_out_at: None,
        })
    }

    /// Fetch a pairing invite by `invite_id`.
    pub fn get_paired_client_invite(&self, invite_id: &str) -> Result<Option<PairedClientInvite>> {
        let conn = self.connect()?;
        conn.query_row(
            &format!("SELECT {INVITE_COLUMNS} FROM paired_client_invites WHERE invite_id = ?1"),
            [invite_id],
            map_invite,
        )
        .optional()
        .map_err(Into::into)
    }

    /// Fetch a pairing invite by its SHA-256 secret digest.
    pub fn find_paired_client_invite_by_secret_hash(
        &self,
        secret_sha256: &[u8; 32],
    ) -> Result<Option<PairedClientInvite>> {
        let conn = self.connect()?;
        conn.query_row(
            &format!("SELECT {INVITE_COLUMNS} FROM paired_client_invites WHERE secret_sha256 = ?1"),
            [secret_sha256.as_slice()],
            map_invite,
        )
        .optional()
        .map_err(Into::into)
    }

    /// Increment `failed_attempts` for one open invite and lock it out once
    /// `max_attempts` is reached.
    pub fn record_paired_client_invite_failure(
        &self,
        invite_id: &str,
        max_attempts: i64,
        now_epoch_s: i64,
    ) -> Result<Option<InviteFailureOutcome>> {
        anyhow::ensure!(max_attempts >= 1, "max_attempts must be at least 1");
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(invite) = tx
            .query_row(
                &format!("SELECT {INVITE_COLUMNS} FROM paired_client_invites WHERE invite_id = ?1"),
                [invite_id],
                map_invite,
            )
            .optional()?
        else {
            return Ok(None);
        };
        if invite.redeemed_at.is_some() || invite.locked_out_at.is_some() {
            return Ok(Some(InviteFailureOutcome {
                invite_id: invite.invite_id,
                failed_attempts: invite.failed_attempts,
                newly_locked_out: false,
            }));
        }
        let next_attempts = invite.failed_attempts.saturating_add(1);
        let newly_locked_out = next_attempts >= max_attempts;
        let locked_out_at = newly_locked_out.then_some(now_epoch_s);
        tx.execute(
            "UPDATE paired_client_invites
                SET failed_attempts = ?2,
                    locked_out_at = COALESCE(locked_out_at, ?3)
              WHERE invite_id = ?1",
            params![invite_id, next_attempts, locked_out_at],
        )?;
        tx.commit()?;
        Ok(Some(InviteFailureOutcome {
            invite_id: invite.invite_id,
            failed_attempts: next_attempts,
            newly_locked_out,
        }))
    }

    /// Increment `failed_attempts` on all currently open (unredeemed,
    /// unexpired, unlocked) invites after an unrecognized pairing secret is
    /// presented, locking out any that reach `max_attempts`.
    ///
    /// Returns the `invite_id`s that transitioned to locked-out during this call.
    pub fn record_open_invite_failed_attempts(&self, max_attempts: i64, now_epoch_s: i64) -> Result<Vec<String>> {
        anyhow::ensure!(max_attempts >= 1, "max_attempts must be at least 1");
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let open_ids: Vec<(String, i64)> = {
            let mut stmt = tx.prepare(
                "SELECT invite_id, failed_attempts
                   FROM paired_client_invites
                  WHERE redeemed_at IS NULL
                    AND locked_out_at IS NULL
                    AND expires_at > ?1
                  ORDER BY invite_id",
            )?;
            let rows = stmt.query_map([now_epoch_s], |row| Ok((row.get(0)?, row.get(1)?)))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let mut newly_locked = Vec::new();
        for (invite_id, failed_attempts) in open_ids {
            let next_attempts = failed_attempts.saturating_add(1);
            let lock_now = next_attempts >= max_attempts;
            tx.execute(
                "UPDATE paired_client_invites
                    SET failed_attempts = ?2,
                        locked_out_at = CASE WHEN ?3 THEN ?4 ELSE locked_out_at END
                  WHERE invite_id = ?1",
                params![invite_id, next_attempts, lock_now, now_epoch_s],
            )?;
            if lock_now {
                newly_locked.push(invite_id);
            }
        }
        tx.commit()?;
        Ok(newly_locked)
    }

    /// Atomically redeem an invite matching `input.secret_sha256` and persist
    /// the newly paired device row (storing only the token's SHA-256 digest).
    ///
    /// Enforces single-use, expiration, and lockout checks under
    /// `BEGIN IMMEDIATE`.
    pub fn redeem_paired_client_invite(
        &self,
        input: &RedeemPairedClientInviteInput,
    ) -> Result<RedeemPairedClientInviteOutcome> {
        validate_non_empty("device_id", &input.device_id)?;
        validate_non_empty("device_name", &input.device_name)?;
        validate_non_empty("platform", &input.platform)?;
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let invite = {
            let mut stmt = tx.prepare(&format!(
                "SELECT {INVITE_COLUMNS}
                   FROM paired_client_invites
                  WHERE redeemed_at IS NULL
                     OR secret_sha256 = ?1"
            ))?;
            let candidates: Vec<PairedClientInvite> = stmt
                .query_map([input.secret_sha256.as_slice()], map_invite)?
                .collect::<rusqlite::Result<_>>()?;
            let mut matched: Option<PairedClientInvite> = None;
            for candidate in candidates {
                if boss_engine_utils::token::constant_time_eq(&candidate.secret_sha256, &input.secret_sha256) {
                    matched = Some(candidate);
                }
            }
            matched
        };
        let Some(invite) = invite else {
            return Ok(RedeemPairedClientInviteOutcome::NotFound);
        };
        if invite.redeemed_at.is_some() {
            return Ok(RedeemPairedClientInviteOutcome::AlreadyRedeemed {
                invite_id: invite.invite_id,
            });
        }
        if invite.locked_out_at.is_some() {
            return Ok(RedeemPairedClientInviteOutcome::LockedOut {
                invite_id: invite.invite_id,
            });
        }
        if input.now_epoch_s >= invite.expires_at {
            return Ok(RedeemPairedClientInviteOutcome::Expired {
                invite_id: invite.invite_id,
            });
        }
        tx.execute(
            "UPDATE paired_client_invites
                SET redeemed_at = ?2,
                    redeemed_device_id = ?3
              WHERE invite_id = ?1
                AND redeemed_at IS NULL",
            params![invite.invite_id, input.now_epoch_s, input.device_id],
        )?;
        tx.execute(
            "INSERT INTO paired_clients (
                 device_id, device_name, platform, token_sha256, created_at,
                 last_seen_at, last_client_version, revoked_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6, NULL)",
            params![
                input.device_id,
                input.device_name,
                input.platform,
                input.token_sha256.as_slice(),
                input.now_epoch_s,
                input.client_version,
            ],
        )?;
        tx.commit()?;
        Ok(RedeemPairedClientInviteOutcome::Redeemed(PairedClient {
            device_id: input.device_id.clone(),
            device_name: input.device_name.clone(),
            platform: input.platform.clone(),
            token_sha256: input.token_sha256,
            created_at: input.now_epoch_s,
            last_seen_at: Some(input.now_epoch_s),
            last_client_version: input.client_version.clone(),
            revoked_at: None,
        }))
    }

    /// List paired client devices, newest first.
    pub fn list_paired_clients(&self, include_revoked: bool) -> Result<Vec<PairedClient>> {
        let conn = self.connect()?;
        let sql = if include_revoked {
            format!("SELECT {CLIENT_COLUMNS} FROM paired_clients ORDER BY created_at DESC, device_id ASC")
        } else {
            format!(
                "SELECT {CLIENT_COLUMNS} FROM paired_clients
                  WHERE revoked_at IS NULL
                  ORDER BY created_at DESC, device_id ASC"
            )
        };
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], map_client)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    /// Fetch one paired client device by `device_id`.
    pub fn get_paired_client(&self, device_id: &str) -> Result<Option<PairedClient>> {
        let conn = self.connect()?;
        conn.query_row(
            &format!("SELECT {CLIENT_COLUMNS} FROM paired_clients WHERE device_id = ?1"),
            [device_id],
            map_client,
        )
        .optional()
        .map_err(Into::into)
    }

    /// Update `last_seen_at` (and optionally `last_client_version`) for an
    /// active paired device. Returns `true` if an active row was updated.
    pub fn touch_paired_client_last_seen(
        &self,
        device_id: &str,
        last_seen_at: i64,
        client_version: Option<&str>,
    ) -> Result<bool> {
        let conn = self.connect()?;
        let updated = conn.execute(
            "UPDATE paired_clients
                SET last_seen_at = ?2,
                    last_client_version = COALESCE(?3, last_client_version)
              WHERE device_id = ?1
                AND revoked_at IS NULL",
            params![device_id, last_seen_at, client_version],
        )?;
        Ok(updated > 0)
    }

    /// Mark a paired device revoked with `revoked_at`.
    pub fn revoke_paired_client(&self, device_id: &str, revoked_at: i64) -> Result<RevokePairedClientOutcome> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<Option<i64>> = tx
            .query_row(
                "SELECT revoked_at FROM paired_clients WHERE device_id = ?1",
                [device_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(existing_revoked_at) = existing else {
            return Ok(RevokePairedClientOutcome::NotFound);
        };
        if existing_revoked_at.is_some() {
            return Ok(RevokePairedClientOutcome::AlreadyRevoked);
        }
        tx.execute(
            "UPDATE paired_clients
                SET revoked_at = ?2
              WHERE device_id = ?1
                AND revoked_at IS NULL",
            params![device_id, revoked_at],
        )?;
        tx.commit()?;
        Ok(RevokePairedClientOutcome::Revoked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest(byte: u8) -> [u8; 32] {
        [byte; 32]
    }

    #[test]
    fn invite_redeem_is_single_use_and_device_revokes_idempotently() {
        let (_dir, db) = crate::test_support::open_db();
        let invite = db
            .create_paired_client_invite(
                &CreatePairedClientInviteInput::builder()
                    .invite_id("inv_1")
                    .label("iPhone 16")
                    .secret_sha256(digest(0x11))
                    .created_at(1000)
                    .expires_at(1600)
                    .build(),
            )
            .unwrap();
        assert_eq!(invite.failed_attempts, 0);
        assert!(invite.redeemed_at.is_none());

        let input = RedeemPairedClientInviteInput::builder()
            .secret_sha256(digest(0x11))
            .device_id("dev_abc")
            .device_name("Brian's iPhone")
            .platform("ios")
            .client_version("1.0.0")
            .token_sha256(digest(0x22))
            .now_epoch_s(1200)
            .build();

        let RedeemPairedClientInviteOutcome::Redeemed(client) = db.redeem_paired_client_invite(&input).unwrap() else {
            panic!("expected redeemed");
        };
        assert_eq!(client.device_id, "dev_abc");
        assert_eq!(client.last_client_version.as_deref(), Some("1.0.0"));
        assert!(client.revoked_at.is_none());

        let second = db
            .redeem_paired_client_invite(
                &RedeemPairedClientInviteInput::builder()
                    .secret_sha256(digest(0x11))
                    .device_id("dev_def")
                    .device_name("Other")
                    .platform("ios")
                    .token_sha256(digest(0x33))
                    .now_epoch_s(1201)
                    .build(),
            )
            .unwrap();
        assert_eq!(
            second,
            RedeemPairedClientInviteOutcome::AlreadyRedeemed {
                invite_id: "inv_1".into()
            }
        );

        assert!(
            db.touch_paired_client_last_seen("dev_abc", 1300, Some("1.0.1"))
                .unwrap()
        );
        let fetched = db.get_paired_client("dev_abc").unwrap().unwrap();
        assert_eq!(fetched.last_seen_at, Some(1300));
        assert_eq!(fetched.last_client_version.as_deref(), Some("1.0.1"));

        assert_eq!(
            db.revoke_paired_client("dev_abc", 1400).unwrap(),
            RevokePairedClientOutcome::Revoked
        );
        assert_eq!(
            db.revoke_paired_client("dev_abc", 1401).unwrap(),
            RevokePairedClientOutcome::AlreadyRevoked
        );
        assert_eq!(
            db.revoke_paired_client("dev_missing", 1401).unwrap(),
            RevokePairedClientOutcome::NotFound
        );
        assert!(
            !db.touch_paired_client_last_seen("dev_abc", 1500, Some("1.0.2"))
                .unwrap()
        );
        assert!(db.list_paired_clients(false).unwrap().is_empty());
        assert_eq!(db.list_paired_clients(true).unwrap().len(), 1);
    }

    #[test]
    fn expired_and_locked_out_invites_are_refused() {
        let (_dir, db) = crate::test_support::open_db();
        db.create_paired_client_invite(
            &CreatePairedClientInviteInput::builder()
                .invite_id("inv_exp")
                .label("Expired")
                .secret_sha256(digest(0x41))
                .created_at(100)
                .expires_at(200)
                .build(),
        )
        .unwrap();
        let expired = db
            .redeem_paired_client_invite(
                &RedeemPairedClientInviteInput::builder()
                    .secret_sha256(digest(0x41))
                    .device_id("dev_1")
                    .device_name("Phone")
                    .platform("ios")
                    .token_sha256(digest(0x51))
                    .now_epoch_s(200)
                    .build(),
            )
            .unwrap();
        assert_eq!(
            expired,
            RedeemPairedClientInviteOutcome::Expired {
                invite_id: "inv_exp".into()
            }
        );

        db.create_paired_client_invite(
            &CreatePairedClientInviteInput::builder()
                .invite_id("inv_lock")
                .label("Lockout")
                .secret_sha256(digest(0x42))
                .created_at(100)
                .expires_at(1000)
                .build(),
        )
        .unwrap();
        assert!(db.record_open_invite_failed_attempts(2, 250).unwrap().is_empty());
        let locked = db.record_open_invite_failed_attempts(2, 251).unwrap();
        assert_eq!(locked, vec!["inv_lock".to_owned()]);
        assert_eq!(
            db.get_paired_client_invite("inv_exp").unwrap().unwrap().failed_attempts,
            0,
            "expired invites must not accumulate lockout failures"
        );
        let after_lock = db
            .redeem_paired_client_invite(
                &RedeemPairedClientInviteInput::builder()
                    .secret_sha256(digest(0x42))
                    .device_id("dev_2")
                    .device_name("Phone")
                    .platform("ios")
                    .token_sha256(digest(0x52))
                    .now_epoch_s(260)
                    .build(),
            )
            .unwrap();
        assert_eq!(
            after_lock,
            RedeemPairedClientInviteOutcome::LockedOut {
                invite_id: "inv_lock".into()
            }
        );
    }

    #[test]
    fn schema_enforces_32_byte_digest_length() {
        let (_dir, db) = crate::test_support::open_db();
        let conn = db.connect().unwrap();
        assert!(
            conn.execute(
                "INSERT INTO paired_client_invites (invite_id, label, secret_sha256, created_at, expires_at)
                 VALUES ('bad', 'bad', X'0102', 1, 2)",
                [],
            )
            .is_err()
        );
        assert!(
            conn.execute(
                "INSERT INTO paired_clients (device_id, device_name, platform, token_sha256, created_at)
                 VALUES ('bad', 'bad', 'ios', X'0102', 1)",
                [],
            )
            .is_err()
        );
    }
}
