//! `users/syncToken` and `users/updateSyncChannels`: the tablet's Sync Gateway session and the
//! channels it subscribes to. Behaviour follows Alexandria's `session.go` and `channels.go`; the
//! code is libreboox's own. The tablet never sees a backend session id, only a front id (`QSG…`) that
//! the `_blipsync` tunnel maps to it. The grant is keyed by the front id's hash.

use std::collections::BTreeSet;
use std::time::Duration;

use axum::http::StatusCode;
use oc_kit::OcError;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::app::AppState;
use crate::error::Error;
use crate::gateway::{CHANNEL_MAX, COOKIE_NAME, principal};
use crate::store::{Store, token, token_hash};

/// How long one backend session lives; the proxy renews it, the tablet never sees it.
pub const BACKEND_SESSION_TTL: Duration = Duration::from_secs(24 * 3600);
/// How long the tablet's front session id stays valid without use: 180 days.
pub const SESSION_TTL: i64 = 180 * 24 * 3600;
const CHANNELS_MAX: usize = 10_000;

type Fail = StatusCode;

fn internal(e: &Error) -> Fail {
    tracing::error!("sync request failed: {e}");
    StatusCode::SERVICE_UNAVAILABLE
}

fn gateway(route: &'static str) -> impl Fn(Error) -> Fail {
    move |e| {
        tracing::warn!(route, "Sync Gateway call failed: {e}");
        StatusCode::SERVICE_UNAVAILABLE
    }
}

impl Store {
    /// The stored channels of a live device; `None` once it is revoked or gone.
    async fn device_channels(&self, id: &str) -> Result<Option<Vec<String>>, Error> {
        let raw = sqlx::query_scalar!(r#"SELECT channels AS "channels!" FROM device WHERE id = ? AND revoked = 0"#, id)
            .fetch_optional(self.pool())
            .await
            .map_err(OcError::from)?;
        Ok(raw.map(|r| serde_json::from_str(&r).unwrap_or_default()))
    }

    /// `false` when the device was revoked meanwhile.
    async fn set_device_channels(&self, id: &str, channels: &[String]) -> Result<bool, Error> {
        let raw = serde_json::to_string(channels).map_err(OcError::internal)?;
        let done = sqlx::query!("UPDATE device SET channels = ? WHERE id = ? AND revoked = 0", raw, id)
            .execute(self.pool())
            .await
            .map_err(OcError::from)?;
        Ok(done.rows_affected() == 1)
    }

    /// Stores a session grant for a live device, keyed by the hash of its front id, and drops the
    /// device's expired session grants; `false` when the device was revoked meanwhile.
    async fn insert_session_grant(
        &self,
        front: &str,
        device: &str,
        backend: &str,
        backend_expires: i64,
    ) -> Result<bool, Error> {
        let now = (self.clock)();
        let expires = now + SESSION_TTL;
        let id = token_hash(front);
        let mut tx = self.pool().begin().await.map_err(OcError::from)?;
        sqlx::query!("DELETE FROM grants WHERE device_id = ? AND kind = 'session' AND expires_at <= ?", device, now)
            .execute(&mut *tx)
            .await
            .map_err(OcError::from)?;
        let done = sqlx::query!(
            "INSERT INTO grants (id, device_id, kind, secret, expires_at, backend_session, backend_expires)
             SELECT ?1, id, 'session', '', ?2, ?3, ?4 FROM device WHERE id = ?5 AND revoked = 0",
            id,
            expires,
            backend,
            backend_expires,
            device
        )
        .execute(&mut *tx)
        .await
        .map_err(OcError::from)?;
        tx.commit().await.map_err(OcError::from)?;
        Ok(done.rows_affected() == 1)
    }
}

/// `GET users/syncToken`: brings the device's Gateway user up to date, opens a backend session and
/// hands the tablet a front id for it.
pub(super) async fn sync_token(st: &AppState, device: &str) -> Result<Value, Fail> {
    let fail = gateway("users/syncToken");
    let p = principal(device);
    let _users = st.gateway.lock_users().await;
    let channels = st.store.device_channels(device).await.map_err(|e| internal(&e))?.ok_or(StatusCode::UNAUTHORIZED)?;
    st.gateway.ensure_user(&p, &channels).await.map_err(&fail)?;
    let (backend, backend_expires) = st.gateway.create_session(&p, BACKEND_SESSION_TTL).await.map_err(&fail)?;
    let front = format!("QSG{}", token());
    let stored = st.store.insert_session_grant(&front, device, &backend, backend_expires.unix_timestamp()).await;
    if !matches!(stored, Ok(true)) {
        if let Err(e) = st.gateway.delete_session(&backend).await {
            tracing::warn!(route = "users/syncToken", "Sync Gateway session cleanup failed: {e}");
        }
        return Err(match stored {
            Err(e) => internal(&e),
            Ok(_) => StatusCode::UNAUTHORIZED,
        });
    }
    Ok(json!({"cookie_name": COOKIE_NAME, "session_id": front}))
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ChannelsBody {
    List(Vec<String>),
    Update {
        #[serde(default)]
        channels: Vec<String>,
        #[serde(default)]
        action: Option<String>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Set,
    Add,
    Remove,
}

/// `POST users/updateSyncChannels`: the body is a JSON array (set) or `{channels, action}` with
/// action `set`, `add` or `remove`. Only channels inside the installation's namespace (`<uid>-…`) are
/// kept. The Gateway user changes first; if that fails nothing is stored.
pub(super) async fn update_channels(st: &AppState, device: &str, body: &[u8]) -> Result<Value, Fail> {
    let (requested, action) = match serde_json::from_slice(body).map_err(|_| StatusCode::BAD_REQUEST)? {
        ChannelsBody::List(c) => (c, Action::Set),
        ChannelsBody::Update { channels, action } => {
            let action = match action.as_deref() {
                None | Some("" | "set") => Action::Set,
                Some("add") => Action::Add,
                Some("remove") => Action::Remove,
                Some(_) => return Err(StatusCode::BAD_REQUEST),
            };
            (channels, action)
        }
    };
    if requested.len() > CHANNELS_MAX || requested.iter().any(|c| c.len() > CHANNEL_MAX) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let prefix = format!("{}-", st.store.uid());
    let _users = st.gateway.lock_users().await;
    let previous = st.store.device_channels(device).await.map_err(|e| internal(&e))?.ok_or(StatusCode::UNAUTHORIZED)?;
    let mut set: BTreeSet<String> = match action {
        Action::Set => BTreeSet::new(),
        Action::Add | Action::Remove => previous.into_iter().collect(),
    };
    for c in requested.into_iter().filter(|c| c.starts_with(&prefix)) {
        if action == Action::Remove {
            set.remove(&c);
        } else {
            set.insert(c);
        }
    }
    let accepted: Vec<String> = set.into_iter().collect();
    st.gateway.ensure_user(&principal(device), &accepted).await.map_err(gateway("users/updateSyncChannels"))?;
    if !st.store.set_device_channels(device, &accepted).await.map_err(|e| internal(&e))? {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(json!({"channels": accepted}))
}
