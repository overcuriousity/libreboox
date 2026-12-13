//! Body capture for confirming the tablet's AI shapes (owner debug mode). Off by default.
//!
//! While [`AiSettings::capture_until`](crate::settings::AiSettings::capture_until) lies ahead
//! (at most [`DURATION`] after the owner turned it on), [`record`] appends one JSON line per entry to
//! `<data_dir>/ai-capture/<YYYY-MM-DD>.jsonl` (folder 0700, files 0600):
//!
//! `{"at":ms,"route":"…","dir":"from_tablet|to_tablet","status":n|null,"headers":{…},"body":…}`
//!
//! - Headers: only [`KEPT_HEADERS`], names in lower case.
//! - Body: JSON as JSON, text as a string; a body over [`MAX_BODY`], or of a type that is not text
//!   (multipart, audio, books, images), becomes `{"omitted":{"bytes":n,"content_type":"…"}}`.
//! - The stored AI keys are replaced by `[removed]` wherever they appear, and so are the values of
//!   JSON fields named like a credential or a device or account id ([`REMOVED_FIELDS`]).
//! - At [`LIMIT`] bytes in the folder, writing stops ("Full") until the files are deleted.
//! - A write error turns capture off and logs the error kind once.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use axum::body::Bytes;
use serde_json::{Map, Value, json};
use tokio::io::AsyncWriteExt;

use crate::app::AppState;
use crate::settings::{AI_FILES_KEY, AI_KEY, Settings};

/// Capture turns itself off this long after it was turned on (seconds).
pub const DURATION: i64 = 86_400;
/// At most this many bytes in the capture folder.
pub const LIMIT: u64 = 64 * 1024 * 1024;
/// Larger bodies are omitted.
pub const MAX_BODY: usize = 256 * 1024;
/// The only request and answer headers written.
pub const KEPT_HEADERS: [&str; 5] = ["content-type", "accept", "version", "language", "device-lang"];
/// JSON fields whose values are never written (compared in lower case, without `_` and `-`).
pub const REMOVED_FIELDS: [&str; 15] = [
    "authorization",
    "cookie",
    "token",
    "accesstoken",
    "refreshtoken",
    "idtoken",
    "password",
    "secret",
    "apikey",
    "accesskeysecret",
    "securitytoken",
    "accountid",
    "deviceuniqueid",
    "mac",
    "buildid",
];
/// What a removed value reads as.
pub const REMOVED: &str = "[removed]";

/// The folder under the data directory.
const FOLDER: &str = "ai-capture";
/// A deleted folder waiting for its Undo window: `ai-capture-deleted-<token>`.
const DELETED: &str = "ai-capture-deleted-";

/// Which way a captured body went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dir {
    FromTablet,
    ToTablet,
}

/// A captured body, or why it was left out.
#[derive(Clone, PartialEq, Eq)]
pub enum Body {
    Json(Bytes),
    Text(String),
    Omitted { bytes: u64, content_type: String },
}

/// Prints lengths, never the body.
impl std::fmt::Debug for Body {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Json(b) => write!(f, "Json({} bytes)", b.len()),
            Self::Text(t) => write!(f, "Text({} bytes)", t.len()),
            Self::Omitted { bytes, content_type } => write!(f, "Omitted({bytes} bytes, {content_type})"),
        }
    }
}

impl Body {
    /// The body as captured: JSON when it parses as JSON, text when it is UTF-8 of a text type,
    /// otherwise (or over [`MAX_BODY`]) only its size and type.
    pub fn of(content_type: &str, bytes: &Bytes) -> Self {
        let omitted = || Self::Omitted { bytes: bytes.len() as u64, content_type: content_type.to_owned() };
        if bytes.len() > MAX_BODY || !textual(content_type) {
            return omitted();
        }
        if serde_json::from_slice::<serde::de::IgnoredAny>(bytes).is_ok() {
            return Self::Json(bytes.clone());
        }
        match std::str::from_utf8(bytes) {
            Ok(s) => Self::Text(s.to_owned()),
            Err(_) => omitted(),
        }
    }
}

