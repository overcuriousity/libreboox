//! Setup sessions: one press of **Create setup code** (Set up tablet, Command line). The setup code is random (256 bits), shown once,
//! stored only as SHA-256, valid [`TTL`] seconds and bound to the owner who made it. It never appears
//! in a URL or a log.

use oc_kit::OcError;

use crate::error::Error;
use crate::store::{Store, token, token_hash};

/// How long a setup code is valid.
pub const TTL: i64 = 30 * 60;
/// Enrollment codes one setup session may hand out (re-runs after a pulled cable need a new one).
pub const ENROLL_CODES_MAX: i64 = 10;
/// How long past [`TTL`] the read-only `signed-in` route still accepts a setup code (the 5-minute
/// wait after the reboot may start near the end of the 30).
pub const SIGNED_IN_GRACE: i64 = 10 * 60;
/// Open setup codes one owner may hold: one per tablet set up at the same time, with room to spare.
pub const OPEN_MAX: i64 = 10;
/// Longest `Authorization: Setup` value looked up.
pub const CODE_MAX: usize = 128;

#[derive(Debug, Clone)]
pub struct Session {
    pub code_hash: String,
    pub owner_id: i64,
    pub created_at: i64,
}

impl Store {
    /// A new setup session for `owner_id`; its code. The owner's earlier codes keep working (several
    /// tablets may be set up at once), except that only the newest [`OPEN_MAX`] stay open; expired
    /// sessions are deleted on the way.
    pub async fn create_setup_session(&self, owner_id: i64) -> Result<String, Error> {
        let now = (self.clock)();
        let keep = OPEN_MAX - 1;
        sqlx::query!(
            "DELETE FROM setup_session WHERE expires_at <= ?1 OR code_hash IN (
               SELECT code_hash FROM setup_session WHERE owner_id = ?2
               ORDER BY created_at DESC, rowid DESC LIMIT -1 OFFSET ?3)",
            now,
            owner_id,
            keep
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        let code = token();
        let hash = token_hash(&code);
        let expires = now + TTL;
        sqlx::query!(
            "INSERT INTO setup_session (code_hash, owner_id, created_at, expires_at) VALUES (?, ?, ?, ?)",
            hash,
            owner_id,
            now,
            expires
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(code)
    }

    /// The session of `code`, live or at most `grace` seconds past its expiry, whose owner still
    /// exists and is not disabled.
    pub async fn setup_session(&self, code: &str, grace: i64) -> Result<Option<Session>, Error> {
        if code.is_empty() || code.len() > CODE_MAX {
            return Ok(None);
        }
        let now = (self.clock)() - grace;
        let hash = token_hash(code);
        let row = sqlx::query!(
            r#"SELECT s.code_hash AS "code_hash!", s.owner_id, s.created_at FROM setup_session s
               JOIN oc_users u ON u.id = s.owner_id AND u.disabled_at IS NULL
               WHERE s.code_hash = ? AND s.expires_at > ?"#,
            hash,
            now
        )
        .fetch_optional(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(row.map(|r| Session { code_hash: r.code_hash, owner_id: r.owner_id, created_at: r.created_at }))
    }

    /// Counts one enrollment code against the session; `false` once [`ENROLL_CODES_MAX`] were handed out.
    pub async fn take_enroll_slot(&self, code_hash: &str) -> Result<bool, Error> {
        let done = sqlx::query!(
            "UPDATE setup_session SET enroll_codes = enroll_codes + 1 WHERE code_hash = ? AND enroll_codes < ?",
            code_hash,
            ENROLL_CODES_MAX
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(done.rows_affected() == 1)
    }

    /// Whether the live device of `installation` signed in to the BOOX side, or made any request
    /// with its native bearer, at or after `since`. The companion signs in during provision, before
    /// `finish`, and the bearer lives 180 days: after the restart the apps mostly just use it.
    pub async fn signed_in_since(&self, installation: &str, since: i64) -> Result<bool, Error> {
        let at = sqlx::query_scalar!(
            r#"SELECT max(coalesce(last_signin_at, 0), coalesce(last_seen_at, 0)) AS "at: i64"
               FROM device WHERE installation_id = ? AND revoked = 0"#,
            installation
        )
        .fetch_optional(self.pool())
        .await
        .map_err(OcError::from)?
        .flatten();
        Ok(at.is_some_and(|t| t >= since))
    }
}
