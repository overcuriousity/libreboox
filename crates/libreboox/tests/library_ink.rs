#![allow(clippy::unwrap_used, clippy::expect_used, clippy::cast_possible_truncation, clippy::cast_sign_loss)]

//! The tablet's handwriting on books: a book's live strokes from the blob store, its ink signature,
//! and the page-name maps from the reading records' changes feed (fake Sync Gateway). Every stroke
//! here is synthetic, built by the small encoder below.

#[path = "../src/gateway/fake.rs"]
mod fake;

use std::io::Write;

use fake::FakeGateway;
use libreboox::app::AppState;
use libreboox::library::ink::{load_ink, sync_note_maps};
use libreboox::store::library::BookRow;
use serde_json::json;

const NOW: i64 = 1_800_000_000;

// ---- A synthetic encoder: shape protos (ReaderShapeDocProto numbering), archives, point files ----

fn varint(o: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        o.push((v as u8) | 0x80);
        v >>= 7;
    }
    o.push(v as u8);
}

fn field_bytes(o: &mut Vec<u8>, num: u64, b: &[u8]) {
    varint(o, num << 3 | 2);
    varint(o, b.len() as u64);
    o.extend_from_slice(b);
}

fn field_varint(o: &mut Vec<u8>, num: u64, v: i64) {
    varint(o, num << 3);
    varint(o, v as u64);
}

struct Shape {
    id: &'static str,
    page_key: &'static str,
    sub_page: &'static str,
    rev: &'static str,
    shape_type: i32,
    created: i64,
    status: Option<i32>,
}

fn shape(id: &'static str, page_key: &'static str, sub_page: &'static str, rev: &'static str) -> Shape {
    Shape { id, page_key, sub_page, rev, shape_type: 2, created: 1000, status: None }
}

fn encode(shapes: &[Shape]) -> Vec<u8> {
    let mut list = Vec::new();
    for s in shapes {
        let mut o = Vec::new();
        field_bytes(&mut o, 1, s.id.as_bytes());
        field_varint(&mut o, 3, s.created);
        field_varint(&mut o, 4, s.created);
        field_bytes(&mut o, 5, s.sub_page.as_bytes());
        field_varint(&mut o, 9, -16_733_441);
        varint(&mut o, 12 << 3 | 5);
        o.extend_from_slice(&2.0f32.to_le_bytes());
        field_varint(&mut o, 15, i64::from(s.shape_type));
        field_bytes(&mut o, 25, s.rev.as_bytes());
        if let Some(st) = s.status {
            field_varint(&mut o, 27, i64::from(st));
        }
        if !s.page_key.is_empty() {
            field_bytes(&mut o, 34, s.page_key.as_bytes());
        }
        field_bytes(&mut list, 1, &o);
    }
    let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    z.start_file("shapes.pb", zip::write::SimpleFileOptions::default()).unwrap();
    z.write_all(&list).unwrap();
    z.finish().unwrap().into_inner()
}

fn points(shapes: &[(&str, &[(f32, f32)])]) -> Vec<u8> {
    let mut o = vec![0u8; 76];
    let mut xref = Vec::new();
    for (id, pts) in shapes {
        let offset = o.len() as u32;
        o.extend_from_slice(&[0; 4]);
        for (x, y) in *pts {
            o.extend_from_slice(&x.to_be_bytes());
            o.extend_from_slice(&y.to_be_bytes());
            o.extend_from_slice(&[0, 1, 0, 9, 0, 0, 0, 0]);
        }
        let mut name = id.as_bytes().to_vec();
        name.resize(36, 0);
        xref.extend_from_slice(&name);
        xref.extend_from_slice(&offset.to_be_bytes());
        xref.extend_from_slice(&(o.len() as u32 - offset).to_be_bytes());
    }
    let at = o.len() as u32;
    o.extend_from_slice(&xref);
    o.extend_from_slice(&at.to_be_bytes());
    o
}

