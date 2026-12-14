//! Books a tablet put into the cloud library itself ("upload to cloud"), for the books list of
//! Integrations → Library.
//!
//! The minute tick reads the READER_LIBRARY changes feed (checkpoint `TABLET_BOOKS`) and keeps the
//! records `<uid>#<id>` that are not libreboox's (no `librebooxBook` marker and an id libreboox
//! never published) and have `status` 0; one is listed once the book's file is stored in libreboox
//! at its native key (checked again every tick), with its `hashTag` and the SHA-256 of the stored
//! file, so the same bytes are not added again. A deleted record, or one whose `status` is no
//! longer 0, leaves the list.
//!
//! A record of libreboox's whose `status` is no longer 0, or that was deleted, asks for its book's
//! Delete (owner decision 2026-12-14: deleted on the tablet is deleted on libreboox), which the
//! minute tick runs (`library::removal`). A book the tablet uploaded and then deleted loses its
//! objects in libreboox's store. Nothing is written to Sync Gateway.

use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

use super::book::{MARKER, native_key};
use crate::app::AppState;
use crate::error::Error;
use crate::gateway::Changes;
use crate::store::library::TabletBook;

/// The checkpoint of the READER_LIBRARY feed read here.
pub const FEED: &str = "TABLET_BOOKS";
/// Records read per request.
const PAGE: u32 = 500;

/// Reads the READER_LIBRARY changes since the last call into `tablet_book` and the books' tablet
/// state, under the mirror's work lock; then hashes newly stored tablet books. An `Err` (Sync
/// Gateway cannot be read) leaves the list and the checkpoint as they were.
pub async fn sync(st: &AppState) -> Result<(), Error> {
    {
        let _w = st.library.lock().await;
        read_changes(st).await?;
    }
    hash_stored(st).await
}

async fn read_changes(st: &AppState) -> Result<(), Error> {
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
    let live = !gone && doc["status"].as_i64() == Some(0);
    let ours = doc.get(MARKER).is_some()
        || st.store.is_own_book(book_id).await?
        || st.store.book_by_id(book_id).await?.is_some();
    if ours {
        st.store.forget_tablet_book(id).await?;
        // Deleted on the tablet: deleted here too, at the next minute's tick. libreboox's own
        // removal writes `status` 1 under the work lock and forgets the book before this reads it.
        if !live && st.store.book_by_id(book_id).await?.is_some() {
            st.store.request_tablet_deletion(book_id, st.store.now().saturating_mul(1000)).await?;
        }
        return Ok(());
    }
    if !live {
        // A book the tablet uploaded and then deleted: its objects in libreboox's store go too.
        if st.store.tablet_book(book_id).await?.is_some() {
            crate::boox::oss::delete_own_prefix(st, &format!("{uid}/reader/{book_id}/")).await?;
        }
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
            hash_tag: doc["hashTag"].as_str().filter(|t| !t.is_empty()).map(str::to_owned),
        })
        .await
}

/// The SHA-256 of every stored tablet book that has none yet, read from libreboox's copy. Then
/// WebDAV files skipped because a tablet book had their bytes are read again where that book is
/// gone.
async fn hash_stored(st: &AppState) -> Result<(), Error> {
    for (doc_id, key) in st.store.tablet_books_without_hash().await? {
        let Some((mut file, _, _)) = crate::boox::oss::open_own(st, &key).await? else {
            continue;
        };
        let mut sha = Sha256::new();
        let mut buf = vec![0u8; 1 << 16];
        loop {
            let n = file.read(&mut buf).await.map_err(oc_kit::OcError::internal)?;
            if n == 0 {
                break;
            }
            sha.update(&buf[..n]);
        }
        st.store.set_tablet_book_hash(&doc_id, &hex::encode(sha.finalize())).await?;
    }
    st.store.forget_files_of_gone_tablet_books().await
}
