//! The Sync Gateway admin client: database check, users, sessions. Behaviour re-derived from
//! Alexandria's `session.go`, `channels.go`, `manage.go` and its gateway HTTP client; the code is
//! libreboox's own.
//!
//! On rosmar the database cannot be created over REST (it would vanish on restart), so it lives in
//! Sync Gateway's legacy config file, which [`render_config`] writes. At runtime libreboox only checks
//! that the database carries libreboox's sync function ([`Client::check_db`]).

#[cfg(test)]
pub(crate) mod fake;

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use reqwest::{Method, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;
use url::Url;

use crate::config::GatewayConfig;
use crate::error::Error;
use crate::store::token;

/// The comment in libreboox's sync function that marks a database as libreboox's.
pub const MARKER: &str = "libreboox-native-v1";
/// The cookie name the tablet's Couchbase Lite sends; Sync Gateway's default.
pub const COOKIE_NAME: &str = "SyncGatewaySession";
/// The Sync Gateway flags a file from [`render_config`] needs (see docs/research/gateway-rosmar.md).
pub const FLAGS: &str = "--disable_persistent_config=true --api.admin_interface_authentication=false \
                         --api.metrics_interface_authentication=false";
/// Channel name limit, as Alexandria.
pub const CHANNEL_MAX: usize = 256;

const TIMEOUT: Duration = Duration::from_secs(20);
/// The status page's limit per check, so it never hangs on a stuck Gateway.
pub const STATUS_TIMEOUT: Duration = Duration::from_secs(3);
const REPLY_MAX: usize = 1 << 20;
/// Per-request timeout of an export or an import batch (documents up to [`DOC_MAX`]).
const BULK_TIMEOUT: Duration = Duration::from_secs(300);
/// One page of the changes feed, documents included.
const CHANGES_MAX: usize = 16 << 20;
/// The largest document a backup reads (attachments inline).
pub const DOC_MAX: usize = 64 << 20;
/// Documents per `_purge` call.
const PURGE_BATCH: u32 = 200;

/// Every document names its owner (`user`, the installation uid) and a scope (`dbId`) inside the
/// owner's namespace; only a user granted the owner's channel may write it. From `manage.go`.
pub fn sync_function() -> String {
    format!(
        r#"function(doc,oldDoc){{ // {MARKER}
var user=doc.user||(oldDoc&&oldDoc.user);var scope=doc.dbId||(oldDoc&&oldDoc.dbId);
if(typeof user!=="string"||!/^[A-Za-z0-9_-]{{1,128}}$/.test(user)||(oldDoc&&oldDoc.user&&oldDoc.user!==user)||typeof scope!=="string"||scope.indexOf(user+"-")!==0){{throw({{forbidden:"outside native library"}});}}
requireAccess(user);channel([user,scope]);}}"#
    )
}

/// Sync Gateway's legacy-format config file defining database `db` on rosmar in `rosmar_dir`,
/// with the public and admin interfaces on the given addresses.
pub fn render_config(db: &str, rosmar_dir: &Path, public: SocketAddr, admin: SocketAddr) -> String {
    let server = format!("rosmar:{}", rosmar_dir.display());
    let mut databases = serde_json::Map::new();
    databases.insert(
        db.to_owned(),
        json!({
            "server": server,
            "bucket": db,
            "enable_shared_bucket_access": true,
            "import_docs": true,
            "num_index_replicas": 0,
            "use_views": true,
            "users": {"GUEST": {"disabled": true}},
            "session_cookie_secure": true,
            "session_cookie_http_only": true,
            "sync": sync_function(),
        }),
    );
    let cfg = json!({
        "interface": public.to_string(),
        "adminInterface": admin.to_string(),
        "logging": {"console": {"enabled": true, "log_level": "warn"}},
        "databases": databases,
    });
    let mut out = serde_json::to_string_pretty(&cfg).unwrap_or_default();
    out.push('\n');
    out
}

/// Default rosmar data directory for `libreboox gateway-configure`.
pub const DEFAULT_ROSMAR_DIR: &str = "/var/lib/sync-gateway/rosmar";

/// Writes [`render_config`] for `cfg` to `out` (mode 0600, replacing it), with the interfaces at
/// the configured loopback URLs.
pub fn write_config(cfg: &GatewayConfig, out: &Path, rosmar_dir: &Path) -> Result<(), Error> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    if !rosmar_dir.is_absolute() || rosmar_dir.to_str().is_none_or(|d| d.contains(char::is_whitespace)) {
        return Err(Error::Config(format!(
            "--rosmar-dir must be an absolute path without spaces; got {}.",
            rosmar_dir.display()
        )));
    }
    let text = render_config(&cfg.database, rosmar_dir, socket_addr(&cfg.public_url)?, socket_addr(&cfg.admin_url)?);
    let fail = |e: std::io::Error| Error::Config(format!("Cannot write {}: {e}.", out.display()));
    let mut f =
        std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(out).map_err(fail)?;
    f.set_permissions(std::fs::Permissions::from_mode(0o600)).map_err(fail)?;
    f.write_all(text.as_bytes()).map_err(fail)?;
    f.sync_all().map_err(fail)
}

