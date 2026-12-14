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
//! - Replaced by `[removed]` wherever they appear: the stored AI keys; the values of the entry's
//!   other headers (and the token after `Bearer `, and each cookie value); any `Bearer <token>`; the
//!   values of fields named like a credential or a device or account id ([`credential_name`]), as
//!   JSON members, `"name":"value"` and `name=value` pairs in text, form fields, and NDJSON or SSE
//!   `data:` lines (each parsed as JSON where it can be).
//! - At [`LIMIT`] bytes in the folder, writing stops ("Full") until the files are deleted.
//! - A write error turns capture off and logs the error kind once.
//! - The files are deleted when capture ends: on Turn off (moved aside for the Undo window, see
//!   [`Capture::delete`]), and when its 24 hours are over or a write error stopped it ([`sweep`], at
//!   start, every [`SWEEP_EVERY`] and when the AI page opens).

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
use crate::settings::{AI_FILES_KEY, AI_KEY, Settings, ai_key_id};

/// Capture turns itself off this long after it was turned on (seconds).
pub const DURATION: i64 = 86_400;
/// At most this many bytes in the capture folder.
pub const LIMIT: u64 = 64 * 1024 * 1024;
/// Larger bodies are omitted.
pub const MAX_BODY: usize = 256 * 1024;
/// The only request and answer headers written.
pub const KEPT_HEADERS: [&str; 5] = ["content-type", "accept", "version", "language", "device-lang"];
/// Names whose values are never written, after [`norm`]; see [`credential_name`] for the
/// substring rules on top.
const REMOVED_NAMES: [&str; 24] = [
    "authorization",
    "cookie",
    "setcookie",
    "sessionid",
    "sid",
    "jwt",
    "bearer",
    "sign",
    "signature",
    "accesskeyid",
    "accesskeysecret",
    "ststoken",
    "securitytoken",
    "credential",
    "credentials",
    "privatekey",
    "authtoken",
    "devicetoken",
    "idtoken",
    "apikey",
    "accountid",
    "deviceuniqueid",
    "mac",
    "buildid",
];
/// Request headers whose values say nothing secret; every other header that is not kept is
/// treated as a secret of its entry.
const PLAIN_HEADERS: [&str; 9] = [
    "content-length",
    "host",
    "connection",
    "accept-encoding",
    "transfer-encoding",
    "te",
    "date",
    "cache-control",
    "pragma",
];
/// What a removed value reads as.
pub const REMOVED: &str = "[removed]";

/// How often [`start_sweeping`] looks whether capture ended.
pub const SWEEP_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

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
#[derive(Clone)]
pub struct Entry {
    pub route: &'static str,
    pub dir: Dir,
    pub status: Option<u16>,
    pub headers: Vec<(String, String)>,
    pub body: Body,
}

