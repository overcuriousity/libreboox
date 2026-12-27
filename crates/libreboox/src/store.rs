use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, KeyInit, Mac};
use oc_kit::OcError;
use rand::RngExt;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use crate::error::Error;

pub mod library;

/// A fresh secret: 32 random bytes as base64url without padding (43 characters).
pub fn token() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// SHA-256 of `s`, lowercase hex. Secrets are stored only in this form.
pub fn token_hash(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

fn new_uid() -> String {
    let mut bytes = [0u8; 16];
    rand::rng().fill(&mut bytes);
    format!("q_{}", hex::encode(bytes))
}

/// Unix seconds. Injectable so expiry can be tested.
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

fn system_clock() -> Clock {
    Arc::new(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
    })
}

#[derive(Clone)]
pub struct Store {
    pool: SqlitePool,
    uid: Arc<str>,
    /// The key of [`Store::device_hash`]: one SHA-256 block, so HMAC uses it as it is.
    device_key: Arc<[u8; 64]>,
    /// The data directory the database lives in (files the AI tables name are below it).
    data_dir: Arc<PathBuf>,
    pub(crate) clock: Clock,
}

impl Store {
    /// Opens `libreboox.sqlite` in `data_dir`, runs the kit's migrations, then libreboox's,
    /// and creates the installation identity on first start.
    pub async fn open(data_dir: &Path) -> Result<Self, Error> {
        let pool = oc_kit::db::connect(data_dir, "libreboox.sqlite").await?;
        oc_kit::db::migrate_kit(&pool).await?;
        let mut m = sqlx::migrate!("./migrations");
        m.set_ignore_missing(true);
        m.run(&pool).await.map_err(OcError::internal)?;
        let (uid, key) = Self::ensure_identity(&pool).await?;
        let key: [u8; 64] = hex::decode(key)
            .ok()
            .and_then(|k| k.try_into().ok())
            .ok_or_else(|| Error::Config("The stored device key is not 64 bytes of hex.".into()))?;
        let store = Self {
            pool,
            uid: uid.into(),
            device_key: Arc::new(key),
            data_dir: Arc::new(data_dir.to_path_buf()),
            clock: system_clock(),
        };
        store.refold_names().await?;
        Ok(store)
    }

    /// Inserts the identity row if absent (a concurrent first start cannot create two), gives it a
    /// device key if it has none, and reads both back.
    async fn ensure_identity(pool: &SqlitePool) -> Result<(String, String), Error> {
        let fresh = new_uid();
        sqlx::query!("INSERT OR IGNORE INTO identity (id, uid) VALUES (1, ?)", fresh)
            .execute(pool)
            .await
            .map_err(OcError::from)?;
        let mut key = [0u8; 64];
        rand::rng().fill(&mut key);
        let key = hex::encode(key);
        sqlx::query!("UPDATE identity SET device_key = ? WHERE id = 1 AND device_key IS NULL", key)
            .execute(pool)
            .await
            .map_err(OcError::from)?;
        let row = sqlx::query!(r#"SELECT uid AS "uid!", device_key AS "key!" FROM identity WHERE id = 1"#)
            .fetch_one(pool)
            .await
            .map_err(OcError::from)?;
        Ok((row.uid, row.key))
    }

    /// A device identifier (MAC, serial) as stored: HMAC-SHA256 under this installation's key, hex.
    /// Without the key the stored value cannot be brute-forced back to the identifier.
    pub fn device_hash(&self, raw: &str) -> String {
        let mut mac = <Hmac<Sha256> as KeyInit>::new(&(*self.device_key).into());
        mac.update(raw.as_bytes());
        hex::encode(mac.finalize().into_bytes())
    }

    /// The same store with another clock (tests).
    #[must_use]
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// A write transaction. It takes the write lock at `BEGIN IMMEDIATE`, so it waits for other
    /// writers (the busy timeout) instead of failing: a deferred transaction that reads before it
    /// writes gets `SQLITE_BUSY_SNAPSHOT` at once in WAL mode when another connection wrote since
    /// its read.
    pub async fn write_tx(&self) -> Result<sqlx::Transaction<'static, sqlx::Sqlite>, sqlx::Error> {
        self.pool.begin_with("BEGIN IMMEDIATE").await
    }

    /// The data directory the store was opened in.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// The store clock (Unix seconds).
    pub fn now(&self) -> i64 {
        (self.clock)()
    }

