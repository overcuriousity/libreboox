//! Enrollment codes, devices and their revocation.

use oc_kit::OcError;
use rand::RngExt;
use serde::Serialize;

use crate::app::AppState;
use crate::error::Error;
use crate::gateway::principal;
use crate::store::{Store, token, token_hash};

const ALPHABET: &[u8] = b"23456789ABCDEFGHJKMNPQRSTUVWXYZ";
const CODE_LEN: usize = 8;
const CODE_TTL: i64 = 600;
/// How long after a revoke [`Store::undo_revoke`] still restores the device.
pub const UNDO_SECS: i64 = 10;

/// A fresh enrollment: the device and the secrets handed to the companion once.
pub struct Enrolled {
    pub device_id: String,
    pub account: String,
    /// The account's login secret (`account.code` of the profile).
    pub login: String,
    pub companion: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeviceSummary {
    pub id: String,
    pub model: Option<String>,
    pub account: String,
    pub created_at: Option<i64>,
    pub last_signin_at: Option<i64>,
    pub revoked: bool,
}

/// The code as stored and compared: trimmed, upper case.
fn normalize(code: &str) -> String {
    code.trim().to_ascii_uppercase()
}

fn new_code() -> String {
    let mut rng = rand::rng();
    (0..CODE_LEN).map(|_| char::from(ALPHABET[rng.random_range(0..ALPHABET.len())])).collect()
}

fn new_id() -> String {
    let mut b = [0u8; 16];
    rand::rng().fill(&mut b);
    hex::encode(b)
}

impl Store {
    /// A single-use code, valid for 10 minutes, stored hashed. Only USB setup hands them out.
    pub async fn issue_enrollment_code(&self) -> Result<String, Error> {
        let expires = (self.clock)() + CODE_TTL;
        for _ in 0..5 {
            let code = new_code();
            let hash = token_hash(&code);
            let done =
                sqlx::query!("INSERT OR IGNORE INTO enrollment (code_hash, expires_at) VALUES (?, ?)", hash, expires)
                    .execute(self.pool())
                    .await
                    .map_err(OcError::from)?;
            if done.rows_affected() == 1 {
                return Ok(code);
            }
        }
        Err(Error::Config("Could not allocate an enrollment code.".into()))
    }

