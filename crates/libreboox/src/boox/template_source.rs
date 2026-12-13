//! Resolves the owner's template source into the Template Hub's index: name, size, MD5, version and
//! the local file whose bytes that MD5 was computed over.
//!
//! - Local folder: regular `.pdf`/`.png` files. When a file is new or its size or mtime changed (on a
//!   hub open), it is copied once into `templates-cache/local/` while the copied bytes are hashed
//!   (`tmp-<random>`, renamed to `<sha256 hex of the path>-<md5 hex>`). The hub advertises and the file
//!   route serves that snapshot, so an in-place rewrite or a torn read can never make the served bytes
//!   differ from the advertised MD5 and size. The file route uses the listing of the last hub open.
//! - Nextcloud folder: listed and downloaded into `<data_dir>/templates-cache/`. A cache file is named
//!   `<sha256 hex of "<account id>\n<remote path>">-<md5 hex>`, never by the remote name, so a
//!   replaced file gets a new cache file and old bytes are never served under a new MD5.
//!   `index.json` there maps names to cache files (written via a temp file and rename). Downloads go
//!   to `tmp-<random>` with the MD5 computed while streaming, then are renamed. The index is renewed
//!   when the hub opens and the last attempt is 60 s old or more; one refresh at a time
//!   (single-flight), and a failed refresh keeps the last good index, marked stale.
//! - `version` comes from the `template_version` table: it goes up whenever a name's MD5 changes.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::SystemTime;

use md5::{Digest, Md5};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::app::AppState;
use crate::error::Error;
use crate::settings::TemplateSource;
use crate::webdav::{RemoteFile, Webdav, WebdavError, secret_id};
use oc_kit::OcError;

/// A Nextcloud index younger than this is used as it is.
pub const REFRESH_SECS: i64 = 60;
/// A larger Nextcloud file is skipped (and logged).
pub const MAX_FILE: u64 = 64 * 1024 * 1024;
const CACHE_DIR: &str = "templates-cache";
const INDEX: &str = "index.json";
const TMP_PREFIX: &str = "tmp-";
/// Subdirectory of the cache holding local-folder snapshots; the Nextcloud prune leaves it alone.
const LOCAL_DIR: &str = "local";

/// One template the hub offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Template {
    pub name: String,
    pub size: u64,
    /// Lowercase hex MD5 of `file`'s bytes.
    pub md5: String,
    pub version: i64,
    pub file: PathBuf,
}

#[derive(Debug, Default)]
pub struct Listing {
    pub templates: Vec<Template>,
    /// Nextcloud could not be read; this is the last good list (or none).
    pub stale: bool,
}

/// `"pdf"` or `"png"` for a template file name (case-insensitive), else `None`.
pub fn format(name: &str) -> Option<&'static str> {
    let (_, ext) = name.rsplit_once('.')?;
    match ext.to_ascii_lowercase().as_str() {
        "pdf" => Some("pdf"),
        "png" => Some("png"),
        _ => None,
    }
}

/// The regular `.pdf`/`.png` files directly in `dir`, by name. Symlinks are not followed (the file
/// type comes from the directory entry itself), so nothing outside the directory is listed.
pub(crate) async fn list_local(dir: &Path) -> Vec<String> {
    let mut names = Vec::new();
    let Ok(mut rd) = tokio::fs::read_dir(dir).await else {
        return names;
    };
    while let Ok(Some(e)) = rd.next_entry().await {
        let is_file = e.file_type().await.is_ok_and(|t| t.is_file());
        if let (true, Ok(name)) = (is_file, e.file_name().into_string())
            && format(&name).is_some()
        {
            names.push(name);
        }
    }
    names.sort();
    names
}

/// A downloaded Nextcloud file, as stored in `index.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Cached {
    name: String,
    /// Remote path, relative to the account root.
    path: String,
    etag: Option<String>,
    /// The size Nextcloud listed (part of the cache key).
    listed: u64,
    /// Bytes in the cache file.
    size: u64,
    md5: String,
    /// File name inside the cache directory.
    file: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RemoteIndex {
    account: String,
    dir: String,
    files: Vec<Cached>,
    #[serde(skip)]
    stale: bool,
}

