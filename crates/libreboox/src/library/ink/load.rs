//! A book's live strokes from the blob store, and the page-name maps from the tablet's reading
//! records. Mirrors Alexandria's `readerInk` and `readerNotePages` (`boox/reader_notes.go`).

use std::collections::{BTreeMap, HashMap};

use oc_kit::OcError;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::point::{TinyPoint, parse_point_file};
use super::shape::decode_shapes;
use crate::app::AppState;
use crate::boox::oss::{self, ObjectInfo};
use crate::error::Error;
use crate::gateway::Changes;

/// Objects under a book's `shape/` and `point/` together.
const OBJECTS_MAX: usize = 20_000;
/// One shape archive or point file.
const BLOB_MAX: u64 = 32 << 20;
/// Everything one load reads.
const LOADED_MAX: u64 = 128 << 20;
/// The checkpoint of the reading records' changes feed.
pub const FEED: &str = "READER_LIBRARY";
/// Changes read per call, and calls per sync.
const PAGE: u32 = 200;
const PAGES_MAX: usize = 1000;

/// One live pen stroke on a page itself.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Stroke {
    /// The shape's uniqueId.
    pub id: String,
    pub page_key: String,
    pub color_argb: i32,
    pub thickness: f32,
    pub shape_type: i32,
    pub points: Vec<TinyPoint>,
}

/// A book's drawable strokes in drawing order, plus what was left out: strokes on side-note pages,
/// other shapes (erasers, text, geometric shapes), and pen strokes without points.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Ink {
    pub strokes: Vec<Stroke>,
    pub side_notes: usize,
    pub other: usize,
    pub missing: usize,
}

/// What a book's ink signature is taken from: the objects under `<uid>/reader/<book>/shape/` and
/// `point/` (keys relative to `<uid>/reader/<book>/`) and the page-name map JSON. Nothing is read
/// from the objects themselves until [`decode_ink`].
#[derive(Debug, Clone)]
pub struct InkListing {
    prefix: String,
    objects: Vec<ObjectInfo>,
    map_json: String,
}

impl InkListing {
    /// Whether any shape archive is listed: without one there is no stroke, and nothing to decode.
    pub fn has_shapes(&self) -> bool {
        self.objects.iter().any(|o| o.size > 0 && o.key.starts_with("shape/") && o.key.ends_with(".zip"))
    }
}

/// The book's live strokes and its ink signature ([`ink_signature`], then [`decode_ink`]).
pub async fn load_ink(st: &AppState, book_id: &str) -> Result<(Ink, String), Error> {
    let (listing, sig) = ink_signature(st, book_id).await?;
    Ok((decode_ink(st, &listing).await?, sig))
}

/// The book's ink signature: SHA-256 over the sorted `(key, md5)` of every object under
/// `<uid>/reader/<book>/shape/` and `point/`, plus the page-name map JSON. Only lists the objects;
/// the listing is what [`decode_ink`] reads the strokes from.
pub async fn ink_signature(st: &AppState, book_id: &str) -> Result<(InkListing, String), Error> {
    if book_id.is_empty() || book_id.contains(['/', '\\']) || book_id == "." || book_id == ".." {
        return Err(OcError::internal("invalid book id").into());
    }
    let map_json = st.store.note_map(book_id).await?.map(|m| m.map_json).unwrap_or_default();
    let prefix = format!("{}/reader/{book_id}/", st.store.uid());
    let mut objects = oss::list_prefix(st, &format!("{prefix}shape/"), OBJECTS_MAX + 1).await?;
    if objects.len() <= OBJECTS_MAX {
        let room = OBJECTS_MAX + 1 - objects.len();
        objects.extend(oss::list_prefix(st, &format!("{prefix}point/"), room).await?);
    }
    if objects.len() > OBJECTS_MAX {
        return Err(OcError::internal("book exceeds the handwriting object limit").into());
    }
    for o in &mut objects {
        o.key = o.key[prefix.len()..].to_owned();
    }
    let sig = signature(&objects, &map_json);
    Ok((InkListing { prefix, objects, map_json }, sig))
}

