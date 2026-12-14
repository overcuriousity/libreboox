//! The native account API the tablet's launcher and sync client call (`users/signin`, `users/me`,
//! `token/refresh`, the storage figures, the note-tree version). Behaviour follows Alexandria's
//! `service.go` account handler; the code is libreboox's own.

use axum::body::to_bytes;
use axum::extract::Request;
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use oc_kit::OcError;
use serde::Deserialize;
use serde_json::{Value, json};

use super::envelope;
use super::sinks::{self, Category};
use crate::app::AppState;
use crate::error::Error;
use crate::store::{Store, token, token_hash};

const BODY_MAX: usize = 64 * 1024;
/// How long a native bearer lives: 180 days.
const BEARER_TTL: i64 = 180 * 24 * 3600;
const STORAGE_LIMIT: i64 = 1 << 40;
const FINGERPRINT_MAX: usize = 200;
/// How often a device's `last_seen_at` is written at most, in seconds.
const SEEN_EVERY: i64 = 30;

/// A signed-in device, as the bearer identifies it.
struct Native {
    id: String,
    account: String,
    expires: i64,
}

/// What a handler answers with besides success: an HTTP status in the envelope.
type Fail = StatusCode;

fn internal(e: &Error) -> Fail {
    tracing::error!("account request failed: {e}");
    StatusCode::SERVICE_UNAVAILABLE
}