/// Text types are written; everything else (multipart, audio, books, images) is omitted. A body
/// without a type counts as text.
fn textual(content_type: &str) -> bool {
    let essence = content_type.split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
    essence.is_empty()
        || essence.starts_with("text/")
        || essence == "application/json"
        || essence.ends_with("+json")
        || essence == "application/x-ndjson"
        || essence == "application/x-www-form-urlencoded"
}

/// One request or answer of an AI route.
#[derive(Debug, Clone)]
pub struct Entry {
    pub route: &'static str,
    pub dir: Dir,
    pub status: Option<u16>,
    pub headers: Vec<(String, String)>,
    pub body: Body,
}

/// Capture as the AI page shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// `failed`: the last capture stopped because a file could not be written.
    Off {
        failed: bool,
    },
    On {
        until: i64,
    },
    /// On, but the folder holds [`LIMIT`] bytes: nothing more is written.
    Full {
        until: i64,
    },
}

/// The capture writer. Cheap to clone; clones share it. [`Capture::default`] never records.
#[derive(Clone, Default)]
pub struct Capture {
    inner: Option<Arc<Inner>>,
}

impl std::fmt::Debug for Capture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Capture").field("enabled", &self.inner.is_some()).finish_non_exhaustive()
    }
}

struct Inner {
    data_dir: PathBuf,
    settings: Settings,
    limit: AtomicU64,
    full: AtomicBool,
    failed: AtomicBool,
    /// The open day file, and the bytes in the folder (`None`: count them before the next write).
    writer: tokio::sync::Mutex<Writer>,
    /// Deleted folders inside their Undo window, by token.
    deleted: Mutex<HashMap<String, Instant>>,
}

#[derive(Default)]
struct Writer {
    file: Option<(String, tokio::fs::File)>,
    used: Option<u64>,
}

impl Capture {
    /// The capture of the installation at `data_dir`, on while `settings` say so. Finishes
    /// deletions whose Undo window a restart cut short.
    pub fn new(data_dir: &Path, settings: Settings) -> Self {
        if let Ok(rd) = std::fs::read_dir(data_dir) {
            for e in rd.flatten() {
                if e.file_name().to_string_lossy().starts_with(DELETED)
                    && let Err(err) = std::fs::remove_dir_all(e.path())
                {
                    tracing::warn!(kind = %err.kind(), "Could not remove deleted AI capture files");
                }
            }
        }
        Self {
            inner: Some(Arc::new(Inner {
                data_dir: data_dir.to_owned(),
                settings,
                limit: AtomicU64::new(LIMIT),
                full: AtomicBool::new(false),
                failed: AtomicBool::new(false),
                writer: tokio::sync::Mutex::new(Writer::default()),
                deleted: Mutex::new(HashMap::new()),
            })),
        }
    }

    /// Lowers the size limit (tests).
    #[doc(hidden)]
    pub fn set_limit(&self, bytes: u64) {
        if let Some(i) = &self.inner {
            i.limit.store(bytes, Ordering::SeqCst);
        }
    }

    /// When capture ends, while it is on at `now` (Unix seconds), full or not.
    pub fn until(&self, now: i64) -> Option<i64> {
        let i = self.inner.as_ref()?;
        i.settings.current().ai.capture_until.filter(|u| now < *u)
    }

    /// Whether an entry recorded at `now` is written.
    pub fn active(&self, now: i64) -> bool {
        self.until(now).is_some() && self.inner.as_ref().is_some_and(|i| !i.full.load(Ordering::SeqCst))
    }

    pub fn state(&self, now: i64) -> State {
        let full = self.inner.as_ref().is_some_and(|i| i.full.load(Ordering::SeqCst));
        match self.until(now) {
            Some(until) if full => State::Full { until },
            Some(until) => State::On { until },
            None => State::Off { failed: self.inner.as_ref().is_some_and(|i| i.failed.load(Ordering::SeqCst)) },
        }
    }