impl RemoteIndex {
    fn is_for(&self, account: &str, dir: &str) -> bool {
        self.account == account && self.dir == dir
    }
}

#[derive(Default)]
struct RefreshState {
    /// `index.json` has been read (once per process).
    loaded: bool,
    /// The source of the last refresh attempt and when (Unix seconds).
    last: Option<(String, String, i64)>,
}

/// A local file's snapshot and the source state it was taken from.
#[derive(Clone)]
struct Snapshot {
    len: u64,
    mtime: SystemTime,
    md5: String,
    /// Bytes in the snapshot.
    size: u64,
    file: PathBuf,
}

#[derive(Default)]
struct Inner {
    /// Local files: source path -> snapshot.
    snapshots: Mutex<HashMap<PathBuf, Snapshot>>,
    /// The local listing of the last hub open, by folder; the file route serves from it.
    local_last: RwLock<Option<(PathBuf, Vec<Template>)>>,
    /// Serialises local listings (snapshots and their prune).
    local_lock: tokio::sync::Mutex<()>,
    /// name -> (md5, version), so known templates cost no database write.
    versions: Mutex<HashMap<String, (String, i64)>>,
    /// The Nextcloud index in use.
    remote: RwLock<Option<Arc<RemoteIndex>>>,
    /// Held for a load or a refresh, so there is only ever one.
    refresh: tokio::sync::Mutex<RefreshState>,
}

/// The template index cache. Cheap to clone; all clones share one cache.
#[derive(Clone, Default)]
pub struct TemplateCache(Arc<Inner>);

impl TemplateCache {
    /// The templates of the current source. With `refresh` (the hub is opening) a Nextcloud index
    /// whose last refresh attempt is 60 s old or more is renewed first.
    pub async fn listing(&self, st: &AppState, refresh: bool) -> Result<Listing, Error> {
        let source = st.settings.current().templates.clone();
        match source {
            TemplateSource::None => Ok(Listing::default()),
            TemplateSource::Local(dir) => {
                if !refresh && let Some(templates) = self.local_last(&dir) {
                    return Ok(Listing { templates, stale: false });
                }
                self.local(st, &dir).await
            }
            TemplateSource::Nextcloud { account, dir } => {
                let Some(idx) = self.remote(st, account, dir, refresh).await else {
                    return Ok(Listing { templates: Vec::new(), stale: refresh });
                };
                let cache = cache_dir(st);
                let mut templates = Vec::with_capacity(idx.files.len());
                for c in &idx.files {
                    templates.push(Template {
                        name: c.name.clone(),
                        size: c.size,
                        md5: c.md5.clone(),
                        version: self.version(st, &c.name, &c.md5).await?,
                        file: cache.join(&c.file),
                    });
                }
                Ok(Listing { templates, stale: idx.stale })
            }
        }
    }

    /// The version of `name` with `md5`; the database is written only when the pair is new to this process.
    async fn version(&self, st: &AppState, name: &str, md5: &str) -> Result<i64, Error> {
        if let Some((m, v)) = self.0.versions.lock().unwrap_or_else(PoisonError::into_inner).get(name)
            && m == md5
        {
            return Ok(*v);
        }
        let v = st.store.template_version(name, md5).await?;
        self.0.versions.lock().unwrap_or_else(PoisonError::into_inner).insert(name.to_owned(), (md5.to_owned(), v));
        Ok(v)
    }

    fn local_last(&self, dir: &Path) -> Option<Vec<Template>> {
        let last = self.0.local_last.read().unwrap_or_else(PoisonError::into_inner);
        last.as_ref().filter(|(d, _)| d == dir).map(|(_, t)| t.clone())
    }

