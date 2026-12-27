//! The OSS-compatible blob store the notes app uploads pages, strokes and resources to, and
//! `config/stss`, which hands out the temporary credentials it signs with. Behaviour follows
//! Alexandria's `oss.go` and `service.go` `sts`; the code is libreboox's own.
//!
//! Objects are plain files under `<data_dir>/blobs/<h[0..2]>/<h>`, `h` the SHA-256 of the key. An
//! upload streams to `blobs/tmp/` first and is renamed into place once its digest checks out. Keys,
//! paths, signatures and credentials are never logged.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use futures_util::StreamExt;
use hmac::{Hmac, KeyInit, Mac};
use md5::Md5;
use oc_kit::OcError;
use percent_encoding::percent_decode_str;
use rand::RngExt;
use serde_json::{Value, json};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncWriteExt, BufWriter};
use tokio::sync::Mutex;

use crate::app::AppState;
use crate::error::Error;
use crate::store::{Store, token};

pub const REQUEST_ID: &str = "libreboox";
/// How long an OSS grant lives.
pub const GRANT_TTL: i64 = 3600;
/// How far the request's `Date` may be from the server's clock (seconds).
const MAX_SKEW: i64 = 15 * 60;
const KEY_MAX: usize = 2048;
const CONTENT_TYPE_MAX: usize = 1024;
const LIST_DEFAULT: usize = 100;
const LIST_MAX: usize = 1000;
/// Rows read per query while a listing rolls keys into common prefixes.
const LIST_BATCH: i64 = 1000;
/// An in-flight upload file older than this is left over from a crash.
const STALE_UPLOAD: Duration = Duration::from_secs(3600);
const WRITE_BUFFER: usize = 256 * 1024;

/// Serialises the short step that makes an upload visible (rename and row) with reads of row and
/// file, so a reader never pairs one upload's row with another's file.
static COMMIT: Mutex<()> = Mutex::const_new(());

/// `<data_dir>/blobs`.
pub fn root(data_dir: &Path) -> PathBuf {
    data_dir.join("blobs")
}

fn tmp_dir(root: &Path) -> PathBuf {
    root.join("tmp")
}

/// Creates `blobs/tmp` and removes uploads a crash left behind (older than one hour).
pub fn prepare(data_dir: &Path) -> Result<(), Error> {
    let tmp = tmp_dir(&root(data_dir));
    std::fs::create_dir_all(&tmp)
        .map_err(|e| Error::Config(format!("Cannot create the blob directory in the data directory: {e}.")))?;
    let now = SystemTime::now();
    let entries = std::fs::read_dir(&tmp).map_err(OcError::internal)?;
    for entry in entries.flatten() {
        let stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|t| now.duration_since(t).is_ok_and(|age| age > STALE_UPLOAD));
        if stale && let Err(e) = std::fs::remove_file(entry.path()) {
            tracing::warn!("cannot remove a stale upload: {e}");
        }
    }
    Ok(())
}

/// One stored object, as its row describes it.
struct Meta {
    key: String,
    size: i64,
    md5: String,
    sha256: Option<String>,
    content_type: String,
    modified: i64,
    file: String,
}

struct Listed {
    key: String,
    size: i64,
    md5: String,
    modified: i64,
}

impl Store {
    /// Stores an OSS grant for a live device and drops its expired ones; `false` when the device
    /// is revoked or gone.
    async fn insert_oss_grant(&self, id: &str, device: &str, secret: &str, security: &str) -> Result<bool, Error> {
        let now = (self.clock)();
        let expires = now + GRANT_TTL;
        let mut tx = self.write_tx().await.map_err(OcError::from)?;
        sqlx::query!("DELETE FROM grants WHERE device_id = ? AND kind = 'oss' AND expires_at <= ?", device, now)
            .execute(&mut *tx)
            .await
            .map_err(OcError::from)?;
        let done = sqlx::query!(
            "INSERT INTO grants (id, device_id, kind, secret, security_token, expires_at)
             SELECT ?1, id, 'oss', ?2, ?3, ?4 FROM device WHERE id = ?5 AND revoked = 0",
            id,
            secret,
            security,
            expires,
            device
        )
        .execute(&mut *tx)
        .await
        .map_err(OcError::from)?;
        tx.commit().await.map_err(OcError::from)?;
        Ok(done.rows_affected() == 1)
    }