    /// Call when the owner turns capture on: forgets "Full" and "failed" and counts the folder again.
    pub async fn turned_on(&self) {
        let Some(i) = &self.inner else { return };
        let mut w = i.writer.lock().await;
        w.used = None;
        i.full.store(false, Ordering::SeqCst);
        i.failed.store(false, Ordering::SeqCst);
    }

    /// Call when the owner turns capture off: closes the open file.
    pub async fn turned_off(&self) {
        let Some(i) = &self.inner else { return };
        i.writer.lock().await.file = None;
    }

    /// The files in the folder and their total size.
    pub fn files(&self) -> (usize, u64) {
        let Some(i) = &self.inner else { return (0, 0) };
        let Ok(rd) = std::fs::read_dir(i.folder()) else { return (0, 0) };
        rd.flatten()
            .filter_map(|e| e.metadata().ok())
            .filter(std::fs::Metadata::is_file)
            .fold((0, 0), |(n, b), m| (n + 1, b + m.len()))
    }

    /// Moves the folder aside for the Undo window and returns the Undo token; `None` when there was
    /// nothing to delete. The folder is removed when the window ends (or at the next start).
    pub async fn delete(&self) -> io::Result<Option<String>> {
        let Some(i) = &self.inner else { return Ok(None) };
        let mut w = i.writer.lock().await;
        w.file = None;
        let token = new_token();
        let aside = i.data_dir.join(format!("{DELETED}{token}"));
        match tokio::fs::rename(i.folder(), &aside).await {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        }
        w.used = Some(0);
        i.full.store(false, Ordering::SeqCst);
        drop(w);
        i.deleted.lock().unwrap_or_else(PoisonError::into_inner).insert(token.clone(), Instant::now());
        let inner = i.clone();
        let t = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(crate::web::Accounts::UNDO).await;
            let ours = inner.deleted.lock().unwrap_or_else(PoisonError::into_inner).remove(&t).is_some();
            if ours {
                remove_aside(&aside).await;
            }
        });
        Ok(Some(token))
    }

    /// Puts deleted files back, beside any written since (a file of the same day comes back as
    /// `<day>-restored-<token>.jsonl`). False when the Undo window has ended.
    pub async fn restore(&self, token: &str) -> io::Result<bool> {
        let Some(i) = &self.inner else { return Ok(false) };
        let taken = i.deleted.lock().unwrap_or_else(PoisonError::into_inner).remove(token);
        let Some(at) = taken else { return Ok(false) };
        let aside = i.data_dir.join(format!("{DELETED}{token}"));
        if at.elapsed() >= crate::web::Accounts::UNDO {
            remove_aside(&aside).await;
            return Ok(false);
        }
        let mut w = i.writer.lock().await;
        w.file = None;
        w.used = None;
        let folder = i.folder();
        if tokio::fs::metadata(&folder).await.is_err() {
            tokio::fs::rename(&aside, &folder).await?;
            return Ok(true);
        }
        let mut rd = tokio::fs::read_dir(&aside).await?;
        while let Some(e) = rd.next_entry().await? {
            let name = e.file_name().to_string_lossy().into_owned();
            let mut target = folder.join(&name);
            if tokio::fs::metadata(&target).await.is_ok() {
                let stem = name.strip_suffix(".jsonl").unwrap_or(&name);
                target = folder.join(format!("{stem}-restored-{token}.jsonl"));
            }
            tokio::fs::rename(e.path(), target).await?;
        }
        remove_aside(&aside).await;
        Ok(true)
    }

    /// Writes one entry. `Err` carries the error kind of a failed write (the caller turns capture off).
    async fn write(&self, now: i64, secrets: &[String], e: Entry) -> Result<(), io::ErrorKind> {
        let Some(i) = &self.inner else { return Ok(()) };
        let at = now_ms();
        let mut line = serde_json::to_vec(&line(at, secrets, e)).map_err(|_| io::ErrorKind::InvalidData)?;
        line.push(b'\n');
        let mut w = i.writer.lock().await;
        if !self.active(now) {
            return Ok(());
        }
        let folder = i.folder();
        let used = match w.used {
            Some(u) => u,
            None => folder_size(&folder).await,
        };
        if used + line.len() as u64 > i.limit.load(Ordering::SeqCst) {
            w.used = Some(used);
            i.full.store(true, Ordering::SeqCst);
            return Ok(());
        }
        let day = day(at);
        if w.file.as_ref().is_none_or(|(d, _)| *d != day) {
            w.file = None;
            w.file = Some((day.clone(), open_day(&folder, &day).await.map_err(|e| e.kind())?));
        }
        let Some((_, f)) = w.file.as_mut() else { return Ok(()) };
        let written = async {
            f.write_all(&line).await?;
            f.flush().await
        }
        .await;
        if let Err(err) = written {
            w.file = None;
            w.used = None;
            return Err(err.kind());
        }
        w.used = Some(used + line.len() as u64);
        Ok(())
    }
}

