//! The BOOX AI features, served through the owner's OpenAI-compatible endpoint.
//!
//! [`AiState`] is the runtime state (client, limits, the endpoint's last check, running streams);
//! [`upstream`] says which endpoint and model serve a feature right now; [`jobs`] runs and stores
//! background jobs; [`prompt`] renders prompt templates; [`extract`] reads a book's text;
//! [`cloud_config`] publishes the book-upload settings to the tablet.

pub mod capture;
pub mod client;
pub mod cloud_config;
pub mod extract;
pub mod jobs;
pub mod prompt;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Instant;

use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::app::AppState;
use crate::error::Error;
use crate::settings::{Feature, ModelRef, Prompt, TabletModel, ai_key_id};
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

/// A tablet model or prompt removed on the AI page, with its position, kept for Undo.
#[derive(Debug, Clone)]
pub(crate) enum Removed {
    Model(TabletModel, usize),
    Prompt(Prompt, usize),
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
    /// The endpoint's last check; "Not tested" after a restart.
    health: Arc<Mutex<Option<Health>>>,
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
            health: Arc::new(Mutex::new(None)),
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

    /// The endpoint's last check, if any since start (or since the endpoint or key changed).
    pub fn health(&self) -> Option<Health> {
        self.health.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Records a check's outcome at `at` (Unix seconds); `why` must name no key or URL.
    pub fn record_health(&self, at: i64, r: Result<(), String>) {
        let h = match r {
            Ok(()) => Health::Working { at },
            Err(why) => Health::Failing { at, why },
        };
        *self.health.lock().unwrap_or_else(PoisonError::into_inner) = Some(h);
    }

    /// Forgets the last check (the endpoint or key changed).
    pub(crate) fn forget_health(&self) {
        *self.health.lock().unwrap_or_else(PoisonError::into_inner) = None;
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

    #[test]
    fn health_is_recorded_and_forgotten() {
        let ai = AiState::default();
        assert_eq!(ai.health(), None);
        ai.record_health(5, Err("The AI endpoint refused the API key.".into()));
        assert!(matches!(ai.health(), Some(Health::Failing { at: 5, .. })));
        ai.record_health(6, Ok(()));
        assert_eq!(ai.health(), Some(Health::Working { at: 6 }));
        ai.forget_health();
        assert_eq!(ai.health(), None);
    }
}
