//! The APKs the USB setup installs on the tablet: the companion and, optionally, RethinkDNS.
//!
//! Each kind has at most one stored APK, a row in `tablet_app` and the file
//! `<data_dir>/apks/<sha256>.apk`. A replaced file is deleted only after the row points to the new
//! one; a removed one stays for the Undo window. At start, files no row names are deleted.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rand::RngExt;
use sqlx::SqlitePool;

use crate::apk::ApkInfo;
use crate::error::Error;

pub const COMPANION_PACKAGE: &str = "dev.overcuriousity.libreboox.companion";
pub const RETHINKDNS_PACKAGE: &str = "com.celzero.bravedns";

/// The folder in the data directory that holds the APKs.
pub const DIR: &str = "apks";
/// Uploads in progress are written to `<DIR>/.upload-<random>.part`.
const PART_PREFIX: &str = ".upload-";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AppKind {
    Companion,
    Rethinkdns,
}

impl AppKind {
    pub const ALL: [Self; 2] = [Self::Companion, Self::Rethinkdns];

    /// The `tablet_app.kind` value and the URL segment.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Companion => "companion",
            Self::Rethinkdns => "rethinkdns",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == s)
    }

    /// The application id an APK of this kind must have.
    pub fn package(self) -> &'static str {
        match self {
            Self::Companion => COMPANION_PACKAGE,
            Self::Rethinkdns => RETHINKDNS_PACKAGE,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Companion => "Companion",
            Self::Rethinkdns => "RethinkDNS",
        }
    }
}

/// A stored APK as its row describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stored {
    pub info: ApkInfo,
    /// The file name inside [`DIR`]: `<sha256>.apk`.
    pub file: String,
    pub uploaded_at: i64,
}

/// What became of an upload.
#[derive(Debug)]
pub enum Upload {
    Stored(ApkInfo),
    /// One sentence for the owner; nothing was changed.
    Refused(String),
}

pub enum Restore {
    Restored,
    /// A row is there already (restored before, or uploaded again).
    Present,
    TooLate,
}

struct Removed {
    stored: Stored,
    /// Tells this removal's expiry apart from a later one of the same kind.
    seq: u64,
}

#[derive(Default)]
struct Pending {
    seq: u64,
    removed: HashMap<AppKind, Removed>,
}

struct Inner {
    pool: SqlitePool,
    dir: PathBuf,
    undo: Duration,
    /// Held across every change of rows and files, so they never disagree.
    lock: tokio::sync::Mutex<Pending>,
}

/// The stored tablet APKs. Cheap to clone.
#[derive(Clone)]
pub struct TabletApps(Arc<Inner>);

fn row_to_stored(
    package: String,
    version_code: i64,
    version_name: String,
    cert_sha256: String,
    sha256: String,
    file: String,
    uploaded_at: i64,
) -> Stored {
    Stored { info: ApkInfo { package, version_code, version_name, cert_sha256, sha256 }, file, uploaded_at }
}