/// The address a loopback gateway URL names (`localhost` is 127.0.0.1).
fn socket_addr(u: &Url) -> Result<SocketAddr, Error> {
    let port = u.port_or_known_default().unwrap_or(80);
    let ip: std::net::IpAddr = match u.host() {
        Some(url::Host::Ipv4(ip)) => ip.into(),
        Some(url::Host::Ipv6(ip)) => ip.into(),
        Some(url::Host::Domain("localhost")) => [127, 0, 0, 1].into(),
        _ => return Err(Error::Config(format!("[app.gateway] URL {u} has no loopback address."))),
    };
    Ok(SocketAddr::new(ip, port))
}

/// The Sync Gateway user name of a device: `q_` plus the device id without dashes.
pub fn principal(device_id: &str) -> String {
    format!("q_{}", device_id.replace('-', ""))
}

/// The admin API's answer to `GET /`, and [`Client::check_db`].
#[derive(Debug)]
pub struct GatewayStatus {
    pub reachable: bool,
    pub database: Result<(), Error>,
}

/// The admin API of one Sync Gateway database.
#[derive(Clone)]
pub struct Client {
    admin: Url,
    public: Url,
    db: String,
    uid: Arc<str>,
    auth: Option<(String, String)>,
    http: reqwest::Client,
    /// Serialises user changes with the stored channels they follow (one process, few devices).
    users: Arc<tokio::sync::Mutex<()>>,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client").field("admin", &self.admin.as_str()).field("db", &self.db).finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
struct SessionReply {
    cookie_name: String,
    session_id: String,
    #[serde(with = "time::serde::rfc3339")]
    expires: OffsetDateTime,
}

impl Client {
    /// `uid` is the installation identity: every user gets it as a channel. Reads the admin
    /// credential file (`user:password`) when one is configured.
    pub fn new(cfg: &GatewayConfig, uid: &str) -> Result<Self, Error> {
        let auth = match &cfg.admin_credential_file {
            None => None,
            Some(path) => Some(read_credential(path)?),
        };
        let http = reqwest::Client::builder()
            .timeout(TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .map_err(|e| Error::Config(format!("Cannot set up the Sync Gateway client: {e}.")))?;
        Ok(Self {
            admin: cfg.admin_url.clone(),
            public: cfg.public_url.clone(),
            db: cfg.database.clone(),
            uid: uid.into(),
            auth,
            http,
            users: Arc::new(tokio::sync::Mutex::new(())),
        })
    }

    pub fn db(&self) -> &str {
        &self.db
    }

    /// The public (replication) API, for the `_blipsync` proxy.
    pub fn public_url(&self) -> &Url {
        &self.public
    }

    /// Held while a device's Gateway user and its stored channels change together.
    pub async fn lock_users(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.users.lock().await
    }

    /// `Ok` when the database exists and its sync function carries [`MARKER`]; libreboox never takes
    /// over a database it did not configure.
    pub async fn check_db(&self) -> Result<(), Error> {
        let (status, body) = self.call(Method::GET, &["_config"], None, "reading the database config").await?;
        if !status.is_success() {
            return Err(Error::Gateway(format!(
                "Sync Gateway has no usable database {:?} (status {status}); render its config with `libreboox gateway-configure`.",
                self.db
            )));
        }
        let cfg: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        if !cfg["sync"].as_str().is_some_and(|s| s.contains(MARKER)) {
            return Err(Error::Gateway(format!(
                "Sync Gateway database {:?} is not libreboox's (its sync function lacks {MARKER}); use a dedicated database from `libreboox gateway-configure`.",
                self.db
            )));
        }
        Ok(())
    }

    /// What the status page shows. Both checks run at once, each within [`STATUS_TIMEOUT`].
    pub async fn status(&self) -> GatewayStatus {
        let reachable = async {
            let mut req = self.http.get(self.admin.clone()).timeout(STATUS_TIMEOUT);
            if let Some((user, pass)) = &self.auth {
                req = req.basic_auth(user, Some(pass));
            }
            matches!(req.send().await, Ok(r) if r.status().is_success())
        };
        let database = async {
            match tokio::time::timeout(STATUS_TIMEOUT, self.check_db()).await {
                Ok(r) => r,
                Err(_) => Err(Error::Gateway("Sync Gateway did not answer in time.".into())),
            }
        };
        let (reachable, database) = tokio::join!(reachable, database);
        GatewayStatus { reachable, database }
    }

    /// Creates or updates the device's user: `admin_channels` = the uid plus those of `channels`
    /// inside the uid's namespace. A new user gets a random password; an existing one keeps its own.
    pub async fn ensure_user(&self, principal: &str, channels: &[String]) -> Result<(), Error> {
        let path = ["_user", principal];
        let (status, _) = self.call(Method::GET, &path, None, "reading a user").await?;
        let mut body = json!({"name": principal, "disabled": false, "admin_channels": self.channels(channels)});
        if status == StatusCode::NOT_FOUND {
            body["password"] = Value::String(token());
        } else if !status.is_success() {
            return Err(unexpected("reading a user", status));
        }
        let (status, _) = self.call(Method::PUT, &path, Some(&body), "updating a user").await?;
        if !status.is_success() {
            return Err(unexpected("updating a user", status));
        }
        Ok(())
    }

    fn channels(&self, requested: &[String]) -> Vec<String> {
        let prefix = format!("{}-", self.uid);
        let mut out = vec![self.uid.to_string()];
        out.extend(requested.iter().filter(|c| c.len() <= CHANNEL_MAX && c.starts_with(&prefix)).cloned());
        out
    }

    /// A backend session for `principal`, valid for `ttl`: its id and expiry.
    pub async fn create_session(&self, principal: &str, ttl: Duration) -> Result<(String, OffsetDateTime), Error> {
        let body = json!({"name": principal, "ttl": ttl.as_secs()});
        let (status, reply) = self.call(Method::POST, &["_session"], Some(&body), "creating a session").await?;
        if !status.is_success() {
            return Err(unexpected("creating a session", status));
        }
        let invalid = || Error::Gateway("Sync Gateway answered an unusable session.".into());
        let s: SessionReply = serde_json::from_slice(&reply).map_err(|_| invalid())?;
        if s.cookie_name != COOKIE_NAME || s.session_id.is_empty() || s.expires <= OffsetDateTime::now_utc() {
            return Err(invalid());
        }
        Ok((s.session_id, s.expires))
    }

    /// Ends one backend session; an unknown one is already gone.
    pub async fn delete_session(&self, id: &str) -> Result<(), Error> {
        let (status, _) = self.call(Method::DELETE, &["_session", id], None, "deleting a session").await?;
        if !status.is_success() && status != StatusCode::NOT_FOUND {
            return Err(unexpected("deleting a session", status));
        }
        Ok(())
    }

    /// Ends every backend session of `principal`; a user that never existed has none.
    pub async fn delete_sessions(&self, principal: &str) -> Result<(), Error> {
        let (status, _) =
            self.call(Method::DELETE, &["_user", principal, "_session"], None, "deleting sessions").await?;
        if !status.is_success() && status != StatusCode::NOT_FOUND {
            return Err(unexpected("deleting sessions", status));
        }
        Ok(())
    }

    /// The document `id`, or `None` when the database has none (or it was deleted).
    pub async fn get_doc(&self, id: &str) -> Result<Option<Value>, Error> {
        let (status, body) = self.call(Method::GET, &[id], None, "reading a document").await?;
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(unexpected("reading a document", status));
        }
        let doc = serde_json::from_slice(&body)
            .map_err(|_| Error::Gateway("Sync Gateway answered an unreadable document.".into()))?;
        Ok(Some(doc))
    }

