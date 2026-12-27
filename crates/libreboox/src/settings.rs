//! Settings the owner edits in the web app (Integrations), kept in the `setting` table and cached.
//! A reader gets an `Arc` snapshot, so a concurrent update is seen whole or not at all.

use std::sync::{Arc, RwLock};

use oc_kit::OcError;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::error::Error;
use crate::store::Store;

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

/// A model on one of the owner's endpoints: `endpoint` is an [`AiEndpoint::id`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRef {
    pub endpoint: String,
    pub model: String,
}

impl ModelRef {
    pub fn new(endpoint: impl Into<String>, model: impl Into<String>) -> Self {
        Self { endpoint: endpoint.into(), model: model.into() }
    }
}

/// The upstream model per feature; `None` means "not set" (some fall back to another, see
/// [`AiSettings::model_for`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FeatureModels {
    pub chat: Option<ModelRef>,
    pub vision: Option<ModelRef>,
    pub translation: Option<ModelRef>,
    pub summary: Option<ModelRef>,
    pub minutes: Option<ModelRef>,
    pub transcription: Option<ModelRef>,
}

impl FeatureModels {
    /// Each feature's own choice with its label on the AI page.
    pub fn labelled(&self) -> [(&'static str, Option<&ModelRef>); 6] {
        [
            ("Chat", self.chat.as_ref()),
            ("Images", self.vision.as_ref()),
            ("Translation", self.translation.as_ref()),
            ("Book summary", self.summary.as_ref()),
            ("Meeting minutes", self.minutes.as_ref()),
            ("Transcription", self.transcription.as_ref()),
        ]
    }
}

/// A model the tablet's model picker shows, served by `upstream`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabletModel {
    /// 8 lowercase hex digits.
    pub id: String,
    pub name: String,
    pub upstream: ModelRef,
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

/// One of the owner's OpenAI-compatible endpoints. Its API key is in the secret table
/// ([`ai_key_id`]), never here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiEndpoint {
    /// Random; letters, digits, `-`, `_` and `.` only. Endpoints migrated from 2026.12.6 have
    /// [`DEFAULT_ENDPOINT`].
    pub id: String,
    /// Shown as the address's host when empty.
    #[serde(default)]
    pub name: String,
    /// The base including `/v1`.
    pub url: Url,
}

impl AiEndpoint {
    /// How the endpoint is called on the page: its name, or its address's host (and port).
    pub fn label(&self) -> String {
        match self.name.trim() {
            "" => self.url.host_str().map_or_else(
                || self.url.to_string(),
                |h| match self.url.port() {
                    Some(p) => format!("{h}:{p}"),
                    None => h.to_owned(),
                },
            ),
            n => n.to_owned(),
        }
    }
}

/// An address as duplicates are told: parsed (scheme and host lower case, default port dropped),
/// without the closing `/`.
fn same_address(a: &Url, b: &Url) -> bool {
    a.as_str().trim_end_matches('/') == b.as_str().trim_end_matches('/')
}

/// The id of the endpoint migrated from the single endpoint of 2026.12.6.
pub const DEFAULT_ENDPOINT: &str = "default";

/// The owner's endpoints and what they serve.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AiSettings {
    pub endpoints: Vec<AiEndpoint>,
    pub models: FeatureModels,
    pub tablet_models: Vec<TabletModel>,
    pub prompts: Vec<Prompt>,
    /// The owner's text for a built-in prompt, by its id (`crate::ai::prompt::EDITABLE`); a missing
    /// id uses libreboox's own text.
    pub builtin: std::collections::BTreeMap<String, String>,
    /// Body capture is on until this time (Unix seconds).
    pub capture_until: Option<i64>,
    /// The Tesseract languages pages are read in (`crate::ai::ocr`), in order; none: OCR is off.
    pub ocr: Vec<String>,
}

impl AiSettings {
    /// The model for a feature: `None` when the feature's choice (after its fallback) is not set or
    /// names no endpoint. Translation and Summary fall back to Chat, Minutes to Vision.
    pub fn model_for(&self, f: Feature) -> Option<&ModelRef> {
        let m = &self.models;
        let r = match f {
            Feature::Chat => m.chat.as_ref(),
            Feature::Vision => m.vision.as_ref(),
            Feature::Translation => m.translation.as_ref().or(m.chat.as_ref()),
            Feature::Summary => m.summary.as_ref().or(m.chat.as_ref()),
            Feature::Minutes => m.minutes.as_ref().or(m.vision.as_ref()),
            Feature::Transcription => m.transcription.as_ref(),
        }?;
        self.endpoint(&r.endpoint).map(|_| r)
    }