    /// Redeems `code` for a device. `None` when the code is unknown, used or expired, or when
    /// `installation` belongs to a device with another native identity (then the code stays unused).
    /// The same installation and identity reuse their device with new secrets, un-revoked.
    pub async fn enroll(
        &self,
        code: &str,
        installation: &str,
        native_device_id: &str,
        model: &str,
    ) -> Result<Option<Enrolled>, Error> {
        let now = (self.clock)();
        let code_hash = token_hash(&normalize(code));
        let hint = self.device_hash(native_device_id);
        let (login, companion) = (token(), token());
        let (login_hash, companion_hash) = (token_hash(&login), token_hash(&companion));
        let mut tx = self.pool().begin().await.map_err(OcError::from)?;
        let used = sqlx::query!(
            "UPDATE enrollment SET used_at = ? WHERE code_hash = ? AND used_at IS NULL AND expires_at > ?",
            now,
            code_hash,
            now
        )
        .execute(&mut *tx)
        .await
        .map_err(OcError::from)?;
        if used.rows_affected() != 1 {
            return Ok(None);
        }
        let prev = sqlx::query!(
            r#"SELECT id AS "id!", account AS "account!", identity_hint FROM device WHERE installation_id = ?"#,
            installation
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(OcError::from)?;
        let (device_id, account) = if let Some(p) = prev {
            // No hint: stored before hints were keyed; this enrollment's identity is taken.
            if p.identity_hint.as_deref().is_some_and(|h| h != hint) {
                return Ok(None);
            }
            sqlx::query!("DELETE FROM grants WHERE device_id = ?", p.id)
                .execute(&mut *tx)
                .await
                .map_err(OcError::from)?;
            sqlx::query!(
                "UPDATE device SET model = ?, identity_hint = ?, login_hash = ?, companion_hash = ?, \
                 bearer_hash = NULL, bearer_expires = NULL, revoked = 0 WHERE id = ?",
                model,
                hint,
                login_hash,
                companion_hash,
                p.id
            )
            .execute(&mut *tx)
            .await
            .map_err(OcError::from)?;
            (p.id, p.account)
        } else {
            let id = new_id();
            let account = format!("device-{id}@libreboox.invalid");
            sqlx::query!(
                "INSERT INTO device (id, installation_id, model, identity_hint, account, login_hash, companion_hash, created_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                id,
                installation,
                model,
                hint,
                account,
                login_hash,
                companion_hash,
                now
            )
            .execute(&mut *tx)
            .await
            .map_err(OcError::from)?;
            (id, account)
        };
        tx.commit().await.map_err(OcError::from)?;
        Ok(Some(Enrolled { device_id, account, login, companion }))
    }

    /// The id of the live device holding this companion token.
    pub async fn device_by_companion(&self, token: &str) -> Result<Option<String>, Error> {
        let hash = token_hash(token);
        let row = sqlx::query!("SELECT id FROM device WHERE companion_hash = ? AND revoked = 0", hash)
            .fetch_optional(self.pool())
            .await
            .map_err(OcError::from)?;
        Ok(row.and_then(|r| r.id))
    }

    /// The id of the live device holding this native bearer token (not revoked, not expired).
    pub async fn device_by_bearer(&self, token: &str) -> Result<Option<String>, Error> {
        let hash = token_hash(token);
        let now = (self.clock)();
        let row = sqlx::query!(
            "SELECT id FROM device WHERE bearer_hash = ? AND revoked = 0 AND (bearer_expires IS NULL OR bearer_expires > ?)",
            hash,
            now
        )
        .fetch_optional(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(row.and_then(|r| r.id))
    }

    /// Marks the device revoked by `by`. `false` when it was already revoked: then the first revoke's
    /// time and author stay, so a later revoke never makes it undoable. A companion's revoke deletes
    /// the grants at once; an owner's keeps them for Undo (every grant lookup needs an unrevoked
    /// device, so they are inert) until [`Store::purge_revoked_grants`] runs after [`UNDO_SECS`].
    pub async fn revoke_device(&self, id: &str, by: Revoker) -> Result<bool, Error> {
        let now = (self.clock)();
        let by = by.as_str();
        let mut tx = self.pool().begin().await.map_err(OcError::from)?;
        let done = sqlx::query!(
            "UPDATE device SET revoked = 1, revoked_at = ?, revoked_by = ? WHERE id = ? AND revoked = 0",
            now,
            by,
            id
        )
        .execute(&mut *tx)
        .await
        .map_err(OcError::from)?;
        if by == Revoker::Companion.as_str() {
            sqlx::query!("DELETE FROM grants WHERE device_id = ?", id)
                .execute(&mut *tx)
                .await
                .map_err(OcError::from)?;
        }
        tx.commit().await.map_err(OcError::from)?;
        Ok(done.rows_affected() == 1)
    }

    /// Deletes the grants of every device whose revoke can no longer be undone. The number deleted.
    pub async fn purge_revoked_grants(&self) -> Result<u64, Error> {
        let since = (self.clock)() - UNDO_SECS;
        let owner = Revoker::Owner.as_str();
        let done = sqlx::query!(
            "DELETE FROM grants WHERE device_id IN (SELECT id FROM device WHERE revoked = 1
               AND NOT (revoked_by IS ? AND revoked_at IS NOT NULL AND revoked_at >= ?))",
            owner,
            since
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(done.rows_affected())
    }

    /// Undoes an owner's revoke made at most [`UNDO_SECS`] ago. `false` when there is none to undo;
    /// a companion's revoke is never undone.
    pub async fn undo_revoke(&self, id: &str) -> Result<bool, Error> {
        let since = (self.clock)() - UNDO_SECS;
        let owner = Revoker::Owner.as_str();
        let done = sqlx::query!(
            "UPDATE device SET revoked = 0, revoked_at = NULL, revoked_by = NULL
             WHERE id = ? AND revoked = 1 AND revoked_by = ? AND revoked_at >= ?",
            id,
            owner,
            since
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(done.rows_affected() == 1)
    }

    /// One device.
    pub async fn device(&self, id: &str) -> Result<Option<DeviceSummary>, Error> {
        Ok(self.list_devices().await?.into_iter().find(|d| d.id == id))
    }

    /// Every device, oldest first.
    pub async fn list_devices(&self) -> Result<Vec<DeviceSummary>, Error> {
        let rows = sqlx::query!(
            r#"SELECT id AS "id!", model, account AS "account!", created_at, last_signin_at,
                      revoked AS "revoked!: bool"
               FROM device ORDER BY created_at, id"#
        )
        .fetch_all(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(rows
            .into_iter()
            .map(|r| DeviceSummary {
                id: r.id,
                model: r.model,
                account: r.account,
                created_at: r.created_at,
                last_signin_at: r.last_signin_at,
                revoked: r.revoked,
            })
            .collect())
    }
}

/// Who revoked a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Revoker {
    /// The owner, in the web UI; undoable for [`UNDO_SECS`].
    Owner,
    /// The companion app on the device; never undone.
    Companion,
}

impl Revoker {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Companion => "companion",
        }
    }
}

/// Revokes the device at once (`false` when it already was), replaces the book-upload key (the
/// tablet's copy of it stops working), then ends its Sync Gateway sessions.
/// The Gateway part is best effort: a revoked device's front session ids no longer resolve anyway,
/// so a failure is logged, not returned. The companion waits for it; the owner's answer does not, so
/// a slow Gateway never eats into the Undo window.
pub async fn revoke(st: &AppState, id: &str, by: Revoker) -> Result<bool, Error> {
    let changed = st.store.revoke_device(id, by).await?;
    if changed && let Err(e) = crate::ai::cloud_config::rotate_key(st).await {
        tracing::warn!("Could not replace the book-upload key: {e}");
    }
    match by {
        Revoker::Companion => end_sessions(st, id).await,
        Revoker::Owner => {
            let (st, id) = (st.clone(), id.to_owned());
            tokio::spawn(async move {
                end_sessions(&st, &id).await;
                // Once Undo is over the grants go; a restart in between leaves it to the next start.
                tokio::time::sleep(std::time::Duration::from_secs(UNDO_SECS.unsigned_abs() + 1)).await;
                if let Err(e) = st.store.purge_revoked_grants().await {
                    tracing::warn!("Could not delete a revoked device's grants: {e}");
                }
            });
        }
    }
    Ok(changed)
}

async fn end_sessions(st: &AppState, id: &str) {
    let _users = st.gateway.lock_users().await;
    if let Err(e) = st.gateway.delete_sessions(&principal(id)).await {
        tracing::warn!("Sync Gateway session cleanup failed: {e}");
    }
}
