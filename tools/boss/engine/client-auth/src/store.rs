//! Active paired-device authentication cache with constant-time SHA-256
//! bearer-token verification and live per-device revocation `watch` channels.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::Result;
use boss_engine_utils::token::constant_time_eq;
use boss_work_db::{
    CreatePairedClientInviteInput, PairedClient, RedeemPairedClientInviteInput, RedeemPairedClientInviteOutcome,
    RevokePairedClientOutcome, WorkDb,
};
use rand::RngCore as _;
use rand::rngs::OsRng;
use tokio::sync::{broadcast, watch};

use crate::pairing::{DEFAULT_INVITE_TTL_SECS, DEFAULT_MAX_INVITE_FAILED_ATTEMPTS, DeviceBearerToken, InviteSecret};

const REVOCATION_BROADCAST_CAPACITY: usize = 64;

struct ActiveDeviceEntry {
    token_sha256: [u8; 32],
    revocation_tx: watch::Sender<bool>,
}

/// Newly created pairing invite whose plaintext secret is returned once to the caller.
#[derive(Debug, Clone)]
pub struct CreatedInvite {
    pub invite_id: String,
    pub label: String,
    pub secret: InviteSecret,
    pub expires_at: i64,
}

/// Input to [`ClientAuthStore::redeem_invite`].
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct RedeemInviteInput {
    pub invite_secret: InviteSecret,
    pub device_name: String,
    pub platform: String,
    pub client_version: Option<String>,
}

/// Why a pairing redemption request was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedeemRejection {
    InvalidSecret,
    AlreadyRedeemed,
    Expired,
    LockedOut,
}

/// Outcome of [`ClientAuthStore::redeem_invite`].
#[derive(Debug, Clone)]
pub enum RedeemInviteResult {
    Redeemed {
        device: PairedClient,
        bearer_token: DeviceBearerToken,
    },
    Rejected {
        reason: RedeemRejection,
        /// Invite IDs that transitioned to locked-out as a result of this attempt.
        locked_out_invite_ids: Vec<String>,
    },
}

/// Verified caller identity attached to authenticated gRPC requests and streams.
#[derive(Debug, Clone)]
pub struct VerifiedDevice {
    pub device_id: String,
    /// Fires (`true`) immediately when this device is revoked.
    pub revocation_rx: watch::Receiver<bool>,
}

/// Shared store managing pairing invites, paired devices, constant-time bearer
/// token checks, and live per-device revocation `watch` channels.
#[derive(Clone)]
pub struct ClientAuthStore {
    db: WorkDb,
    active: Arc<Mutex<HashMap<String, ActiveDeviceEntry>>>,
    // Redemption/revocation lock mutation before the DB, then active.
    // Verification only needs active and never waits on the database.
    mutation: Arc<Mutex<()>>,
    revoked_broadcast_tx: broadcast::Sender<String>,
    max_invite_failed_attempts: i64,
}

impl ClientAuthStore {
    /// Open the store and load every non-revoked paired device from `WorkDb`.
    pub fn open(db: WorkDb) -> Result<Self> {
        Self::open_with_lockout(db, DEFAULT_MAX_INVITE_FAILED_ATTEMPTS)
    }

    /// Open the store with an explicit failed-attempt lockout threshold.
    pub fn open_with_lockout(db: WorkDb, max_invite_failed_attempts: i64) -> Result<Self> {
        anyhow::ensure!(
            max_invite_failed_attempts >= 1,
            "max_invite_failed_attempts must be at least 1"
        );
        let devices = db.list_paired_clients(false)?;
        let mut active = HashMap::with_capacity(devices.len());
        for device in devices {
            let (tx, _rx) = watch::channel(false);
            active.insert(
                device.device_id,
                ActiveDeviceEntry {
                    token_sha256: device.token_sha256,
                    revocation_tx: tx,
                },
            );
        }
        let (revoked_broadcast_tx, _) = broadcast::channel(REVOCATION_BROADCAST_CAPACITY);
        Ok(Self {
            db,
            active: Arc::new(Mutex::new(active)),
            mutation: Arc::new(Mutex::new(())),
            revoked_broadcast_tx,
            max_invite_failed_attempts,
        })
    }

    /// Create a single-use pairing invite with the default TTL (`600s`).
    pub fn create_invite(&self, label: &str, now_epoch_s: i64) -> Result<CreatedInvite> {
        self.create_invite_with_ttl(label, now_epoch_s, DEFAULT_INVITE_TTL_SECS)
    }

