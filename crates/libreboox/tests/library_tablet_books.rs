#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Books a tablet put into the cloud library itself ("upload to cloud"): listed in the books
//! catalog from the READER_LIBRARY changes feed, against the fake Sync Gateway.

#[path = "../src/gateway/fake.rs"]
mod fake;

use std::io::Write;

use axum::body::Bytes;
use fake::FakeGateway;
use libreboox::app::AppState;
use libreboox::boox::oss;
use libreboox::library::book::{MARKER, metadata_doc, native_key};
use libreboox::library::catalog::{self, Source};
use libreboox::library::tablet_books;
use serde_json::json;

const HOST: &str = "libreboox.test";

async fn setup() -> (AppState, FakeGateway, tempfile::TempDir) {
    let gw = FakeGateway::start("neocloud").await;
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("libreboox.toml");
    let toml = format!(
        "public_url = \"https://{HOST}\"\ndata_dir = {:?}\n[app.gateway]\npublic_url = \"http://127.0.0.1:4984\"\nadmin_url = \"{}\"\n",
        d.path().join("data"),
        gw.url
    );
    std::fs::write(&path, toml).unwrap();
    let st = AppState::open(libreboox::config::load(&path).unwrap()).await.unwrap();
    (st, gw, d)
}

fn epub(tag: &str) -> Vec<u8> {
    let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let o = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    z.start_file("mimetype", o).unwrap();
    z.write_all(b"application/epub+zip").unwrap();
    z.start_file("content.txt", o).unwrap();
    z.write_all(tag.repeat(200).as_bytes()).unwrap();
    z.finish().unwrap().into_inner()
}

async fn store_blob(st: &AppState, key: &str, bytes: &[u8]) {
    let tmp = oss::tmp_path(st);
    std::fs::write(&tmp, bytes).unwrap();
    oss::store_own_file(st, key, &tmp, "application/epub+zip").await.unwrap();
}

/// A READER_LIBRARY record as the tablet writes it: libreboox's shape without its marker.
fn tablet_record(uid: &str, book: &str, name: &str, size: u64) -> serde_json::Value {
    let mut doc = metadata_doc(uid, book, name, "epub", size, "fp-tablet", 1_700_000_000_000);
    doc.as_object_mut().unwrap().remove(MARKER);
    doc
}

#[tokio::test]
async fn tablet_record_with_blob_is_listed_and_dropped_on_delete() {
    let (st, gw, _d) = setup().await;
    let uid = st.store.uid().to_owned();
    let bytes = epub("tablet");
    let book = "0123456789abcdef0123456789abcdef";
    store_blob(&st, &native_key(&uid, book, "epub"), &bytes).await;
    gw.put_raw(&format!("{uid}#{book}"), tablet_record(&uid, book, "From the tablet.epub", bytes.len() as u64));
    // A record whose file is not in libreboox's store (a local book) is not listed.
    let local = "fedcba9876543210fedcba9876543210";
    gw.put_raw(&format!("{uid}#{local}"), tablet_record(&uid, local, "Only on the tablet.epub", 10));
    // A book libreboox published is listed as its own, never as the tablet's.
    let up = libreboox::library::upload::upload(
        &st,
        "Uploaded.epub",
        futures_util::stream::iter([Ok::<_, std::io::Error>(Bytes::from(epub("mine")))]),
    )
    .await
    .unwrap();
    assert!(matches!(up, libreboox::library::mirror::NewBook::Added(_)));

    tablet_books::sync(&st).await.unwrap();
    let rows = catalog::page(&st, "", 1, false).await.unwrap().0;
    let tablet: Vec<_> = rows.iter().filter(|r| r.source == Source::Tablet).collect();
    assert_eq!(tablet.len(), 1, "{rows:?}");
    assert_eq!(tablet[0].name, "From the tablet.epub");
    assert_eq!(tablet[0].title, "From the tablet");
    assert_eq!(tablet[0].size, bytes.len() as i64);
    assert_eq!(rows.iter().filter(|r| r.source == Source::Upload).count(), 1);
    assert_eq!(catalog::page(&st, "tablet", 1, false).await.unwrap().1, 1, "searchable");

    // Moved to the tablet's trash (status 1): still listed, as in the tablet's trash.
    let mut doc = gw.doc(&format!("{uid}#{book}")).unwrap();
    doc["status"] = json!(1);
    gw.put_raw(&format!("{uid}#{book}"), doc);
    tablet_books::sync(&st).await.unwrap();
    let rows = catalog::page(&st, "", 1, false).await.unwrap().0;
    let tablet: Vec<_> = rows.iter().filter(|r| r.source == Source::Tablet).collect();
    assert_eq!(tablet.len(), 1, "{rows:?}");
    assert_eq!(tablet[0].state, catalog::TABLET_TRASH);
    // Deleted for good there: gone from the list after the next sync.
    gw.put_raw(&format!("{uid}#{book}"), json!({"_deleted": true, "dbId": format!("{uid}-READER_LIBRARY")}));
    tablet_books::sync(&st).await.unwrap();
    let rows = catalog::page(&st, "", 1, false).await.unwrap().0;
    assert!(rows.iter().all(|r| r.source != Source::Tablet), "{rows:?}");
    // A sync with nothing new changes nothing.
    tablet_books::sync(&st).await.unwrap();
    assert_eq!(catalog::page(&st, "", 1, false).await.unwrap().1, 1);
}

#[tokio::test]
async fn deleted_tablet_record_is_dropped() {
    let (st, gw, _d) = setup().await;
    let uid = st.store.uid().to_owned();
    let book = "00112233445566778899aabbccddeeff";
    store_blob(&st, &native_key(&uid, book, "epub"), &epub("d")).await;
    gw.put_raw(&format!("{uid}#{book}"), tablet_record(&uid, book, "Doomed.epub", 5));
    tablet_books::sync(&st).await.unwrap();
    assert_eq!(catalog::page(&st, "", 1, false).await.unwrap().1, 1);
    gw.put_raw(&format!("{uid}#{book}"), json!({"_deleted": true, "dbId": format!("{uid}-READER_LIBRARY")}));
    tablet_books::sync(&st).await.unwrap();
    assert_eq!(catalog::page(&st, "", 1, false).await.unwrap().1, 0);
    // Sync Gateway down: an error, and the list stays as it was.
    gw.set_fail(true);
    assert!(tablet_books::sync(&st).await.is_err());
}

#[tokio::test]
async fn record_seen_before_its_file_is_listed_once_the_file_arrives() {
    let (st, gw, _d) = setup().await;
    let uid = st.store.uid().to_owned();
    let book = "aabbccddeeff00112233445566778899";
    let bytes = epub("late");
    gw.put_raw(&format!("{uid}#{book}"), tablet_record(&uid, book, "Late.epub", bytes.len() as u64));
    tablet_books::sync(&st).await.unwrap();
    assert_eq!(catalog::page(&st, "", 1, false).await.unwrap().1, 0, "no file yet");
    // The upload finishes after the record was read; the record itself does not change.
    store_blob(&st, &native_key(&uid, book, "epub"), &bytes).await;
    tablet_books::sync(&st).await.unwrap();
    let (rows, total) = catalog::page(&st, "", 1, false).await.unwrap();
    assert_eq!(total, 1);
    assert_eq!(rows[0].size, bytes.len() as i64);
}
