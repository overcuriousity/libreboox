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

/// A BOOX AI feature, each served by one upstream model (see [`AiSettings::model_for`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Feature {
    Chat,
    Vision,
    Translation,
    Summary,
    Minutes,
    Transcription,
}

/// The upstream model per feature; empty means "not set" (some fall back to another, see
/// [`AiSettings::model_for`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FeatureModels {
    pub chat: String,
    pub vision: String,
    pub translation: String,
    pub summary: String,
    pub minutes: String,
    pub transcription: String,
}

/// A model the tablet's model picker shows, served by `upstream`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabletModel {
    /// 8 lowercase hex digits.
    pub id: String,
    pub name: String,
    pub upstream: String,
    /// The picker's preselection; at most one model has it.
    pub default: bool,
}

/// A prompt the tablet lists for a scene; `template` may hold `{author}`, `{book}`, `{text}`,
/// `{lang}` and `{words}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prompt {
    /// Unique; letters, digits, `-`, `_` and `.` only (it is part of a URL path).
    pub name: String,
    pub title: String,
    pub scene: String,
    pub template: String,
}

/// The owner's OpenAI-compatible endpoint and what it serves. The API key is in the secret table
/// ([`AI_KEY`]), never here.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AiSettings {
    /// The base including `/v1`.
    pub endpoint: Option<Url>,
    pub models: FeatureModels,
    pub tablet_models: Vec<TabletModel>,
    pub prompts: Vec<Prompt>,
    /// Body capture is on until this time (Unix seconds).
    pub capture_until: Option<i64>,
}

impl AiSettings {
    /// The upstream model for a feature: `None` without an endpoint or when the feature's model
    /// (after its fallback) is empty. Translation and Summary fall back to Chat, Minutes to Vision.
    pub fn model_for(&self, f: Feature) -> Option<&str> {
        self.endpoint.as_ref()?;
        let m = &self.models;
        let s: &str = match f {
            Feature::Chat => &m.chat,
            Feature::Vision => &m.vision,
            Feature::Translation if m.translation.is_empty() => &m.chat,
            Feature::Translation => &m.translation,
            Feature::Summary if m.summary.is_empty() => &m.chat,
            Feature::Summary => &m.summary,
            Feature::Minutes if m.minutes.is_empty() => &m.vision,
            Feature::Minutes => &m.minutes,
            Feature::Transcription => &m.transcription,
        };
        (!s.is_empty()).then_some(s)
    }
}

/// The secret-table id of the AI endpoint's API key.
pub const AI_KEY: &str = "ai:api-key";
/// The secret-table id of the key the tablet uploads books with (`/compatible-mode/v1/files`).
pub const AI_FILES_KEY: &str = "ai:files-key";

/// A WebDAV directory whose books are mirrored into the library.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryDir {
    /// Stable id of this entry (the status rows key on it).
    pub id: String,
    /// A WebDAV account id (`Integrations::nextcloud`).
    pub account: String,
    /// Relative to the account root, trimmed of slashes; `""` is the root.
    pub path: String,
    /// Also read the folders below it.
    #[serde(default)]
    pub subfolders: bool,
}

/// The library mirror: which directories, and how often to look.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LibrarySettings {
    pub dirs: Vec<LibraryDir>,
    /// Minutes between passes, 5..=1440.
    pub poll_minutes: u32,
}

impl Default for LibrarySettings {
    fn default() -> Self {
        Self { dirs: Vec::new(), poll_minutes: 30 }
    }
}

/// A folder path as stored: no leading or trailing `/`, repeated `/` collapsed.
pub fn normalize_dir_path(path: &str) -> String {
    path.trim().split('/').filter(|seg| !seg.is_empty()).collect::<Vec<_>>().join("/")
}