    /// Secret and security token of a live OSS grant whose device is not revoked.
    async fn oss_grant(&self, id: &str) -> Result<Option<(String, String)>, Error> {
        let now = (self.clock)();
        let row = sqlx::query!(
            r#"SELECT g.secret AS "secret!", g.security_token AS "security!" FROM grants g
               JOIN device d ON d.id = g.device_id
               WHERE g.id = ? AND g.kind = 'oss' AND g.expires_at > ? AND d.revoked = 0"#,
            id,
            now
        )
        .fetch_optional(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(row.map(|r| (r.secret, r.security)))
    }

    async fn blob_meta(&self, key: &str) -> Result<Option<Meta>, Error> {
        let row = sqlx::query!(
            r#"SELECT key AS "key!", size AS "size!", md5 AS "md5!", sha256, content_type AS "content_type!",
                      modified AS "modified!", file AS "file!"
               FROM blob WHERE key = ?"#,
            key
        )
        .fetch_optional(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(row.map(|r| Meta {
            key: r.key,
            size: r.size,
            md5: r.md5,
            sha256: r.sha256,
            content_type: r.content_type,
            modified: r.modified,
            file: r.file,
        }))
    }

    /// Objects under `<uid>/note/` whose key ends in `/point/<name>`, newest first.
    async fn point_copies(&self, name: &str) -> Result<Vec<Meta>, Error> {
        let lower = format!("{}/note/", self.uid());
        let upper = format!("{}/note0", self.uid());
        let suffix = format!("/point/{name}");
        let n = i64::try_from(suffix.chars().count()).unwrap_or(i64::MAX);
        let rows = sqlx::query!(
            r#"SELECT key AS "key!", size AS "size!", md5 AS "md5!", sha256, content_type AS "content_type!",
                      modified AS "modified!", file AS "file!"
               FROM blob WHERE key >= ?1 AND key < ?2 AND substr(key, -?3) = ?4 ORDER BY modified DESC, key"#,
            lower,
            upper,
            n,
            suffix
        )
        .fetch_all(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(rows
            .into_iter()
            .map(|r| Meta {
                key: r.key,
                size: r.size,
                md5: r.md5,
                sha256: r.sha256,
                content_type: r.content_type,
                modified: r.modified,
                file: r.file,
            })
            .collect())
    }

    async fn upsert_blob(&self, m: &Meta) -> Result<(), Error> {
        sqlx::query!(
            "INSERT INTO blob (key, size, md5, sha256, content_type, modified, file) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT (key) DO UPDATE SET size = ?2, md5 = ?3, sha256 = ?4, content_type = ?5, modified = ?6, file = ?7",
            m.key,
            m.size,
            m.md5,
            m.sha256,
            m.content_type,
            m.modified,
            m.file
        )
        .execute(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(())
    }

    /// Deletes the row; returns its file, if there was one.
    async fn delete_blob(&self, key: &str) -> Result<Option<String>, Error> {
        let file = sqlx::query_scalar!(r#"DELETE FROM blob WHERE key = ? RETURNING file AS "file!""#, key)
            .fetch_optional(self.pool())
            .await
            .map_err(OcError::from)?;
        Ok(file)
    }

    /// Keys in `[lower, upper)` after `after`, in key order.
    async fn list_blobs(
        &self,
        lower: &str,
        upper: Option<&str>,
        after: &str,
        limit: i64,
    ) -> Result<Vec<Listed>, Error> {
        let rows = sqlx::query!(
            r#"SELECT key AS "key!", size AS "size!", md5 AS "md5!", modified AS "modified!" FROM blob
               WHERE key >= ?1 AND (?2 IS NULL OR key < ?2) AND key > ?3 ORDER BY key LIMIT ?4"#,
            lower,
            upper,
            after,
            limit
        )
        .fetch_all(self.pool())
        .await
        .map_err(OcError::from)?;
        Ok(rows.into_iter().map(|r| Listed { key: r.key, size: r.size, md5: r.md5, modified: r.modified }).collect())
    }
}

/// `GET config/stss`: a one-hour OSS grant for the signed-in device.
pub(super) async fn sts(st: &AppState, device: &str) -> Result<Value, StatusCode> {
    let (id, secret, security) = (format!("QS{}", token()), token(), token());
    let stored = st.store.insert_oss_grant(&id, device, &secret, &security).await.map_err(|e| {
        tracing::error!("config/stss failed: {e}");
        StatusCode::SERVICE_UNAVAILABLE
    })?;
    if !stored {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let (y, mo, d, h, mi, s) = civil((st.store.clock)() + GRANT_TTL);
    Ok(json!({
        "AccessKeyId": id,
        "AccessKeySecret": secret,
        "SecurityToken": security,
        "Expiration": format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z"),
    }))
}

/// UTC calendar fields of a unix time.
fn civil(secs: i64) -> (i32, u8, u8, u8, u8, u8) {
    let t = time::OffsetDateTime::from_unix_timestamp(secs).unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    (t.year(), u8::from(t.month()), t.day(), t.hour(), t.minute(), t.second())
}

/// `2006-01-02T15:04:05.000Z`, as OSS writes times in XML.
pub(super) fn iso_millis(secs: i64) -> String {
    let (y, mo, d, h, mi, s) = civil(secs);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.000Z")
}

fn http_date(secs: i64) -> String {
    httpdate::fmt_http_date(UNIX_EPOCH + Duration::from_secs(u64::try_from(secs).unwrap_or(0)))
}

/// An OSS error: status, code, and any extra elements (already escaped).
struct Fail {
    status: StatusCode,
    code: &'static str,
    extra: String,
}

impl Fail {
    fn new(status: StatusCode, code: &'static str) -> Self {
        Self { status, code, extra: String::new() }
    }

    fn denied() -> Self {
        Self::new(StatusCode::FORBIDDEN, "AccessDenied")
    }

    fn invalid() -> Self {
        Self::new(StatusCode::BAD_REQUEST, "InvalidArgument")
    }

    fn unavailable(what: &str, e: &dyn std::fmt::Display) -> Self {
        tracing::error!("blob store {what} failed: {e}");
        Self::new(StatusCode::SERVICE_UNAVAILABLE, "ServiceUnavailable")
    }

    fn message(&self) -> &'static str {
        match self.code {
            "AccessDenied" => "Access denied.",
            "InvalidArgument" => "The request is not valid.",
            "SignatureDoesNotMatch" => "The request signature does not match.",
            "RequestTimeTooSkewed" => "The difference between the request time and the current time is too large.",
            "NoSuchKey" => "The specified key does not exist.",
            "BadDigest" => "The Content-MD5 you specified did not match what was received.",
            "InvalidDigest" => "The Content-MD5 you specified is not valid.",
            "NotImplemented" => "This operation is not implemented.",
            _ => "The service is unavailable; try again later.",
        }
    }
}

impl IntoResponse for Fail {
    fn into_response(self) -> Response {
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Error><Code>{}</Code><Message>{}</Message><RequestId>{REQUEST_ID}</RequestId>{}</Error>",
            self.code,
            self.message(),
            self.extra
        );
        (self.status, [(header::CONTENT_TYPE, "application/xml")], body).into_response()
    }
}

/// Every request `classify` sends to OSS.
pub async fn handle(st: &AppState, req: Request) -> Response {
    let mut res = serve(st, req).await.unwrap_or_else(IntoResponse::into_response);
    res.headers_mut().insert("x-oss-request-id", HeaderValue::from_static(REQUEST_ID));
    res
}

/// Go's `path.Clean(key) == key` for a relative key, plus the character and length limits.
fn native_key(key: &str, uid: &str) -> bool {
    key.strip_prefix(uid).is_some_and(|r| r.starts_with('/'))
        && !key.contains(['\\', '\0', '\r', '\n'])
        && key.len() <= KEY_MAX
        && key.split('/').all(|s| !s.is_empty() && s != "." && s != "..")
}

/// The OSS V1 string to sign: method, `Content-MD5`, `Content-Type`, `Date`, the `x-oss-*` headers
/// sorted by lowercase name as `name:value`, then the resource `/<bucket>/<key>`.
fn canonical(method: &Method, headers: &HeaderMap, resource: &str) -> String {
    let mut selected: BTreeMap<String, Vec<String>> =
        ["content-md5", "content-type", "date"].into_iter().map(|k| (k.to_owned(), Vec::new())).collect();
    for (name, value) in headers {
        let n = name.as_str();
        if matches!(n, "content-md5" | "content-type" | "date") || n.starts_with("x-oss-") {
            selected.entry(n.to_owned()).or_default().push(String::from_utf8_lossy(value.as_bytes()).into_owned());
        }
    }
    let mut s = format!("{method}\n");
    for (k, v) in selected {
        if k.starts_with("x-oss-") {
            s.push_str(&k);
            s.push(':');
        }
        s.push_str(v.join(",").trim());
        s.push('\n');
    }
    s.push_str(resource);
    s
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn header_str(h: &HeaderMap, name: impl header::AsHeaderName) -> Option<&str> {
    h.get(name).and_then(|v| v.to_str().ok())
}

async fn serve(st: &AppState, req: Request) -> Result<Response, Fail> {
    let uid = st.store.uid();
    let bucket = st.store.bucket();
    let raw = req.uri().path();
    let path = percent_decode_str(raw).decode_utf8().map_err(|_| Fail::invalid())?;
    let root_paths = ["/".to_owned(), format!("/{bucket}"), format!("/{bucket}/")];
    let key = if root_paths.iter().any(|p| *p == path) {
        String::new()
    } else {
        let k = path.strip_prefix('/').unwrap_or(&path);
        k.strip_prefix(&format!("{bucket}/")).unwrap_or(k).to_owned()
    };
    if !key.is_empty() && !native_key(&key, uid) {
        return Err(Fail::denied());
    }
    let query = req.uri().query().unwrap_or("");
    if raw.to_ascii_lowercase().contains("%2f") {
        return Err(Fail::invalid());
    }
    let resource = format!("/{bucket}/{key}");
    if !query.is_empty() && !key.is_empty() {
        presigned(st, req.method(), query, &resource).await?;
    } else {
        authenticate(st, req.method(), req.headers(), &resource).await?;
    }
    if key.is_empty() {
        if *req.method() != Method::GET {
            return Err(Fail::new(StatusCode::NOT_IMPLEMENTED, "NotImplemented"));
        }
        return list(st, &bucket, query).await;
    }
    let blobs = root(&st.cfg.data_dir);
    match *req.method() {
        Method::PUT => put(st, &blobs, key, req).await,
        Method::GET | Method::HEAD => get(st, &blobs, &key, *req.method() == Method::GET).await,
        Method::DELETE => delete(st, &blobs, &key).await,
        _ => Err(Fail::new(StatusCode::NOT_IMPLEMENTED, "NotImplemented")),
    }
}

/// The grant must be live and its device not revoked; the security token must match; `Date` must be
/// within 15 minutes; and the signature over the canonical string must match.
async fn authenticate(st: &AppState, method: &Method, h: &HeaderMap, resource: &str) -> Result<(), Fail> {
    let (id, signature) = header_str(h, header::AUTHORIZATION)
        .and_then(|a| a.strip_prefix("OSS "))
        .and_then(|a| a.split_once(':'))
        .ok_or_else(Fail::denied)?;
    let (secret, security) =
        st.store.oss_grant(id).await.map_err(|e| Fail::unavailable("grant lookup", &e))?.ok_or_else(Fail::denied)?;
    let presented = header_str(h, "x-oss-security-token").unwrap_or("");
    if !constant_time_eq(security.as_bytes(), presented.as_bytes()) {
        return Err(Fail::denied());
    }
    let date = header_str(h, header::DATE).and_then(|d| httpdate::parse_http_date(d).ok()).ok_or_else(Fail::denied)?;
    let date = match date.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
        Err(e) => -i64::try_from(e.duration().as_secs()).unwrap_or(i64::MAX),
    };
    let now = (st.store.clock)();
    if (now - date).abs() > MAX_SKEW {
        let mut f = Fail::new(StatusCode::FORBIDDEN, "RequestTimeTooSkewed");
        f.extra = format!(
            "<MaxAllowedSkewMilliseconds>{}</MaxAllowedSkewMilliseconds><RequestTime>{}</RequestTime><ServerTime>{}</ServerTime>",
            MAX_SKEW * 1000,
            iso_millis(date),
            iso_millis(now)
        );
        return Err(f);
    }
    check_signature(&secret, &canonical(method, h, resource), signature)
}

fn check_signature(secret: &str, signed: &str, signature: &str) -> Result<(), Fail> {
    let mut mac = Hmac::<Sha1>::new_from_slice(secret.as_bytes()).map_err(|e| Fail::unavailable("signing", &e))?;
    mac.update(signed.as_bytes());
    let expected = STANDARD.encode(mac.finalize().into_bytes());
    if !constant_time_eq(expected.as_bytes(), signature.as_bytes()) {
        return Err(Fail::new(StatusCode::FORBIDDEN, "SignatureDoesNotMatch"));
    }
    Ok(())
}

/// A GET whose URL the tablet signed itself (BooxDrop, [`super::push`]): the query holds exactly
/// `OSSAccessKeyId`, `Expires` (Unix seconds), `Signature` and `security-token`. The signature covers
/// the method, `Expires` in place of `Date` and the resource with the token; no header is signed. The
/// same grant as for a signed request must be live, so no URL outlives it.
async fn presigned(st: &AppState, method: &Method, query: &str, resource: &str) -> Result<(), Fail> {
    if *method != Method::GET {
        return Err(Fail::invalid());
    }
    let pairs: Vec<(String, String)> = url::form_urlencoded::parse(query.as_bytes()).into_owned().collect();
    let one = |name: &str| pairs.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str()).ok_or_else(Fail::invalid);
    let (id, expires) = (one("OSSAccessKeyId")?, one("Expires")?);
    let (signature, token) = (one("Signature")?, one("security-token")?);
    if pairs.len() != 4 {
        return Err(Fail::invalid());
    }
    if expires.parse::<i64>().map_err(|_| Fail::invalid())? <= (st.store.clock)() {
        return Err(Fail::denied());
    }
    let (secret, security) =
        st.store.oss_grant(id).await.map_err(|e| Fail::unavailable("grant lookup", &e))?.ok_or_else(Fail::denied)?;
    if !constant_time_eq(security.as_bytes(), token.as_bytes()) {
        return Err(Fail::denied());
    }
    check_signature(&secret, &format!("{method}\n\n\n{expires}\n{resource}?security-token={token}"), signature)
}

/// Removes an in-flight upload file unless it was moved into place.
struct TmpFile(Option<PathBuf>);

impl Drop for TmpFile {
    fn drop(&mut self) {
        if let Some(p) = self.0.take()
            && let Err(e) = std::fs::remove_file(&p)
            && e.kind() != ErrorKind::NotFound
        {
            tracing::warn!("cannot remove an aborted upload: {e}");
        }
    }
}

/// `blobs/<h[0..2]>` and `<h[0..2]>/<h>` for a key.
fn object_path(key: &str) -> (String, String) {
    let h = hex::encode(Sha256::digest(key.as_bytes()));
    let dir = h[..2].to_owned();
    (dir.clone(), format!("{dir}/{h}"))
}

async fn put(st: &AppState, blobs: &Path, key: String, req: Request) -> Result<Response, Fail> {
    let (parts, body) = req.into_parts();
    let supplied = match header_str(&parts.headers, "content-md5") {
        Some(v) => Some(
            STANDARD
                .decode(v.trim())
                .ok()
                .filter(|d| d.len() == 16)
                .ok_or_else(|| Fail::new(StatusCode::BAD_REQUEST, "InvalidDigest"))?,
        ),
        None => None,
    };
    let content_type = match header_str(&parts.headers, header::CONTENT_TYPE) {
        Some(t) if t.len() > CONTENT_TYPE_MAX => return Err(Fail::invalid()),
        Some(t) if !t.is_empty() => t.to_owned(),
        _ => "application/octet-stream".to_owned(),
    };

    let tmp_path = tmp_path(st);
    let mut tmp = TmpFile(Some(tmp_path.clone()));
    let file = tokio::fs::File::create(&tmp_path).await.map_err(|e| Fail::unavailable("upload", &e))?;
    let mut out = BufWriter::with_capacity(WRITE_BUFFER, file);
    let (mut md5, mut sha) = (Md5::new(), Sha256::new());
    let mut size: u64 = 0;
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| Fail::invalid())?;
        md5.update(&chunk);
        sha.update(&chunk);
        size += chunk.len() as u64;
        out.write_all(&chunk).await.map_err(|e| Fail::unavailable("upload", &e))?;
    }
    out.flush().await.map_err(|e| Fail::unavailable("upload", &e))?;
    let file = out.into_inner();
    file.sync_all().await.map_err(|e| Fail::unavailable("upload", &e))?;
    drop(file);
    let md5 = md5.finalize();
    if supplied.is_some_and(|s| s.as_slice() != md5.as_slice()) {
        return Err(Fail::new(StatusCode::BAD_REQUEST, "BadDigest"));
    }

    let meta = Meta {
        size: i64::try_from(size).map_err(|e| Fail::unavailable("upload", &e))?,
        md5: hex::encode(md5),
        sha256: Some(hex::encode(sha.finalize())),
        content_type,
        modified: (st.store.clock)(),
        file: object_path(&key).1,
        key,
    };
    let committed = commit(st, blobs, &tmp_path, &meta).await;
    if committed.is_ok() {
        tmp.0 = None;
    }
    committed.map_err(|e| Fail::unavailable("upload", &e))?;
    let etag = format!("\"{}\"", meta.md5.to_ascii_uppercase());
    Ok((StatusCode::OK, [(header::ETAG, etag)]).into_response())
}

/// Makes a finished file in `blobs/tmp` the object `meta` describes: renames it into place and
/// writes the row under the commit lock, so a reader never pairs this row with another file.
async fn commit(st: &AppState, blobs: &Path, src: &Path, meta: &Meta) -> Result<(), Error> {
    let dest = blobs.join(&meta.file);
    let dir = dest.parent().ok_or_else(|| OcError::internal("an object path has no directory"))?;
    tokio::fs::create_dir_all(dir).await.map_err(OcError::internal)?;
    let _commit = COMMIT.lock().await;
    tokio::fs::rename(src, &dest).await.map_err(OcError::internal)?;
    sync_dir(dir).await;
    st.store.upsert_blob(meta).await
}

/// A fresh random path in `blobs/tmp/`, for a file the server makes itself and then hands to
/// [`store_own_file`].
pub fn tmp_path(st: &AppState) -> PathBuf {
    let mut name = [0u8; 16];
    rand::rng().fill(&mut name);
    tmp_dir(&root(&st.cfg.data_dir)).join(hex::encode(name))
}

/// Moves the finished file `src` (a path in `blobs/tmp/`, see [`tmp_path`]) into the blob store as
/// `key` and writes its row, the way an upload of the same bytes would: the same MD5 (hex) and
/// SHA-256, so a signed GET answers with the same headers. The file is read once, in chunks, to hash
/// it. `key` must be a native key of this installation. A `src` outside `blobs/tmp/` is refused and left
/// alone; on any other error it is removed.
pub async fn store_own_file(st: &AppState, key: &str, src: &Path, content_type: &str) -> Result<(), Error> {
    let blobs = root(&st.cfg.data_dir);
    if src.parent() != Some(tmp_dir(&blobs).as_path()) {
        return Err(OcError::internal("a file to store is not in the blob upload directory").into());
    }
    let _src = TmpFile(Some(src.to_owned()));
    if !native_key(key, st.store.uid()) || content_type.is_empty() || content_type.len() > CONTENT_TYPE_MAX {
        return Err(OcError::internal("an object to store has an invalid key or content type").into());
    }
    let mut file = tokio::fs::File::open(src).await.map_err(OcError::internal)?;
    let (mut md5, mut sha) = (Md5::new(), Sha256::new());
    let mut size: u64 = 0;
    let mut buf = vec![0u8; WRITE_BUFFER];
    loop {
        let n = tokio::io::AsyncReadExt::read(&mut file, &mut buf).await.map_err(OcError::internal)?;
        if n == 0 {
            break;
        }
        md5.update(&buf[..n]);
        sha.update(&buf[..n]);
        size += n as u64;
    }
    file.sync_all().await.map_err(OcError::internal)?;
    drop(file);
    let meta = Meta {
        key: key.to_owned(),
        size: i64::try_from(size).map_err(OcError::internal)?,
        md5: hex::encode(md5.finalize()),
        sha256: Some(hex::encode(sha.finalize())),
        content_type: content_type.to_owned(),
        modified: (st.store.clock)(),
        file: object_path(key).1,
    };
    commit(st, &blobs, src, &meta).await
}

/// Makes a rename durable. A failure is logged; the file itself is already synced.
async fn sync_dir(dir: &Path) {
    let synced = match tokio::fs::File::open(dir).await {
        Ok(d) => d.sync_all().await,
        Err(e) => Err(e),
    };
    if let Err(e) = synced {
        tracing::warn!("cannot sync the blob directory: {e}");
    }
}

/// ksync's V2 point fallback: when a pull of `<uid>/note/<doc>/point/<name>` fails, it retries the
/// flat key `<uid>/point/<name>` and takes a 404 there as done, so the strokes never arrive. The name
/// carries page and revision, so the note copy is found by name; differing bodies are never guessed.
async fn legacy_point(st: &AppState, key: &str) -> Result<Option<Meta>, Error> {
    let Some(name) = key.strip_prefix(&format!("{}/point/", st.store.uid())) else {
        return Ok(None);
    };
    if name.contains('/') || name.matches('#').count() != 2 || !name.ends_with("#points") {
        return Ok(None);
    }
    let copies: Vec<Meta> = st
        .store
        .point_copies(name)
        .await?
        .into_iter()
        .filter(|m| m.key.split('/').count() == 5 && m.key.split('/').nth(3) == Some("point"))
        .collect();
    let same = |a: &Meta, b: &Meta| a.size == b.size && a.md5 == b.md5 && a.sha256 == b.sha256;
    let mut copies = copies.into_iter();
    let Some(first) = copies.next() else {
        return Ok(None);
    };
    if copies.any(|m| !same(&first, &m)) {
        tracing::warn!("legacy point key ambiguous");
        return Ok(None);
    }
    Ok(Some(first))
}

async fn get(st: &AppState, blobs: &Path, key: &str, with_body: bool) -> Result<Response, Fail> {
    let (meta, file) = {
        let _commit = COMMIT.lock().await;
        let meta = match st.store.blob_meta(key).await.map_err(|e| Fail::unavailable("read", &e))? {
            Some(m) => Some(m),
            None => legacy_point(st, key).await.map_err(|e| Fail::unavailable("read", &e))?,
        };
        let Some(meta) = meta else {
            return Err(Fail::new(StatusCode::NOT_FOUND, "NoSuchKey"));
        };
        let file = tokio::fs::File::open(blobs.join(&meta.file)).await.map_err(|e| Fail::unavailable("read", &e))?;
        (meta, file)
    };
    let len = file.metadata().await.map_err(|e| Fail::unavailable("read", &e))?.len();
    if i64::try_from(len).ok() != Some(meta.size) {
        return Err(Fail::unavailable("read", &"stored size differs from the record"));
    }
    let md5 = hex::decode(&meta.md5).map_err(|e| Fail::unavailable("read", &e))?;
    let body = if with_body { Body::from_stream(tokio_util::io::ReaderStream::new(file)) } else { Body::empty() };
    let mut res = Response::new(body);
    let h = res.headers_mut();
    let value = |s: String| HeaderValue::from_str(&s).map_err(|e| Fail::unavailable("read", &e));
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    h.insert(header::CONTENT_TYPE, value(meta.content_type)?);
    h.insert(header::ETAG, value(format!("\"{}\"", meta.md5.to_ascii_uppercase()))?);
    h.insert("content-md5", value(STANDARD.encode(md5))?);
    h.insert(header::LAST_MODIFIED, value(http_date(meta.modified))?);
    Ok(res)
}

async fn delete(st: &AppState, blobs: &Path, key: &str) -> Result<Response, Fail> {
    let _commit = COMMIT.lock().await;
    if let Some(file) = st.store.delete_blob(key).await.map_err(|e| Fail::unavailable("delete", &e))?
        && let Err(e) = tokio::fs::remove_file(blobs.join(file)).await
        && e.kind() != ErrorKind::NotFound
    {
        tracing::warn!("cannot remove a deleted object's file: {e}");
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// An object of this installation's own store, read for the AI (an image or a recording the tablet
/// uploaded and then names by URL).
pub struct OwnBlob {
    pub key: String,
    pub content_type: String,
    pub bytes: Vec<u8>,
}

/// Lengths only: neither the key (it names the tablet's documents) nor the bytes.
impl std::fmt::Debug for OwnBlob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OwnBlob")
            .field("key_len", &self.key.len())
            .field("content_type", &self.content_type)
            .field("len", &self.bytes.len())
            .finish()
    }
}

/// The object a tablet-supplied URL names, read from the blob table and its file; never an HTTP
/// request (PRI-06: libreboox fetches no URL the tablet sends).
///
/// Accepted, with the public URL's host and port over `https` only: `https://<host>/<key>`,
/// `https://<host>/<bucket>/<key>` and `https://<bucket>.<host>/<key>`. The query (a presigned
/// URL's signature) and fragment are ignored. The key is percent-decoded and must pass the same
/// rule as an OSS request for this installation's uid (no `..`, `.` or empty segment, no `%2F`).
///
/// `Ok(None)` for any other URL, for an object that is not stored, and for one over `max` bytes.
/// `Err` only when the database or the stored file cannot be read.
pub async fn read_own(st: &AppState, url: &str, max: u64) -> Result<Option<OwnBlob>, Error> {
    let Some(key) = own_key(&st.cfg.public_url, &st.store.bucket(), st.store.uid(), url) else {
        return Ok(None);
    };
    Ok(read_stored(st, &key, max).await?.map(|(meta, bytes)| OwnBlob {
        key: meta.key,
        content_type: meta.content_type,
        bytes,
    }))
}

/// The bytes of the stored object `key` (this installation's own store, read from its file).
/// `Ok(None)` for an object that is not stored and for one over `max` bytes; `Err` only when the
/// database or the stored file cannot be read.
pub async fn read_key(st: &AppState, key: &str, max: u64) -> Result<Option<Vec<u8>>, Error> {
    Ok(read_stored(st, key, max).await?.map(|(_, bytes)| bytes))
}

/// An object's key, size, MD5 (hex) and upload time (Unix seconds), as listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectInfo {
    pub key: String,
    pub size: i64,
    pub md5: String,
    pub modified: i64,
}