impl Inner {
    fn folder(&self) -> PathBuf {
        self.data_dir.join(FOLDER)
    }
}

/// Records `e` while capture is on; does nothing otherwise. The hook for every AI route: call it
/// once with the tablet's request ([`Dir::FromTablet`]) and once with libreboox's answer
/// ([`Dir::ToTablet`]). Never fails: a write error turns capture off and is logged once.
pub async fn record(st: &AppState, e: Entry) {
    let now = (st.store.clock)();
    let capture = &st.ai.capture;
    if !capture.active(now) {
        return;
    }
    let secrets = match (st.store.secret(AI_KEY).await, st.store.secret(AI_FILES_KEY).await) {
        (Ok(a), Ok(b)) => [a, b].into_iter().flatten().filter(|s| !s.is_empty()).collect::<Vec<_>>(),
        // Without the keys they cannot be removed from the line, so nothing is written.
        _ => return,
    };
    if let Err(kind) = capture.write(now, &secrets, e).await {
        tracing::warn!(%kind, "AI capture turned off: a capture file could not be written");
        if let Some(i) = &capture.inner {
            i.failed.store(true, Ordering::SeqCst);
        }
        if let Err(err) = st.settings.update(&st.store, |i| i.ai.capture_until = None).await {
            tracing::warn!("Could not save that AI capture is off: {err}");
        }
    }
}

fn line(at: i64, secrets: &[String], e: Entry) -> Value {
    let mut headers = Map::new();
    let mut content_type = String::new();
    for (name, value) in e.headers {
        let name = name.to_ascii_lowercase();
        if !KEPT_HEADERS.contains(&name.as_str()) {
            continue;
        }
        if name == "content-type" {
            content_type.clone_from(&value);
        }
        let value = scrub_str(&value, secrets);
        match headers.get_mut(&name) {
            Some(Value::String(v)) => {
                v.push_str(", ");
                v.push_str(&value);
            }
            _ => {
                headers.insert(name, Value::String(value));
            }
        }
    }
    json!({
        "at": at,
        "route": e.route,
        "dir": match e.dir { Dir::FromTablet => "from_tablet", Dir::ToTablet => "to_tablet" },
        "status": e.status,
        "headers": headers,
        "body": body(e.body, &content_type, secrets),
    })
}

fn body(b: Body, content_type: &str, secrets: &[String]) -> Value {
    let omitted = |bytes: usize| json!({"omitted": {"bytes": bytes, "content_type": content_type}});
    match b {
        Body::Omitted { bytes, content_type } => json!({"omitted": {"bytes": bytes, "content_type": content_type}}),
        Body::Json(b) if b.len() > MAX_BODY || !textual(content_type) => omitted(b.len()),
        Body::Text(t) if t.len() > MAX_BODY || !textual(content_type) => omitted(t.len()),
        Body::Json(b) => match serde_json::from_slice::<Value>(&b) {
            Ok(mut v) => {
                scrub(&mut v, secrets);
                v
            }
            Err(_) => match std::str::from_utf8(&b) {
                Ok(s) => Value::String(scrub_str(s, secrets)),
                Err(_) => omitted(b.len()),
            },
        },
        Body::Text(t) => Value::String(scrub_str(&t, secrets)),
    }
}