    /// Create a single-use pairing invite persisting only `SHA-256(secret)`.
    pub fn create_invite_with_ttl(&self, label: &str, now_epoch_s: i64, ttl_secs: i64) -> Result<CreatedInvite> {
        anyhow::ensure!(ttl_secs > 0, "invite ttl_secs must be positive");
        let invite_id = random_prefixed_id("inv_");
        let secret = InviteSecret::generate();
        let expires_at = now_epoch_s.saturating_add(ttl_secs);
        self.db.create_paired_client_invite(
            &CreatePairedClientInviteInput::builder()
                .invite_id(invite_id.clone())
                .label(label)
                .secret_sha256(secret.sha256_digest())
                .created_at(now_epoch_s)
                .expires_at(expires_at)
                .build(),
        )?;
        Ok(CreatedInvite {
            invite_id,
            label: label.to_owned(),
            secret,
            expires_at,
        })
    }

    /// Redeem a single-use pairing invite atomically. On success, mints a fresh
    /// 256-bit bearer token, persists only its SHA-256 digest, and activates its
    /// live revocation `watch` channel.
    pub fn redeem_invite(&self, input: &RedeemInviteInput, now_epoch_s: i64) -> Result<RedeemInviteResult> {
        self.redeem_invite_with_activation(input, now_epoch_s, |_, _| {})
    }

    fn redeem_invite_with_activation(
        &self,
        input: &RedeemInviteInput,
        now_epoch_s: i64,
        before_activation: impl FnOnce(&PairedClient, watch::Receiver<bool>),
    ) -> Result<RedeemInviteResult> {
        let _mutation = self.mutation.lock().unwrap_or_else(PoisonError::into_inner);
        let device_id = random_prefixed_id("dev_");
        let bearer_token = DeviceBearerToken::generate();
        let token_sha256 = bearer_token.sha256_digest();
        let outcome = self.db.redeem_paired_client_invite(
            &RedeemPairedClientInviteInput::builder()
                .secret_sha256(input.invite_secret.sha256_digest())
                .device_id(device_id.clone())
                .device_name(input.device_name.clone())
                .platform(input.platform.clone())
                .maybe_client_version(input.client_version.clone())
                .token_sha256(token_sha256)
                .now_epoch_s(now_epoch_s)
                .max_failed_attempts(self.max_invite_failed_attempts)
                .build(),
        )?;
        match outcome {
            RedeemPairedClientInviteOutcome::Redeemed(device) => {
                let (tx, rx) = watch::channel(false);
                before_activation(&device, rx);
                self.active.lock().unwrap_or_else(PoisonError::into_inner).insert(
                    device.device_id.clone(),
                    ActiveDeviceEntry {
                        token_sha256,
                        revocation_tx: tx,
                    },
                );
                Ok(RedeemInviteResult::Redeemed { device, bearer_token })
            }
            RedeemPairedClientInviteOutcome::NotFound { locked_out_invite_ids } => Ok(RedeemInviteResult::Rejected {
                reason: RedeemRejection::InvalidSecret,
                locked_out_invite_ids,
            }),
            RedeemPairedClientInviteOutcome::AlreadyRedeemed { .. } => Ok(RedeemInviteResult::Rejected {
                reason: RedeemRejection::AlreadyRedeemed,
                locked_out_invite_ids: Vec::new(),
            }),
            RedeemPairedClientInviteOutcome::Expired { .. } => Ok(RedeemInviteResult::Rejected {
                reason: RedeemRejection::Expired,
                locked_out_invite_ids: Vec::new(),
            }),
            RedeemPairedClientInviteOutcome::LockedOut { .. } => Ok(RedeemInviteResult::Rejected {
                reason: RedeemRejection::LockedOut,
                locked_out_invite_ids: Vec::new(),
            }),
        }
    }

    /// Verify a raw `boss_dev_<base64url>` bearer token against all active
    /// devices using constant-time SHA-256 comparison (never short-circuiting
    /// across entries).
    pub fn verify_bearer_token(&self, raw_token: &str) -> Option<VerifiedDevice> {
        let token = DeviceBearerToken::parse(raw_token)?;
        let candidate_hash = token.sha256_digest();
        let active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        let mut matched: Option<VerifiedDevice> = None;
        for (device_id, entry) in active.iter() {
            if constant_time_eq(&entry.token_sha256, &candidate_hash) {
                matched = Some(VerifiedDevice {
                    device_id: device_id.clone(),
                    revocation_rx: entry.revocation_tx.subscribe(),
                });
            }
        }
        matched
    }