/// The stored objects whose key starts with `prefix`, in key order, at most `max`.
pub async fn list_prefix(st: &AppState, prefix: &str, max: usize) -> Result<Vec<ObjectInfo>, Error> {
    let upper = prefix_upper(prefix);
    let mut out: Vec<ObjectInfo> = Vec::new();
    let mut after = String::new();
    while out.len() < max {
        let batch = LIST_BATCH.min(i64::try_from(max - out.len()).unwrap_or(LIST_BATCH));
        let rows = st.store.list_blobs(prefix, upper.as_deref(), &after, batch).await?;
        let done = rows.len() < usize::try_from(batch).unwrap_or(usize::MAX);
        if let Some(last) = rows.last() {
            after.clone_from(&last.key);
        }
        out.extend(rows.into_iter().map(|r| ObjectInfo { key: r.key, size: r.size, md5: r.md5, modified: r.modified }));
        if done {
            break;
        }
    }
    Ok(out)
}

/// Deletes every stored object whose key starts with `prefix` (rows and files), under the same
/// commit lock as an upload or a `DELETE`, in batches. `prefix` must name a folder of this
/// installation's own store (`<uid>/…/`). Returns how many objects were deleted.
pub async fn delete_own_prefix(st: &AppState, prefix: &str) -> Result<usize, Error> {
    let own = format!("{}/", st.store.uid());
    if !prefix.starts_with(&own) || prefix.len() <= own.len() || !prefix.ends_with('/') {
        return Err(OcError::internal("a prefix to delete is not a folder of this installation").into());
    }
    let blobs = root(&st.cfg.data_dir);
    let upper = prefix_upper(prefix);
    let mut n = 0;
    loop {
        let _commit = COMMIT.lock().await;
        let rows = st.store.list_blobs(prefix, upper.as_deref(), "", LIST_BATCH).await?;
        if rows.is_empty() {
            return Ok(n);
        }
        for r in rows {
            if let Some(file) = st.store.delete_blob(&r.key).await?
                && let Err(e) = tokio::fs::remove_file(blobs.join(file)).await
                && e.kind() != ErrorKind::NotFound
            {
                tracing::warn!("cannot remove a deleted object's file: {e}");
            }
            n += 1;
        }
    }
}