    /// Creates or replaces the document `id` with `body`: reads its current `_rev` first, so an
    /// existing document is updated, not refused as a conflict.
    pub async fn put_doc(&self, id: &str, body: &Value) -> Result<(), Error> {
        let mut body = body.clone();
        let Some(o) = body.as_object_mut() else {
            return Err(Error::Gateway("A document must be a JSON object.".into()));
        };
        o.remove("_rev");
        if let Some(rev) = self.get_doc(id).await?.and_then(|d| d.get("_rev").cloned()) {
            o.insert("_rev".into(), rev);
        }
        let (status, _) = self.call(Method::PUT, &[id], Some(&body), "writing a document").await?;
        if !status.is_success() {
            return Err(unexpected("writing a document", status));
        }
        Ok(())
    }

    /// Writes `body` as the document `id` only if it is still at the revision `body["_rev"]`
    /// (none: only if it does not exist). `Ok(false)` when someone wrote it in between (409).
    pub async fn put_doc_if(&self, id: &str, body: &Value) -> Result<bool, Error> {
        if !body.is_object() {
            return Err(Error::Gateway("A document must be a JSON object.".into()));
        }
        let (status, _) = self.call(Method::PUT, &[id], Some(body), "writing a document").await?;
        if status == StatusCode::CONFLICT {
            return Ok(false);
        }
        if !status.is_success() {
            return Err(unexpected("writing a document", status));
        }
        Ok(true)
    }

    /// Deletes the document `id`; fine when there is none. The tombstone names the document's owner
    /// and scope, so the devices that pulled it learn of the deletion.
    pub async fn delete_doc(&self, id: &str) -> Result<(), Error> {
        let Some(doc) = self.get_doc(id).await? else {
            return Ok(());
        };
        let tombstone = json!({"_rev": doc["_rev"], "_deleted": true, "user": doc["user"], "dbId": doc["dbId"]});
        if self.put_doc_if(id, &tombstone).await? {
            Ok(())
        } else {
            Err(Error::Gateway("A document changed while it was being deleted.".into()))
        }
    }

    /// One page of every document in the database, tombstones included, regardless of channel: each
    /// one's winning revision, at most `limit` changes after `since` (`""`: from the start), and the
    /// sequence to continue from (equal to `since` when nothing is left). `_local/` documents and
    /// `_user/` entries are not documents and are skipped.
    pub async fn doc_revs(&self, since: &str, limit: u32) -> Result<(Vec<DocRev>, String), Error> {
        const WHAT: &str = "listing the documents";
        let limit = limit.to_string();
        let mut query =
            vec![("style", "all_docs"), ("active_only", "false"), ("include_docs", "false"), ("limit", limit.as_str())];
        if !since.is_empty() {
            query.push(("since", since));
        }
        let (status, body) =
            self.call_with(Method::GET, &["_changes"], &query, None, Limits::reply(CHANGES_MAX), WHAT).await?;
        let invalid = || Error::Gateway("Sync Gateway answered an unreadable changes feed.".into());
        let body = body.ok_or_else(invalid)?;
        if !status.is_success() {
            return Err(unexpected(WHAT, status));
        }
        let reply: Value = serde_json::from_slice(&body).map_err(|_| invalid())?;
        let mut out = Vec::new();
        for r in reply["results"].as_array().ok_or_else(invalid)? {
            let id = r["id"].as_str().ok_or_else(invalid)?;
            if id.starts_with("_local/") || id.starts_with("_user/") {
                continue;
            }
            let rev = r["changes"][0]["rev"].as_str().ok_or_else(invalid)?;
            out.push(DocRev { id: id.to_owned(), rev: rev.to_owned(), deleted: r["deleted"].as_bool() == Some(true) });
        }
        Ok((out, last_seq(&reply)?))
    }