/// Removes credential and id fields and every occurrence of a stored key.
fn scrub(v: &mut Value, secrets: &[String]) {
    match v {
        Value::String(s) => *s = scrub_str(s, secrets),
        Value::Array(a) => a.iter_mut().for_each(|v| scrub(v, secrets)),
        Value::Object(o) => {
            let mut renamed = vec![];
            for (k, v) in o.iter_mut() {
                let norm: String =
                    k.chars().filter(|c| *c != '_' && *c != '-').collect::<String>().to_ascii_lowercase();
                if REMOVED_FIELDS.contains(&norm.as_str()) {
                    *v = Value::String(REMOVED.into());
                } else {
                    scrub(v, secrets);
                }
                let clean = scrub_str(k, secrets);
                if clean != *k {
                    renamed.push((k.clone(), clean));
                }
            }
            for (old, new) in renamed {
                if let Some(v) = o.remove(&old) {
                    o.insert(new, v);
                }
            }
        }
        _ => {}
    }
}

fn scrub_str(s: &str, secrets: &[String]) -> String {
    let mut out = s.to_owned();
    for k in secrets {
        if out.contains(k.as_str()) {
            out = out.replace(k.as_str(), REMOVED);
        }
    }
    out
}

async fn open_day(folder: &Path, day: &str) -> io::Result<tokio::fs::File> {
    use std::os::unix::fs::PermissionsExt;
    match tokio::fs::DirBuilder::new().mode(0o700).create(folder).await {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            tokio::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o700)).await?;
        }
        Err(e) => return Err(e),
    }
    let path = folder.join(format!("{day}.jsonl"));
    let f = tokio::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(&path).await?;
    // An older file keeps its mode on open.
    f.set_permissions(std::fs::Permissions::from_mode(0o600)).await?;
    Ok(f)
}

async fn folder_size(folder: &Path) -> u64 {
    let Ok(mut rd) = tokio::fs::read_dir(folder).await else { return 0 };
    let mut total = 0;
    while let Ok(Some(e)) = rd.next_entry().await {
        if let Ok(m) = e.metadata().await {
            total += m.len();
        }
    }
    total
}

async fn remove_aside(aside: &Path) {
    match tokio::fs::remove_dir_all(aside).await {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!(kind = %e.kind(), "Could not remove deleted AI capture files"),
    }
}

fn new_token() -> String {
    use rand::RngExt;
    let mut b = [0u8; 16];
    rand::rng().fill(&mut b);
    hex::encode(b)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// `YYYY-MM-DD` (UTC) of `at` (Unix milliseconds).
fn day(at: i64) -> String {
    let d = time::OffsetDateTime::from_unix_timestamp(at.div_euclid(1000)).map_or(time::Date::MIN, |t| t.date());
    format!("{:04}-{:02}-{:02}", d.year(), u8::from(d.month()), d.day())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_of_classifies() {
        assert!(matches!(Body::of("application/json", &Bytes::from_static(b"{\"a\":1}")), Body::Json(_)));
        assert!(matches!(Body::of("text/event-stream", &Bytes::from_static(b"data: x\n\n")), Body::Text(_)));
        assert!(matches!(Body::of("audio/wav", &Bytes::from_static(b"RIFF")), Body::Omitted { bytes: 4, .. }));
        assert!(matches!(Body::of("", &Bytes::from_static(b"\xff\xfe")), Body::Omitted { .. }));
        let big = Bytes::from(vec![b'a'; MAX_BODY + 1]);
        assert!(matches!(Body::of("text/plain", &big), Body::Omitted { .. }));
    }

    #[test]
    fn scrub_removes_fields_and_keys_at_any_depth() {
        let secrets = vec!["k-1".to_owned()];
        let mut v = json!({"Access_Token": "t", "list": [{"mac": "m", "x": "a k-1 b"}], "k-1": 1});
        scrub(&mut v, &secrets);
        assert_eq!(
            v,
            json!({"Access_Token": REMOVED, "list": [{"mac": REMOVED, "x": "a [removed] b"}], "[removed]": 1})
        );
    }

    #[test]
    fn day_is_utc() {
        assert_eq!(day(1_800_000_000_000), "2027-01-15");
    }
}