/// Deletes the one stored object `key` of this installation's own store (row and file), under the
/// commit lock. True when there was one.
pub async fn delete_own_key(st: &AppState, key: &str) -> Result<bool, Error> {
    if !native_key(key, st.store.uid()) {
        return Err(OcError::internal("an object to delete has an invalid key").into());
    }
    let blobs = root(&st.cfg.data_dir);
    let _commit = COMMIT.lock().await;
    let Some(file) = st.store.delete_blob(key).await? else {
        return Ok(false);
    };
    if let Err(e) = tokio::fs::remove_file(blobs.join(file)).await
        && e.kind() != ErrorKind::NotFound
    {
        tracing::warn!("cannot remove a deleted object's file: {e}");
    }
    Ok(true)
}

/// Gives the stored object `from` the key `to` (both this installation's own); its file and upload
/// time stay. `to` must be a key that is never uploaded to, as an upload picks its file by its key.
pub async fn rename_own_key(st: &AppState, from: &str, to: &str) -> Result<(), Error> {
    if !native_key(to, st.store.uid()) {
        return Err(OcError::internal("an object to rename gets an invalid key").into());
    }
    let _commit = COMMIT.lock().await;
    sqlx::query!("UPDATE blob SET key = ?1 WHERE key = ?2", to, from)
        .execute(st.store.pool())
        .await
        .map_err(OcError::from)?;
    Ok(())
}