    /// The document at revision `r.rev` with its revision history (`_revisions`) and attachments
    /// inline, as `import_docs` takes it back. A tombstone has no body, which the sync function
    /// refuses on import (it needs an owner and a scope), so one without gets this installation's
    /// uid as `user` and `<uid>-` as `dbId` (the exporting server owns the document); Sync Gateway
    /// drops the body of a tombstone again, but keeps its channel. Over [`DOC_MAX`] is an error.
    pub async fn export_doc(&self, r: &DocRev) -> Result<Value, Error> {
        const WHAT: &str = "exporting a document";
        let query = [("rev", r.rev.as_str()), ("revs", "true"), ("attachments", "true")];
        let (status, body) = self
            .call_with(Method::GET, &[&r.id], &query, None, Limits { reply_max: DOC_MAX, timeout: BULK_TIMEOUT }, WHAT)
            .await?;
        let Some(body) = body else {
            return Err(Error::Gateway("A Sync Gateway document is larger than 64 MiB; the backup stopped.".into()));
        };
        if !status.is_success() {
            return Err(unexpected(WHAT, status));
        }
        let mut doc: Value = serde_json::from_slice(&body)
            .map_err(|_| Error::Gateway("Sync Gateway answered an unreadable document.".into()))?;
        if let Some(o) = doc.as_object_mut()
            && o.get("_deleted").and_then(Value::as_bool) == Some(true)
        {
            o.entry("user").or_insert_with(|| json!(self.uid.to_string()));
            o.entry("dbId").or_insert_with(|| json!(format!("{}-", self.uid)));
        }
        Ok(doc)
    }

    /// Writes exported documents as they are: `_rev` and `_revisions` kept, no new revision made
    /// (`new_edits: false`); documents are sent as given, so a tombstone without an owner fails. Any
    /// document Sync Gateway refuses makes the call an error.
    pub async fn import_docs(&self, docs: &[Value]) -> Result<(), Error> {
        if docs.is_empty() {
            return Ok(());
        }
        const WHAT: &str = "importing documents";
        let body = json!({"new_edits": false, "docs": docs});
        let limits = Limits { reply_max: REPLY_MAX, timeout: BULK_TIMEOUT };
        let (status, reply) = self.call_with(Method::POST, &["_bulk_docs"], &[], Some(&body), limits, WHAT).await?;
        let reply = reply.ok_or_else(|| Error::Gateway(format!("Sync Gateway's reply to {WHAT} is too large.")))?;
        if !status.is_success() {
            return Err(unexpected(WHAT, status));
        }
        let results: Vec<Value> = serde_json::from_slice(&reply)
            .map_err(|_| Error::Gateway("Sync Gateway answered an unreadable import result.".into()))?;
        let failed = results.iter().filter(|r| r.get("error").is_some()).count();
        if failed > 0 {
            return Err(Error::Gateway(format!("Sync Gateway refused {failed} of {} documents.", docs.len())));
        }
        Ok(())
    }

    /// Purges every document, tombstones included (no trace stays, so an import starts clean), in
    /// batches of 200. Returns how many were purged.
    pub async fn purge_all(&self) -> Result<u64, Error> {
        const WHAT: &str = "purging documents";
        let mut since = String::new();
        let mut purged = 0;
        loop {
            let (revs, next) = self.doc_revs(&since, PURGE_BATCH).await?;
            if next == since {
                return Ok(purged);
            }
            if !revs.is_empty() {
                let body: serde_json::Map<String, Value> = revs.iter().map(|r| (r.id.clone(), json!(["*"]))).collect();
                let (status, reply) = self.call(Method::POST, &["_purge"], Some(&Value::Object(body)), WHAT).await?;
                if !status.is_success() {
                    return Err(unexpected(WHAT, status));
                }
                let reply: Value = serde_json::from_slice(&reply)
                    .map_err(|_| Error::Gateway("Sync Gateway answered an unreadable purge result.".into()))?;
                purged += reply["purged"].as_object().map_or(0, |o| o.len() as u64);
            }
            since = next;
        }
    }

    /// Removes the user `principal` (and so its sessions); a user that does not exist is fine.
    pub async fn delete_user(&self, principal: &str) -> Result<(), Error> {
        let (status, _) = self.call(Method::DELETE, &["_user", principal], None, "deleting a user").await?;
        if !status.is_success() && status != StatusCode::NOT_FOUND {
            return Err(unexpected("deleting a user", status));
        }
        Ok(())
    }

