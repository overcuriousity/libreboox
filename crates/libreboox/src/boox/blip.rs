//! `GET /replicate/_blipsync`: the tablet's Couchbase Lite replication, tunnelled to Sync Gateway.
//! Behaviour follows Alexandria's `proxy.go` and `session.go`; the code is libreboox's own.
//!
//! The tablet presents the front id `users/syncToken` gave it as its `SyncGatewaySession` cookie.
//! libreboox looks up the grant (keyed by the id's hash), renews the backend session if it is about to
//! expire, and sends the upgrade on to Sync Gateway with the backend session as the only cookie.
//! After Sync Gateway's `101` the two connections are joined byte for byte, so BLIP subprotocols
//! and extensions pass untouched. A watchdog closes the tunnel once the grant expires or the device
//! is revoked. No timeout applies to the tunnel itself; replication may stay open for days.

use std::time::Duration;

use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use hyper::upgrade::{OnUpgrade, Upgraded};
use hyper_util::rt::TokioIo;
use oc_kit::OcError;

use super::envelope;
use super::sync::{BACKEND_SESSION_TTL, SESSION_TTL};
use crate::app::AppState;
use crate::error::Error;
use crate::gateway::{COOKIE_NAME, principal};
use crate::store::{Store, token_hash};

/// A backend session that expires sooner than this is replaced before connecting.
const RENEW_BEFORE: i64 = 5 * 60;
/// Opening the connection to Sync Gateway and reading its answer.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How often an open tunnel re-checks its grant.
const CHECK_EVERY: Duration = Duration::from_secs(1);
/// An open tunnel pushes its grant's expiry forward at most this often (seconds).
const EXTEND_EVERY: i64 = 3600;

/// Hop-by-hop headers (RFC 9110 §7.6.1, plus the proxy ones) and those libreboox sets itself or never
/// passes on: the client's cookies and credentials, and anything naming the client's address.
const DROPPED: [&str; 16] = [
    "connection",
    "keep-alive",
    "proxy-connection",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "host",
    "cookie",
    "authorization",
    "content-length",
    "forwarded",
    "x-real-ip",
    "via",
];

struct Grant {
    device: String,
    backend: Option<String>,
    backend_expires: Option<i64>,
}