/// The stored object `key` opened for reading, with its size and content type.
pub async fn open_own(st: &AppState, key: &str) -> Result<Option<(tokio::fs::File, u64, String)>, Error> {
    let blobs = root(&st.cfg.data_dir);
    let _commit = COMMIT.lock().await;
    let Some(meta) = st.store.blob_meta(key).await? else {
        return Ok(None);
    };
    let file = tokio::fs::File::open(blobs.join(&meta.file)).await.map_err(OcError::internal)?;
    Ok(Some((file, u64::try_from(meta.size).unwrap_or(0), meta.content_type)))
}

/// The size of the object stored at `key`, if one is.
pub async fn stored_size(st: &AppState, key: &str) -> Result<Option<i64>, Error> {
    Ok(st.store.blob_meta(key).await?.map(|m| m.size))
}

async fn read_stored(st: &AppState, key: &str, max: u64) -> Result<Option<(Meta, Vec<u8>)>, Error> {
    let blobs = root(&st.cfg.data_dir);
    let (meta, file) = {
        let _commit = COMMIT.lock().await;
        let Some(meta) = st.store.blob_meta(key).await? else {
            return Ok(None);
        };
        if u64::try_from(meta.size).map_or(true, |size| size > max) {
            return Ok(None);
        }
        let file = tokio::fs::File::open(blobs.join(&meta.file)).await.map_err(OcError::internal)?;
        (meta, file)
    };
    let mut bytes = Vec::with_capacity(usize::try_from(meta.size).unwrap_or(0));
    tokio::io::AsyncReadExt::read_to_end(&mut tokio::io::AsyncReadExt::take(file, max + 1), &mut bytes)
        .await
        .map_err(OcError::internal)?;
    if i64::try_from(bytes.len()).ok() != Some(meta.size) {
        return Err(OcError::internal("a stored object's size differs from its record").into());
    }
    Ok(Some((meta, bytes)))
}

