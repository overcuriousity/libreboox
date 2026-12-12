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
    /// A Nextcloud folder, cached under `<data_dir>/templates-cache/` (see `boox::template_source`).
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
    writer: Arc<tokio::sync::Mutex<()>>,
}

/// Cheap to clone; all clones share one cache.
#[derive(Clone)]
pub struct Settings(Arc<Inner>);

fn bad(msg: String) -> Error {
    Error::Config(msg)
}

/// The setting a refused value belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Ntp,
    CaptivePortal,
    NextcloudUrl,
    TemplatePath,
    TemplateAccount,
}

fn invalid(field: Field, msg: String) -> Error {
    Error::Invalid { field, msg }
}

/// A stored value that does not parse falls back to the default; only the key is logged, never the value.
fn decode<T: DeserializeOwned>(rows: &[(String, String)], key: &str) -> Option<T> {
    let (_, v) = rows.iter().find(|(k, _)| k == key)?;
    match serde_json::from_str(v) {
        Ok(t) => Some(t),
        Err(_) => {
            tracing::warn!("Stored setting {key:?} is unreadable; using its default until the owner saves it again");
            None
        }
    }
}

fn is_http(u: &Url) -> bool {
    matches!(u.scheme(), "http" | "https") && u.has_host()
}

impl Integrations {
    /// What the owner may save. Called by [`Settings::update`] before anything is stored.
    pub fn validate(&self) -> Result<(), Error> {
        if let Some(h) = &self.ntp_override
            && (h.is_empty() || h.contains(|c: char| c == '/' || c.is_whitespace()))
        {
            return Err(invalid(Field::Ntp, format!("The NTP host must be a bare host name; got {h:?}.")));
        }
        if let Some(u) = &self.captive_portal_url
            && !is_http(u)
        {
            return Err(invalid(
                Field::CaptivePortal,
                format!("The captive portal address must be http or https; got {u}."),
            ));
        }
        if let Some(a) = self.nextcloud.iter().find(|a| !is_http(&a.url)) {
            return Err(invalid(
                Field::NextcloudUrl,
                format!("The Nextcloud address of {:?} must be http or https.", a.label),
            ));
        }
        match &self.templates {
            TemplateSource::None => {}
            TemplateSource::Local(p) if !p.is_absolute() => {
                return Err(invalid(
                    Field::TemplatePath,
                    format!("The template folder must be an absolute path; got {}.", p.display()),
                ));
            }
            TemplateSource::Local(_) => {}
            TemplateSource::Nextcloud { account, .. } => {
                if !self.nextcloud.iter().any(|a| a.id == *account) {
                    return Err(invalid(
                        Field::TemplateAccount,
                        "The template source names a Nextcloud account that does not exist.".into(),
                    ));
                }
            }
        }
        Ok(())
    }
}

impl Settings {
    pub async fn load(store: &Store) -> Result<Self, Error> {
        let rows: Vec<(String, String)> = sqlx::query!(r#"SELECT key AS "key!", value FROM setting"#)
            .fetch_all(store.pool())
            .await
            .map_err(OcError::from)?
            .into_iter()
            .map(|r| (r.key, r.value))
            .collect();
        let integ = Integrations {
            templates: decode(&rows, K_TEMPLATES).unwrap_or_default(),
            ntp_override: decode(&rows, K_NTP).flatten(),
            captive_portal_url: decode(&rows, K_CAPTIVE).flatten(),
            nextcloud: decode(&rows, K_NEXTCLOUD).unwrap_or_default(),
        };
        Ok(Self(Arc::new(Inner {
            current: RwLock::new(Arc::new(integ)),
            writer: Arc::new(tokio::sync::Mutex::new(())),
        })))
    }

    /// The snapshot at this moment; it never changes afterwards.
    pub fn current(&self) -> Arc<Integrations> {
        match self.0.current.read() {
            Ok(g) => g.clone(),
            Err(p) => p.into_inner().clone(),
        }
    }

    /// Applies `f` to a copy and validates it; then stores the keys that changed in one transaction
    /// and swaps the snapshot in. On any failure the stored rows and the snapshot stay as they were.
    /// Keys the update does not change are not rewritten (an unreadable row stays until its key is saved).
    /// The write and the swap run in their own task, so dropping this future cannot leave the database
    /// and the snapshot apart.
    pub async fn update(&self, store: &Store, f: impl FnOnce(&mut Integrations)) -> Result<(), Error> {
        let guard = self.0.writer.clone().lock_owned().await;
        let old = self.current();
        let mut next = (*old).clone();
        f(&mut next);
        next.validate()?;
        let mut changed: Vec<(&'static str, String)> = Vec::new();
        let mut put = |key: &'static str, differs: bool, v: serde_json::Result<String>| -> Result<(), Error> {
            if differs {
                changed.push((key, v.map_err(|e| bad(format!("Setting {key:?} cannot be stored: {e}.")))?));
            }
            Ok(())
        };
        put(K_TEMPLATES, old.templates != next.templates, serde_json::to_string(&next.templates))?;
        put(K_NTP, old.ntp_override != next.ntp_override, serde_json::to_string(&next.ntp_override))?;
        put(
            K_CAPTIVE,
            old.captive_portal_url != next.captive_portal_url,
            serde_json::to_string(&next.captive_portal_url),
        )?;
        put(K_NEXTCLOUD, old.nextcloud != next.nextcloud, serde_json::to_string(&next.nextcloud))?;
        let (this, store, now) = (self.clone(), store.clone(), (store.clock)());
        tokio::spawn(async move {
            let _guard = guard;
            let mut tx = store.pool().begin().await.map_err(OcError::from)?;
            for (key, value) in changed {
                sqlx::query!(
                    "INSERT INTO setting (key, value, updated_at) VALUES (?, ?, ?) \
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                    key,
                    value,
                    now
                )
                .execute(&mut *tx)
                .await
                .map_err(OcError::from)?;
            }
            tx.commit().await.map_err(OcError::from)?;
            let mut g = match this.0.current.write() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            *g = Arc::new(next);
            Ok(())
        })
        .await
        .map_err(|e| Error::Kit(OcError::internal(e)))?
    }
}