    async fn local(&self, st: &AppState, dir: &Path) -> Result<Listing, Error> {
        let _one = self.0.local_lock.lock().await;
        let snaps = cache_dir(st).join(LOCAL_DIR);
        tokio::fs::create_dir_all(&snaps).await.map_err(OcError::internal)?;
        let names = list_local(dir).await;
        let mut templates = Vec::with_capacity(names.len());
        for name in names {
            let Some(snap) = self.snapshot_local(&dir.join(&name), &snaps).await else { continue };
            let version = self.version(st, &name, &snap.md5).await?;
            templates.push(Template { name, size: snap.size, md5: snap.md5, version, file: snap.file });
        }
        // Forget files that are no longer listed, and their snapshots.
        let listed: HashSet<PathBuf> = templates.iter().map(|t| dir.join(&t.name)).collect();
        self.0.snapshots.lock().unwrap_or_else(PoisonError::into_inner).retain(|p, _| listed.contains(p));
        let keep: HashSet<String> =
            templates.iter().filter_map(|t| t.file.file_name()?.to_str().map(str::to_owned)).collect();
        prune_dir(&snaps, |n| keep.contains(n)).await;
        *self.0.local_last.write().unwrap_or_else(PoisonError::into_inner) =
            Some((dir.to_path_buf(), templates.clone()));
        Ok(Listing { templates, stale: false })
    }

    /// The snapshot of a local file, taken again when its size or mtime changed.
    async fn snapshot_local(&self, path: &Path, snaps: &Path) -> Option<Snapshot> {
        let meta = tokio::fs::symlink_metadata(path).await.ok()?;
        if !meta.is_file() {
            return None;
        }
        let (len, mtime) = (meta.len(), meta.modified().ok()?);
        let known = self.0.snapshots.lock().unwrap_or_else(PoisonError::into_inner).get(path).cloned();
        if let Some(s) = known
            && (s.len, s.mtime) == (len, mtime)
            && tokio::fs::metadata(&s.file).await.is_ok_and(|m| m.is_file())
        {
            return Some(s);
        }
        let key = hex::encode(Sha256::digest(path.as_os_str().as_encoded_bytes()));
        let (size, md5, file) = copy_hashed(path, snaps, &key).await.ok()?;
        let snap = Snapshot { len, mtime, md5, size, file };
        // Changed while copied: the snapshot is still self-consistent, but is taken again next time.
        let after = tokio::fs::symlink_metadata(path).await.ok();
        if after.is_some_and(|m| m.len() == len && m.modified().ok() == Some(mtime)) {
            self.0.snapshots.lock().unwrap_or_else(PoisonError::into_inner).insert(path.to_path_buf(), snap.clone());
        }
        Some(snap)
    }