    pub fn endpoint(&self, id: &str) -> Option<&AiEndpoint> {
        self.endpoints.iter().find(|e| e.id == id)
    }

    /// What uses endpoint `id`: feature labels, then `tablet model '<name>'` per tablet model.
    pub fn uses(&self, id: &str) -> Vec<String> {
        let mut uses: Vec<String> = self
            .models
            .labelled()
            .into_iter()
            .filter(|(_, r)| r.is_some_and(|r| r.endpoint == id))
            .map(|(l, _)| l.to_owned())
            .collect();
        uses.extend(
            self.tablet_models
                .iter()
                .filter(|t| t.upstream.endpoint == id)
                .map(|t| format!("tablet model '{}'", t.name)),
        );
        uses
    }

    /// Every model choice: the features' and the tablet models'.
    fn refs(&self) -> impl Iterator<Item = &ModelRef> {
        self.models.labelled().into_iter().filter_map(|(_, r)| r).chain(self.tablet_models.iter().map(|t| &t.upstream))
    }
}

/// The secret-table id of endpoint `endpoint`'s API key.
pub fn ai_key_id(endpoint: &str) -> String {
    format!("ai:key:{endpoint}")
}

/// The secret-table id of the single endpoint's key in 2026.12.6 and earlier. [`Settings::load`]
/// copies it to `ai_key_id(DEFAULT_ENDPOINT)` once per install (unless that exists already) and then
/// records it did, so a key the owner removes later does not come back. The old row stays until the
/// `default` endpoint's key is changed or removed, or the endpoint is removed (`web::ai`).
pub const AI_KEY: &str = "ai:api-key";
/// The secret-table id of the key the tablet uploads books with (`/compatible-mode/v1/files`).
pub const AI_FILES_KEY: &str = "ai:files-key";
/// The secret-table id of the key that signs live dictation tokens (never leaves the server).
pub const AI_SPEECH_KEY: &str = "ai:speech-key";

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

/// The listed folder of `account` that holds the file at `path` (relative to the account root): a
/// direct child, or at any depth when the folder includes subfolders. When several match, the
/// deepest wins.
pub fn dir_of<'a>(lib: &'a LibrarySettings, account: &str, path: &str) -> Option<&'a LibraryDir> {
    let path = normalize_dir_path(path);
    let parent = path.rsplit_once('/').map_or("", |(p, _)| p);
    lib.dirs
        .iter()
        .filter(|d| d.account == account && !path.is_empty())
        .filter(|d| {
            parent == d.path
                || (d.subfolders
                    && (d.path.is_empty() || parent.strip_prefix(d.path.as_str()).is_some_and(|r| r.starts_with('/'))))
        })
        .max_by_key(|d| if d.path.is_empty() { 0 } else { d.path.split('/').count() })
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
    pub nextcloud: Vec<NextcloudAccount>,
    pub ai: AiSettings,
    pub library: LibrarySettings,
    pub filter: FilterSettings,
    pub share: ShareSettings,
}

/// What the companion's DNS filter blocks besides libreboox's own block list.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FilterSettings {
    /// The owner's entries, as [`normalize_entry`] returns them. `example.com` and `*.example.com`
    /// both block the name and its subdomains.
    pub custom: Vec<String>,
}

/// Where the QR codes that NeoReader shows point.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ShareSettings {
    /// The bitvault that takes the shared files; none: libreboox serves them itself.
    pub bitvault: Option<Url>,
}

/// The secret id of that bitvault's uploader password.
pub const BITVAULT_PASSWORD: &str = "share:bitvault";

/// Most custom filter entries accepted.
pub const MAX_FILTER_ENTRIES: usize = 500;

