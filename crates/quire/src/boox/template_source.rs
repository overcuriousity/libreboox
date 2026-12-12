//! Resolves the owner's template source into the Template Hub's index: name, size, MD5, version and
//! the local file whose bytes that MD5 was computed over.
//!
//! - Local folder: regular `.pdf`/`.png` files read in place; MD5s are kept in memory by
//!   (path, size, mtime).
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

/// A Nextcloud index younger than this is used as it is.
pub const REFRESH_SECS: i64 = 60;
/// A larger Nextcloud file is skipped (and logged).
pub const MAX_FILE: u64 = 64 * 1024 * 1024;
const CACHE_DIR: &str = "templates-cache";
const INDEX: &str = "index.json";
const TMP_PREFIX: &str = "tmp-";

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

#[derive(Default)]
struct Inner {
    /// Local files: path -> (size, mtime, md5).
    md5s: Mutex<HashMap<PathBuf, (u64, SystemTime, String)>>,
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
            TemplateSource::Local(dir) => self.local(st, &dir).await,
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
                        version: st.store.template_version(&c.name, &c.md5).await?,
                        file: cache.join(&c.file),
                    });
                }
                Ok(Listing { templates, stale: idx.stale })
            }
        }
    }

    async fn local(&self, st: &AppState, dir: &Path) -> Result<Listing, Error> {
        let names = list_local(dir).await;
        let mut templates = Vec::with_capacity(names.len());
        for name in names {
            let file = dir.join(&name);
            let Some((size, md5)) = self.local_md5(&file).await else { continue };
            let version = st.store.template_version(&name, &md5).await?;
            templates.push(Template { name, size, md5, version, file });
        }
        // Forget files that are no longer listed.
        let keep: HashSet<&PathBuf> = templates.iter().map(|t| &t.file).collect();
        self.0.md5s.lock().unwrap_or_else(PoisonError::into_inner).retain(|p, _| keep.contains(p));
        Ok(Listing { templates, stale: false })
    }

    /// (bytes, MD5) of a local file, recomputed when its size or mtime changed.
    async fn local_md5(&self, path: &Path) -> Option<(u64, String)> {
        let meta = tokio::fs::symlink_metadata(path).await.ok()?;
        if !meta.is_file() {
            return None;
        }
        let (len, mtime) = (meta.len(), meta.modified().ok()?);
        if let Some((l, m, h)) = self.0.md5s.lock().unwrap_or_else(PoisonError::into_inner).get(path)
            && (*l, *m) == (len, mtime)
        {
            return Some((len, h.clone()));
        }
        let (n, md5) = md5_file(path).await.ok()?;
        if n != len {
            return None; // changed while read; the next open tries again
        }
        self.0
            .md5s
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(path.to_path_buf(), (len, mtime, md5.clone()));
        Some((len, md5))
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
                if let Err(e) = save(cache, &idx).await {
                    tracing::warn!("Could not write the template cache index: {e}");
                }
                prune(cache, &idx).await;
                self.set(Some(Arc::new(idx)));
            }
            Err(why) => {
                tracing::warn!("Templates from Nextcloud could not be refreshed: {why}");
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

async fn md5_file(path: &Path) -> std::io::Result<(u64, String)> {
    let mut f = tokio::fs::File::open(path).await?;
    let mut h = Md5::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut n = 0u64;
    loop {
        let r = f.read(&mut buf).await?;
        if r == 0 {
            break;
        }
        n += r as u64;
        h.update(&buf[..r]);
    }
    Ok((n, hex::encode(h.finalize())))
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

/// Deletes cache files the index does not name (old versions, leftovers of interrupted downloads).
/// Runs under the refresh lock, so no download is in progress.
async fn prune(cache: &Path, idx: &RemoteIndex) {
    let keep: HashSet<&str> = idx.files.iter().map(|c| c.file.as_str()).collect();
    let Ok(mut rd) = tokio::fs::read_dir(cache).await else { return };
    while let Ok(Some(e)) = rd.next_entry().await {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if name != INDEX && !keep.contains(name.as_ref()) {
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
        .ok_or_else(|| "The Nextcloud account no longer exists.".to_owned())?;
    let pw = match st.store.secret(&secret_id(account)).await {
        Ok(Some(pw)) => pw,
        Ok(None) => return Err(crate::web::NO_PASSWORD.to_owned()),
        Err(_) => return Err("The app password could not be read.".to_owned()),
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