    /// Parse and verify an HTTP `authorization` header (`Bearer <token>`).
    pub fn verify_authorization_header(&self, header_value: &str) -> Option<VerifiedDevice> {
        let trimmed = header_value.trim();
        let (scheme, token) = trimmed.split_once(' ')?;
        if !scheme.eq_ignore_ascii_case("bearer") {
            return None;
        }
        self.verify_bearer_token(token.trim())
    }

    /// List paired devices from `WorkDb`.
    pub fn list_devices(&self, include_revoked: bool) -> Result<Vec<PairedClient>> {
        self.db.list_paired_clients(include_revoked)
    }

    /// Update `last_seen_at` (and optionally `last_client_version`) for an active device.
    pub fn touch_last_seen(&self, device_id: &str, now_epoch_s: i64, client_version: Option<&str>) -> Result<bool> {
        self.db
            .touch_paired_client_last_seen(device_id, now_epoch_s, client_version)
    }

    /// Revoke a paired device in `WorkDb`, remove its token from the in-memory
    /// cache, and immediately fire its `watch` cancellation channel so all open
    /// streams terminate.
    pub fn revoke_device(&self, device_id: &str, now_epoch_s: i64) -> Result<RevokePairedClientOutcome> {
        let _mutation = self.mutation.lock().unwrap_or_else(PoisonError::into_inner);
        let outcome = self.db.revoke_paired_client(device_id, now_epoch_s)?;
        let removed = self
            .active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(device_id);
        if let Some(entry) = removed {
            let _ = entry.revocation_tx.send(true);
        }
        if outcome == RevokePairedClientOutcome::Revoked {
            let _ = self.revoked_broadcast_tx.send(device_id.to_owned());
        }
        Ok(outcome)
    }

    /// Subscribe to `device_id` notifications emitted when a device is revoked.
    pub fn subscribe_revocations(&self) -> broadcast::Receiver<String> {
        self.revoked_broadcast_tx.subscribe()
    }

    /// Number of currently active (non-revoked) devices cached in memory.
    pub fn active_device_count(&self) -> usize {
        self.active.lock().unwrap_or_else(PoisonError::into_inner).len()
    }
}

