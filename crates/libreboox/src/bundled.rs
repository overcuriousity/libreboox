//! The companion APK that ships inside the libreboox release bundle (`[app] companion_apk`).
//!
//! `install.sh` puts it at `<prefix>/share/libreboox/companion.apk` and replaces it on update with a
//! rename, while libreboox may be running. So the file is inspected at startup and again whenever it
//! changed on disk (device, inode, size, modification time); serving checks that the open handle is
//! the file that was inspected, so the `x-libreboox-sha256` header always matches the bytes sent.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::apk::{self, ApkInfo};
use crate::error::Error;
use crate::tablet_apps::COMPANION_PACKAGE;

/// Shown when there is no file at `companion_apk`.
pub const MISSING: &str = "This libreboox has no companion bundled; install a release bundle or set companion_apk.";

/// What the file at `companion_apk` is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Bundled {
    Ready(ApkInfo),
    Missing,
    /// A file is there but cannot be installed: the reason, one sentence.
    Unusable(String),
}

impl Bundled {
    pub fn ready(&self) -> Option<&ApkInfo> {
        match self {
            Self::Ready(i) => Some(i),
            _ => None,
        }
    }

    /// One sentence for the owner when setup cannot install the companion.
    pub fn problem(&self, path: &Path) -> Option<String> {
        match self {
            Self::Ready(_) => None,
            Self::Missing => Some(MISSING.to_owned()),
            Self::Unusable(why) => Some(format!(
                "The bundled companion ({}) cannot be used: {why} Install a release bundle or set companion_apk.",
                path.display()
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: i64,
    mtime_nsec: i64,
}

fn stamp(m: &std::fs::Metadata) -> Stamp {
    Stamp { dev: m.dev(), ino: m.ino(), len: m.len(), mtime: m.mtime(), mtime_nsec: m.mtime_nsec() }
}

struct Inner {
    path: PathBuf,
    /// The last inspection and the file it was made of. Held while inspecting, so one runs at a time.
    cache: tokio::sync::Mutex<Option<(Stamp, Bundled)>>,
}

/// The bundled companion. Cheap to clone.
#[derive(Clone)]
pub struct BundledCompanion(Arc<Inner>);

fn judge(path: &Path) -> Bundled {
    match apk::inspect(path) {
        Ok(info) if info.package == COMPANION_PACKAGE => Bundled::Ready(info),
        Ok(info) => {
            Bundled::Unusable(format!("it is {}, not libreboox Companion ({COMPANION_PACKAGE}).", info.package))
        }
        Err(apk::ApkError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => Bundled::Missing,
        Err(apk::ApkError::Io(e)) => Bundled::Unusable(format!("it cannot be read ({e}).")),
        Err(e) => Bundled::Unusable(e.to_string()),
    }
}

impl BundledCompanion {
    pub fn new(path: PathBuf) -> Self {
        Self(Arc::new(Inner { path, cache: tokio::sync::Mutex::new(None) }))
    }

    pub fn path(&self) -> &Path {
        &self.0.path
    }

    /// What the file is now, inspected again if it changed since the last look.
    pub async fn status(&self) -> Bundled {
        self.check().await.1
    }

    /// The status and the stamp of the file it describes (`None` when there is no stable file).
    async fn check(&self) -> (Option<Stamp>, Bundled) {
        let mut cache = self.0.cache.lock().await;
        let path = self.0.path.clone();
        let before = match std::fs::metadata(&path) {
            Ok(m) => stamp(&m),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                *cache = None;
                return (None, Bundled::Missing);
            }
            Err(e) => return (None, Bundled::Unusable(format!("it cannot be read ({e})."))),
        };
        if let Some((s, b)) = &*cache
            && *s == before
        {
            return (Some(before), b.clone());
        }
        let p = path.clone();
        let judged = match tokio::task::spawn_blocking(move || judge(&p)).await {
            Ok(b) => b,
            Err(e) => return (None, Bundled::Unusable(format!("inspecting it failed ({e})."))),
        };
        // Replaced while being read: nothing is cached, the next look reads the new file.
        if std::fs::metadata(&path).map(|m| stamp(&m)).ok() != Some(before) {
            return (None, Bundled::Unusable("it changed while being read; try again.".into()));
        }
        match &judged {
            Bundled::Ready(i) => tracing::info!(
                "Bundled companion {} ({}) at {}, certificate SHA-256 {}",
                i.version_name,
                i.version_code,
                path.display(),
                i.cert_sha256
            ),
            other => {
                if let Some(p) = other.problem(&path) {
                    tracing::warn!("{p}");
                }
            }
        }
        *cache = Some((before, judged.clone()));
        (Some(before), judged)
    }

    /// The companion opened for serving, with the inspection of exactly the file the handle reads.
    /// `Ok(Err(status))` when it cannot be served.
    pub async fn open(&self) -> Result<Result<(ApkInfo, tokio::fs::File, u64), Bundled>, Error> {
        // A rename between the open and the check is retried once.
        for _ in 0..2 {
            let file = match tokio::fs::File::open(&self.0.path).await {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Err(Bundled::Missing)),
                Err(e) => return Err(Error::Config(format!("Cannot read the bundled companion: {e}."))),
            };
            let meta =
                file.metadata().await.map_err(|e| Error::Config(format!("Cannot read the bundled companion: {e}.")))?;
            let opened = stamp(&meta);
            match self.check().await {
                (Some(s), Bundled::Ready(info)) if s == opened => return Ok(Ok((info, file, meta.len()))),
                (Some(_), Bundled::Ready(_)) => {}
                (_, other) => return Ok(Err(other)),
            }
        }
        Ok(Err(Bundled::Unusable("it changed while being read; try again.".into())))
    }
}
