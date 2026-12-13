//! Books a tablet put into the cloud library itself ("upload to cloud"), for the books list of
//! Integrations → Library.
//!
//! The minute tick reads the READER_LIBRARY changes feed (checkpoint `TABLET_BOOKS`) and keeps the
//! records `<uid>#<id>` without libreboox's `librebooxBook` marker and with `status` 0; one is
//! listed once the book's file is stored in libreboox at its native key (checked again every
//! tick). A deleted record, or one whose `status` is no longer 0, leaves the list. Nothing is written to Sync Gateway or the blob store.

use serde_json::Value;

use super::book::{MARKER, native_key};
use crate::app::AppState;
use crate::error::Error;
use crate::gateway::Changes;
use crate::store::library::TabletBook;

/// The checkpoint of the READER_LIBRARY feed read here.
pub const FEED: &str = "TABLET_BOOKS";
/// Records read per request.
const PAGE: u32 = 500;

/// Reads the READER_LIBRARY changes since the last call into `tablet_book`. An `Err` (Sync Gateway
/// cannot be read) leaves the list and the checkpoint as they were.
pub async fn sync(st: &AppState) -> Result<(), Error> {
    let uid = st.store.uid().to_owned();
    let channel = format!("{uid}-READER_LIBRARY");
    let mut since = st.store.checkpoint(FEED).await?.unwrap_or_default();
    loop {
        let (docs, next, skipped) = match st.gateway.changes(&channel, &since, PAGE).await? {
            Changes::Page(docs, next) => (docs, next, false),
            // One record too large to read: not a book record libreboox can list.
            Changes::TooLarge => (Vec::new(), st.gateway.changes_skip(&channel, &since).await?, true),
        };
        for doc in &docs {
            apply(st, &uid, doc).await?;
        }
        st.store.set_checkpoint(FEED, &next).await?;
        let full = docs.len() >= PAGE as usize;
        if next == since || !(full || skipped) {
            break;
        }
        since = next;
    }
    for (doc_id, key) in st.store.unstored_tablet_books().await? {
        if let Some(size) = crate::boox::oss::stored_size(st, &key).await? {
            st.store.tablet_book_stored(&doc_id, size).await?;
        }
    }
    Ok(())
}

async fn apply(st: &AppState, uid: &str, doc: &Value) -> Result<(), Error> {
    let Some(id) = doc["_id"].as_str() else {
        return Ok(());
    };
    let Some(book_id) = id.strip_prefix(&format!("{uid}#")).filter(|b| !b.is_empty() && !b.contains('#')) else {
        return Ok(());
    };
    let gone = doc["_deleted"].as_bool() == Some(true) || doc["_removed"].as_bool() == Some(true);
    if gone || doc["status"].as_i64() != Some(0) || doc.get(MARKER).is_some() {
        return st.store.forget_tablet_book(id).await;
    }
    let (Some(name), Some(ext)) = (doc["name"].as_str(), doc["type"].as_str()) else {
        return st.store.forget_tablet_book(id).await;
    };
    let ext = ext.to_ascii_lowercase();
    let key = native_key(uid, book_id, &ext);
    // Not stored (yet): kept, but not listed. The tablet may write the record before its upload
    // ends, and the record need not change again once the file is here: every sync looks again.
    let stored = crate::boox::oss::stored_size(st, &key).await?;
    let at = |k: &str| doc[k].as_i64().unwrap_or(0);
    st.store
        .upsert_tablet_book(&TabletBook {
            doc_id: id.to_owned(),
            book_id: book_id.to_owned(),
            name: name.to_owned(),
            size: stored.unwrap_or(0),
            ext,
            oss_key: key,
            created_at: at("createdAt"),
            updated_at: at("updatedAt"),
            stored: stored.is_some(),
        })
        .await
}