    /// The documents of `channel` changed after `since` (`""`: from the start), at most `limit`,
    /// with their bodies, and the sequence to continue from. Deleted and removed documents come
    /// back too (`_deleted`, `_removed`); entries without a body are left out. A reply over 16 MiB
    /// is [`Changes::TooLarge`]: ask for fewer.
    pub async fn changes(&self, channel: &str, since: &str, limit: u32) -> Result<Changes, Error> {
        let Some(reply) = self.changes_reply(channel, since, limit, true).await? else {
            return Ok(Changes::TooLarge);
        };
        let invalid = || Error::Gateway("Sync Gateway answered an unreadable changes feed.".into());
        let results = reply["results"].as_array().ok_or_else(invalid)?;
        let docs = results.iter().filter_map(|r| r.get("doc").filter(|d| d.is_object()).cloned()).collect();
        Ok(Changes::Page(docs, last_seq(&reply)?))
    }

    /// The sequence after the next change of `channel` after `since`, without its body: for
    /// stepping over one document too large to read.
    pub async fn changes_skip(&self, channel: &str, since: &str) -> Result<String, Error> {
        let reply = self
            .changes_reply(channel, since, 1, false)
            .await?
            .ok_or_else(|| Error::Gateway("Sync Gateway's reply to reading the changes feed is too large.".into()))?;
        last_seq(&reply)
    }

    async fn changes_reply(&self, channel: &str, since: &str, limit: u32, docs: bool) -> Result<Option<Value>, Error> {
        const WHAT: &str = "reading the changes feed";
        let limit = limit.to_string();
        let include = if docs { "true" } else { "false" };
        let mut query = vec![("filter", "sync_gateway/bychannel"), ("channels", channel), ("include_docs", include)];
        if !since.is_empty() {
            query.push(("since", since));
        }
        query.push(("limit", limit.as_str()));
        let (status, body) =
            self.call_with(Method::GET, &["_changes"], &query, None, Limits::reply(CHANGES_MAX), WHAT).await?;
        let Some(body) = body else {
            return Ok(None);
        };
        if !status.is_success() {
            return Err(unexpected(WHAT, status));
        }
        serde_json::from_slice(&body)
            .map(Some)
            .map_err(|_| Error::Gateway("Sync Gateway answered an unreadable changes feed.".into()))
    }

    /// One admin call below `/{db}/`. Errors name `what`, never the path (it may hold a session id).
    async fn call(
        &self,
        method: Method,
        segments: &[&str],
        body: Option<&Value>,
        what: &str,
    ) -> Result<(StatusCode, Vec<u8>), Error> {
        let (status, body) = self.call_with(method, segments, &[], body, Limits::reply(REPLY_MAX), what).await?;
        let body = body.ok_or_else(|| Error::Gateway(format!("Sync Gateway's reply to {what} is too large.")))?;
        Ok((status, body))
    }

    /// [`Self::call`] with a query string and [`Limits`]; `None` for a reply over `limits.reply_max`.
    async fn call_with(
        &self,
        method: Method,
        segments: &[&str],
        query: &[(&str, &str)],
        body: Option<&Value>,
        limits: Limits,
        what: &str,
    ) -> Result<(StatusCode, Option<Vec<u8>>), Error> {
        let mut url = self.admin.clone();
        url.path_segments_mut()
            .map_err(|()| Error::Gateway("The Sync Gateway admin URL cannot take a path.".into()))?
            .clear()
            .push(&self.db)
            .extend(segments);
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        // Without it a document read with attachments comes back as multipart.
        let mut req =
            self.http.request(method, url).timeout(limits.timeout).header(reqwest::header::ACCEPT, "application/json");
        if let Some((user, pass)) = &self.auth {
            req = req.basic_auth(user, Some(pass));
        }
        if let Some(b) = body {
            req = req.json(b);
        }
        let unreachable =
            |e: reqwest::Error| Error::Gateway(format!("Sync Gateway did not answer {what}: {}.", e.without_url()));
        let mut res = req.send().await.map_err(unreachable)?;
        let status = res.status();
        let mut out = Vec::new();
        while let Some(chunk) = res.chunk().await.map_err(unreachable)? {
            if out.len() + chunk.len() > limits.reply_max {
                return Ok((status, None));
            }
            out.extend_from_slice(&chunk);
        }
        Ok((status, Some(out)))
    }
}

/// What one admin call may take: reply size and time.
#[derive(Clone, Copy)]
struct Limits {
    reply_max: usize,
    timeout: Duration,
}

impl Limits {
    fn reply(reply_max: usize) -> Self {
        Self { reply_max, timeout: TIMEOUT }
    }
}

/// One document's winning revision, from [`Client::doc_revs`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocRev {
    pub id: String,
    pub rev: String,
    pub deleted: bool,
}

/// One page of [`Client::changes`].
#[derive(Debug)]
pub enum Changes {
    /// The documents and the sequence to continue from.
    Page(Vec<Value>, String),
    /// The reply was over the limit.
    TooLarge,
}

fn last_seq(reply: &Value) -> Result<String, Error> {
    match &reply["last_seq"] {
        Value::String(s) => Ok(s.clone()),
        Value::Number(n) => Ok(n.to_string()),
        _ => Err(Error::Gateway("Sync Gateway answered an unreadable changes feed.".into())),
    }
}

fn unexpected(what: &str, status: StatusCode) -> Error {
    Error::Gateway(format!("Sync Gateway refused {what} (status {status})."))
}