/// The only names a row may point to, so a row can never lead outside [`DIR`].
fn file_name(sha256: &str) -> Option<String> {
    (sha256.len() == 64 && sha256.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .then(|| format!("{sha256}.apk"))
}

fn io(what: &str, path: &Path, e: &std::io::Error) -> Error {
    Error::Config(format!("Cannot {what} {}: {e}.", path.display()))
}

impl TabletApps {
    /// How long a removed APK can be restored; its file is deleted afterwards.
    pub const UNDO: Duration = Duration::from_secs(10);

    /// Creates `<data_dir>/apks` if needed and deletes leftover uploads and files no row names.
    pub async fn open(pool: SqlitePool, data_dir: &Path) -> Result<Self, Error> {
        let dir = data_dir.join(DIR);
        std::fs::create_dir_all(&dir).map_err(|e| io("create", &dir, &e))?;
        let apps =
            Self(Arc::new(Inner { pool, dir, undo: Self::UNDO, lock: tokio::sync::Mutex::new(Pending::default()) }));
        apps.prune().await?;
        Ok(apps)
    }

    /// The same store with another Undo window (tests).
    pub fn with_undo(self, undo: Duration) -> Self {
        let i = &self.0;
        Self(Arc::new(Inner {
            pool: i.pool.clone(),
            dir: i.dir.clone(),
            undo,
            lock: tokio::sync::Mutex::new(Pending::default()),
        }))
    }

    async fn prune(&self) -> Result<(), Error> {
        let keep: Vec<String> = self.all().await?.into_iter().map(|s| s.file).collect();
        let entries = std::fs::read_dir(&self.0.dir).map_err(|e| io("read", &self.0.dir, &e))?;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let leftover = name.starts_with(PART_PREFIX) || (name.ends_with(".apk") && !keep.contains(&name));
            if leftover && let Err(e) = std::fs::remove_file(entry.path()) {
                tracing::warn!("Could not delete the leftover APK file {name}: {e}");
            }
        }
        Ok(())
    }

    async fn all(&self) -> Result<Vec<Stored>, Error> {
        let rows = sqlx::query!(
            r#"SELECT package AS "package!", version_code AS "version_code!", version_name AS "version_name!",
                      cert_sha256 AS "cert_sha256!", sha256 AS "sha256!", file AS "file!", uploaded_at AS "uploaded_at!"
               FROM tablet_app"#
        )
        .fetch_all(&self.0.pool)
        .await
        .map_err(oc_kit::OcError::from)?;
        Ok(rows
            .into_iter()
            .map(|r| {
                row_to_stored(r.package, r.version_code, r.version_name, r.cert_sha256, r.sha256, r.file, r.uploaded_at)
            })
            .collect())
    }

    /// The stored APK of `kind` as its row describes it.
    pub async fn stored(&self, kind: AppKind) -> Result<Option<Stored>, Error> {
        let k = kind.as_str();
        let row = sqlx::query!(
            r#"SELECT package AS "package!", version_code AS "version_code!", version_name AS "version_name!",
                      cert_sha256 AS "cert_sha256!", sha256 AS "sha256!", file AS "file!", uploaded_at AS "uploaded_at!"
               FROM tablet_app WHERE kind = ?"#,
            k
        )
        .fetch_optional(&self.0.pool)
        .await
        .map_err(oc_kit::OcError::from)?;
        Ok(row.map(|r| {
            row_to_stored(r.package, r.version_code, r.version_name, r.cert_sha256, r.sha256, r.file, r.uploaded_at)
        }))
    }

    /// The stored APK of `kind` and the path of its file, for serving it to the installer.
    pub async fn get(&self, kind: AppKind) -> Result<Option<(ApkInfo, PathBuf)>, Error> {
        Ok(self.stored(kind).await?.map(|s| {
            let path = self.0.dir.join(&s.file);
            (s.info, path)
        }))
    }

    /// A fresh path for an upload in progress, in the same folder (so storing it is a rename).
    pub fn part_path(&self) -> PathBuf {
        let mut b = [0u8; 12];
        rand::rng().fill(&mut b);
        self.0.dir.join(format!("{PART_PREFIX}{}.part", hex::encode(b)))
    }

    /// Stores the inspected upload at `part` as `kind`'s APK, unless its package is not `kind`'s or it
    /// is signed with another certificate than the stored one. A refused upload changes nothing; the
    /// caller deletes `part`.
    pub async fn store(&self, kind: AppKind, part: &Path, info: ApkInfo, now: i64) -> Result<Upload, Error> {
        if info.package != kind.package() {
            return Ok(Upload::Refused(format!(
                "This APK is {}, not the {} app ({}).",
                info.package,
                kind.label(),
                kind.package()
            )));
        }
        let Some(file) = file_name(&info.sha256) else {
            return Err(Error::Config("An upload's SHA-256 is malformed.".into()));
        };
        let mut pending = self.0.lock.lock().await;
        let old = self.stored(kind).await?;
        if let Some(old) = &old
            && old.info.cert_sha256 != info.cert_sha256
        {
            return Ok(Upload::Refused(
                "This APK is signed with a different key than the stored one, so the tablet would refuse it \
                 as an update. Remove the stored APK first to change keys."
                    .into(),
            ));
        }
        let path = self.0.dir.join(&file);
        std::fs::rename(part, &path).map_err(|e| io("store", &path, &e))?;
        let k = kind.as_str();
        let r = sqlx::query!(
            "INSERT INTO tablet_app (kind, file, package, version_code, version_name, cert_sha256, sha256, uploaded_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT (kind) DO UPDATE SET file = excluded.file, package = excluded.package,
               version_code = excluded.version_code, version_name = excluded.version_name,
               cert_sha256 = excluded.cert_sha256, sha256 = excluded.sha256, uploaded_at = excluded.uploaded_at",
            k,
            file,
            info.package,
            info.version_code,
            info.version_name,
            info.cert_sha256,
            info.sha256,
            now
        )
        .execute(&self.0.pool)
        .await;
        if let Err(e) = r {
            // The row still names the old file; the new one is deleted at the next start if no row names it.
            return Err(oc_kit::OcError::from(e).into());
        }
        // A pending removal of this kind is superseded: its file goes now unless it is the new one.
        let superseded = pending.removed.remove(&kind).map(|r| r.stored.file);
        drop(pending);
        for gone in old.map(|o| o.file).into_iter().chain(superseded) {
            if gone != file {
                self.delete_unless_named(&gone).await;
            }
        }
        tracing::info!("Stored the {} APK, version code {}", kind.label(), info.version_code);
        Ok(Upload::Stored(info))
    }

    /// Deletes a file in [`DIR`] unless a row names it.
    async fn delete_unless_named(&self, file: &str) {
        match self.all().await {
            Ok(rows) if rows.iter().any(|s| s.file == file) => {}
            Ok(_) => {
                if let Err(e) = std::fs::remove_file(self.0.dir.join(file))
                    && e.kind() != std::io::ErrorKind::NotFound
                {
                    tracing::warn!("Could not delete the APK file {file}: {e}");
                }
            }
            Err(e) => tracing::warn!("Kept the APK file {file}: {e}"),
        }
    }

    /// Removes `kind`'s row; its file stays for the Undo window. `None` when nothing is stored.
    pub async fn remove(&self, kind: AppKind) -> Result<Option<Stored>, Error> {
        let mut pending = self.0.lock.lock().await;
        let Some(stored) = self.stored(kind).await? else {
            return Ok(None);
        };
        let k = kind.as_str();
        sqlx::query!("DELETE FROM tablet_app WHERE kind = ?", k)
            .execute(&self.0.pool)
            .await
            .map_err(oc_kit::OcError::from)?;
        pending.seq += 1;
        let seq = pending.seq;
        pending.removed.insert(kind, Removed { stored: stored.clone(), seq });
        drop(pending);
        let apps = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(apps.0.undo).await;
            let mut pending = apps.0.lock.lock().await;
            if pending.removed.get(&kind).is_some_and(|r| r.seq == seq)
                && let Some(r) = pending.removed.remove(&kind)
            {
                apps.delete_unless_named(&r.stored.file).await;
            }
        });
        Ok(Some(stored))
    }

    /// Puts back an APK removed inside the Undo window.
    pub async fn restore(&self, kind: AppKind) -> Result<Restore, Error> {
        let mut pending = self.0.lock.lock().await;
        if self.stored(kind).await?.is_some() {
            return Ok(Restore::Present);
        }
        let Some(r) = pending.removed.remove(&kind) else {
            return Ok(Restore::TooLate);
        };
        let (s, k) = (&r.stored, kind.as_str());
        let result = sqlx::query!(
            "INSERT INTO tablet_app (kind, file, package, version_code, version_name, cert_sha256, sha256, uploaded_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            k,
            s.file,
            s.info.package,
            s.info.version_code,
            s.info.version_name,
            s.info.cert_sha256,
            s.info.sha256,
            s.uploaded_at
        )
        .execute(&self.0.pool)
        .await;
        if let Err(e) = result {
            pending.removed.insert(kind, r);
            return Err(oc_kit::OcError::from(e).into());
        }
        Ok(Restore::Restored)
    }
}