/// A filter entry in its stored form: trimmed, lowercase, no trailing `.`, a leading `*.` kept.
/// `None` if the rest is not a host name (labels of letters, digits and `-`, 1 to 63 long, no edge
/// `-`, 253 in all; no `_`, which the companion's filter never matches) or is an IP address.
pub fn normalize_entry(s: &str) -> Option<String> {
    let s = s.trim().to_ascii_lowercase();
    let s = s.strip_suffix('.').unwrap_or(&s);
    let name = s.strip_prefix("*.").unwrap_or(s);
    if name.is_empty() || name.len() > 253 || name.parse::<std::net::IpAddr>().is_ok() {
        return None;
    }
    let label = |l: &str| {
        (1..=63).contains(&l.len())
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    };
    // A name ending in digits only (`1.2.3`) reads as a malformed IP address.
    let last_numeric = name.rsplit('.').next().is_some_and(|l| l.bytes().all(|b| b.is_ascii_digit()));
    (name.split('.').all(label) && !last_numeric).then(|| s.to_string())
}

/// The template source (before 2026.12.9); deleted on load, templates are uploads now.
const K_OLD_TEMPLATES: &str = "templates";
/// The tablet's time server and connectivity check (before 2026-12-14); deleted on load, the
/// tablet keeps BOOX's (owner decision: the BOOX launcher writes both back on every start).
const K_OLD_TABLET: [&str; 2] = ["ntp_override", "captive_portal_url"];
pub const K_NEXTCLOUD: &str = "nextcloud";
const K_AI: &str = "ai";
const K_LIBRARY: &str = "library";
const K_FILTER: &str = "filter";
const K_SHARE: &str = "share";
/// Present once [`Settings::load`] has looked for the 2026.12.6 key ([`AI_KEY`]) to copy.
const K_AI_KEY_CHECKED: &str = "ai_legacy_key_checked";
/// The secret id of the engram integration's API token (2026.12.25 and 2026.12.26); deleted on load.
const OLD_ENGRAM_TOKEN: &str = "engram:token";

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
    NextcloudUrl,
    /// An http address outside the local network.
    NextcloudHttp,
    /// A new WebDAV account has the address and user of one already added.
    NextcloudDuplicate,
    /// The AI endpoint is not an http or https address.
    AiEndpoint,
    /// An AI endpoint's id is empty, not a token or repeated (ids are made by libreboox).
    AiEndpointId,
    /// An AI endpoint's name is too long or holds control characters.
    AiEndpointName,
    /// The AI endpoint is plain http outside the local network.
    AiEndpointHttp,
    /// A new AI endpoint has the address of one already added.
    AiEndpointDuplicate,
    /// A new AI endpoint would be shown under the name of another; the message names it.
    AiEndpointNameTaken,
    /// A removed AI endpoint is still chosen for a feature or tablet model; the message lists the
    /// uses.
    AiEndpointInUse,
    /// A per-feature or tablet model is refused.
    AiModel,
    /// A prompt is refused.
    AiPrompt,
    /// An OCR language is no language name, or there are too many.
    OcrLanguage,
    /// A library folder is refused.
    LibraryDir,
    /// The library check interval is out of range.
    LibraryInterval,
    /// A custom filter entry is not a host name, or there are too many.
    FilterEntry,
    /// The bitvault address is not http or https, or plain http outside the local network.
    BitvaultUrl,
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
pub(crate) fn is_local_host(u: &Url) -> bool {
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

impl Integrations {
    /// What the owner may save. Called by [`Settings::update`] before anything is stored.
    pub fn validate(&self) -> Result<(), Error> {
        self.validate_from(&Integrations::default())
    }

    /// [`Integrations::validate`], told what the settings were before this change. Duplicates are
    /// refused only for what this change adds, so ones an older release stored never block a save.
    fn validate_from(&self, old: &Integrations) -> Result<(), Error> {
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
        let added = |id: &str| !old.nextcloud.iter().any(|o| o.id == id);
        for (i, a) in self.nextcloud.iter().enumerate() {
            let twin = |o: &NextcloudAccount| o.id != a.id && o.user == a.user && same_address(&o.url, &a.url);
            if added(&a.id) && self.nextcloud[..i].iter().chain(&self.nextcloud[i + 1..]).any(twin) {
                return Err(invalid(Field::NextcloudDuplicate, "This WebDAV account is added already.".into()));
            }
        }
        self.ai.validate(&old.ai)?;
        self.library.validate(&self.nextcloud)?;
        // Only a changed list is checked: a stored row that no longer validates never blocks other saves.
        if self.filter != old.filter {
            self.filter.validate()?;
        }
        if let Some(u) = self.share.bitvault.as_ref().filter(|_| self.share != old.share) {
            let why = match u.scheme() {
                _ if !is_http(u) => "The bitvault address must be http or https.",
                "http" if !is_local_host(u) => "The bitvault address must use https outside the local network.",
                _ => return Ok(()),
            };
            return Err(invalid(Field::BitvaultUrl, why.into()));
        }
        Ok(())
    }
}

impl FilterSettings {
    /// The own-host check needs the configured address, which settings do not see: the web form
    /// refuses an entry that covers the server host.
    fn validate(&self) -> Result<(), Error> {
        if self.custom.len() > MAX_FILTER_ENTRIES {
            return Err(invalid(Field::FilterEntry, format!("Use at most {MAX_FILTER_ENTRIES} entries.")));
        }
        if let Some(e) = self.custom.iter().find(|e| normalize_entry(e).as_deref() != Some(e.as_str())) {
            return Err(invalid(Field::FilterEntry, format!("{e:?} is not a host name.")));
        }
        Ok(())
    }
}

/// Longest model name, tablet model name and prompt title or name accepted.
const MAX_NAME: usize = 200;
/// Every further language makes a page slower to read, and less exact.
const MAX_OCR_LANGUAGES: usize = 8;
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
    /// What may be saved; `old` is the stored value, so a removed endpoint that is still chosen is
    /// told apart from one that never existed.
    fn validate(&self, old: &AiSettings) -> Result<(), Error> {
        for (i, e) in self.endpoints.iter().enumerate() {
            if !is_token(&e.id) || self.endpoints[..i].iter().any(|o| o.id == e.id) {
                return Err(invalid(Field::AiEndpointId, "An AI endpoint has an empty, bad or repeated id.".into()));
            }
            if !plain(&e.name, MAX_NAME) {
                return Err(invalid(
                    Field::AiEndpointName,
                    "An AI endpoint's name is too long or holds control characters.".into(),
                ));
            }
            let u = &e.url;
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
            if old.endpoint(&e.id).is_none() {
                let others = || self.endpoints.iter().filter(|o| o.id != e.id);
                if others().any(|o| same_address(&o.url, &e.url)) {
                    return Err(invalid(Field::AiEndpointDuplicate, "This endpoint is added already.".into()));
                }
                let label = e.label();
                if others().any(|o| o.label() == label) {
                    return Err(invalid(
                        Field::AiEndpointNameTaken,
                        format!("Another endpoint is called '{label}'. Enter another name."),
                    ));
                }
            }
        }
        for r in self.refs() {
            if self.endpoint(&r.endpoint).is_some() {
                continue;
            }
            if old.endpoint(&r.endpoint).is_some() {
                return Err(invalid(
                    Field::AiEndpointInUse,
                    format!(
                        "This endpoint is used by: {}. Choose other models first.",
                        self.uses(&r.endpoint).join(", ")
                    ),
                ));
            }
            return Err(invalid(Field::AiModel, "A model names an AI endpoint that does not exist.".into()));
        }
        for r in self.refs() {
            if r.model.is_empty() || !plain(&r.model, MAX_NAME) || r.model.trim() != r.model {
                return Err(invalid(
                    Field::AiModel,
                    "A model name is empty, too long or holds control characters.".into(),
                ));
            }
        }
        for (i, t) in self.tablet_models.iter().enumerate() {
            let id_ok = t.id.len() == 8 && t.id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
            if !id_ok || self.tablet_models[..i].iter().any(|o| o.id == t.id) {
                return Err(invalid(Field::AiModel, "A tablet model has a bad or repeated id.".into()));
            }
            if t.name.trim().is_empty() {
                return Err(invalid(Field::AiModel, "Enter a name and the endpoint's model.".into()));
            }
            if !plain(&t.name, MAX_NAME) {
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
        if self.ocr.len() > MAX_OCR_LANGUAGES || !self.ocr.iter().all(|l| crate::ai::ocr::is_language(l)) {
            return Err(invalid(
                Field::OcrLanguage,
                format!("Choose at most {MAX_OCR_LANGUAGES} languages from the list."),
            ));
        }
        for (id, t) in &self.builtin {
            if !crate::ai::prompt::EDITABLE.iter().any(|b| b.id == id) {
                return Err(invalid(Field::AiPrompt, format!("There is no built-in prompt {id:?}.")));
            }
            if t.trim().is_empty() || t.len() > MAX_TEMPLATE || t.contains('\0') {
                return Err(invalid(Field::AiPrompt, "Enter a template of at most 64 KiB.".into()));
            }
        }
        Ok(())
    }
}

/// The AI settings as 2026.12.6 and earlier stored them: one endpoint, model names as strings.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct AiSettingsV1 {
    endpoint: Option<Url>,
    models: FeatureModelsV1,
    tablet_models: Vec<TabletModelV1>,
    prompts: Vec<Prompt>,
    capture_until: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct FeatureModelsV1 {
    chat: String,
    vision: String,
    translation: String,
    summary: String,
    minutes: String,
    transcription: String,
}

#[derive(Debug, Deserialize)]
struct TabletModelV1 {
    id: String,
    name: String,
    upstream: String,
    default: bool,
}

/// A stored `ai` row: V2 has `endpoints`.
enum StoredAi {
    V1(AiSettingsV1),
    /// The settings, and whether [`drop_engram`] took something out of the row.
    V2(AiSettings, bool),
}

/// Takes the retired engram integration (2026.12.25 and 2026.12.26) out of a stored `ai` row: its
/// address and the prompts engram answered (`kind` `engram_ask` or `engram_keep`; their template
/// was not used and may be empty, which no prompt may be now). Whether there was any.
fn drop_engram(row: &mut serde_json::Value) -> bool {
    let Some(row) = row.as_object_mut() else { return false };
    let mut found = row.remove("engram").is_some_and(|e| !e.is_null());
    if let Some(prompts) = row.get_mut("prompts").and_then(serde_json::Value::as_array_mut) {
        let n = prompts.len();
        prompts.retain(|p| !matches!(p["kind"].as_str(), Some("engram_ask" | "engram_keep")));
        found |= prompts.len() < n;
    }
    found
}

impl<'de> Deserialize<'de> for StoredAi {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let mut v = serde_json::Value::deserialize(d)?;
        let r = if v.get("endpoints").is_some() {
            let dropped = drop_engram(&mut v);
            serde_json::from_value(v).map(|ai| StoredAi::V2(ai, dropped))
        } else {
            serde_json::from_value(v).map(StoredAi::V1)
        };
        r.map_err(serde::de::Error::custom)
    }
}

impl AiSettingsV1 {
    /// The endpoint becomes [`DEFAULT_ENDPOINT`] and every model name a [`ModelRef`] on it. Without
    /// an endpoint the model names served nothing and cannot name an endpoint, so they are dropped.
    fn migrate(self) -> AiSettings {
        let Some(url) = self.endpoint else {
            return AiSettings { prompts: self.prompts, capture_until: self.capture_until, ..AiSettings::default() };
        };
        let r = |m: String| (!m.is_empty()).then(|| ModelRef::new(DEFAULT_ENDPOINT, m));
        let m = self.models;
        AiSettings {
            endpoints: vec![AiEndpoint { id: DEFAULT_ENDPOINT.into(), name: String::new(), url }],
            models: FeatureModels {
                chat: r(m.chat),
                vision: r(m.vision),
                translation: r(m.translation),
                summary: r(m.summary),
                minutes: r(m.minutes),
                transcription: r(m.transcription),
            },
            tablet_models: self
                .tablet_models
                .into_iter()
                .map(|t| TabletModel {
                    id: t.id,
                    name: t.name,
                    upstream: ModelRef::new(DEFAULT_ENDPOINT, t.upstream),
                    default: t.default,
                })
                .collect(),
            prompts: self.prompts,
            builtin: Default::default(),
            capture_until: self.capture_until,
            ocr: Vec::new(),
        }
    }
}

/// Copies the 2026.12.6 key [`AI_KEY`] to `ai_key_id(DEFAULT_ENDPOINT)` when the old row exists and
/// the copy does not (2026.12.6 stored the key with or without an address). Never overwrites the
/// copy; the old row stays. Runs once per install ([`K_AI_KEY_CHECKED`]).
async fn copy_legacy_key(store: &Store) -> Result<(), Error> {
    let new_key = ai_key_id(DEFAULT_ENDPOINT);
    if store.secret(&new_key).await?.is_none()
        && let Some(k) = store.secret(AI_KEY).await?
    {
        store.set_secret(&new_key, &k).await?;
    }
    Ok(())
}

/// Moves a 2026.12.6 `ai` row to V2 and stores it, once.
async fn migrate_ai(store: &Store, v1: AiSettingsV1) -> Result<AiSettings, Error> {
    let ai = v1.migrate();
    put_ai(store, &ai).await?;
    tracing::info!("Moved the stored AI settings to the endpoint list");
    Ok(ai)
}

/// Stores the `ai` row outside [`Settings::update`] (migrations at load only).
async fn put_ai(store: &Store, ai: &AiSettings) -> Result<(), Error> {
    let value = serde_json::to_string(ai).map_err(|e| bad(format!("Setting {K_AI:?} cannot be stored: {e}.")))?;
    put_row(store, K_AI, &value).await
}

/// Stores one `setting` row outside [`Settings::update`] (migrations at load only).
async fn put_row(store: &Store, key: &str, value: &str) -> Result<(), Error> {
    let now = (store.clock)();
    sqlx::query!(
        "INSERT INTO setting (key, value, updated_at) VALUES (?, ?, ?) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        key,
        value,
        now
    )
    .execute(store.pool())
    .await
    .map_err(OcError::from)?;
    Ok(())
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
        if rows.iter().any(|(k, _)| k == K_OLD_TEMPLATES) {
            sqlx::query!("DELETE FROM setting WHERE key = ?", K_OLD_TEMPLATES)
                .execute(store.pool())
                .await
                .map_err(OcError::from)?;
            tracing::info!("Dropped the old template source setting: templates are uploads now");
        }
        for key in K_OLD_TABLET.into_iter().filter(|k| rows.iter().any(|(r, _)| r == k)) {
            sqlx::query!("DELETE FROM setting WHERE key = ?", key)
                .execute(store.pool())
                .await
                .map_err(OcError::from)?;
            tracing::info!("Dropped the setting {key}: the tablet keeps BOOX's time server and connectivity check");
        }
        let mut bad = Vec::new();
        if !rows.iter().any(|(k, _)| k == K_AI_KEY_CHECKED) {
            copy_legacy_key(store).await?;
            put_row(store, K_AI_KEY_CHECKED, "1").await?;
        }
        // A credential nothing uses any more; also after restoring an older backup.
        if store.secret(OLD_ENGRAM_TOKEN).await?.is_some() {
            store.delete_secret(OLD_ENGRAM_TOKEN).await?;
            tracing::info!("Deleted the stored engram token: the integration is gone");
        }
        let ai = match decode::<StoredAi>(&rows, K_AI, &mut bad) {
            None => AiSettings::default(),
            Some(StoredAi::V2(ai, dropped)) => {
                if dropped {
                    put_ai(store, &ai).await?;
                    tracing::info!("Dropped the engram settings and prompts: the integration is gone");
                }
                ai
            }
            Some(StoredAi::V1(v1)) => migrate_ai(store, v1).await?,
        };
        let integ = Integrations {
            nextcloud: decode(&rows, K_NEXTCLOUD, &mut bad).unwrap_or_default(),
            ai,
            library: decode(&rows, K_LIBRARY, &mut bad).unwrap_or_default(),
            filter: decode(&rows, K_FILTER, &mut bad).unwrap_or_default(),
            share: decode(&rows, K_SHARE, &mut bad).unwrap_or_default(),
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
        next.validate_from(&old)?;
        let mut changed: Vec<(&'static str, String)> = Vec::new();
        let mut put = |key: &'static str, differs: bool, v: serde_json::Result<String>| -> Result<(), Error> {
            if differs {
                changed.push((key, v.map_err(|e| bad(format!("Setting {key:?} cannot be stored: {e}.")))?));
            }
            Ok(())
        };
        put(K_NEXTCLOUD, old.nextcloud != next.nextcloud, serde_json::to_string(&next.nextcloud))?;
        put(K_AI, old.ai != next.ai, serde_json::to_string(&next.ai))?;
        put(K_LIBRARY, old.library != next.library, serde_json::to_string(&next.library))?;
        put(K_FILTER, old.filter != next.filter, serde_json::to_string(&next.filter))?;
        put(K_SHARE, old.share != next.share, serde_json::to_string(&next.share))?;
        let (this, store, now) = (self.clone(), store.clone(), (store.clock)());
        tokio::spawn(async move {
            let _guard = guard;
            let mut tx = store.write_tx().await.map_err(OcError::from)?;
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