// ---- The app ----

struct T {
    st: AppState,
    gw: FakeGateway,
    _dir: tempfile::TempDir,
}

async fn setup() -> T {
    let gw = FakeGateway::start("neocloud").await;
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("libreboox.toml");
    let toml = format!(
        "public_url = \"https://libreboox.test\"\ndata_dir = {:?}\n[app.gateway]\npublic_url = \"http://127.0.0.1:4984\"\nadmin_url = \"{}\"\n",
        d.path().join("data"),
        gw.url
    );
    std::fs::write(&path, toml).unwrap();
    let mut st = AppState::open(libreboox::config::load(&path).unwrap()).await.unwrap();
    st.store = st.store.clone().with_clock(std::sync::Arc::new(|| NOW));
    for id in ["bk1", "bk2", "bk10"] {
        st.store
            .insert_book(&BookRow {
                book_id: id.into(),
                sha256: format!("sha-{id}"),
                fingerprint: format!("fp-{id}"),
                size: 10,
                ext: "pdf".into(),
                name: format!("{id}.pdf"),
                account: "nc1".into(),
                path: format!("{id}.pdf"),
                state: "published".into(),
                error: None,
                published_at: Some(NOW * 1000),
                created_at: NOW * 1000,
                updated_at: NOW * 1000,
            })
            .await
            .unwrap();
    }
    T { st, gw, _dir: d }
}

impl T {
    /// Stores `bytes` at `<uid>/reader/<book>/<rel>`.
    async fn blob(&self, book: &str, rel: &str, bytes: &[u8]) {
        let key = format!("{}/reader/{book}/{rel}", self.st.store.uid());
        let src = libreboox::boox::oss::tmp_path(&self.st);
        std::fs::write(&src, bytes).unwrap();
        libreboox::boox::oss::store_own_file(&self.st, &key, &src, "application/octet-stream").await.unwrap();
    }

    fn channel(&self) -> String {
        format!("{}-READER_LIBRARY", self.st.store.uid())
    }

    async fn record(&self, id: &str, body: serde_json::Value) {
        let mut doc = json!({"user": self.st.store.uid(), "dbId": self.channel()});
        for (k, v) in body.as_object().unwrap() {
            doc[k] = v.clone();
        }
        self.st.gateway.put_doc(id, &doc).await.unwrap();
    }
}

fn ids(ink: &libreboox::library::ink::Ink) -> Vec<String> {
    let mut v: Vec<String> = ink.strokes.iter().map(|s| s.id.clone()).collect();
    v.sort();
    v
}

// ---- Tests ----