/// Prints header names, never their values, and the body's length.
impl std::fmt::Debug for Entry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Entry")
            .field("route", &self.route)
            .field("dir", &self.dir)
            .field("status", &self.status)
            .field("headers", &self.headers.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>())
            .field("body", &self.body)
            .finish()
    }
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
    /// Deleted folders inside their Undo window, by token: when, and for a Turn off the end of
    /// the capture it stopped (Undo turns it back on until then).
    deleted: Mutex<HashMap<String, (Instant, Option<i64>)>>,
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
    /// `resume`: the end of the capture a Turn off stopped, which its Undo turns back on.
    pub async fn delete(&self, resume: Option<i64>) -> io::Result<Option<String>> {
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
        i.deleted.lock().unwrap_or_else(PoisonError::into_inner).insert(token.clone(), (Instant::now(), resume));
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
    /// `<day>-restored-<token>.jsonl`). [`Restored::TooLate`] when the Undo window has ended, or
    /// when the files would outlive their capture (a Delete files whose capture has ended since, a
    /// Turn off whose capture would have ended by `now`): those are deleted.
    pub async fn restore(&self, token: &str, now: i64) -> io::Result<Restored> {
        let Some(i) = &self.inner else { return Ok(Restored::TooLate) };
        let taken = i.deleted.lock().unwrap_or_else(PoisonError::into_inner).remove(token);
        let Some((at, resume)) = taken else { return Ok(Restored::TooLate) };
        let aside = i.data_dir.join(format!("{DELETED}{token}"));
        let ended = match resume {
            Some(until) => until <= now,
            None => self.until(now).is_none(),
        };
        if at.elapsed() >= crate::web::Accounts::UNDO || ended {
            remove_aside(&aside).await;
            return Ok(Restored::TooLate);
        }
        let mut w = i.writer.lock().await;
        w.file = None;
        w.used = None;
        let folder = i.folder();
        let moved = merge(&aside, &folder, token).await;
        // The folder now holds the restored files too: count it and say whether it is full.
        let used = folder_size(&folder).await;
        w.used = Some(used);
        i.full.store(used >= i.limit.load(Ordering::SeqCst), Ordering::SeqCst);
        moved?;
        Ok(match resume {
            Some(until) => Restored::On { until },
            None => Restored::Files,
        })
    }

    /// Deletes the folder when capture is not on at `now` (its 24 hours are over, a write error
    /// stopped it, or files are left from before this rule); true when there was one. Folders
    /// moved aside for an Undo are left to their window.
    pub async fn end_if_over(&self, now: i64) -> io::Result<bool> {
        let Some(i) = &self.inner else { return Ok(false) };
        if self.until(now).is_some() {
            return Ok(false);
        }
        let mut w = i.writer.lock().await;
        w.file = None;
        w.used = None;
        match tokio::fs::remove_dir_all(i.folder()).await {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        }
        i.full.store(false, Ordering::SeqCst);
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

/// Moves the files of `aside` into `folder` (all of `aside` when `folder` is missing).
async fn merge(aside: &Path, folder: &Path, token: &str) -> io::Result<()> {
    if tokio::fs::metadata(folder).await.is_err() {
        return tokio::fs::rename(aside, folder).await;
    }
    let mut rd = tokio::fs::read_dir(aside).await?;
    while let Some(e) = rd.next_entry().await? {
        let name = e.file_name().to_string_lossy().into_owned();
        let mut target = folder.join(&name);
        if tokio::fs::metadata(&target).await.is_ok() {
            let stem = name.strip_suffix(".jsonl").unwrap_or(&name);
            target = folder.join(format!("{stem}-restored-{token}.jsonl"));
        }
        tokio::fs::rename(e.path(), target).await?;
    }
    remove_aside(aside).await;
    Ok(())
}

impl Inner {
    fn folder(&self) -> PathBuf {
        self.data_dir.join(FOLDER)
    }
}

/// What [`Capture::restore`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Restored {
    /// Nothing: the Undo window ended, or the files would outlive their capture.
    TooLate,
    /// The files of a Delete files are back.
    Files,
    /// The files of a Turn off are back; the caller turns capture on until `until`.
    On { until: i64 },
}

/// Deletes the capture files once capture has ended ([`Capture::end_if_over`]); errors are logged
/// by kind.
pub async fn sweep(st: &AppState) {
    match st.ai.capture.end_if_over((st.store.clock)()).await {
        Ok(true) => tracing::info!("AI capture ended: its files were deleted"),
        Ok(false) => {}
        Err(e) => tracing::warn!(kind = %e.kind(), "Could not delete the AI capture files"),
    }
}

/// [`sweep`] now, then every [`SWEEP_EVERY`] in the background. Run by `app::build`.
pub async fn start_sweeping(st: &AppState) {
    sweep(st).await;
    let st = st.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + SWEEP_EVERY, SWEEP_EVERY);
        loop {
            tick.tick().await;
            sweep(&st).await;
        }
    });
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
    // Every endpoint's key, the 2026.12.6 key row and the files key.
    let mut ids: Vec<String> = st.settings.current().ai.endpoints.iter().map(|e| ai_key_id(&e.id)).collect();
    ids.extend([AI_KEY.to_owned(), AI_FILES_KEY.to_owned()]);
    let mut secrets = Vec::new();
    for id in &ids {
        match st.store.secret(id).await {
            Ok(s) => secrets.extend(s.filter(|s| !s.is_empty())),
            // Without the keys they cannot be removed from the line, so nothing is written.
            Err(_) => return,
        }
    }
    if let Err(kind) = capture.write(now, &secrets, e).await {
        // Only the first failure since capture was turned on is logged.
        if capture.inner.as_ref().is_some_and(|i| !i.failed.swap(true, Ordering::SeqCst)) {
            tracing::warn!(%kind, "AI capture turned off: a capture file could not be written");
        }
        if let Err(err) = st.settings.update(&st.store, |i| i.ai.capture_until = None).await {
            tracing::warn!("Could not save that AI capture is off: {err}");
        }
    }
}