/// One line `user:password`.
fn read_credential(path: &Path) -> Result<(String, String), Error> {
    let raw = std::fs::read_to_string(path).map_err(|e| {
        Error::Config(format!("Cannot read the Sync Gateway admin credential file {}: {e}.", path.display()))
    })?;
    let line = raw.lines().next().unwrap_or_default().trim_end_matches('\r');
    match line.split_once(':') {
        Some((u, p)) if !u.is_empty() && !p.is_empty() => Ok((u.to_owned(), p.to_owned())),
        _ => Err(Error::Config(format!(
            "The Sync Gateway admin credential file {} must hold one line user:password.",
            path.display()
        ))),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::fake::FakeGateway;
    use super::*;

    const UID: &str = "q_0123456789abcdef0123456789abcdef";

    fn cfg(admin: &str) -> GatewayConfig {
        GatewayConfig {
            public_url: "http://127.0.0.1:4984".parse().unwrap(),
            admin_url: admin.parse().unwrap(),
            database: "neocloud".into(),
            admin_credential_file: None,
        }
    }

    async fn client() -> (FakeGateway, Client) {
        let fake = FakeGateway::start("neocloud").await;
        let c = Client::new(&cfg(&fake.url), UID).unwrap();
        (fake, c)
    }

    #[tokio::test]
    async fn configure_refuses_foreign_database() {
        let (fake, c) = client().await;
        c.check_db().await.unwrap();
        fake.state.lock().unwrap().sync = "function(doc){ // alexandria-boox-library:other\n}".into();
        let err = c.check_db().await.unwrap_err();
        assert!(err.to_string().contains("is not libreboox's"), "{err}");
        // An absent database is refused too.
        let mut other = cfg(&fake.url);
        other.database = "elsewhere".into();
        assert!(Client::new(&other, UID).unwrap().check_db().await.is_err());
        fake.set_fail(true);
        assert!(c.check_db().await.is_err());
    }

    #[tokio::test]
    async fn ensure_user_grants_uid_and_namespaced_channels_and_keeps_the_password() {
        let (fake, c) = client().await;
        let p = principal("0a1b-2c3d");
        assert_eq!(p, "q_0a1b2c3d");
        let long = format!("{UID}-{}", "x".repeat(CHANNEL_MAX));
        c.ensure_user(&p, &[format!("{UID}-a"), "other-b".into(), long]).await.unwrap();
        let u = fake.user(&p).unwrap();
        assert_eq!(u["admin_channels"], json!([UID, format!("{UID}-a")]));
        assert_eq!(u["disabled"], false);
        let pw = u["password"].as_str().unwrap().to_owned();
        assert_eq!(pw.len(), 43);
        c.ensure_user(&p, &[]).await.unwrap();
        let u = fake.user(&p).unwrap();
        assert_eq!(u["admin_channels"], json!([UID]));
        assert_eq!(u["password"], pw.as_str(), "an existing user's password changed");
    }

    #[tokio::test]
    async fn sessions_are_created_and_deleted() {
        let (fake, c) = client().await;
        let p = principal("dev1");
        c.ensure_user(&p, &[]).await.unwrap();
        let (id, expires) = c.create_session(&p, Duration::from_secs(3600)).await.unwrap();
        let left = expires - OffsetDateTime::now_utc();
        assert!(left > time::Duration::minutes(59) && left <= time::Duration::hours(1), "{left}");
        let (id2, _) = c.create_session(&p, Duration::from_secs(3600)).await.unwrap();
        assert_eq!(fake.sessions_of(&p).len(), 2);
        c.delete_session(&id).await.unwrap();
        assert_eq!(fake.sessions_of(&p), [id2]);
        c.delete_session(&id).await.unwrap();
        c.delete_sessions(&p).await.unwrap();
        assert!(fake.sessions_of(&p).is_empty());
        // A device that never synced has no user and nothing to delete.
        c.delete_sessions(&principal("never")).await.unwrap();
    }

    #[tokio::test]
    async fn a_conditional_write_is_refused_after_someone_else_wrote() {
        let (_fake, c) = client().await;
        c.put_doc("d1", &json!({"a": 1})).await.unwrap();
        let mut seen = c.get_doc("d1").await.unwrap().unwrap();
        c.put_doc("d1", &json!({"a": 2})).await.unwrap();
        seen["a"] = json!(3);
        assert!(!c.put_doc_if("d1", &seen).await.unwrap(), "a stale revision is a conflict");
        assert_eq!(c.get_doc("d1").await.unwrap().unwrap()["a"], 2);
        let mut fresh = c.get_doc("d1").await.unwrap().unwrap();
        fresh["a"] = json!(3);
        assert!(c.put_doc_if("d1", &fresh).await.unwrap());
        assert_eq!(c.get_doc("d1").await.unwrap().unwrap()["a"], 3);
    }

    #[tokio::test]
    async fn documents_are_created_then_updated_with_their_rev() {
        let (fake, c) = client().await;
        assert_eq!(c.get_doc("d1").await.unwrap(), None);
        c.put_doc("d1", &json!({"a": 1, "_rev": "stale"})).await.unwrap();
        let d = c.get_doc("d1").await.unwrap().unwrap();
        assert_eq!((d["a"].clone(), d["_rev"].clone()), (json!(1), json!("1-fake")));
        c.put_doc("d1", &json!({"a": 2})).await.unwrap();
        assert_eq!(fake.doc("d1").unwrap()["a"], 2);
        assert_eq!(fake.doc("d1").unwrap()["_rev"], "2-fake");
        assert!(c.put_doc("d1", &json!([1])).await.is_err());
        fake.set_fail(true);
        assert!(matches!(c.get_doc("d1").await.unwrap_err(), Error::Gateway(_)));
        assert!(matches!(c.put_doc("d1", &json!({})).await.unwrap_err(), Error::Gateway(_)));
    }

    #[tokio::test]
    async fn doc_revs_pages_through_every_document_including_tombstones() {
        let (fake, gw) = client().await;
        for n in 1..=4 {
            fake.put_raw(&format!("doc-{n}"), json!({"user": UID, "dbId": format!("{UID}-1")}));
        }
        fake.put_raw("gone", json!({"_deleted": true}));
        let mut since = String::new();
        let mut seen = Vec::new();
        loop {
            let (page, next) = gw.doc_revs(&since, 2).await.unwrap();
            if next == since {
                break;
            }
            assert!(page.len() <= 2);
            seen.extend(page);
            since = next;
        }
        let ids: Vec<_> = seen.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["doc-1", "doc-2", "doc-3", "doc-4", "gone"]);
        assert!(seen[4].deleted && !seen[0].deleted);
        assert_eq!(seen[0].rev, "1-fake");
    }

    #[tokio::test]
    async fn import_docs_reports_failed_documents_as_an_error() {
        let (fake, gw) = client().await;
        let good = json!({"_id": "a", "_rev": "1-abc", "user": UID});
        let bad = json!({"_id": "b", "user": UID});
        let err = gw.import_docs(&[good.clone(), bad]).await.unwrap_err();
        assert!(err.to_string().contains("1 of 2"), "{err}");
        gw.import_docs(&[good]).await.unwrap();
        assert_eq!(fake.doc("a").unwrap()["_rev"], "1-abc");
    }

    #[tokio::test]
    async fn an_exported_tombstone_names_its_owner_and_scope() {
        let (fake, gw) = client().await;
        fake.put_raw("t", json!({"_deleted": true}));
        let rev = DocRev { id: "t".into(), rev: "1-fake".into(), deleted: true };
        let d = gw.export_doc(&rev).await.unwrap();
        assert_eq!((d["user"].as_str(), d["dbId"].as_str()), (Some(UID), Some(format!("{UID}-").as_str())));
        assert_eq!(d["_rev"], "1-fake");
    }

    #[tokio::test]
    async fn the_fake_refuses_imports_after_the_set_number() {
        let (fake, gw) = client().await;
        fake.fail_imports_after(1);
        gw.import_docs(&[json!({"_id": "a", "_rev": "1-a"})]).await.unwrap();
        assert!(gw.import_docs(&[json!({"_id": "b", "_rev": "1-b"})]).await.is_err());
        assert!(fake.doc("b").is_none());
    }

    #[tokio::test]
    async fn purge_all_removes_every_document_and_counts_them() {
        let (fake, gw) = client().await;
        for n in 0..5 {
            fake.put_raw(&format!("d{n}"), json!({"user": UID}));
        }
        fake.put_raw("gone", json!({"_deleted": true}));
        assert_eq!(gw.purge_all().await.unwrap(), 6);
        assert!(gw.doc_revs("", 10).await.unwrap().0.is_empty());
    }

    #[tokio::test]
    async fn a_user_is_deleted_and_a_missing_one_is_fine() {
        let (fake, gw) = client().await;
        gw.ensure_user("p", &[]).await.unwrap();
        gw.delete_user("p").await.unwrap();
        assert!(fake.user("p").is_none());
        gw.delete_user("p").await.unwrap();
    }

    #[tokio::test]
    async fn a_session_with_another_cookie_name_is_refused() {
        let (fake, c) = client().await;
        c.ensure_user("q_x", &[]).await.unwrap();
        fake.state.lock().unwrap().cookie_name = Some("Other".into());
        assert!(c.create_session("q_x", Duration::from_secs(60)).await.is_err());
    }

    #[tokio::test]
    async fn failures_are_gateway_errors_without_paths() {
        let (fake, c) = client().await;
        fake.set_fail(true);
        for e in [
            c.ensure_user("q_x", &[]).await.unwrap_err(),
            c.create_session("q_x", Duration::from_secs(60)).await.unwrap_err(),
            c.delete_session("secret-session-id").await.unwrap_err(),
            c.delete_sessions("q_x").await.unwrap_err(),
        ] {
            assert!(matches!(e, Error::Gateway(_)), "{e}");
            assert_eq!(e.status(), axum::http::StatusCode::SERVICE_UNAVAILABLE);
            assert!(!e.to_string().contains("secret-session-id"), "{e}");
        }
        // Nothing listening.
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        drop(l);
        let down = Client::new(&cfg(&format!("http://{addr}")), UID).unwrap();
        let e = down.delete_session("secret-session-id").await.unwrap_err();
        assert!(matches!(e, Error::Gateway(_)), "{e}");
        assert!(!e.to_string().contains("secret-session-id"), "{e}");
    }

    #[test]
    fn admin_credentials_come_from_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cred");
        std::fs::write(&path, "admin:pa:ss\n").unwrap();
        let mut c = cfg("http://127.0.0.1:4985");
        c.admin_credential_file = Some(path.clone());
        let client = Client::new(&c, UID).unwrap();
        assert_eq!(client.auth, Some(("admin".into(), "pa:ss".into())));
        std::fs::write(&path, "nocolon\n").unwrap();
        assert!(Client::new(&c, UID).is_err());
        c.admin_credential_file = Some(dir.path().join("missing"));
        assert!(Client::new(&c, UID).is_err());
        assert_eq!(Client::new(&cfg("http://127.0.0.1:4985"), UID).unwrap().auth, None);
    }

    #[tokio::test]
    async fn basic_auth_is_sent_only_when_configured() {
        use axum::http::HeaderMap;
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let s = seen.clone();
        let app = axum::Router::new().fallback(move |h: HeaderMap| {
            let s = s.clone();
            async move {
                s.lock().unwrap().push(h.get("authorization").map(|v| v.to_str().unwrap().to_owned()));
                axum::http::StatusCode::NOT_FOUND
            }
        });
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cred");
        std::fs::write(&path, "admin:pw").unwrap();
        let mut c = cfg(&url);
        let _ = Client::new(&c, UID).unwrap().delete_sessions("q_x").await;
        c.admin_credential_file = Some(path);
        let _ = Client::new(&c, UID).unwrap().delete_sessions("q_x").await;
        assert_eq!(*seen.lock().unwrap(), [None, Some("Basic YWRtaW46cHc=".to_owned())]);
    }

    #[test]
    fn rendered_config_defines_the_database_with_the_marker() {
        let out = render_config(
            "neocloud",
            Path::new("/var/lib/sync-gateway/rosmar"),
            "127.0.0.1:4984".parse().unwrap(),
            "127.0.0.1:4985".parse().unwrap(),
        );
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["interface"], "127.0.0.1:4984");
        assert_eq!(v["adminInterface"], "127.0.0.1:4985");
        let db = &v["databases"]["neocloud"];
        assert_eq!(db["server"], "rosmar:/var/lib/sync-gateway/rosmar");
        assert_eq!(db["bucket"], "neocloud");
        assert_eq!(db["enable_shared_bucket_access"], true);
        assert_eq!(db["use_views"], true, "rosmar has no GSI");
        assert_eq!(db["users"]["GUEST"]["disabled"], true);
        assert_eq!(db["session_cookie_secure"], true);
        assert_eq!(db["session_cookie_http_only"], true);
        let sync = db["sync"].as_str().unwrap();
        assert!(sync.starts_with("function(doc,oldDoc){ // libreboox-native-v1\n"), "{sync}");
        assert!(sync.contains("requireAccess(user);channel([user,scope]);}"), "{sync}");
        assert_eq!(v["databases"].as_object().unwrap().len(), 1);
    }

    #[test]
    fn write_config_uses_the_configured_addresses_and_mode_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("sg.json");
        std::fs::write(&out, "old").unwrap();
        std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mut c = cfg("http://localhost:4985");
        c.public_url = "http://[::1]:4984".parse().unwrap();
        write_config(&c, &out, Path::new("/srv/rosmar")).unwrap();
        assert_eq!(std::fs::metadata(&out).unwrap().permissions().mode() & 0o777, 0o600);
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
        assert_eq!(v["interface"], "[::1]:4984");
        assert_eq!(v["adminInterface"], "127.0.0.1:4985");
        assert_eq!(v["databases"]["neocloud"]["server"], "rosmar:/srv/rosmar");
        assert!(write_config(&c, &out, Path::new("rel/dir")).is_err());
        assert!(write_config(&c, &out, Path::new("/a b")).is_err());
    }

    /// The podman fixture runs the rendered file (interfaces on 0.0.0.0 for port publishing).
    /// `LIBREBOOX_BLESS=1` rewrites it.
    #[test]
    fn fixture_config_is_the_rendered_config() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/gateway/config.json");
        let fixture = std::fs::read_to_string(&path).unwrap();
        let rendered = render_config(
            "neocloud",
            Path::new("/rosmar"),
            "0.0.0.0:4984".parse().unwrap(),
            "0.0.0.0:4985".parse().unwrap(),
        );
        if std::env::var_os("LIBREBOOX_BLESS").is_some() {
            std::fs::write(&path, &rendered).unwrap();
            return;
        }
        assert_eq!(fixture, rendered, "regenerate with LIBREBOOX_BLESS=1 cargo test -p libreboox fixture_config");
    }

    /// The deployment example is what `gateway-configure` writes for `config.example.toml`.
    /// `LIBREBOOX_BLESS=1` rewrites it.
    #[test]
    fn deploy_example_is_the_rendered_config() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/sync-gateway.json.example");
        let rendered = render_config(
            "neocloud",
            Path::new(DEFAULT_ROSMAR_DIR),
            "127.0.0.1:4984".parse().unwrap(),
            "127.0.0.1:4985".parse().unwrap(),
        );
        if std::env::var_os("LIBREBOOX_BLESS").is_some() {
            std::fs::write(&path, &rendered).unwrap();
            return;
        }
        let example = std::fs::read_to_string(&path).unwrap_or_default();
        assert_eq!(example, rendered, "regenerate with LIBREBOOX_BLESS=1 cargo test -p libreboox deploy_example");
    }
}
