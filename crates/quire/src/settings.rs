//! Settings the owner edits in the web app (Integrations), kept in the `setting` table and cached.
//! A reader gets an `Arc` snapshot, so a concurrent update is seen whole or not at all.

use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use oc_kit::OcError;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::error::Error;
use crate::store::Store;

/// Where the Template Hub lists templates from.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum TemplateSource {
    #[default]
    None,
    Local(PathBuf),
    /// Resolved in a later task; until then the hub treats it like `None`.
    Nextcloud {
        account: String,
        dir: String,
    },
}

/// A Nextcloud account. Its app password lives in its own row, never here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NextcloudAccount {
    pub id: String,
    pub label: String,
    pub url: Url,
    pub user: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Integrations {
    pub templates: TemplateSource,
    /// One NTP host replacing the default PTB hosts.
    pub ntp_override: Option<String>,
    /// Replaces the default `<public_url>/generate_204`.
    pub captive_portal_url: Option<Url>,
    pub nextcloud: Vec<NextcloudAccount>,
}

const K_TEMPLATES: &str = "templates";
const K_NTP: &str = "ntp_override";
const K_CAPTIVE: &str = "captive_portal_url";
const K_NEXTCLOUD: &str = "nextcloud";

struct Inner {
    current: RwLock<Arc<Integrations>>,
    /// Serialises writers so each update starts from the latest snapshot.
    writer: tokio::sync::Mutex<()>,
}

/// Cheap to clone; all clones share one cache.
#[derive(Clone)]
pub struct Settings(Arc<Inner>);

fn corrupt(key: &str, e: &serde_json::Error) -> Error {
    Error::Config(format!("Stored setting {key:?} is unreadable ({e}); fix or delete that row in the setting table."))
}

fn decode<T: DeserializeOwned>(rows: &[(String, String)], key: &str) -> Result<Option<T>, Error> {
    rows.iter().find(|(k, _)| k == key).map(|(_, v)| serde_json::from_str(v).map_err(|e| corrupt(key, &e))).transpose()
}

impl Settings {
    pub async fn load(store: &Store) -> Result<Self, Error> {
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT key, value FROM setting").fetch_all(store.pool()).await.map_err(OcError::from)?;
        let integ = Integrations {
            templates: decode(&rows, K_TEMPLATES)?.unwrap_or_default(),
            ntp_override: decode(&rows, K_NTP)?.flatten(),
            captive_portal_url: decode(&rows, K_CAPTIVE)?.flatten(),
            nextcloud: decode(&rows, K_NEXTCLOUD)?.unwrap_or_default(),
        };
        Ok(Self(Arc::new(Inner { current: RwLock::new(Arc::new(integ)), writer: tokio::sync::Mutex::new(()) })))
    }

    /// The snapshot at this moment; it never changes afterwards.
    pub fn current(&self) -> Arc<Integrations> {
        match self.0.current.read() {
            Ok(g) => g.clone(),
            Err(p) => p.into_inner().clone(),
        }
    }

    /// Applies `f` to a copy, stores every key in one transaction, then swaps the snapshot in.
    /// On failure the stored rows and the snapshot stay as they were.
    pub async fn update(&self, store: &Store, f: impl FnOnce(&mut Integrations)) -> Result<(), Error> {
        let _w = self.0.writer.lock().await;
        let mut next = (*self.current()).clone();
        f(&mut next);
        let values = [
            (K_TEMPLATES, serde_json::to_string(&next.templates)),
            (K_NTP, serde_json::to_string(&next.ntp_override)),
            (K_CAPTIVE, serde_json::to_string(&next.captive_portal_url)),
            (K_NEXTCLOUD, serde_json::to_string(&next.nextcloud)),
        ];
        let now = (store.clock)();
        let mut tx = store.pool().begin().await.map_err(OcError::from)?;
        for (key, value) in values {
            let value = value.map_err(|e| corrupt(key, &e))?;
            sqlx::query(
                "INSERT INTO setting (key, value, updated_at) VALUES (?, ?, ?) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            )
            .bind(key)
            .bind(value)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(OcError::from)?;
        }
        tx.commit().await.map_err(OcError::from)?;
        let mut g = match self.0.current.write() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        *g = Arc::new(next);
        Ok(())
    }
}