#[tokio::test]
async fn load_ink_filters_unlisted_pages_and_side_notes() {
    let t = setup().await;
    let map = r#"{"data":{"111":["sp-main","sp-side"],"222":["sp2"]}}"#;
    t.st.store.upsert_note_map("bk1", map, 5).await.unwrap();

    let mut eraser = shape("s3", "111", "sp-main", "r1");
    eraser.shape_type = 7;
    let mut removed = shape("s4", "111", "sp-main", "r1");
    removed.status = Some(1);
    let mut marker = shape("s6", "111", "sp-main", "r2");
    marker.shape_type = 15;
    marker.created = 900;
    let page_111 = encode(&[
        shape("s1", "111", "sp-main", "r1"),
        shape("s2", "111", "sp-side", "r1"),
        eraser,
        removed,
        shape("s5", "111", "sp-main", "r1"),
        marker,
    ]);
    t.blob("bk1", "shape/111#r1#1000.zip", &page_111).await;
    t.blob("bk1", "point/111#r1#points", &points(&[("s1", &[(1.0, 2.0), (3.0, 4.0)]), ("s2", &[(5.0, 5.0)])])).await;
    t.blob("bk1", "point/111#r2#points", &points(&[("s6", &[(7.0, 8.0)])])).await;
    // A page the reader no longer lists.
    t.blob("bk1", "shape/333#r9#1000.zip", &encode(&[shape("s7", "333", "x", "r9")])).await;
    t.blob("bk1", "point/333#r9#points", &points(&[("s7", &[(1.0, 1.0)])])).await;
    // No page key in the shape: the archive's is used.
    t.blob("bk1", "shape/222#r3#1000.zip", &encode(&[shape("s8", "", "sp2", "r3")])).await;
    t.blob("bk1", "point/222#r3#points", &points(&[("s8", &[(9.0, 9.0)])])).await;
    // Another book whose id starts the same.
    t.blob("bk10", "shape/111#r1#1000.zip", &encode(&[shape("x1", "111", "sp-main", "r1")])).await;
    t.blob("bk10", "point/111#r1#points", &points(&[("x1", &[(1.0, 1.0)])])).await;

    let (ink, sig) = load_ink(&t.st, "bk1").await.unwrap();
    assert_eq!(ids(&ink), ["s1", "s6", "s8"]);
    assert_eq!((ink.side_notes, ink.other, ink.missing), (1, 1, 1));
    assert_eq!(sig.len(), 64);
    let s1 = ink.strokes.iter().find(|s| s.id == "s1").unwrap();
    assert_eq!(s1.page_key, "111");
    assert_eq!(s1.color_argb, -16_733_441);
    assert!((s1.thickness - 2.0).abs() < f32::EPSILON);
    assert_eq!(s1.shape_type, 2);
    assert_eq!(s1.points.len(), 2);
    assert!((s1.points[1].x - 3.0).abs() < f32::EPSILON && (s1.points[1].pressure - 9.0).abs() < f32::EPSILON);
    assert_eq!(ink.strokes.iter().find(|s| s.id == "s8").unwrap().page_key, "222");
    // Drawing order within a page: the marker was created first.
    let order: Vec<&str> = ink.strokes.iter().map(|s| s.id.as_str()).collect();
    assert!(order.iter().position(|i| *i == "s6") < order.iter().position(|i| *i == "s1"), "{order:?}");

    // Without a known map every page counts, and nothing is a side note.
    t.blob("bk2", "shape/111#r1#1000.zip", &page_111).await;
    t.blob("bk2", "shape/333#r9#1000.zip", &encode(&[shape("s7", "333", "x", "r9")])).await;
    t.blob("bk2", "point/111#r1#points", &points(&[("s1", &[(1.0, 2.0)]), ("s2", &[(5.0, 5.0)])])).await;
    t.blob("bk2", "point/333#r9#points", &points(&[("s7", &[(1.0, 1.0)])])).await;
    let (ink, _) = load_ink(&t.st, "bk2").await.unwrap();
    assert_eq!(ids(&ink), ["s1", "s2", "s7"]);
    assert_eq!((ink.side_notes, ink.other, ink.missing), (0, 1, 2));

    // A book without any ink.
    let (ink, _) = load_ink(&t.st, "nothing").await.unwrap();
    assert!(ink.strokes.is_empty());
}

