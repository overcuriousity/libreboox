//! Notes: how many notebooks libreboox holds, and how many each tablet's companion counted. A cue
//! that notes are there, not a notes browser: only counts are kept, never titles or content.
//!
//! [`run`] reads the `<uid>-NOTE_TREE` changes feed (checkpoint [`FEED`]) every minute into
//! `gateway_note`, one row per live notebook or folder, so the count never asks Sync Gateway for
//! more than what changed. The documents are the notes app's `NoteModel` as ksync syncs it: `type`
//! 1 a notebook, 0 a folder; `status` 1 live, 0 in the notes app's trash, 2 deleted for good.
//! The companion sends its own count (`POST /api/v1/companion/notes`, [`save`]) on every app open
//! and with Check connections.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use oc_kit::OcError;
use serde::Deserialize;
use serde_json::Value;

use crate::app::AppState;
use crate::error::Error;
use crate::gateway::Changes;
use crate::store::Store;

/// The checkpoint of the NOTE_TREE feed read here.
/// `NOTES_TREE`: 2026.12.12 read the wrong channel under `NOTES`; its position would skip the real notes.
pub const FEED: &str = "NOTES_TREE";
/// Documents read per request.
const PAGE: u32 = 500;
const TICK: Duration = Duration::from_secs(60);
/// How long a tablet may count more notebooks than libreboox holds before the overview warns.
pub const BEHIND_SECS: i64 = 3600;
/// Highest count a companion may report.
const MAX_COUNT: i64 = 1_000_000;

/// What a document of the NOTE channel is, if it counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Folder = 0,
    Notebook = 1,
}

/// A live notebook or folder, or `None`: deleted, in the notes app's trash, or not a `NoteModel`
/// (another kind of document in the channel). Fields that would tell are checked when present, so
/// a firmware that drops `status` still counts; a document without `type` counts as a notebook
/// only when it has pages.
pub fn kind(doc: &Value) -> Option<Kind> {
    if doc["_deleted"].as_bool() == Some(true) || doc["_removed"].as_bool() == Some(true) {
        return None;
    }
    if doc.get("status").is_some_and(|s| !s.is_null() && s.as_i64() != Some(1)) {
        return None;
    }
    if !["title", "parentUniqueId", "pageNameList", "notePageInfo"].iter().any(|k| doc.get(k).is_some()) {
        return None;
    }
    match doc.get("type").and_then(Value::as_i64) {
        Some(1) => Some(Kind::Notebook),
        Some(0) => Some(Kind::Folder),
        None if doc.get("type").is_none() && doc.get("pageNameList").is_some() => Some(Kind::Notebook),
        _ => None,
    }
}

/// The last attempt to read the NOTE feed (memory only).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Read {
    Ok,
    /// `why` is an [`Error`] message: never a path or secret.
    Failed(String),
}

/// The state of the notes count between ticks. Cheap to clone.
#[derive(Clone, Default)]
pub struct Notes(Arc<Mutex<Option<Read>>>);

impl Notes {
    /// The last read since start, `None` before the first.
    pub fn last(&self) -> Option<Read> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Records a read; true when it failed after working (or first), so an outage is logged once.
    pub fn record(&self, r: Read) -> bool {
        let mut last = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let new_failure = matches!(r, Read::Failed(_)) && !matches!(*last, Some(Read::Failed(_)));
        *last = Some(r);
        new_failure
    }
}

/// Reads the NOTE feed now, then every minute.
pub async fn run(st: AppState) {
    let mut ticks = tokio::time::interval(TICK);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        tick(&st).await;
    }
}

/// One read of the feed, its outcome recorded for the overview.
pub async fn tick(st: &AppState) {
    match sync(st).await {
        Ok(()) => {
            st.notes.record(Read::Ok);
        }
        Err(e) => {
            if st.notes.record(Read::Failed(e.to_string())) {
                tracing::warn!("Notes: the notebooks in Sync Gateway could not be counted: {e}");
            }
        }
    }
}