impl Store {
    async fn signin_row(&self, account: &str) -> Result<Option<(String, String, Option<String>)>, Error> {
        let row = sqlx::query!(
            r#"SELECT id AS "id!", login_hash AS "login_hash!", fingerprint FROM device
               WHERE account = ? AND revoked = 0 AND login_hash IS NOT NULL"#,
            account
        )
        .fetch_optional(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(row.map(|r| (r.id, r.login_hash, r.fingerprint)))
    }

    /// Stores a fresh bearer and binds the fingerprint if none is bound. `false` when another
    /// fingerprint is bound (or the device was revoked meanwhile).
    async fn issue_bearer(&self, id: &str, fingerprint: &str, bearer: &str, expires: i64) -> Result<bool, Error> {
        let hash = token_hash(bearer);
        let now = (self.clock)();
        let done = sqlx::query!(
            "UPDATE device SET fingerprint = ?1, bearer_hash = ?2, bearer_expires = ?3, last_signin_at = ?5,
               last_seen_at = ?5
             WHERE id = ?4 AND revoked = 0 AND (fingerprint IS NULL OR fingerprint = ?1)",
            fingerprint,
            hash,
            expires,
            id,
            now
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(done.rows_affected() == 1)
    }

    /// The live device holding this bearer. `allow_expired` is for `token/refresh` only.
    async fn native_device(&self, bearer: &str, allow_expired: bool) -> Result<Option<Native>, Error> {
        let hash = token_hash(bearer);
        let now = (self.clock)();
        let row = sqlx::query!(
            r#"SELECT id AS "id!", account AS "account!", bearer_expires FROM device
               WHERE bearer_hash = ?1 AND revoked = 0 AND (?2 OR bearer_expires IS NULL OR bearer_expires > ?3)"#,
            hash,
            allow_expired,
            now
        )
        .fetch_optional(self.pool())
        .await
        .map_err(OcError::from)?;
        let Some(r) = row else { return Ok(None) };
        self.note_seen(&r.id, now).await?;
        Ok(Some(Native { id: r.id, account: r.account, expires: r.bearer_expires.unwrap_or(0) }))
    }

    /// Notes a bearer request of device `id` (at most every [`SEEN_EVERY`] seconds).
    async fn note_seen(&self, id: &str, now: i64) -> Result<(), Error> {
        let before = now - SEEN_EVERY;
        sqlx::query!(
            "UPDATE device SET last_seen_at = ?1 WHERE id = ?2 AND (last_seen_at IS NULL OR last_seen_at <= ?3)",
            now,
            id,
            before
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(())
    }

    async fn extend_bearer(&self, id: &str, bearer: &str, expires: i64) -> Result<(), Error> {
        let hash = token_hash(bearer);
        sqlx::query!(
            "UPDATE device SET bearer_expires = ? WHERE id = ? AND revoked = 0 AND bearer_hash = ?",
            expires,
            id,
            hash
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(())
    }

    async fn blob_exists(&self, key: &str) -> Result<bool, Error> {
        let n = sqlx::query_scalar!(r#"SELECT COUNT(*) AS "n!: i64" FROM blob WHERE key = ?"#, key)
            .fetch_one(self.pool())
            .await
            .map_err(OcError::from)?;
        Ok(n > 0)
    }

    /// Stored bytes per domain (the second key segment) under this installation's prefix.
    async fn storage_by_domain(&self) -> Result<Vec<(String, i64)>, Error> {
        let prefix = format!("{}/", self.uid());
        let upper = format!("{}0", self.uid());
        let skip = i64::try_from(prefix.len() + 1).unwrap_or(i64::MAX);
        let rows = sqlx::query!(
            r#"SELECT substr(substr(key, ?3), 1, instr(substr(key, ?3) || '/', '/') - 1) AS "domain!: String",
                      COALESCE(SUM(size), 0) AS "bytes!: i64"
               FROM blob WHERE key >= ?1 AND key < ?2 GROUP BY 1 ORDER BY 1"#,
            prefix,
            upper,
            skip
        )
        .fetch_all(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(rows.into_iter().map(|r| (r.domain, r.bytes)).collect())
    }
}

/// [`Store::device_hash`] of the lowercased, trimmed `DeviceUniqueId` (else `Mac`) header.
fn fingerprint(store: &Store, headers: &HeaderMap) -> Option<String> {
    let get = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).filter(|v| !v.is_empty());
    let v = get("DeviceUniqueId").or_else(|| get("Mac"))?.trim().to_ascii_lowercase();
    (!v.is_empty() && v.len() <= FINGERPRINT_MAX).then(|| store.device_hash(&v))
}

/// `Authorization: Bearer <t>`, or Onyx's storage SDK's bare 43-character base64url value.
fn bearer(headers: &HeaderMap) -> Option<&str> {
    let v = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    if let Some(t) = v.strip_prefix("Bearer ") {
        return (!t.is_empty()).then_some(t);
    }
    (v.len() == 43 && v.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')).then_some(v)
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// A success response: the envelope around `data`, valid until `expires`.
fn ok(data: Value, expires: i64) -> Response {
    envelope::ok(data, expires)
}

/// Checks the bearer of a live device, for handlers outside this module that answer to a signed-in
/// device only. `401` when the bearer is missing, unknown, expired or revoked.
pub(crate) async fn authenticate(st: &AppState, headers: &HeaderMap) -> Result<(), StatusCode> {
    let presented = bearer(headers).ok_or(StatusCode::UNAUTHORIZED)?;
    let dev = st.store.native_device(presented, false).await.map_err(|e| internal(&e))?;
    dev.map(|_| ()).ok_or(StatusCode::UNAUTHORIZED)
}

pub async fn handle(st: &AppState, path: &str, req: Request) -> Response {
    let method = req.method().clone();
    if method == Method::GET && path == "/service/core/feature" {
        return core_feature();
    }
    let known = matches!(
        (&method, path),
        (
            &Method::POST,
            "/users/signin"
                | "/users/checkRegistrationStatus"
                | "/notes/version"
                | "/users/device"
                | "/devices/logout"
                | "/users/updateSyncChannels"
        ) | (
            &Method::GET,
            "/users/me"
                | "/token/refresh"
                | "/statistics/user/left"
                | "/statistics/v2/user/storage"
                | "/users/syncToken"
                | "/config/stss"
        )
    );
    if !known {
        sinks::record(&st.store, &method, req.uri().path(), Category::Unknown).await;
        return envelope::fail(StatusCode::NOT_IMPLEMENTED);
    }
    let res = if method == Method::POST && matches!(path, "/users/signin" | "/users/checkRegistrationStatus") {
        signin(st, path, req).await
    } else {
        native(st, path, req).await
    };
    res.unwrap_or_else(envelope::fail)
}

/// Alexandria's answer, kept byte for byte in shape (`tests/fixtures/core_feature.json`): the
/// launcher's SIM check reads it anonymously.
fn core_feature() -> Response {
    axum::Json(json!({"result_code": 0, "message": "SUCCESS", "data": {"list": [
        {"key": "thirdPartySms", "config": {}},
        {"key": "thirdPartyPhoneCall", "config": {}},
    ]}}))
    .into_response()
}

async fn signin(st: &AppState, path: &str, req: Request) -> Result<Response, Fail> {
    let (parts, body) = req.into_parts();
    let fp = fingerprint(&st.store, &parts.headers).ok_or(StatusCode::UNAUTHORIZED)?;
    let bytes = to_bytes(body, BODY_MAX).await.map_err(|_| StatusCode::BAD_REQUEST)?;
    let field = |name: &str| {
        url::form_urlencoded::parse(&bytes).find(|(k, _)| k == name).map(|(_, v)| v.into_owned()).unwrap_or_default()
    };
    let (account, code) = (field("account"), field("code"));
    let (id, expected, bound) =
        st.store.signin_row(&account).await.map_err(|e| internal(&e))?.ok_or(StatusCode::UNAUTHORIZED)?;
    if path == "/users/checkRegistrationStatus" {
        return Ok(ok(json!({"isRegistered": true}), (st.store.clock)() + BEARER_TTL));
    }
    let code_ok = constant_time_eq(&expected, &token_hash(&code));
    if !code_ok || bound.is_some_and(|b| b != fp) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let (t, expires) = (token(), (st.store.clock)() + BEARER_TTL);
    if !st.store.issue_bearer(&id, &fp, &t, expires).await.map_err(|e| internal(&e))? {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(ok(json!({"token": t, "tokenExpiredAt": expires}), expires))
}

/// Only `ossKey` matters; every other field is ignored whatever its type, so a firmware that adds
/// or retypes one does not make ksync repeat the whole note-tree upload.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NoteVersion {
    oss_key: String,
}

async fn native(st: &AppState, path: &str, req: Request) -> Result<Response, Fail> {
    let refresh = path == "/token/refresh";
    let (parts, body) = req.into_parts();
    let presented = bearer(&parts.headers).ok_or(StatusCode::UNAUTHORIZED)?;
    let dev =
        st.store.native_device(presented, refresh).await.map_err(|e| internal(&e))?.ok_or(StatusCode::UNAUTHORIZED)?;
    let data = match path {
        "/users/me" => json!({
            "id": 2_000_000_001_i64, "uid": st.store.uid(), "name": "libreboox", "nickname": "libreboox",
            "email": dev.account, "parent": "", "storage_limit": STORAGE_LIMIT, "storage_used": 0,
        }),
        "/token/refresh" => {
            let expires = (st.store.clock)() + BEARER_TTL;
            st.store.extend_bearer(&dev.id, presented, expires).await.map_err(|e| internal(&e))?;
            return Ok(ok(json!({"token": presented, "tokenExpiredAt": expires}), expires));
        }
        "/notes/version" => {
            let bytes = to_bytes(body, BODY_MAX).await.map_err(|_| StatusCode::BAD_REQUEST)?;
            let v: NoteVersion = serde_json::from_slice(&bytes).map_err(|_| StatusCode::BAD_REQUEST)?;
            if !v.oss_key.starts_with(&format!("{}/note/pb/", st.store.uid())) || v.oss_key.contains("..") {
                return Err(StatusCode::BAD_REQUEST);
            }
            if !st.store.blob_exists(&v.oss_key).await.map_err(|e| internal(&e))? {
                return Err(StatusCode::NOT_FOUND);
            }
            json!({})
        }
        "/users/syncToken" => super::sync::sync_token(st, &dev.id).await?,
        "/config/stss" => super::oss::sts(st, &dev.id).await?,
        "/users/updateSyncChannels" => {
            let bytes = to_bytes(body, BODY_MAX).await.map_err(|_| StatusCode::BAD_REQUEST)?;
            super::sync::update_channels(st, &dev.id, &bytes).await?
        }
        "/users/device" | "/devices/logout" => json!({}),
        "/statistics/user/left" => json!({
            "storage_left": STORAGE_LIMIT, "storage_limit": STORAGE_LIMIT, "storage_used": 0, "storage_red": 1_048_576,
        }),
        _ => return storage(st).await,
    };
    Ok(ok(data, dev.expires))
}

/// The launcher's `CloudStorageStatusBean` reads this object directly: no envelope.
async fn storage(st: &AppState) -> Result<Response, Fail> {
    let domains = st.store.storage_by_domain().await.map_err(|e| internal(&e))?;
    let used: i64 = domains.iter().map(|(_, b)| b).sum();
    let total = STORAGE_LIMIT.max(used);
    let mut data = serde_json::Map::new();
    for (domain, bytes) in domains {
        let name = match domain.as_str() {
            "note" => "Notebook resources".to_owned(),
            "reader" => "Reading resources".to_owned(),
            "calendar" => "Calendar resources".to_owned(),
            other => format!("{other} resources"),
        };
        data.insert(domain, json!({"name": name, "data": bytes}));
    }
    data.insert("left".into(), json!({"name": "Available", "data": total - used}));
    Ok(axum::Json(json!({"total": total, "data": data})).into_response())
}