/// The size of the object a tablet-supplied URL names, without reading it: the same URL rule as
/// [`read_own`]. `Ok(None)` for any other URL, an object that is not stored, and one over `max`
/// bytes.
pub async fn own_meta(st: &AppState, url: &str, max: u64) -> Result<Option<u64>, Error> {
    let Some(key) = own_key(&st.cfg.public_url, &st.store.bucket(), st.store.uid(), url) else {
        return Ok(None);
    };
    let Some(meta) = st.store.blob_meta(&key).await? else {
        return Ok(None);
    };
    Ok(u64::try_from(meta.size).ok().filter(|size| *size <= max))
}

/// The object key an own-store URL names (see [`read_own`]), or `None`.
fn own_key(public: &url::Url, bucket: &str, uid: &str, raw: &str) -> Option<String> {
    let u = url::Url::parse(raw).ok()?;
    if u.scheme() != "https" || !u.username().is_empty() || u.password().is_some() {
        return None;
    }
    if u.port_or_known_default() != public.port_or_known_default() {
        return None;
    }
    let (host, public_host) = (u.host_str()?, public.host_str()?);
    let bucket_host = host.strip_suffix(public_host).and_then(|p| p.strip_suffix('.')) == Some(bucket);
    if host != public_host && !bucket_host {
        return None;
    }
    let lower = u.path().to_ascii_lowercase();
    if lower.contains("%2f") || lower.contains("%5c") {
        return None;
    }
    let path = percent_decode_str(u.path()).decode_utf8().ok()?;
    let key = path.strip_prefix('/')?;
    let key = if bucket_host { key } else { key.strip_prefix(&format!("{bucket}/")).unwrap_or(key) };
    native_key(key, uid).then(|| key.to_owned())
}