fn random_prefixed_id(prefix: &str) -> String {
    let mut bytes = [0u8; 8];
    OsRng.fill_bytes(&mut bytes);
    let mut id = String::with_capacity(prefix.len() + bytes.len() * 2);
    id.push_str(prefix);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut id, "{byte:02x}");
    }
    id
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revocation_during_activation_cannot_resurrect_a_device() {
        let (_dir, db) = boss_work_db::test_support::open_db();
        let store = ClientAuthStore::open(db.clone()).unwrap();
        let invite = store.create_invite("Phone", 1000).unwrap();
        let (committed_tx, committed_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let redeem_store = store.clone();
        let redeem = std::thread::spawn(move || {
            redeem_store
                .redeem_invite_with_activation(
                    &RedeemInviteInput::builder()
                        .invite_secret(invite.secret)
                        .device_name("Phone")
                        .platform("ios")
                        .build(),
                    1010,
                    |device, rx| {
                        committed_tx.send((device.device_id.clone(), rx)).unwrap();
                        resume_rx.recv().unwrap();
                    },
                )
                .unwrap()
        });
        let (device_id, rx) = committed_rx.recv().unwrap();
        assert!(db.get_paired_client(&device_id).unwrap().is_some());
        // The row is visible but its cache entry has not been installed yet.
        assert!(store.active.lock().unwrap().is_empty());
        assert!(store.mutation.try_lock().is_err());
        let revoke_store = store.clone();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let revoke = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            revoke_store.revoke_device(&device_id, 1020).unwrap()
        });
        started_rx.recv().unwrap();
        resume_tx.send(()).unwrap();
        let RedeemInviteResult::Redeemed { bearer_token, .. } = redeem.join().unwrap() else {
            panic!("expected redemption");
        };
        assert_eq!(revoke.join().unwrap(), RevokePairedClientOutcome::Revoked);
        assert!(store.verify_bearer_token(bearer_token.as_str()).is_none());
        assert!(*rx.borrow());
        assert_eq!(store.active_device_count(), 0);
    }

    #[tokio::test]
    async fn pairing_verify_and_live_revocation_watch() {
        let (_dir, db) = boss_work_db::test_support::open_db();
        let store = ClientAuthStore::open_with_lockout(db.clone(), 2).unwrap();
        let mut revoke_events = store.subscribe_revocations();

        let invite = store.create_invite("iPhone", 1000).unwrap();
        let RedeemInviteResult::Redeemed { device, bearer_token } = store
            .redeem_invite(
                &RedeemInviteInput::builder()
                    .invite_secret(invite.secret.clone())
                    .device_name("Brian's iPhone")
                    .platform("ios")
                    .client_version("1.0.0")
                    .build(),
                1010,
            )
            .unwrap()
        else {
            panic!("expected redeemed");
        };
        assert!(device.device_id.starts_with("dev_"));
        assert_eq!(store.active_device_count(), 1);

        // Plaintext secret and token must not appear in WorkDb rows.
        let stored_invite = db.get_paired_client_invite(&invite.invite_id).unwrap().unwrap();
        assert_eq!(stored_invite.secret_sha256, invite.secret.sha256_digest());
        let stored_client = db.get_paired_client(&device.device_id).unwrap().unwrap();
        assert_eq!(stored_client.token_sha256, bearer_token.sha256_digest());

        // Single-use invite refuses replay.
        let replay = store
            .redeem_invite(
                &RedeemInviteInput::builder()
                    .invite_secret(invite.secret)
                    .device_name("Second")
                    .platform("ios")
                    .build(),
                1020,
            )
            .unwrap();
        assert!(matches!(
            replay,
            RedeemInviteResult::Rejected {
                reason: RedeemRejection::AlreadyRedeemed,
                ..
            }
        ));

        // Verify via header and subscribe to live revocation watch.
        let mut verified = store
            .verify_authorization_header(&format!("Bearer {}", bearer_token.as_str()))
            .expect("valid token");
        assert_eq!(verified.device_id, device.device_id);
        assert!(!*verified.revocation_rx.borrow());
        assert!(store.verify_authorization_header("Basic abc").is_none());
        assert!(
            store
                .verify_bearer_token(DeviceBearerToken::generate().as_str())
                .is_none()
        );

        // Reopening from WorkDb preserves active devices.
        let reopened = ClientAuthStore::open(db).unwrap();
        assert!(reopened.verify_bearer_token(bearer_token.as_str()).is_some());

        // Revocation triggers watch receiver immediately and rejects subsequent checks.
        assert_eq!(
            store.revoke_device(&device.device_id, 1050).unwrap(),
            RevokePairedClientOutcome::Revoked
        );
        verified.revocation_rx.changed().await.unwrap();
        assert!(*verified.revocation_rx.borrow());
        assert_eq!(revoke_events.recv().await.unwrap(), device.device_id);
        assert!(store.verify_bearer_token(bearer_token.as_str()).is_none());
        assert_eq!(store.active_device_count(), 0);
    }

    #[test]
    fn repeated_invalid_secrets_lock_out_open_invite() {
        let (_dir, db) = boss_work_db::test_support::open_db();
        let store = ClientAuthStore::open_with_lockout(db, 2).unwrap();
        let invite = store.create_invite("Phone", 1000).unwrap();

        let first = store
            .redeem_invite(
                &RedeemInviteInput::builder()
                    .invite_secret(InviteSecret::generate())
                    .device_name("Attacker")
                    .platform("ios")
                    .build(),
                1001,
            )
            .unwrap();
        assert!(matches!(
            first,
            RedeemInviteResult::Rejected {
                reason: RedeemRejection::InvalidSecret,
                locked_out_invite_ids,
            } if locked_out_invite_ids.is_empty()
        ));

        let second = store
            .redeem_invite(
                &RedeemInviteInput::builder()
                    .invite_secret(InviteSecret::generate())
                    .device_name("Attacker")
                    .platform("ios")
                    .build(),
                1002,
            )
            .unwrap();
        assert!(matches!(
            second,
            RedeemInviteResult::Rejected {
                reason: RedeemRejection::InvalidSecret,
                locked_out_invite_ids,
            } if locked_out_invite_ids == vec![invite.invite_id.clone()]
        ));

        // Even the real secret is now rejected because the invite is locked out.
        let real = store
            .redeem_invite(
                &RedeemInviteInput::builder()
                    .invite_secret(invite.secret)
                    .device_name("Owner")
                    .platform("ios")
                    .build(),
                1003,
            )
            .unwrap();
        assert!(matches!(
            real,
            RedeemInviteResult::Rejected {
                reason: RedeemRejection::LockedOut,
                ..
            }
        ));
    }
}