/// Reads the NOTE changes since the last call into `gateway_note`. An `Err` leaves the rows and
/// the checkpoint as they were.
pub async fn sync(st: &AppState) -> Result<(), Error> {
    let channel = format!("{}-NOTE_TREE", st.store.uid());
    let mut since = st.store.checkpoint(FEED).await?.unwrap_or_default();
    let mut limit = PAGE;
    loop {
        let (docs, next) = match st.gateway.changes(&channel, &since, limit).await? {
            Changes::Page(docs, next) => (docs, next),
            // Many large documents: one at a time, then full pages again.
            Changes::TooLarge if limit > 1 => {
                limit = 1;
                continue;
            }
            // One document too large to read: a notebook's metadata never is, so it is skipped.
            Changes::TooLarge => (Vec::new(), st.gateway.changes_skip(&channel, &since).await?),
        };
        let full = docs.len() >= limit as usize;
        for doc in &docs {
            if let Some(id) = doc["_id"].as_str() {
                set_note(&st.store, id, kind(doc)).await?;
            }
        }
        st.store.set_checkpoint(FEED, &next).await?;
        let single = limit == 1;
        limit = PAGE;
        if next == since || !(full || single) {
            break;
        }
        since = next;
    }
    let (notebooks, _) = held(&st.store).await?;
    sqlx::query!("UPDATE tablet_notes SET ahead_since = NULL WHERE notebooks IS NULL OR notebooks <= ?", notebooks)
        .execute(st.store.pool())
        .await
        .map_err(OcError::from)?;
    Ok(())
}

async fn set_note(store: &Store, id: &str, kind: Option<Kind>) -> Result<(), Error> {
    match kind {
        Some(k) => {
            let k = k as i64;
            sqlx::query!(
                "INSERT INTO gateway_note (doc_id, kind) VALUES (?, ?) ON CONFLICT(doc_id) DO UPDATE SET kind = excluded.kind",
                id,
                k
            )
            .execute(store.pool())
            .await
        }
        None => sqlx::query!("DELETE FROM gateway_note WHERE doc_id = ?", id).execute(store.pool()).await,
    }
    .map_err(OcError::from)?;
    Ok(())
}

/// Notebooks and folders libreboox holds, as last read from Sync Gateway.
pub async fn held(store: &Store) -> Result<(i64, i64), Error> {
    let r = sqlx::query!(
        r#"SELECT COALESCE(SUM(kind = 1), 0) AS "notebooks!: i64", COALESCE(SUM(kind = 0), 0) AS "folders!: i64"
           FROM gateway_note"#
    )
    .fetch_one(store.pool())
    .await
    .map_err(OcError::from)?;
    Ok((r.notebooks, r.folders))
}

/// Bytes of the notes' files in libreboox's blob store (`<uid>/note/…`).
pub async fn stored_bytes(store: &Store) -> Result<i64, Error> {
    let from = format!("{}/note/", store.uid());
    let to = format!("{}/note0", store.uid());
    sqlx::query_scalar!(r#"SELECT COALESCE(SUM(size), 0) AS "n!: i64" FROM blob WHERE key >= ? AND key < ?"#, from, to)
        .fetch_one(store.pool())
        .await
        .map_err(|e| OcError::from(e).into())
}

/// What the companion sends. A count is `null` when the notes app could not be read.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Count {
    pub notebooks: Option<i64>,
    pub folders: Option<i64>,
    /// Unix milliseconds on the tablet.
    pub measured_at: i64,
}

impl Count {
    /// Counts between 0 and a million.
    pub fn valid(&self) -> bool {
        [self.notebooks, self.folders].iter().flatten().all(|n| (0..=MAX_COUNT).contains(n))
    }
}

/// Stores a device's latest count, replacing the one before. `ahead_since` starts when the tablet
/// counts more notebooks than libreboox holds and is kept while that lasts.
pub async fn save(store: &Store, device: &str, c: &Count) -> Result<(), Error> {
    let now = store.now();
    let (held, _) = held(store).await?;
    let ahead = c.notebooks.is_some_and(|n| n > held).then_some(now);
    sqlx::query!(
        "INSERT INTO tablet_notes (device_id, at, measured_at, notebooks, folders, ahead_since) VALUES (?, ?, ?, ?, ?, ?)
         ON CONFLICT(device_id) DO UPDATE SET at = excluded.at, measured_at = excluded.measured_at,
             notebooks = excluded.notebooks, folders = excluded.folders,
             ahead_since = CASE WHEN excluded.ahead_since IS NULL THEN NULL
                                ELSE COALESCE(tablet_notes.ahead_since, excluded.ahead_since) END",
        device,
        now,
        c.measured_at,
        c.notebooks,
        c.folders,
        ahead
    )
    .execute(store.pool())
    .await
    .map_err(OcError::from)?;
    Ok(())
}