/// The least string above every string that starts with `p`, if there is one.
fn prefix_upper(p: &str) -> Option<String> {
    let mut chars: Vec<char> = p.chars().collect();
    while let Some(c) = chars.pop() {
        let next = match c {
            '\u{D7FF}' => Some('\u{E000}'),
            c => char::from_u32(u32::from(c) + 1),
        };
        if let Some(n) = next {
            chars.push(n);
            return Some(chars.into_iter().collect());
        }
    }
    None
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

enum Item {
    Object(Listed),
    Prefix(String),
}

/// Bucket `GET`: the objects under the installation's prefix, by `prefix`, `marker`, `max-keys`
/// (default 100, at most 1000) and `delimiter`.
async fn list(st: &AppState, bucket: &str, query: &str) -> Result<Response, Fail> {
    let mut params: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        let known = matches!(k.as_ref(), "prefix" | "marker" | "max-keys" | "delimiter");
        if !known || params.insert(k.into_owned(), v.into_owned()).is_some() {
            return Err(Fail::invalid());
        }
    }
    let param = |k: &str| params.get(k).map_or("", String::as_str);
    let (prefix, marker, delimiter) = (param("prefix"), param("marker"), param("delimiter"));
    let uid = st.store.uid();
    if !prefix.is_empty() && prefix != uid && !prefix.starts_with(&format!("{uid}/")) {
        return Err(Fail::denied());
    }
    let max = match params.get("max-keys") {
        None => LIST_DEFAULT,
        Some(v) => v.parse::<usize>().ok().filter(|n| (1..=LIST_MAX).contains(n)).ok_or_else(Fail::invalid)?,
    };
    let effective = if prefix.is_empty() || prefix == uid { format!("{uid}/") } else { prefix.to_owned() };
    let upper = prefix_upper(&effective);

    let mut items: Vec<Item> = Vec::new();
    let mut truncated = false;
    let mut cursor = marker.to_owned();
    'scan: loop {
        let rows = st
            .store
            .list_blobs(&effective, upper.as_deref(), &cursor, LIST_BATCH)
            .await
            .map_err(|e| Fail::unavailable("listing", &e))?;
        let full = i64::try_from(rows.len()).unwrap_or(i64::MAX) == LIST_BATCH;
        for row in rows {
            cursor.clone_from(&row.key);
            let common = (!delimiter.is_empty())
                .then(|| row.key.strip_prefix(prefix))
                .flatten()
                .and_then(|rest| rest.find(delimiter))
                .map(|i| row.key[..prefix.len() + i + delimiter.len()].to_owned());
            let item = match common {
                Some(cp) => {
                    let repeat = matches!(items.last(), Some(Item::Prefix(last)) if *last == cp);
                    if repeat || cp.as_str() <= marker {
                        continue;
                    }
                    Item::Prefix(cp)
                }
                None => Item::Object(row),
            };
            if items.len() == max {
                truncated = true;
                break 'scan;
            }
            items.push(item);
        }
        if !full {
            break;
        }
    }

    let mut xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<ListBucketResult><Name>{}</Name><Prefix>{}</Prefix><Marker>{}</Marker><MaxKeys>{max}</MaxKeys><Delimiter>{}</Delimiter><IsTruncated>{truncated}</IsTruncated>",
        xml_escape(bucket),
        xml_escape(prefix),
        xml_escape(marker),
        xml_escape(delimiter)
    );
    if truncated {
        let next = match items.last() {
            Some(Item::Object(o)) => o.key.as_str(),
            Some(Item::Prefix(p)) => p.as_str(),
            None => "",
        };
        xml.push_str(&format!("<NextMarker>{}</NextMarker>", xml_escape(next)));
    }
    let mut prefixes = String::new();
    for item in &items {
        match item {
            Item::Object(o) => xml.push_str(&format!(
                "<Contents><Key>{}</Key><LastModified>{}</LastModified><ETag>{}</ETag><Type>Normal</Type><Size>{}</Size><StorageClass>Standard</StorageClass></Contents>",
                xml_escape(&o.key),
                iso_millis(o.modified),
                xml_escape(&format!("\"{}\"", o.md5.to_ascii_uppercase())),
                o.size
            )),
            Item::Prefix(p) => {
                prefixes.push_str(&format!("<CommonPrefixes><Prefix>{}</Prefix></CommonPrefixes>", xml_escape(p)));
            }
        }
    }
    xml.push_str(&prefixes);
    xml.push_str("</ListBucketResult>");
    Ok((StatusCode::OK, [(header::CONTENT_TYPE, "application/xml")], xml).into_response())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn canonical_matches_alexandria_vector() {
        let mut h = HeaderMap::new();
        h.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        h.insert(header::DATE, HeaderValue::from_static("today"));
        h.insert("x-oss-security-token", HeaderValue::from_static("token"));
        h.insert("x-other", HeaderValue::from_static("ignored"));
        assert_eq!(
            canonical(&Method::PUT, &h, "/bucket/key"),
            "PUT\n\ntext/plain\ntoday\nx-oss-security-token:token\n/bucket/key"
        );
        h.insert("x-oss-meta-b", HeaderValue::from_static(" 2 "));
        h.append("x-oss-meta-a", HeaderValue::from_static("1"));
        h.append("x-oss-meta-a", HeaderValue::from_static("3"));
        assert_eq!(
            canonical(&Method::GET, &h, "/b/"),
            "GET\n\ntext/plain\ntoday\nx-oss-meta-a:1,3\nx-oss-meta-b:2\nx-oss-security-token:token\n/b/"
        );
    }

    #[test]
    fn native_key_rules() {
        assert!(native_key("q_1/note/a#b", "q_1"));
        for bad in ["q_1", "q_1/", "q_2/x", "q_1x/a", "q_1/a//b", "q_1/./a", "q_1/a/..", "q_1/a\\b", "q_1/a\nb"] {
            assert!(!native_key(bad, "q_1"), "{bad:?}");
        }
        assert!(native_key(&format!("q_1/{}", "a".repeat(2044)), "q_1"));
        assert!(!native_key(&format!("q_1/{}", "a".repeat(2045)), "q_1"));
    }

    #[test]
    fn prefix_upper_is_the_next_string() {
        assert_eq!(prefix_upper("q_1/").as_deref(), Some("q_10"));
        assert_eq!(prefix_upper("a\u{D7FF}").as_deref(), Some("a\u{E000}"));
        assert_eq!(prefix_upper("a\u{10FFFF}").as_deref(), Some("b"));
        assert_eq!(prefix_upper("\u{10FFFF}"), None);
    }
}