fn line(at: i64, secrets: &[String], e: Entry) -> Value {
    let scrub = Scrub::new(secrets, &e.headers);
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
        let value = scrub.loose(&value);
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
        "body": scrub.body(e.body, &content_type),
    })
}

/// Usage counts that stay visible, normalised like [`credential_name`] compares them.
const USAGE_COUNTS: &[&str] = &[
    "maxtokens",
    "maxcompletiontokens",
    "prompttokens",
    "completiontokens",
    "totaltokens",
    "reasoningtokens",
    "cachedtokens",
];

/// A name that holds a credential or an identifier: compared lower case with every character but
/// ASCII letters and digits dropped, against [`REMOVED_NAMES`], or holding `token`, `secret`,
/// `password` or `passwd`, starting with `refresh` or ending in `key`; never one of the usage
/// counts in [`USAGE_COUNTS`]. Cost is linear in the name.
pub fn credential_name(name: &str) -> bool {
    let n: String = name.chars().filter(char::is_ascii_alphanumeric).map(|c| c.to_ascii_lowercase()).collect();
    !n.is_empty()
        && !USAGE_COUNTS.contains(&n.as_str())
        && (REMOVED_NAMES.contains(&n.as_str())
            || ["token", "secret", "password", "passwd"].iter().any(|s| n.contains(s))
            || n.starts_with("refresh")
            || n.ends_with("key"))
}

fn is_form(content_type: &str) -> bool {
    content_type.split(';').next().unwrap_or_default().trim().eq_ignore_ascii_case("application/x-www-form-urlencoded")
}

/// Removes what [the module docs](self) list from one entry.
struct Scrub {
    /// Longest first, so a secret holding another is replaced whole.
    secrets: Vec<String>,
}

impl Scrub {
    /// The stored keys plus the values of the entry's headers that are not written.
    fn new(stored: &[String], headers: &[(String, String)]) -> Self {
        let mut secrets: Vec<String> = stored.to_vec();
        for (name, value) in headers {
            let name = name.to_ascii_lowercase();
            if KEPT_HEADERS.contains(&name.as_str()) || PLAIN_HEADERS.contains(&name.as_str()) {
                continue;
            }
            let value = value.trim();
            secrets.push(value.to_owned());
            let lower = value.to_ascii_lowercase();
            if lower.starts_with("bearer ") || lower.starts_with("basic ") {
                secrets.extend(value.split_once(' ').map(|(_, t)| t.trim().to_owned()));
            }
            for part in value.split([';', ',']) {
                secrets.push(part.trim().to_owned());
                secrets.extend(part.split_once('=').map(|(_, v)| v.trim().to_owned()));
            }
        }
        // Very short values (a flag, a digit) would blank ordinary text and protect nothing.
        secrets.retain(|s| s.len() >= 4);
        secrets.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        secrets.dedup();
        Self { secrets }
    }

    fn body(&self, b: Body, content_type: &str) -> Value {
        let omitted = |bytes: usize| json!({"omitted": {"bytes": bytes, "content_type": self.loose(content_type)}});
        match b {
            Body::Omitted { bytes, content_type } => {
                json!({"omitted": {"bytes": bytes, "content_type": self.loose(&content_type)}})
            }
            Body::Json(b) if b.len() > MAX_BODY || !textual(content_type) => omitted(b.len()),
            Body::Text(t) if t.len() > MAX_BODY || !textual(content_type) => omitted(t.len()),
            Body::Json(b) => match (serde_json::from_slice::<Value>(&b), std::str::from_utf8(&b)) {
                (_, Ok(s)) if is_form(content_type) => Value::String(self.form(s)),
                (Ok(mut v), _) => {
                    self.json(&mut v);
                    v
                }
                (Err(_), Ok(s)) => Value::String(self.text(s)),
                (Err(_), Err(_)) => omitted(b.len()),
            },
            Body::Text(t) if is_form(content_type) => Value::String(self.form(&t)),
            Body::Text(t) => Value::String(self.text(&t)),
        }
    }

