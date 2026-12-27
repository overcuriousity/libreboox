//! The BOOX AI features, served through the owner's OpenAI-compatible endpoint.
//!
//! [`AiState`] is the runtime state (client, limits, the endpoints' model lists, running streams);
//! [`upstream`] says which endpoint and model serve a feature right now; [`jobs`] runs and stores
//! background jobs; [`prompt`] renders prompt templates; [`extract`] reads a book's text;
//! [`cloud_config`] publishes the book-upload settings to the tablet.

pub mod capture;
pub mod client;
pub mod cloud_config;
pub mod extract;
pub mod jobs;
pub mod ocr;
pub mod prompt;
pub mod seen;
pub mod speech;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Instant;

use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::app::AppState;
use crate::error::Error;
use crate::settings::{AiEndpoint, Feature, ModelRef, Prompt, TabletModel, ai_key_id};
use crate::web::Health;
use client::{AiClient, Timings, Upstream};

/// At most this many upstream calls at once.
pub const UPSTREAM_CALLS: usize = 4;
/// Background jobs (minutes, book summary, transcription) run one at a time.
pub const JOBS: usize = 1;

/// Uploaded books may take at most this many bytes in all (`ai-files/`).
pub const FILES_MAX: u64 = 2 * 1024 * 1024 * 1024;

/// The book summary's limits: how book text is extracted, and the room for uploads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Books {
    pub extract: extract::Runner,
    /// Bytes all uploaded books may take ([`FILES_MAX`]).
    pub files_max: u64,
}

impl Default for Books {
    fn default() -> Self {
        Self { extract: extract::Runner::default(), files_max: FILES_MAX }
    }
}

/// An endpoint, an API key, a tablet model or prompt removed on the AI page (or a built-in prompt
/// reset), with its position, kept for Undo.
/// A removed endpoint's key is deleted from the secret table at once and kept here only.
#[derive(Clone)]
pub(crate) enum Removed {
    Endpoint(AiEndpoint, usize, Option<String>),
    Model(TabletModel, usize),
    Prompt(Prompt, usize),
    /// A built-in prompt's id and the owner's text it had.
    Builtin(String, String),
    /// An endpoint's id and the API key it had.
    Key(String, String),
}

/// A model list is used this long (seconds) before the AI page asks the endpoint again.
pub const MODELS_FRESH: i64 = 5 * 60;

/// One endpoint's last model listing.
#[derive(Debug, Clone)]
struct Listing {
    /// When it was asked (Unix seconds, the store's clock).
    at: i64,
    /// The address it was asked at; another address is not the same list.
    url: Url,
    /// The model ids, sorted; or the reason, which names no key or URL.
    result: Result<Vec<String>, String>,
}

/// The endpoints' model lists (`GET <url>/models`), in memory by endpoint id, each used for
/// [`MODELS_FRESH`]. The last listing is also the endpoint's health on the AI page.
#[derive(Clone, Default)]
pub struct ModelCatalog {
    lists: Arc<Mutex<HashMap<String, Listing>>>,
}

impl ModelCatalog {
    /// The models endpoint `endpoint_id` offers: the cached list while it is fresh, unless
    /// `refresh`; otherwise asked now with the endpoint's key. On failure the reason, also kept
    /// until the next attempt.
    pub async fn models(&self, st: &AppState, endpoint_id: &str, refresh: bool) -> Result<Vec<String>, String> {
        let integ = st.settings.current();
        let Some(e) = integ.ai.endpoint(endpoint_id) else {
            return Err("No such endpoint.".into());
        };
        let now = (st.store.clock)();
        if !refresh && let Some(l) = self.fresh(e, now) {
            return l.result;
        }
        let result = match st.store.secret(&ai_key_id(&e.id)).await {
            Ok(key) => match st.ai.client.models(&Upstream::new(e.url.clone(), key)).await {
                Ok(Some(mut ids)) => {
                    ids.sort();
                    ids.dedup();
                    Ok(ids)
                }
                Ok(None) => Err("The endpoint does not list its models.".into()),
                Err(err) => Err(err.to_string()),
            },
            Err(_) => Err("The API key could not be read.".into()),
        };
        let listing = Listing { at: (st.store.clock)(), url: e.url.clone(), result: result.clone() };
        self.lock().insert(e.id.clone(), listing);
        result
    }

    /// The cached listing of `e` if it is younger than [`MODELS_FRESH`] at `now`.
    fn fresh(&self, e: &AiEndpoint, now: i64) -> Option<Listing> {
        self.lock().get(&e.id).filter(|l| l.url == e.url && (l.at..l.at + MODELS_FRESH).contains(&now)).cloned()
    }

    /// Whether the page should ask `e` again at `now`.
    pub fn stale(&self, e: &AiEndpoint, now: i64) -> bool {
        self.fresh(e, now).is_none()
    }

    /// The last listing of `e` (fresh or not), without asking.
    pub fn cached(&self, e: &AiEndpoint) -> Option<Result<Vec<String>, String>> {
        self.lock().get(&e.id).filter(|l| l.url == e.url).map(|l| l.result.clone())
    }