impl LibrarySettings {
    fn validate(&self, accounts: &[NextcloudAccount]) -> Result<(), Error> {
        if !(5..=1440).contains(&self.poll_minutes) {
            return Err(invalid(Field::LibraryInterval, "The interval must be 5 to 1440 minutes.".into()));
        }
        for (i, d) in self.dirs.iter().enumerate() {
            if d.id.is_empty() || self.dirs[..i].iter().any(|o| o.id == d.id) {
                return Err(invalid(Field::LibraryDir, "A library folder has an empty or repeated id.".into()));
            }
            if !accounts.iter().any(|a| a.id == d.account) {
                return Err(invalid(
                    Field::LibraryDir,
                    "A library folder names a WebDAV account that does not exist.".into(),
                ));
            }
            if d.path.len() > 1024
                || d.path.chars().any(char::is_control)
                || d.path.split('/').any(|seg| seg == ".." || seg == ".")
            {
                return Err(invalid(
                    Field::LibraryDir,
                    format!("The folder {:?} is too long or has a \".\" or \"..\" part or control characters.", d.path),
                ));
            }
            if self.dirs[..i].iter().any(|o| o.account == d.account && o.path == d.path) {
                return Err(invalid(Field::LibraryDir, format!("The folder {:?} is listed twice.", d.path)));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Integrations {
    pub templates: TemplateSource,
    /// One NTP host replacing the default PTB hosts.
    pub ntp_override: Option<String>,
    /// Replaces the default `<public_url>/generate_204`.
    pub captive_portal_url: Option<Url>,
    pub nextcloud: Vec<NextcloudAccount>,
    pub ai: AiSettings,
    pub library: LibrarySettings,
}

const K_TEMPLATES: &str = "templates";
const K_NTP: &str = "ntp_override";
const K_CAPTIVE: &str = "captive_portal_url";
pub const K_NEXTCLOUD: &str = "nextcloud";
const K_AI: &str = "ai";
const K_LIBRARY: &str = "library";

struct Inner {
    current: RwLock<Arc<Integrations>>,
    /// Keys whose stored row did not parse at load and fell back to the default.
    unreadable: Vec<&'static str>,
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
    /// An http address outside the local network.
    NextcloudHttp,
    TemplatePath,
    TemplateAccount,
    /// The AI endpoint is not an http or https address.
    AiEndpoint,
    /// The AI endpoint is plain http outside the local network.
    AiEndpointHttp,
    /// A per-feature or tablet model is refused.
    AiModel,
    /// A prompt is refused.
    AiPrompt,
    /// A library folder is refused.
    LibraryDir,
    /// The library check interval is out of range.
    LibraryInterval,
}

fn invalid(field: Field, msg: String) -> Error {
    Error::Invalid { field, msg }
}

/// A stored value that does not parse falls back to the default and its key is noted in `bad`; only
/// the key is logged, never the value.
fn decode<T: DeserializeOwned>(rows: &[(String, String)], key: &'static str, bad: &mut Vec<&'static str>) -> Option<T> {
    let (_, v) = rows.iter().find(|(k, _)| k == key)?;
    match serde_json::from_str(v) {
        Ok(t) => Some(t),
        Err(_) => {
            tracing::warn!("Stored setting {key:?} is unreadable; using its default until the owner saves it again");
            bad.push(key);
            None
        }
    }
}

fn is_http(u: &Url) -> bool {
    matches!(u.scheme(), "http" | "https") && u.has_host()
}

/// A host on the owner's own network: loopback, private or link-local addresses, `localhost`, a
/// single-label name, or a name under `.lan`, `.local`, `.home.arpa` or `.internal`.
fn is_local_host(u: &Url) -> bool {
    match u.host() {
        Some(url::Host::Ipv4(a)) => a.is_loopback() || a.is_private() || a.is_link_local(),
        Some(url::Host::Ipv6(a)) => a.is_loopback() || a.is_unique_local() || a.is_unicast_link_local(),
        Some(url::Host::Domain(d)) => {
            let d = d.trim_end_matches('.').to_ascii_lowercase();
            !d.contains('.')
                || [".lan", ".local", ".home.arpa", ".internal", ".localhost"].iter().any(|s| d.ends_with(s))
        }
        None => false,
    }
}

/// A host name (RFC 1123 labels) or an IP literal, with an optional `:port` in 1..=65535.
/// A bare IPv6 address is taken whole; with a port it must be in brackets.
fn is_host_port(s: &str) -> bool {
    if s.parse::<std::net::Ipv6Addr>().is_ok() {
        return true;
    }
    let (host, port) = if let Some(rest) = s.strip_prefix('[') {
        let Some((ip, after)) = rest.split_once(']') else {
            return false;
        };
        if ip.parse::<std::net::Ipv6Addr>().is_err() {
            return false;
        }
        match after {
            "" => return true,
            p => match p.strip_prefix(':') {
                Some(p) => ("", Some(p)),
                None => return false,
            },
        }
    } else {
        match s.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (s, None),
        }
    };
    let port_ok = port.is_none_or(|p| {
        !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u16>().is_ok_and(|n| n > 0)
    });
    let host_ok =
        (host.is_empty() && s.starts_with('[')) || host.parse::<std::net::Ipv4Addr>().is_ok() || is_hostname(host);
    port_ok && host_ok
}

fn is_hostname(h: &str) -> bool {
    let h = h.strip_suffix('.').unwrap_or(h);
    !h.is_empty()
        && h.len() <= 253
        && h.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

impl Integrations {
    /// What the owner may save. Called by [`Settings::update`] before anything is stored.
    pub fn validate(&self) -> Result<(), Error> {
        if let Some(h) = &self.ntp_override
            && !is_host_port(h)
        {
            return Err(invalid(
                Field::Ntp,
                format!("The NTP host must be a host name or address, with an optional port; got {h:?}."),
            ));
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
                format!("The WebDAV address of {:?} must be http or https.", a.label),
            ));
        }
        // The app password goes along as Basic auth: in clear only inside the owner's network.
        if let Some(a) = self.nextcloud.iter().find(|a| a.url.scheme() == "http" && !is_local_host(&a.url)) {
            return Err(invalid(
                Field::NextcloudHttp,
                format!("The WebDAV address of {:?} must use https outside the local network.", a.label),
            ));
        }
        self.ai.validate()?;
        self.library.validate(&self.nextcloud)?;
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
                        "The template source names a WebDAV account that does not exist.".into(),
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Longest model name, tablet model name and prompt title or name accepted.
const MAX_NAME: usize = 200;
/// Longest prompt template accepted (64 KiB).
const MAX_TEMPLATE: usize = 64 * 1024;

fn plain(s: &str, max: usize) -> bool {
    s.len() <= max && !s.chars().any(char::is_control)
}

/// A prompt name or scene: 1 to 64 letters, digits, `-`, `_` or `.`.
fn is_token(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

impl AiSettings {
    fn validate(&self) -> Result<(), Error> {
        if let Some(u) = &self.endpoint {
            if !is_http(u) {
                return Err(invalid(Field::AiEndpoint, format!("The AI endpoint must be http or https; got {u}.")));
            }
            // The API key goes along as a bearer token: in clear only inside the owner's network.
            if u.scheme() == "http" && !is_local_host(u) {
                return Err(invalid(
                    Field::AiEndpointHttp,
                    "The AI endpoint must use https outside the local network.".into(),
                ));
            }
        }
        let m = &self.models;
        for name in [&m.chat, &m.vision, &m.translation, &m.summary, &m.minutes, &m.transcription] {
            if !plain(name, MAX_NAME) || name.trim() != name {
                return Err(invalid(Field::AiModel, "A model name is too long or holds control characters.".into()));
            }
        }
        for (i, t) in self.tablet_models.iter().enumerate() {
            let id_ok = t.id.len() == 8 && t.id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
            if !id_ok || self.tablet_models[..i].iter().any(|o| o.id == t.id) {
                return Err(invalid(Field::AiModel, "A tablet model has a bad or repeated id.".into()));
            }
            if t.name.trim().is_empty() || t.upstream.trim().is_empty() {
                return Err(invalid(Field::AiModel, "Enter a name and the endpoint's model.".into()));
            }
            if !plain(&t.name, MAX_NAME) || !plain(&t.upstream, MAX_NAME) {
                return Err(invalid(Field::AiModel, "A model name is too long or holds control characters.".into()));
            }
        }
        if self.tablet_models.iter().filter(|t| t.default).count() > 1 {
            return Err(invalid(Field::AiModel, "Only one tablet model can be the default.".into()));
        }
        for (i, p) in self.prompts.iter().enumerate() {
            if p.name.is_empty() || p.template.trim().is_empty() {
                return Err(invalid(Field::AiPrompt, "Enter a name and a template.".into()));
            }
            if !is_token(&p.name) || !is_token(&p.scene) {
                return Err(invalid(
                    Field::AiPrompt,
                    "Use only letters, digits, - _ and . in a prompt's name and scene.".into(),
                ));
            }
            if !plain(&p.title, MAX_NAME) || p.template.len() > MAX_TEMPLATE || p.template.contains('\0') {
                return Err(invalid(Field::AiPrompt, "The prompt's title or template is too long.".into()));
            }
            if self.prompts[..i].iter().any(|o| o.name == p.name) {
                return Err(invalid(Field::AiPrompt, format!("A prompt named {:?} exists already.", p.name)));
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
        let mut bad = Vec::new();
        let integ = Integrations {
            templates: decode(&rows, K_TEMPLATES, &mut bad).unwrap_or_default(),
            ntp_override: decode(&rows, K_NTP, &mut bad).flatten(),
            captive_portal_url: decode(&rows, K_CAPTIVE, &mut bad).flatten(),
            nextcloud: decode(&rows, K_NEXTCLOUD, &mut bad).unwrap_or_default(),
            ai: decode(&rows, K_AI, &mut bad).unwrap_or_default(),
            library: decode(&rows, K_LIBRARY, &mut bad).unwrap_or_default(),
        };
        Ok(Self(Arc::new(Inner {
            current: RwLock::new(Arc::new(integ)),
            unreadable: bad,
            writer: Arc::new(tokio::sync::Mutex::new(())),
        })))
    }

    /// Keys whose stored row was unreadable at load (their defaults are in use).
    pub fn unreadable(&self) -> &[&'static str] {
        &self.0.unreadable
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
        put(K_AI, old.ai != next.ai, serde_json::to_string(&next.ai))?;
        put(K_LIBRARY, old.library != next.library, serde_json::to_string(&next.library))?;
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