/// One device's latest count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabletCount {
    /// The device's model as enrolled (may be empty).
    pub model: String,
    /// Received, Unix seconds.
    pub at: i64,
    pub notebooks: Option<i64>,
    pub folders: Option<i64>,
    pub ahead_since: Option<i64>,
}

/// The latest count of every device that is not revoked, newest first.
pub async fn tablets(store: &Store) -> Result<Vec<TabletCount>, Error> {
    let rows = sqlx::query!(
        r#"SELECT d.model, n.at, n.notebooks, n.folders, n.ahead_since
           FROM tablet_notes n JOIN device d ON d.id = n.device_id
           WHERE d.revoked = 0 ORDER BY n.at DESC"#
    )
    .fetch_all(store.pool())
    .await
    .map_err(OcError::from)?;
    Ok(rows
        .into_iter()
        .map(|r| TabletCount {
            model: r.model.unwrap_or_default(),
            at: r.at,
            notebooks: r.notebooks,
            folders: r.folders,
            ahead_since: r.ahead_since,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn notebooks_and_folders_are_told_apart_by_type() {
        let nb = json!({"_id": "a", "type": 1, "status": 1, "title": "x", "parentUniqueId": ""});
        assert_eq!(kind(&nb), Some(Kind::Notebook));
        let folder = json!({"_id": "b", "type": 0, "status": 1, "title": "x"});
        assert_eq!(kind(&folder), Some(Kind::Folder));
    }

    #[test]
    fn deleted_and_trashed_notes_do_not_count() {
        assert_eq!(kind(&json!({"_id": "a", "_deleted": true})), None);
        assert_eq!(kind(&json!({"_id": "a", "_removed": true, "type": 1, "title": "x"})), None);
        assert_eq!(kind(&json!({"type": 1, "status": 0, "title": "x"})), None, "in the notes app's trash");
        assert_eq!(kind(&json!({"type": 1, "status": 2, "title": "x"})), None, "deleted for good");
        assert_eq!(kind(&json!({"type": 1, "status": "1", "title": "x"})), None, "a status that is no number");
    }

    #[test]
    fn missing_fields_fall_back_to_what_the_document_shows() {
        assert_eq!(kind(&json!({"type": 1, "title": "x"})), Some(Kind::Notebook), "no status: live");
        assert_eq!(kind(&json!({"status": 1, "pageNameList": {}})), Some(Kind::Notebook), "no type, with pages");
        assert_eq!(kind(&json!({"status": 1, "title": "x"})), None, "no type, no pages");
        assert_eq!(kind(&json!({"type": 1, "status": 1})), None, "not a NoteModel");
        assert_eq!(kind(&json!({"type": 7, "title": "x"})), None, "an unknown type");
    }

    #[test]
    fn counts_must_be_plausible() {
        assert!(Count { notebooks: Some(6), folders: Some(1), measured_at: 1 }.valid());
        assert!(Count { notebooks: None, folders: None, measured_at: 1 }.valid());
        assert!(!Count { notebooks: Some(-1), folders: Some(0), measured_at: 1 }.valid());
        assert!(!Count { notebooks: Some(0), folders: Some(MAX_COUNT + 1), measured_at: 1 }.valid());
    }

    #[test]
    fn an_outage_is_reported_once() {
        let n = Notes::default();
        assert_eq!(n.last(), None);
        assert!(n.record(Read::Failed("down".into())));
        assert!(!n.record(Read::Failed("still down".into())));
        assert!(!n.record(Read::Ok));
        assert!(n.record(Read::Failed("down again".into())));
    }
}