    /// The endpoint's last listing as health; `None` before the first since start.
    pub fn health(&self, endpoint_id: &str) -> Option<Health> {
        self.lock().get(endpoint_id).map(|l| match &l.result {
            Ok(_) => Health::Working { at: l.at },
            Err(why) => Health::Failing { at: l.at, why: why.clone() },
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Listing>> {
        self.lists.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

type Cancels = Arc<Mutex<(u64, HashMap<String, (u64, CancellationToken)>)>>;

/// Runtime state of the AI features (memory only). Cheap to clone; clones share it.
#[derive(Clone)]
pub struct AiState {
    pub client: AiClient,
    pub timings: Timings,
    /// A permit per upstream call ([`UPSTREAM_CALLS`]).
    pub upstream: Arc<Semaphore>,
    /// A permit per running job ([`JOBS`]).
    pub jobs: Arc<Semaphore>,
    pub capture: capture::Capture,
    /// Book-summary limits, shared by clones (tests change them after the router is built).
    books: Arc<RwLock<Books>>,
    /// How Tesseract is started, shared by clones like `books`.
    ocr: Arc<RwLock<ocr::Runner>>,
    /// The endpoints' model lists and last checks; "Not checked" after a restart.
    pub catalog: ModelCatalog,
    /// Running streams by conversation id, each with the registration's sequence number.
    cancels: Cancels,
    /// Removals still inside their Undo window, by undo token, with the time of removal.
    pub(crate) removed: Arc<Mutex<HashMap<String, (Instant, Removed)>>>,
}

impl Default for AiState {
    fn default() -> Self {
        Self::new(Timings::default())
    }
}

impl AiState {
    pub fn new(timings: Timings) -> Self {
        Self {
            client: AiClient::new(timings),
            timings,
            upstream: Arc::new(Semaphore::new(UPSTREAM_CALLS)),
            jobs: Arc::new(Semaphore::new(JOBS)),
            capture: capture::Capture::default(),
            books: Arc::new(RwLock::new(Books::default())),
            ocr: Arc::new(RwLock::new(ocr::Runner::default())),
            catalog: ModelCatalog::default(),
            cancels: Arc::new(Mutex::new((0, HashMap::new()))),
            removed: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn books(&self) -> Books {
        self.books.read().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Replaces the book-summary limits for every clone.
    pub fn set_books(&self, b: Books) {
        *self.books.write().unwrap_or_else(PoisonError::into_inner) = b;
    }

    pub fn ocr(&self) -> ocr::Runner {
        self.ocr.read().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Replaces how Tesseract is started for every clone.
    pub fn set_ocr(&self, r: ocr::Runner) {
        *self.ocr.write().unwrap_or_else(PoisonError::into_inner) = r;
    }

    /// Registers a running stream of `conversation`; [`AiState::interrupt`] cancels its token until
    /// the guard is dropped. A newer registration of the same conversation replaces it.
    pub fn register(&self, conversation: &str) -> CancelGuard {
        let token = CancellationToken::new();
        let mut g = self.cancels.lock().unwrap_or_else(PoisonError::into_inner);
        g.0 += 1;
        let seq = g.0;
        g.1.insert(conversation.to_owned(), (seq, token.clone()));
        CancelGuard { cancels: self.cancels.clone(), conversation: conversation.to_owned(), seq, token }
    }

    /// Cancels the running stream of `conversation`; false when none is registered.
    pub fn interrupt(&self, conversation: &str) -> bool {
        let g = self.cancels.lock().unwrap_or_else(PoisonError::into_inner);
        match g.1.get(conversation) {
            Some((_, t)) => {
                t.cancel();
                true
            }
            None => false,
        }
    }
}

/// A registered stream; dropping it unregisters it.
pub struct CancelGuard {
    cancels: Cancels,
    conversation: String,
    seq: u64,
    token: CancellationToken,
}

impl CancelGuard {
    /// Cancelled when the owner's tablet interrupts the conversation.
    pub fn token(&self) -> &CancellationToken {
        &self.token
    }
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        let mut g = self.cancels.lock().unwrap_or_else(PoisonError::into_inner);
        if g.1.get(&self.conversation).is_some_and(|(s, _)| *s == self.seq) {
            g.1.remove(&self.conversation);
        }
    }
}

/// The endpoint and model that serve `f`, or `None` when the feature is not set up. The key is read
/// from the secret table on every call, so an edit applies to the next call.
pub async fn upstream(st: &AppState, f: Feature) -> Result<Option<(Upstream, String)>, Error> {
    let integ = st.settings.current();
    match integ.ai.model_for(f) {
        Some(r) => resolve(st, r).await,
        None => Ok(None),
    }
}

/// The endpoint `r` names, with its key, and the model; `None` when no such endpoint exists.
pub async fn resolve(st: &AppState, r: &ModelRef) -> Result<Option<(Upstream, String)>, Error> {
    let integ = st.settings.current();
    let Some(endpoint) = integ.ai.endpoint(&r.endpoint) else {
        return Ok(None);
    };
    let key = st.store.secret(&ai_key_id(&endpoint.id)).await?;
    Ok(Some((Upstream::new(endpoint.url.clone(), key), r.model.clone())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupt_cancels_the_registered_stream_until_dropped() {
        let ai = AiState::default();
        assert!(!ai.interrupt("c1"));
        let g = ai.register("c1");
        assert!(ai.interrupt("c1"));
        assert!(g.token().is_cancelled());
        drop(g);
        assert!(!ai.interrupt("c1"));
    }

    #[test]
    fn an_older_guard_does_not_unregister_a_newer_stream() {
        let ai = AiState::default();
        let old = ai.register("c1");
        let new = ai.register("c1");
        drop(old);
        assert!(ai.interrupt("c1"));
        assert!(new.token().is_cancelled());
    }
}