    fn snapshot(&self) -> Option<Arc<RemoteIndex>> {
        self.0.remote.read().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn set(&self, idx: Option<Arc<RemoteIndex>>) {
        *self.0.remote.write().unwrap_or_else(PoisonError::into_inner) = idx;
    }

    /// The Nextcloud index for this source, refreshed first if asked and due. Runs in its own task, so
    /// a hub request that goes away cannot cut a refresh short.
    async fn remote(&self, st: &AppState, account: String, dir: String, refresh: bool) -> Option<Arc<RemoteIndex>> {
        let current = self.snapshot().filter(|i| i.is_for(&account, &dir));
        if !refresh && current.is_some() {
            return current;
        }
        // A refresh is already running: render from the last index instead of waiting for it.
        if current.is_some() && self.0.refresh.try_lock().is_err() {
            return current;
        }
        let (this, st) = (self.clone(), st.clone());
        let task = tokio::spawn(async move {
            let mut g = this.0.refresh.lock().await;
            let cache = cache_dir(&st);
            if !g.loaded {
                g.loaded = true;
                this.set(load(&cache).await.map(Arc::new));
            }
            let now = (st.store.clock)();
            let due = match &g.last {
                Some((a, d, at)) if *a == account && *d == dir => now.saturating_sub(*at) >= REFRESH_SECS,
                _ => true,
            };
            if refresh && due {
                g.last = Some((account.clone(), dir.clone(), now));
                this.refresh(&st, &cache, account.clone(), dir.clone(), now).await;
            }
            this.snapshot().filter(|i| i.is_for(&account, &dir))
        });
        task.await.ok().flatten()
    }

    async fn refresh(&self, st: &AppState, cache: &Path, account: String, dir: String, now: i64) {
        let prev = self.snapshot().filter(|i| i.is_for(&account, &dir));
        match fetch(st, cache, &account, &dir, prev.as_deref()).await {
            Ok((files, failed)) => {
                st.accounts.record(&account, now, failed.clone().map_or(Ok(()), Err));
                let idx = RemoteIndex { account, dir, files, stale: failed.is_some() };
                let saved = save(cache, &idx).await;
                let keep: HashSet<String> = idx.files.iter().map(|c| c.file.clone()).collect();
                self.set(Some(Arc::new(idx)));
                match saved {
                    // Only once the index on disk no longer names them may old files go.
                    Ok(()) => prune_dir(cache, |n| n == INDEX || n == LOCAL_DIR || keep.contains(n)).await,
                    Err(e) => tracing::warn!("Could not write the template cache index: {e}"),
                }
            }
            Err(why) => {
                tracing::warn!("Templates from the WebDAV server could not be refreshed: {why}");
                st.accounts.record(&account, now, Err(why));
                let mut idx =
                    prev.as_deref().cloned().unwrap_or(RemoteIndex { account, dir, files: Vec::new(), stale: true });
                idx.stale = true;
                self.set(Some(Arc::new(idx)));
            }
        }
    }
}

fn cache_dir(st: &AppState) -> PathBuf {
    st.cfg.data_dir.join(CACHE_DIR)
}

/// Copies `src` into `dir` while hashing the copied bytes: `tmp-<random>`, then renamed to
/// `<key>-<md5>`. Returns (bytes, md5, snapshot path).
async fn copy_hashed(src: &Path, dir: &Path, key: &str) -> std::io::Result<(u64, String, PathBuf)> {
    let tmp = dir.join(format!("{TMP_PREFIX}{}", crate::store::token()));
    let res = async {
        let mut from = tokio::fs::File::open(src).await?;
        let mut out = tokio::fs::File::create(&tmp).await?;
        let mut h = Md5::new();
        let mut buf = vec![0u8; 64 * 1024];
        let mut n = 0u64;
        loop {
            let r = from.read(&mut buf).await?;
            if r == 0 {
                break;
            }
            n += r as u64;
            h.update(&buf[..r]);
            out.write_all(&buf[..r]).await?;
        }
        out.sync_all().await?;
        drop(out);
        let md5 = hex::encode(h.finalize());
        let file = dir.join(format!("{key}-{md5}"));
        tokio::fs::rename(&tmp, &file).await?;
        Ok((n, md5, file))
    }
    .await;
    if res.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    res
}

async fn load(cache: &Path) -> Option<RemoteIndex> {
    let bytes = tokio::fs::read(cache.join(INDEX)).await.ok()?;
    match serde_json::from_slice(&bytes) {
        Ok(i) => Some(i),
        Err(_) => {
            tracing::warn!("The template cache index is unreadable; it is rebuilt at the next refresh");
            None
        }
    }
}

async fn save(cache: &Path, idx: &RemoteIndex) -> std::io::Result<()> {
    let json = serde_json::to_vec(idx).map_err(std::io::Error::other)?;
    let tmp = cache.join(format!("{TMP_PREFIX}{}", crate::store::token()));
    tokio::fs::write(&tmp, json).await?;
    let res = tokio::fs::rename(&tmp, cache.join(INDEX)).await;
    if res.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    res
}

/// Deletes the files in `dir` that `keep` does not accept (old versions, leftovers of interrupted
/// copies). Callers hold the lock of whatever writes there, so nothing is in progress.
async fn prune_dir(dir: &Path, keep: impl Fn(&str) -> bool) {
    let Ok(mut rd) = tokio::fs::read_dir(dir).await else { return };
    while let Ok(Some(e)) = rd.next_entry().await {
        let name = e.file_name();
        if !keep(&name.to_string_lossy()) && e.file_type().await.is_ok_and(|t| t.is_file()) {
            let _ = tokio::fs::remove_file(e.path()).await;
        }
    }
}

/// Lists the folder and brings the cache up to date. `Ok((files, Some(why)))` when some download
/// failed (that file keeps its previous copy if it had one); `Err(why)` when nothing could be listed.
/// `why` is a [`WebdavError`] sentence or a fixed one: never a secret.
async fn fetch(
    st: &AppState,
    cache: &Path,
    account: &str,
    dir: &str,
    prev: Option<&RemoteIndex>,
) -> Result<(Vec<Cached>, Option<String>), String> {
    let settings = st.settings.current();
    let acc = settings
        .nextcloud
        .iter()
        .find(|a| a.id == account)
        .ok_or_else(|| "The WebDAV account no longer exists.".to_owned())?;
    let pw = match st.store.secret(&secret_id(account)).await {
        Ok(Some(pw)) => pw,
        Ok(None) => return Err(crate::web::NO_PASSWORD.to_owned()),
        Err(_) => return Err("The password could not be read.".to_owned()),
    };
    let dav = Webdav::new(acc, &pw).map_err(|e| e.to_string())?;
    let mut listed = dav.list(dir).await.map_err(|e| e.to_string())?;
    listed.retain(|f| format(&f.name).is_some());
    listed.sort_by(|a, b| a.name.cmp(&b.name));
    tokio::fs::create_dir_all(cache).await.map_err(|_| "The template cache folder cannot be written.".to_owned())?;
    let mut files = Vec::with_capacity(listed.len());
    let mut failed = None;
    for f in listed {
        if f.size > MAX_FILE {
            tracing::warn!("Template {:?} is larger than 64 MiB and is skipped", f.name);
            continue;
        }
        let old = prev.and_then(|p| p.files.iter().find(|c| c.name == f.name));
        let present = |c: &Cached| cache.join(&c.file).is_file();
        if let Some(c) = old
            && c.listed == f.size
            && c.etag.is_some()
            && c.etag == f.etag
            && present(c)
        {
            files.push(c.clone());
            continue;
        }
        match download(&dav, &f, account, cache).await {
            Ok(c) => files.push(c),
            Err(why) => {
                tracing::warn!("Template {:?} could not be downloaded: {why}", f.name);
                failed.get_or_insert(why);
                if let Some(c) = old.filter(|c| present(c)) {
                    files.push(c.clone());
                }
            }
        }
    }
    Ok((files, failed))
}

async fn download(dav: &Webdav, f: &RemoteFile, account: &str, cache: &Path) -> Result<Cached, String> {
    let mut resp = dav.get(&f.path).await.map_err(|e| e.to_string())?;
    let tmp = cache.join(format!("{TMP_PREFIX}{}", crate::store::token()));
    let res = async {
        let io = |_| "The template cache folder cannot be written.".to_owned();
        let mut out = tokio::fs::File::create(&tmp).await.map_err(io)?;
        let mut h = Md5::new();
        let mut n = 0u64;
        while let Some(chunk) = resp.chunk().await.map_err(|e| WebdavError::from(e).to_string())? {
            n += chunk.len() as u64;
            if n > MAX_FILE {
                return Err("The file is larger than 64 MiB.".to_owned());
            }
            h.update(&chunk);
            out.write_all(&chunk).await.map_err(io)?;
        }
        out.sync_all().await.map_err(io)?;
        drop(out);
        let md5 = hex::encode(h.finalize());
        let key = hex::encode(Sha256::digest(format!("{account}\n{}", f.path).as_bytes()));
        let file = format!("{key}-{md5}");
        tokio::fs::rename(&tmp, cache.join(&file)).await.map_err(io)?;
        Ok(Cached {
            name: f.name.clone(),
            path: f.path.clone(),
            etag: f.etag.clone(),
            listed: f.size,
            size: n,
            md5,
            file,
        })
    }
    .await;
    if res.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    res
}