#[tokio::test]
async fn signature_changes_with_new_shape_blob() {
    let t = setup().await;
    t.blob("bk1", "shape/111#r1#1000.zip", &encode(&[shape("s1", "111", "a", "r1")])).await;
    t.blob("bk1", "point/111#r1#points", &points(&[("s1", &[(1.0, 2.0)])])).await;
    let (_, sig1) = load_ink(&t.st, "bk1").await.unwrap();
    assert_eq!(load_ink(&t.st, "bk1").await.unwrap().1, sig1, "stable");

    // Another book's ink is not this book's.
    t.blob("bk10", "shape/111#r1#2000.zip", &encode(&[shape("s9", "111", "a", "r1")])).await;
    assert_eq!(load_ink(&t.st, "bk1").await.unwrap().1, sig1);

    t.blob("bk1", "shape/111#r1#2000.zip", &encode(&[shape("s2", "111", "a", "r1")])).await;
    let (_, sig2) = load_ink(&t.st, "bk1").await.unwrap();
    assert_ne!(sig2, sig1);

    // Same key, new bytes.
    t.blob("bk1", "point/111#r1#points", &points(&[("s1", &[(1.0, 2.0)]), ("s2", &[(3.0, 3.0)])])).await;
    let (ink, sig3) = load_ink(&t.st, "bk1").await.unwrap();
    assert_ne!(sig3, sig2);
    assert_eq!(ids(&ink), ["s1", "s2"]);

    // The page-name map is part of it.
    t.st.store.upsert_note_map("bk1", r#"{"data":{"111":["a"]}}"#, 1).await.unwrap();
    let (_, sig4) = load_ink(&t.st, "bk1").await.unwrap();
    assert_ne!(sig4, sig3);
}

#[tokio::test]
async fn note_map_from_changes_feed() {
    let t = setup().await;
    let m1 = r#"{"data":{"111":["a"]}}"#;
    t.record(
        "r-1",
        json!({"modeType": 7, "documentId": "bk1", "status": 0, "updatedAt": 100, "readerNotePageNameMap": m1}),
    )
    .await;
    // Not a library book, not modeType 7, a commit, removed, and another channel.
    t.record("r-2", json!({"modeType": 7, "documentId": "elsewhere", "updatedAt": 900, "readerNotePageNameMap": "{}"}))
        .await;
    t.record("r-3", json!({"modeType": 4, "documentId": "bk1", "updatedAt": 900, "readerNotePageNameMap": "{}"})).await;
    t.record(
        "r-4",
        json!({"modeType": 7, "documentId": "bk1", "commitType": 1, "updatedAt": 900, "readerNotePageNameMap": "{}"}),
    )
    .await;
    t.record(
        "r-5",
        json!({"modeType": 7, "documentId": "bk1", "status": 1, "updatedAt": 900, "readerNotePageNameMap": "{}"}),
    )
    .await;
    let other = json!({"user": t.st.store.uid(), "dbId": format!("{}-MESSAGE", t.st.store.uid()),
        "modeType": 7, "documentId": "bk2", "updatedAt": 900, "readerNotePageNameMap": "{}"});
    t.st.gateway.put_doc("r-6", &other).await.unwrap();

    sync_note_maps(&t.st).await.unwrap();
    let got = t.st.store.note_map("bk1").await.unwrap().unwrap();
    assert_eq!((got.map_json.as_str(), got.updated_at), (m1, 100));
    assert!(t.st.store.note_map("bk2").await.unwrap().is_none());
    assert!(t.st.store.note_map("elsewhere").await.unwrap().is_none());
    let since = t.st.store.checkpoint("READER_LIBRARY").await.unwrap().unwrap();
    assert_eq!(since, "5");
    let calls: Vec<String> = t.gw.calls().into_iter().filter(|c| c.contains("/_changes")).collect();
    assert!(calls[0].contains(&format!("channels={}", t.channel())), "{calls:?}");
    assert!(calls[0].contains("filter=sync_gateway/bychannel") && calls[0].contains("include_docs=true"));

    // An older record (updatedAt as a string) does not replace it; a newer one does.
    t.record(
        "r-7",
        json!({"modeType": 7, "documentId": "bk1", "status": "0", "updatedAt": "50", "readerNotePageNameMap": "{}"}),
    )
    .await;
    sync_note_maps(&t.st).await.unwrap();
    assert_eq!(t.st.store.note_map("bk1").await.unwrap().unwrap().map_json, m1);
    let m2 = r#"{"data":{"111":["a"],"222":["b"]}}"#;
    t.record("r-1", json!({"modeType": 7, "documentId": "bk1", "updatedAt": "200", "readerNotePageNameMap": m2})).await;
    t.gw.state.lock().unwrap().calls.clear();
    sync_note_maps(&t.st).await.unwrap();
    let got = t.st.store.note_map("bk1").await.unwrap().unwrap();
    assert_eq!((got.map_json.as_str(), got.updated_at), (m2, 200));
    let calls: Vec<String> = t.gw.calls().into_iter().filter(|c| c.contains("/_changes")).collect();
    assert!(calls[0].contains("since=7"), "{calls:?}");
    assert_eq!(t.st.store.checkpoint("READER_LIBRARY").await.unwrap().unwrap(), "8");
}

/// A book's map is its newest live record's: a record that is removed (status 1), deleted or loses
/// its map gives the map back to the next newest; a record changed with the same updatedAt
/// replaces its map; no live record with a map leaves the book unmapped.
#[tokio::test]
async fn note_map_newest_live_record() {
    let t = setup().await;
    let map = |n: u32| format!(r#"{{"data":{{"{n}":["p"]}}}}"#);
    let rec = |updated: i64, m: Option<String>, status: i64| {
        json!({"modeType": 7, "documentId": "bk1", "status": status, "updatedAt": updated,
               "readerNotePageNameMap": m})
    };
    let got = async || t.st.store.note_map("bk1").await.unwrap().map(|m| m.map_json);
    t.record("ra", rec(100, Some(map(1)), 0)).await;
    t.record("rb", rec(200, Some(map(2)), 0)).await;
    sync_note_maps(&t.st).await.unwrap();
    assert_eq!(got().await, Some(map(2)));

    // The newest is removed: the next one's map.
    t.record("rb", rec(300, Some(map(2)), 1)).await;
    sync_note_maps(&t.st).await.unwrap();
    assert_eq!(got().await, Some(map(1)));

    // The newest has no map: the next one's.
    t.record("rb", rec(400, None, 0)).await;
    sync_note_maps(&t.st).await.unwrap();
    assert_eq!(got().await, Some(map(1)));

    // Same updatedAt, new body: replaced.
    t.record("ra", rec(100, Some(map(3)), 0)).await;
    sync_note_maps(&t.st).await.unwrap();
    assert_eq!(got().await, Some(map(3)));

    // A live newest again, then deleted.
    t.record("rb", rec(500, Some(map(4)), 0)).await;
    sync_note_maps(&t.st).await.unwrap();
    assert_eq!(got().await, Some(map(4)));
    // A tombstone still comes through the channel it was in.
    t.gw.put_raw("rb", json!({"_deleted": true, "dbId": t.channel()}));
    sync_note_maps(&t.st).await.unwrap();
    assert_eq!(got().await, Some(map(3)));

    // The last one removed from the channel: unmapped.
    t.gw.put_raw("ra", json!({"_removed": true, "dbId": t.channel()}));
    sync_note_maps(&t.st).await.unwrap();
    assert_eq!(got().await, None);
}

/// More than one page of changes: each page is asked for from the last one's sequence, the
/// checkpoint follows, and an empty page stops.
#[tokio::test]
async fn changes_feed_pages() {
    let t = setup().await;
    for i in 0..449 {
        t.gw.put_raw(&format!("x{i}"), json!({"user": t.st.store.uid(), "dbId": t.channel(), "modeType": 4}));
    }
    let m = r#"{"data":{"1":["p"]}}"#;
    t.gw.put_raw(
        "r-last",
        json!({"user": t.st.store.uid(), "dbId": t.channel(), "modeType": 7,
        "documentId": "bk1", "updatedAt": 1, "readerNotePageNameMap": m}),
    );
    sync_note_maps(&t.st).await.unwrap();
    assert_eq!(t.st.store.note_map("bk1").await.unwrap().unwrap().map_json, m);
    assert_eq!(t.st.store.checkpoint("READER_LIBRARY").await.unwrap().unwrap(), "450");
    let calls: Vec<String> = t.gw.calls().into_iter().filter(|c| c.contains("/_changes")).collect();
    assert_eq!(calls.len(), 4, "{calls:?}");
    assert!(!calls[0].contains("since="));
    for (c, since) in calls[1..].iter().zip(["since=200", "since=400", "since=450"]) {
        assert!(c.contains(since) && c.contains("limit=200"), "{c}");
    }
}

/// A change that cannot be applied keeps the checkpoint where it was.
#[tokio::test]
async fn checkpoint_kept_when_a_change_fails() {
    let t = setup().await;
    let rec = json!({"modeType": 7, "documentId": "bk1", "updatedAt": 1, "readerNotePageNameMap": "{}"});
    t.record("r-1", rec.clone()).await;
    sync_note_maps(&t.st).await.unwrap();
    assert_eq!(t.st.store.checkpoint("READER_LIBRARY").await.unwrap().unwrap(), "1");
    t.record("r-2", rec).await;
    sqlx::query("DROP TABLE reader_note_map").execute(t.st.store.pool()).await.unwrap();
    assert!(sync_note_maps(&t.st).await.is_err());
    assert_eq!(t.st.store.checkpoint("READER_LIBRARY").await.unwrap().unwrap(), "1");
}

/// A page over the reply limit is asked for again with fewer changes; a single change over it is
/// stepped over, and the changes after it still count.
#[tokio::test]
async fn changes_feed_too_large() {
    let t = setup().await;
    let rec = |book: &str, n: u32| {
        json!({"user": t.st.store.uid(), "dbId": t.channel(), "modeType": 7, "documentId": book,
               "updatedAt": 1, "readerNotePageNameMap": format!(r#"{{"data":{{"{n}":["p"]}}}}"#)})
    };
    t.gw.put_raw("r-1", rec("bk1", 1));
    let mut huge = rec("bk10", 2);
    huge["padding"] = json!("x".repeat(17 << 20));
    t.gw.put_raw("r-2", huge);
    t.gw.put_raw("r-3", rec("bk2", 3));
    sync_note_maps(&t.st).await.unwrap();
    assert!(t.st.store.note_map("bk1").await.unwrap().is_some());
    assert!(t.st.store.note_map("bk10").await.unwrap().is_none(), "skipped");
    assert!(t.st.store.note_map("bk2").await.unwrap().is_some());
    assert_eq!(t.st.store.checkpoint("READER_LIBRARY").await.unwrap().unwrap(), "3");
    let calls: Vec<String> = t.gw.calls().into_iter().filter(|c| c.contains("/_changes")).collect();
    assert!(calls.iter().any(|c| c.contains("include_docs=false") && c.contains("limit=1")), "{calls:?}");
}

/// After a smaller page was read, the next one asks for twice as many again, up to the usual 200.
#[tokio::test]
async fn changes_feed_limit_grows_back() {
    let t = setup().await;
    let big = |n: u32| json!({"user": t.st.store.uid(), "dbId": t.channel(), "modeType": 4, "n": n, "padding": "x".repeat(9 << 20)});
    t.gw.put_raw("big-1", big(1));
    t.gw.put_raw("big-2", big(2));
    for i in 0..10 {
        t.gw.put_raw(&format!("s{i}"), json!({"user": t.st.store.uid(), "dbId": t.channel(), "modeType": 4}));
    }
    sync_note_maps(&t.st).await.unwrap();
    assert_eq!(t.st.store.checkpoint("READER_LIBRARY").await.unwrap().unwrap(), "12");
    let limits: Vec<u32> =
        t.gw.calls()
            .into_iter()
            .filter(|c| c.contains("/_changes"))
            .map(|c| c.split("limit=").nth(1).unwrap().split('&').next().unwrap().parse().unwrap())
            .collect();
    // 200 down to 1 (two 9 MiB records together are too large), then 2, 4, ...
    let one = limits.iter().position(|l| *l == 1).unwrap();
    assert_eq!(limits[one + 1..one + 3], [2, 4], "{limits:?}");
}