impl Store {
    /// The session grant `id` (a front id's hash), if it is unexpired and its device not revoked.
    async fn live_session(&self, id: &str) -> Result<Option<Grant>, Error> {
        let now = (self.clock)();
        let row = sqlx::query!(
            r#"SELECT g.device_id AS "device!", g.backend_session, g.backend_expires
               FROM grants g JOIN device d ON d.id = g.device_id
               WHERE g.id = ? AND g.kind = 'session' AND g.expires_at > ? AND d.revoked = 0"#,
            id,
            now
        )
        .fetch_optional(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(row.map(|r| Grant { device: r.device, backend: r.backend_session, backend_expires: r.backend_expires }))
    }

    /// Stores a fresh backend session on a live grant; `false` when the grant is gone.
    async fn set_backend_session(&self, id: &str, backend: &str, expires: i64) -> Result<bool, Error> {
        let now = (self.clock)();
        let done = sqlx::query!(
            "UPDATE grants SET backend_session = ?, backend_expires = ?
             WHERE id = ? AND kind = 'session' AND expires_at > ?
               AND device_id IN (SELECT id FROM device WHERE revoked = 0)",
            backend,
            expires,
            id,
            now
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(done.rows_affected() == 1)
    }

    /// Forgets grant `id`'s backend session if it is still `backend`, so the next connect makes a
    /// new one.
    async fn drop_backend_session(&self, id: &str, backend: &str) -> Result<(), Error> {
        sqlx::query!(
            "UPDATE grants SET backend_session = NULL, backend_expires = NULL
             WHERE id = ? AND kind = 'session' AND backend_session = ?",
            id,
            backend
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(())
    }

    /// The watchdog's check: `true` while grant `id` is live. One indexed read per call; the expiry
    /// is pushed forward only once it is more than an hour behind.
    async fn keep_session(&self, id: &str) -> Result<bool, Error> {
        let now = (self.clock)();
        let expires = sqlx::query_scalar!(
            r#"SELECT g.expires_at AS "expires!" FROM grants g JOIN device d ON d.id = g.device_id
               WHERE g.id = ? AND g.kind = 'session' AND g.expires_at > ? AND d.revoked = 0"#,
            id,
            now
        )
        .fetch_optional(self.pool())
        .await
        .map_err(OcError::from)?;
        let Some(expires) = expires else {
            return Ok(false);
        };
        let target = now + SESSION_TTL;
        if expires < target - EXTEND_EVERY {
            sqlx::query!(
                "UPDATE grants SET expires_at = ? WHERE id = ? AND kind = 'session' AND expires_at > ?",
                target,
                id,
                now
            )
            .execute(self.pool())
            .await
            .map_err(OcError::from)?;
        }
        Ok(true)
    }
}

fn internal(e: &Error) -> StatusCode {
    tracing::error!(route = "replicate", "BLIP tunnel failed: {e}");
    StatusCode::SERVICE_UNAVAILABLE
}

/// Answers `/replicate` and everything below it.
pub(super) async fn handle(st: &AppState, req: Request) -> Response {
    let path = req.uri().path();
    if path != "/replicate/_blipsync" && path != "/replicate" {
        return envelope::fail(StatusCode::NOT_FOUND);
    }
    match open(st, req).await {
        Ok(res) => res,
        Err(status) => envelope::fail(status),
    }
}

async fn open(st: &AppState, mut req: Request) -> Result<Response, StatusCode> {
    if req.method() != Method::GET || !wants_websocket(req.headers()) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let id = token_hash(front_id(req.headers()).ok_or(StatusCode::UNAUTHORIZED)?);
    let client = hyper::upgrade::on(&mut req);
    let mut retried = false;
    let (headers, backend_io) = loop {
        let grant = st.store.live_session(&id).await.map_err(|e| internal(&e))?.ok_or(StatusCode::UNAUTHORIZED)?;
        let backend = backend_session(st, &id, grant).await?;
        let upstream = upstream_request(st, &req, &backend)?;
        match tokio::time::timeout(CONNECT_TIMEOUT, connect(st, upstream)).await {
            Ok(Ok(Ok(up))) => break up,
            // The Gateway no longer knows the backend session (its data was reset or restored, or
            // an owner's revoke ended it before Undo): drop it, and connect once more with a new one.
            Ok(Ok(Err(StatusCode::UNAUTHORIZED))) if !retried => {
                tracing::info!(route = "replicate", "Sync Gateway refused the backend session; replacing it");
                st.store.drop_backend_session(&id, &backend).await.map_err(|e| internal(&e))?;
                retried = true;
            }
            Ok(Ok(Err(status))) => {
                tracing::warn!(route = "replicate", %status, "Sync Gateway refused the replication upgrade");
                if status == StatusCode::UNAUTHORIZED {
                    st.store.drop_backend_session(&id, &backend).await.map_err(|e| internal(&e))?;
                    return Err(status);
                }
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
            Ok(Err(e)) => {
                tracing::warn!(route = "replicate", "Sync Gateway did not take the replication upgrade: {e}");
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
            Err(_) => {
                tracing::warn!(route = "replicate", "Sync Gateway did not answer the replication upgrade in time");
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
        }
    };
    tokio::spawn(tunnel(st.store.clone(), id, st.backup.restore_watch(), client, backend_io));
    let mut res = Response::new(Body::empty());
    *res.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
    *res.headers_mut() = headers;
    Ok(res.into_response())
}

/// `Upgrade: websocket` with `upgrade` among the `Connection` tokens.
fn wants_websocket(h: &HeaderMap) -> bool {
    let upgrade =
        h.get_all(header::UPGRADE).iter().any(|v| v.to_str().is_ok_and(|v| v.eq_ignore_ascii_case("websocket")));
    upgrade && connection_tokens(h).any(|t| t.eq_ignore_ascii_case("upgrade"))
}

fn connection_tokens(h: &HeaderMap) -> impl Iterator<Item = &str> {
    h.get_all(header::CONNECTION).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(',')).map(str::trim)
}

/// The `SyncGatewaySession` cookie's value, from any `Cookie` header.
fn front_id(h: &HeaderMap) -> Option<&str> {
    h.get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|c| c.trim().split_once('='))
        .find(|(name, value)| *name == COOKIE_NAME && !value.is_empty())
        .map(|(_, value)| value)
}

/// The grant's backend session, replaced first when it expires within five minutes.
async fn backend_session(st: &AppState, id: &str, grant: Grant) -> Result<String, StatusCode> {
    let fresh_enough = |g: &Grant| {
        let now = (st.store.clock)();
        match (&g.backend, g.backend_expires) {
            (Some(b), Some(exp)) if exp > now + RENEW_BEFORE => Some(b.clone()),
            _ => None,
        }
    };
    if let Some(b) = fresh_enough(&grant) {
        return Ok(b);
    }
    // Serialised with syncToken and revoke; another tunnel may have renewed meanwhile.
    let _users = st.gateway.lock_users().await;
    let grant = st.store.live_session(id).await.map_err(|e| internal(&e))?.ok_or(StatusCode::UNAUTHORIZED)?;
    if let Some(b) = fresh_enough(&grant) {
        return Ok(b);
    }
    let (fresh, expires) =
        st.gateway.create_session(&principal(&grant.device), BACKEND_SESSION_TTL).await.map_err(|e| {
            tracing::warn!(route = "replicate", "Sync Gateway session renewal failed: {e}");
            StatusCode::SERVICE_UNAVAILABLE
        })?;
    match st.store.set_backend_session(id, &fresh, expires.unix_timestamp()).await {
        Ok(true) => Ok(fresh),
        stored => {
            if let Err(e) = st.gateway.delete_session(&fresh).await {
                tracing::warn!(route = "replicate", "Sync Gateway session cleanup failed: {e}");
            }
            Err(match stored {
                Err(e) => internal(&e),
                Ok(_) => StatusCode::UNAUTHORIZED,
            })
        }
    }
}

/// The client's upgrade as Sync Gateway gets it: path `/{db}/_blipsync` (query kept), `Host` the
/// Gateway's address, the backend session as the only cookie, every other end-to-end header
/// (all `Sec-WebSocket-*` among them) unchanged.
fn upstream_request(st: &AppState, req: &Request, backend: &str) -> Result<Request, StatusCode> {
    let public = st.gateway.public_url();
    let mut path = format!("/{}/_blipsync", st.gateway.db());
    if let Some(q) = req.uri().query() {
        path.push('?');
        path.push_str(q);
    }
    let named: Vec<String> = connection_tokens(req.headers()).map(str::to_ascii_lowercase).collect();
    let mut headers = HeaderMap::new();
    for (name, value) in req.headers() {
        let n = name.as_str();
        if DROPPED.contains(&n) || n.starts_with("x-forwarded-") || named.iter().any(|t| t == n) {
            continue;
        }
        headers.append(name.clone(), value.clone());
    }
    let bad = |_| {
        tracing::error!(route = "replicate", "cannot build the Sync Gateway upgrade request");
        StatusCode::SERVICE_UNAVAILABLE
    };
    let host = &public[url::Position::BeforeHost..url::Position::AfterPort];
    headers.insert(header::HOST, HeaderValue::from_str(host).map_err(bad)?);
    headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
    headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    headers.insert(header::COOKIE, HeaderValue::from_str(&format!("{COOKIE_NAME}={backend}")).map_err(bad)?);
    let mut out = Request::new(Body::empty());
    *out.uri_mut() = path.parse().map_err(|_| {
        tracing::error!(route = "replicate", "cannot build the Sync Gateway upgrade path");
        StatusCode::SERVICE_UNAVAILABLE
    })?;
    *out.headers_mut() = headers;
    Ok(out)
}

/// Sends the upgrade to Sync Gateway. `Ok(Ok(..))` is its `101`: the headers for the tablet and the
/// upgraded connection; `Ok(Err(status))` is any other answer.
async fn connect(
    st: &AppState,
    upstream: Request,
) -> Result<Result<(HeaderMap, Upgraded), StatusCode>, std::io::Error> {
    let addrs = st.gateway.public_url().socket_addrs(|| Some(80))?;
    let tcp = tokio::net::TcpStream::connect(addrs.as_slice()).await?;
    let (mut sender, conn) =
        hyper::client::conn::http1::handshake::<_, Body>(TokioIo::new(tcp)).await.map_err(std::io::Error::other)?;
    tokio::spawn(async move {
        if let Err(e) = conn.with_upgrades().await {
            tracing::debug!(route = "replicate", "Sync Gateway connection ended: {e}");
        }
    });
    let mut res = sender.send_request(upstream).await.map_err(std::io::Error::other)?;
    if res.status() != StatusCode::SWITCHING_PROTOCOLS {
        return Ok(Err(res.status()));
    }
    let mut headers = std::mem::take(res.headers_mut());
    // Sync Gateway's own session cookie is a backend credential.
    headers.remove(header::SET_COOKIE);
    for h in ["keep-alive", "proxy-connection", "transfer-encoding", "te", "trailer", "content-length"] {
        headers.remove(HeaderName::from_static(h));
    }
    let io = hyper::upgrade::on(res).await.map_err(std::io::Error::other)?;
    Ok(Ok((headers, io)))
}

/// Joins the tablet's connection to Sync Gateway's until either side closes or the watchdog stops
/// it; both are dropped on return.
async fn tunnel(
    store: Store,
    id: String,
    mut restoring: tokio::sync::watch::Receiver<bool>,
    client: OnUpgrade,
    backend: Upgraded,
) {
    let client = match client.await {
        Ok(c) => c,
        Err(e) => {
            tracing::debug!(route = "replicate", "the tablet's upgrade did not complete: {e}");
            return;
        }
    };
    let mut client = TokioIo::new(client);
    let mut backend = TokioIo::new(backend);
    tokio::select! {
        r = tokio::io::copy_bidirectional(&mut client, &mut backend) => {
            if let Err(e) = r {
                tracing::debug!(route = "replicate", "replication tunnel ended: {e}");
            }
        }
        _ = restoring.wait_for(|r| *r) => tracing::info!(route = "replicate", "replication tunnel closed: restore started"),
        () = watch(&store, &id) => tracing::info!(route = "replicate", "replication tunnel closed: session ended"),
    }
}

/// Returns once grant `id` has expired, its device is revoked, or the check fails.
async fn watch(store: &Store, id: &str) {
    let mut every = tokio::time::interval(CHECK_EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    every.tick().await;
    loop {
        every.tick().await;
        match store.keep_session(id).await {
            Ok(true) => {}
            Ok(false) => return,
            Err(e) => {
                tracing::warn!(route = "replicate", "replication session check failed: {e}");
                return;
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.append(HeaderName::from_static(k), HeaderValue::from_static(v));
        }
        h
    }

    #[test]
    fn front_id_is_found_among_cookies() {
        assert_eq!(front_id(&headers(&[("cookie", "a=1; SyncGatewaySession=QSGx; b=2")])), Some("QSGx"));
        assert_eq!(front_id(&headers(&[("cookie", "a=1"), ("cookie", "SyncGatewaySession=y")])), Some("y"));
        assert_eq!(front_id(&headers(&[("cookie", "SyncGatewaySession=")])), None);
        assert_eq!(front_id(&headers(&[("cookie", "syncgatewaysession=z")])), None);
        assert_eq!(front_id(&HeaderMap::new()), None);
    }

    #[test]
    fn websocket_upgrade_needs_both_headers() {
        assert!(wants_websocket(&headers(&[("connection", "keep-alive, Upgrade"), ("upgrade", "WebSocket")])));
        assert!(!wants_websocket(&headers(&[("upgrade", "websocket")])));
        assert!(!wants_websocket(&headers(&[("connection", "upgrade"), ("upgrade", "h2c")])));
    }
}