    fn json(&self, v: &mut Value) {
        match v {
            Value::String(s) => *s = self.loose(s),
            Value::Array(a) => a.iter_mut().for_each(|v| self.json(v)),
            Value::Object(o) => {
                let mut renamed = vec![];
                for (k, v) in o.iter_mut() {
                    if credential_name(k) {
                        *v = Value::String(REMOVED.into());
                    } else {
                        self.json(v);
                    }
                    let clean = self.plain(k);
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

    /// Text line by line: a line (or an SSE `data:` line's rest) that is JSON is scrubbed as JSON,
    /// any other as [`Scrub::loose`].
    fn text(&self, s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        for line in s.split_inclusive('\n') {
            let content = line.trim_end_matches(['\n', '\r']);
            let end = &line[content.len()..];
            let (prefix, rest) = match content.strip_prefix("data:") {
                Some(rest) => {
                    let data = rest.trim_start();
                    (&content[..content.len() - data.len()], data)
                }
                None => ("", content),
            };
            out.push_str(prefix);
            match serde_json::from_str::<Value>(rest) {
                Ok(mut v) if rest.starts_with(['{', '[']) => {
                    self.json(&mut v);
                    out.push_str(&v.to_string());
                }
                _ => out.push_str(&self.loose(rest)),
            }
            out.push_str(end);
        }
        out
    }

    /// A form body, re-encoded with credential fields removed.
    fn form(&self, s: &str) -> String {
        let mut ser = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in url::form_urlencoded::parse(s.as_bytes()) {
            let v = if credential_name(&k) { REMOVED.to_owned() } else { self.loose(&v) };
            ser.append_pair(&self.plain(&k), &v);
        }
        ser.finish()
    }

    /// Free text: credential `"name":"value"` and `name=value` pairs, then [`Scrub::plain`].
    fn loose(&self, s: &str) -> String {
        self.plain(&eq_pairs(&quoted_pairs(s)))
    }

    /// Secrets and `Bearer <token>`.
    fn plain(&self, s: &str) -> String {
        let mut out = s.to_owned();
        for k in &self.secrets {
            if out.contains(k.as_str()) {
                out = out.replace(k.as_str(), REMOVED);
            }
        }
        bearer(&out)
    }
}

/// The end (exclusive) of a JSON string whose content starts at `from`: the closing quote's index.
fn string_end(b: &[u8], from: usize) -> Option<usize> {
    let mut i = from;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b'"' => return Some(i),
            _ => i += 1,
        }
    }
    None
}

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && b[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

/// `"name": "value"` with a credential name: the value becomes `[removed]` (text that is not
/// whole JSON, such as a cut-off line).
fn quoted_pairs(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let (mut i, mut copied) = (0, 0);
    while i < b.len() {
        if b[i] != b'"' {
            i += 1;
            continue;
        }
        let Some(name_end) = string_end(b, i + 1) else { break };
        let name = &s[i + 1..name_end];
        let colon = skip_ws(b, name_end + 1);
        if colon < b.len() && b[colon] == b':' {
            let open = skip_ws(b, colon + 1);
            if open < b.len() && b[open] == b'"' {
                let Some(close) = string_end(b, open + 1) else { break };
                if credential_name(name) {
                    out.push_str(&s[copied..=open]);
                    out.push_str(REMOVED);
                    copied = close;
                }
                i = close + 1;
                continue;
            }
        }
        i = name_end + 1;
    }
    // After an unclosed string the rest is copied; `name=value` and the plain rules still apply.
    out.push_str(&s[copied..]);
    out
}

/// `name=value` with a credential name: the value (up to `&`, `;`, `,`, a quote, `<`, `>` or
/// white space) becomes `[removed]`.
fn eq_pairs(s: &str) -> String {
    let b = s.as_bytes();
    let name_char = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.');
    let stop = |c: u8| matches!(c, b'&' | b';' | b',' | b'"' | b'\'' | b'<' | b'>') || c.is_ascii_whitespace();
    let mut out = String::with_capacity(s.len());
    let mut copied = 0;
    // Where the current name began: the byte after the last character that is not a name
    // character. Tracked going forward, so no byte is looked at twice.
    let mut name_start = 0;
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c == b'=' && name_start < i && credential_name(&s[name_start..i]) {
            let mut end = i + 1;
            while end < b.len() && !stop(b[end]) {
                end += 1;
            }
            if end > i + 1 {
                out.push_str(&s[copied..=i]);
                out.push_str(REMOVED);
                copied = end;
            }
            // The value (or nothing) is skipped; the next name starts after it.
            i = end;
            name_start = end;
            continue;
        }
        if !name_char(c) {
            name_start = i + 1;
        }
        i += 1;
    }
    out.push_str(&s[copied..]);
    out
}

/// `Bearer <token>` (any case, any white space): the token becomes `[removed]`.
fn bearer(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let (mut i, mut copied) = (0, 0);
    while i + 6 < b.len() {
        if b[i..i + 6].eq_ignore_ascii_case(b"bearer") && (i == 0 || !b[i - 1].is_ascii_alphanumeric()) {
            let start = i + 6;
            let tok = skip_ws(b, start);
            if tok > start && tok < b.len() {
                let mut end = tok;
                while end < b.len() && !b[end].is_ascii_whitespace() && !matches!(b[end], b'"' | b'\'') {
                    end += 1;
                }
                if &s[tok..end] != REMOVED {
                    out.push_str(&s[copied..tok]);
                    out.push_str(REMOVED);
                    copied = end;
                }
                i = end;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&s[copied..]);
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
        let scrub = Scrub::new(&["key-1".to_owned()], &[]);
        let mut v = json!({"Access_Token": "t", "list": [{"mac": "m", "x": "a key-1 b"}], "key-1": 1});
        scrub.json(&mut v);
        assert_eq!(
            v,
            json!({"Access_Token": REMOVED, "list": [{"mac": REMOVED, "x": "a [removed] b"}], "[removed]": 1})
        );
    }

    #[test]
    fn pair_rules_are_linear() {
        let n = MAX_BODY;
        for body in ["=".repeat(n), "a=".repeat(n / 2), "token=".repeat(n / 6), "\"".repeat(n), "\"a\":".repeat(n / 4)]
        {
            let t = std::time::Instant::now();
            let scrub = Scrub::new(&[], &[]);
            let _ = scrub.text(&body);
            assert!(t.elapsed() < std::time::Duration::from_secs(1), "{:?} for {:?}", t.elapsed(), &body[..8]);
        }
        assert_eq!(eq_pairs("token=a=b&x=1"), "token=[removed]&x=1");
    }

    #[test]
    fn usage_counts_are_not_credentials() {
        for n in ["max_tokens", "prompt_tokens", "total_tokens", "completion_tokens", "maxTokens"] {
            assert!(!credential_name(n), "{n}");
        }
        assert!(credential_name("access_token"));
        for n in ["access_tokens", "refresh_tokens", "api_tokens", "tokens", "secret_tokens"] {
            assert!(credential_name(n), "{n}");
        }
    }

    #[test]
    fn credential_names() {
        for n in
            ["X-Auth-Token", "session.id", "SID", "my_secret_2", "newPassword", "refresh", "ossKey", "key", "sts-token"]
        {
            assert!(credential_name(n), "{n}");
        }
        for n in ["keyword", "model", "inside", "text", "q", "", "--"] {
            assert!(!credential_name(n), "{n}");
        }
    }

    #[test]
    fn pairs_and_bearer() {
        assert_eq!(eq_pairs("a=1&token=xyz&b=2"), "a=1&token=[removed]&b=2");
        assert_eq!(eq_pairs("==token= x"), "==token= x");
        assert_eq!(
            quoted_pairs(r#"{"sign": "abc", "t":"ok", "pw\"x":"q"#),
            r#"{"sign": "[removed]", "t":"ok", "pw\"x":"q"#
        );
        assert_eq!(quoted_pairs(r#"{"apiKey":"unterminated"#), r#"{"apiKey":"unterminated"#);
        assert_eq!(bearer("x BEARER\tabc d bearer"), "x BEARER\t[removed] d bearer");
        assert_eq!(bearer("Bearer [removed]"), "Bearer [removed]");
        assert_eq!(bearer("unbearer abc"), "unbearer abc");
    }

    #[test]
    fn entry_debug_names_headers_only() {
        let e = Entry {
            route: "r",
            dir: Dir::FromTablet,
            status: None,
            headers: vec![("Authorization".into(), "Bearer v-dbg".into())],
            body: Body::Text("v-body".into()),
        };
        let d = format!("{e:?}");
        assert!(d.contains("Authorization") && !d.contains("v-dbg") && !d.contains("v-body"), "{d}");
    }

    #[test]
    fn day_is_utc() {
        assert_eq!(day(1_800_000_000_000), "2027-01-15");
    }
}