/// The live strokes of a listing from [`ink_signature`].
///
/// As Alexandria's `readerInk`: archives of pages the map does not list are skipped (every page
/// counts when no map is known); each stroke's newest record wins; removed strokes are dropped;
/// strokes off the first sub-page are side notes; only pen types are drawn; a stroke without points
/// is missing. Strokes come page by page (page key order), each page in drawing order.
pub async fn decode_ink(st: &AppState, listing: &InkListing) -> Result<Ink, Error> {
    let pages = parse_map(&listing.map_json);
    let assets: HashMap<&str, &ObjectInfo> =
        listing.objects.iter().filter(|o| o.size > 0).map(|o| (o.key.as_str(), o)).collect();
    let mut archives: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for o in assets.values() {
        if let Some(name) = o.key.strip_prefix("shape/")
            && name.ends_with(".zip")
        {
            let key = name.split('#').next().unwrap_or(name);
            archives.entry(key).or_default().push(&o.key);
        }
    }
    let mut loader = Loader { st, prefix: &listing.prefix, assets: &assets, total: 0 };
    let mut ink = Ink::default();
    for (key, mut names) in archives {
        let sub_pages = match &pages {
            Some(p) => match p.get(key) {
                Some(s) => s.as_slice(),
                None => continue, // a page the reader no longer lists
            },
            None => &[],
        };
        names.sort_unstable();
        let mut raw = Vec::with_capacity(names.len());
        for name in names {
            raw.push(loader.load(name).await?);
        }
        let mut points: HashMap<String, HashMap<String, Vec<TinyPoint>>> = HashMap::new();
        for sh in decode_shapes(&raw)? {
            if sh.status != 0 {
                continue;
            }
            if sub_pages.first().is_some_and(|first| sh.sub_page != *first) {
                ink.side_notes += 1;
                continue;
            }
            if !sh.pen() {
                ink.other += 1;
                continue;
            }
            if !points.contains_key(&sh.revision_id) {
                let name = format!("point/{key}#{}#points", sh.revision_id);
                let parsed = match loader.load(&name).await {
                    Ok(b) => parse_point_file(&b).unwrap_or_default(),
                    Err(_) => HashMap::new(),
                };
                points.insert(sh.revision_id.clone(), parsed);
            }
            let pts = points.get(&sh.revision_id).and_then(|p| p.get(&sh.unique_id)).cloned().unwrap_or_default();
            if pts.is_empty() {
                ink.missing += 1;
                continue;
            }
            let page_key = if sh.page_key.is_empty() { key.to_owned() } else { sh.page_key };
            ink.strokes.push(Stroke {
                id: sh.unique_id,
                page_key,
                color_argb: sh.color,
                thickness: sh.thickness,
                shape_type: sh.shape_type,
                points: pts,
            });
        }
    }
    Ok(ink)
}

/// The page-name map's pages: each key's sub-pages, the first being the page itself (a null list is
/// an empty one). `None` when no usable map is known.
fn parse_map(json: &str) -> Option<HashMap<String, Vec<String>>> {
    #[derive(serde::Deserialize)]
    struct Map {
        data: Option<HashMap<String, Option<Vec<String>>>>,
    }
    let data = serde_json::from_str::<Map>(json).ok()?.data?;
    Some(data.into_iter().map(|(k, v)| (k, v.unwrap_or_default())).collect())
}

fn signature(objects: &[ObjectInfo], map_json: &str) -> String {
    let mut sorted: Vec<(&str, &str)> = objects.iter().map(|o| (o.key.as_str(), o.md5.as_str())).collect();
    sorted.sort_unstable();
    let mut h = Sha256::new();
    h.update(b"libreboox-ink-v1\0");
    for (key, md5) in sorted {
        h.update(key.as_bytes());
        h.update(b"\0");
        h.update(md5.as_bytes());
        h.update(b"\n");
    }
    h.update(b"\0map\0");
    h.update(map_json.as_bytes());
    hex::encode(h.finalize())
}

/// Reads listed objects within the per-object and per-load limits.
struct Loader<'a> {
    st: &'a AppState,
    prefix: &'a str,
    assets: &'a HashMap<&'a str, &'a ObjectInfo>,
    total: u64,
}

impl Loader<'_> {
    async fn load(&mut self, name: &str) -> Result<Vec<u8>, Error> {
        let Some(o) = self.assets.get(name) else {
            return Err(OcError::internal("handwriting object unavailable").into());
        };
        let size = u64::try_from(o.size).unwrap_or(u64::MAX);
        if size > BLOB_MAX || self.total.saturating_add(size) > LOADED_MAX {
            return Err(OcError::internal("handwriting exceeds the read limit").into());
        }
        self.total += size;
        oss::read_key(self.st, &format!("{}{name}", self.prefix), BLOB_MAX)
            .await?
            .ok_or_else(|| OcError::internal("handwriting object unavailable").into())
    }
}