    /// Stores (or replaces) a secret. The value is never logged. Ids: `nextcloud:<account id>`,
    /// `ai:key:<endpoint id>` (an AI endpoint's key), `ai:api-key` (2026.12.6's single AI key, read
    /// by the settings migration only), `ai:files-key` (the book-upload key),
    /// `ai:speech-key` (signs live dictation tokens).
    pub async fn set_secret(&self, id: &str, value: &str) -> Result<(), Error> {
        sqlx::query!(
            "INSERT INTO secret (id, value) VALUES (?, ?) ON CONFLICT(id) DO UPDATE SET value = excluded.value",
            id,
            value
        )
        .execute(&self.pool)
        .await
        .map_err(OcError::from)?;
        Ok(())
    }

    pub async fn secret(&self, id: &str) -> Result<Option<String>, Error> {
        let row = sqlx::query!(r#"SELECT value AS "value!" FROM secret WHERE id = ?"#, id)
            .fetch_optional(&self.pool)
            .await
            .map_err(OcError::from)?;
        Ok(row.map(|r| r.value))
    }

    pub async fn delete_secret(&self, id: &str) -> Result<(), Error> {
        sqlx::query!("DELETE FROM secret WHERE id = ?", id).execute(&self.pool).await.map_err(OcError::from)?;
        Ok(())
    }

    /// Deletes every secret whose id starts with `prefix` and is not in `keep`; how many went.
    pub async fn prune_secrets(&self, prefix: &str, keep: &[String]) -> Result<usize, Error> {
        let ids = sqlx::query_scalar!(r#"SELECT id AS "id!" FROM secret"#)
            .fetch_all(&self.pool)
            .await
            .map_err(OcError::from)?;
        let mut n = 0;
        for id in ids.into_iter().filter(|id| id.starts_with(prefix) && !keep.contains(id)) {
            self.delete_secret(&id).await?;
            n += 1;
        }
        Ok(n)
    }

    /// The Template Hub version of `name` with content `md5`: 1 the first time, one more whenever the
    /// MD5 differs from the last one stored. One statement, so concurrent callers cannot bump twice.
    pub async fn template_version(&self, name: &str, md5: &str) -> Result<i64, Error> {
        let v = sqlx::query_scalar!(
            r#"INSERT INTO template_version (name, md5, version) VALUES (?, ?, 1)
               ON CONFLICT(name) DO UPDATE SET
                 version = CASE WHEN template_version.md5 = excluded.md5 THEN template_version.version
                                ELSE template_version.version + 1 END,
                 md5 = excluded.md5
               RETURNING version AS "version!: i64""#,
            name,
            md5
        )
        .fetch_one(&self.pool)
        .await
        .map_err(OcError::from)?;
        Ok(v)
    }

    /// The installation identity, `q_` plus 32 lowercase hex characters.
    pub fn uid(&self) -> &str {
        &self.uid
    }

    /// The object-store bucket name: `libreboox-` plus the uid without its prefix.
    pub fn bucket(&self) -> String {
        format!("libreboox-{}", self.uid.trim_start_matches("q_"))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn token_is_43_url_safe_chars() {
        let t = token();
        assert_eq!(t.len(), 43);
        assert!(t.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
        assert_ne!(t, token());
    }

    #[test]
    fn token_hash_is_sha256_hex() {
        assert_eq!(token_hash("abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    #[tokio::test]
    async fn uid_is_created_once_and_stable_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let first = Store::open(dir.path()).await.unwrap();
        let uid = first.uid().to_owned();
        assert!(uid.starts_with("q_"));
        assert_eq!(uid.len(), 34);
        assert!(uid[2..].chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')));
        drop(first);
        let second = Store::open(dir.path()).await.unwrap();
        assert_eq!(second.uid(), uid);
        let rows = sqlx::query_scalar!("SELECT COUNT(*) FROM identity").fetch_one(second.pool()).await.unwrap();
        assert_eq!(rows, 1);
    }

    #[tokio::test]
    async fn device_hash_is_keyed_per_installation_and_stable() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let first = Store::open(a.path()).await.unwrap();
        let h = first.device_hash("aa:bb:cc:dd:ee:ff");
        assert_eq!(h.len(), 64);
        assert_ne!(h, token_hash("aa:bb:cc:dd:ee:ff"));
        drop(first);
        assert_eq!(Store::open(a.path()).await.unwrap().device_hash("aa:bb:cc:dd:ee:ff"), h);
        assert_ne!(Store::open(b.path()).await.unwrap().device_hash("aa:bb:cc:dd:ee:ff"), h);
    }

    #[tokio::test]
    async fn bucket_derives_from_uid() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).await.unwrap();
        assert_eq!(s.bucket(), format!("libreboox-{}", &s.uid()[2..]));
        assert_eq!(s.bucket().len(), 10 + 32);
    }
}