/// Reads the reading records' changes (`<uid>-READER_LIBRARY`) since the stored checkpoint and
/// keeps, per library book, every live reading record with a page-name map (modeType 7, status 0,
/// no `commitType`, not deleted); the book's map is its newest record's ([`apply_record`]). The
/// checkpoint is stored after each page of changes, never past a change that could not be applied.
/// A page over Sync Gateway's reply limit is asked for again with half as many changes (each page
/// that goes through doubles the number again, up to the usual one); a single change over it is
/// stepped over with a warning.
pub async fn sync_note_maps(st: &AppState) -> Result<(), Error> {
    let channel = format!("{}-READER_LIBRARY", st.store.uid());
    let mut since = st.store.checkpoint(FEED).await?.unwrap_or_default();
    let mut limit = PAGE;
    for _ in 0..PAGES_MAX {
        let last = match st.gateway.changes(&channel, &since, limit).await? {
            Changes::Page(docs, last) => {
                for doc in &docs {
                    apply_record(st, doc).await?;
                }
                // A smaller page went through: the next one may be larger again.
                limit = limit.saturating_mul(2).min(PAGE);
                last
            }
            Changes::TooLarge if limit > 1 => {
                limit /= 2;
                continue;
            }
            Changes::TooLarge => {
                tracing::warn!("Write-back: a reading record is too large to read; it is skipped");
                limit = PAGE;
                st.gateway.changes_skip(&channel, &since).await?
            }
        };
        if last == since || last.is_empty() {
            break;
        }
        st.store.set_checkpoint(FEED, &last).await?;
        since = last;
    }
    Ok(())
}

/// One change of the reading records. A live record (modeType 7, status 0 or none, no
/// `commitType`) of a library book with a page-name map is stored under its document id; any other
/// change of a stored record (deleted, removed from the channel, another status, no map) forgets
/// it. Either way the book's map becomes its newest remaining record's (the smallest document id
/// on a tie), or none: a record changed with the same `updatedAt` replaces its old map, and a
/// record that stops being live gives the map back to the next newest one.
async fn apply_record(st: &AppState, doc: &Value) -> Result<(), Error> {
    let Some(id) = doc["_id"].as_str().filter(|i| !i.is_empty()) else {
        return Ok(());
    };
    let live = doc.get("_deleted").and_then(Value::as_bool) != Some(true)
        && doc.get("_removed").and_then(Value::as_bool) != Some(true)
        && number(&doc["modeType"]) == Some(7)
        && doc.get("commitType").is_none()
        && (doc["status"].is_null() || number(&doc["status"]) == Some(0));
    let book = doc["documentId"].as_str().filter(|b| !b.is_empty());
    let map_json = match &doc["readerNotePageNameMap"] {
        Value::String(s) => Some(s.clone()),
        v @ Value::Object(_) => Some(v.to_string()),
        _ => None,
    };
    let (true, Some(book), Some(map_json)) = (live, book, map_json) else {
        return st.store.drop_note_record(id).await;
    };
    if st.store.ink_state(book).await?.is_none() {
        return st.store.drop_note_record(id).await;
    }
    // An updatedAt that is not a number of up to 15 digits counts as 0.
    let updated = match &doc["updatedAt"] {
        Value::Number(n) => n.as_i64().unwrap_or(0),
        Value::String(s) if (1..=15).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()) => {
            s.parse().unwrap_or(0)
        }
        _ => 0,
    };
    st.store.put_note_record(id, book, updated, &map_json).await
}

/// A JSON number or a string of digits.
fn number(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// A page whose sub-page list is null has no sub-pages; the other pages keep theirs.
    #[test]
    fn map_with_null_sub_pages() {
        let map = parse_map(r#"{"data":{"1":["a","b"],"2":null}}"#).unwrap();
        assert_eq!(map["1"], ["a", "b"]);
        assert!(map["2"].is_empty());
        assert!(parse_map("").is_none());
        assert!(parse_map(r#"{"data":null}"#).is_none());
    }
}
