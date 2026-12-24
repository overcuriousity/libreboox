//! A whole backup and restore: server A's backup restored onto a fresh server B.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../src/gateway/fake.rs"]
mod fake;
mod support;

use std::collections::BTreeMap;
use std::io::Write;
use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use libreboox::app::{AppState, build};
use libreboox::backup::restore::{Applied, apply_pending_with, open_with};
use libreboox::boox::oss;
use libreboox::library::book::{MARKER, metadata_doc, native_key};
use libreboox::library::catalog;
use libreboox::library::mirror::NewBook;
use libreboox::settings::{AiEndpoint, NextcloudAccount, ai_key_id};
use serde_json::{Value, json};
use support::owner::{HOST, ORIGIN, Owner, config_with};
use tower::ServiceExt;

use fake::FakeGateway;

const B_PASSWORD: &str = "server-b-password";

fn epub(tag: &str) -> Vec<u8> {
    let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let o = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    z.start_file("mimetype", o).unwrap();
    z.write_all(b"application/epub+zip").unwrap();
    z.start_file("content.txt", o).unwrap();
    z.write_all(tag.repeat(200).as_bytes()).unwrap();
    z.finish().unwrap().into_inner()
}

fn body(bytes: Vec<u8>) -> impl futures_util::Stream<Item = Result<Bytes, std::io::Error>> {
    futures_util::stream::iter([Ok(Bytes::from(bytes))])
}

/// What server A held, to compare B with.
struct A {
    uid: String,
    book_id: String,
    book: Vec<u8>,
    endpoint: String,
    docs: BTreeMap<String, Value>,
    tablet_books: i64,
    notes: i64,
}

async fn count(pool: &sqlx::SqlitePool, table: &str) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}"))).fetch_one(pool).await.unwrap()
}

/// Server A, seeded, and its backup.
async fn server_a(dir: &Path) -> (A, Vec<u8>) {
    let fake = FakeGateway::start("neocloud").await;
    std::fs::create_dir_all(dir.join("a")).unwrap();
    let o = Owner::with_gateway(&dir.join("a"), &fake.url).await;
    let st = &o.st;
    let uid = st.store.uid().to_owned();

    // An uploaded book.
    let book = epub("restored");
    let NewBook::Added(b) = libreboox::library::upload::upload(st, "Restored.epub", body(book.clone())).await.unwrap()
    else {
        panic!("not added")
    };
    // A template.
    st.templates.put(st, "Week.pdf", body(b"%PDF-1.4\nweek".to_vec())).await.unwrap();
    // An AI endpoint with its key, and a WebDAV account with its password.
    let endpoint = "e1".to_owned();
    st.settings
        .update(&st.store, |i| {
            i.ai.endpoints = vec![AiEndpoint {
                id: endpoint.clone(),
                name: "Lab".into(),
                url: "http://10.0.0.5:8000/v1".parse().unwrap(),
            }];
            i.nextcloud.push(NextcloudAccount {
                id: "nc1".into(),
                label: "Home".into(),
                url: "https://cloud.example.org".parse().unwrap(),
                user: "ann".into(),
            });
        })
        .await
        .unwrap();
    st.store.set_secret(&ai_key_id(&endpoint), "sk-test").await.unwrap();
    st.store.set_secret(&libreboox::webdav::secret_id("nc1"), "app-pw").await.unwrap();
    // What 2026.12.26 stored for its engram integration: address, a prompt it answered, token.
    sqlx::query(
        "UPDATE setting SET value = json_set(value, '$.engram', json('{\"url\":\"https://notes.example.org/\"}'), \
         '$.prompts', json('[{\"name\":\"ask\",\"title\":\"Ask\",\"scene\":\"conversation\",\"template\":\"\",\"kind\":\"engram_ask\"}, \
         {\"name\":\"mine\",\"title\":\"Mine\",\"scene\":\"conversation\",\"template\":\"{text} {notes}\",\"kind\":\"model\"}]')) \
         WHERE key = 'ai'",
    )
    .execute(st.store.pool())
    .await
    .unwrap();
    st.store.set_secret("engram:token", "made-up-token").await.unwrap();
    // Gateway documents: one with an attachment, one tombstone, a notebook, a book the tablet uploaded.
    fake.put_raw(
        "with-attachment",
        json!({"user": uid, "_attachments": {"page.png": {"content_type": "image/png", "digest": "sha1-abc", "data": "aGk="}}}),
    );
    fake.put_raw("gone", json!({"_deleted": true, "user": uid, "dbId": format!("{uid}-")}));
    fake.put_raw("note1", json!({"dbId": format!("{uid}-NOTE_TREE"), "title": "Ideas", "type": 1}));
    let tablet_book = "tb1";
    let tablet_bytes = epub("tablet");
    let tmp = oss::tmp_path(st);
    std::fs::write(&tmp, &tablet_bytes).unwrap();
    oss::store_own_file(st, &native_key(&uid, tablet_book, "epub"), &tmp, "application/epub+zip").await.unwrap();
    let mut record = metadata_doc(
        &uid,
        tablet_book,
        "From the tablet.epub",
        "epub",
        tablet_bytes.len() as u64,
        "fp",
        1_700_000_000_000,
    );
    record.as_object_mut().unwrap().remove(MARKER);
    fake.put_raw(&format!("{uid}#{tablet_book}"), record);
    libreboox::library::tablet_books::sync(st).await.unwrap();
    libreboox::notes::sync(st).await.unwrap();
    // A device.
    sqlx::query("INSERT INTO device (id, channels) VALUES ('dev1', '[]')").execute(st.store.pool()).await.unwrap();

    let res = o.get("/backup/download").await;
    assert_eq!(res.status(), StatusCode::OK);
    let tar = res.into_body().collect().await.unwrap().to_bytes().to_vec();
    let docs = fake.state.lock().unwrap().docs.clone();
    let a = A {
        uid,
        book_id: b.book_id.clone(),
        book,
        endpoint,
        docs,
        tablet_books: count(st.store.pool(), "tablet_book").await,
        notes: count(st.store.pool(), "gateway_note").await,
    };
    assert_eq!((a.tablet_books, a.notes), (1, 1), "A read its feeds");
    (a, tar)
}

/// A fresh server B that took A's backup: upload, start, apply at start, open again.
async fn restored(dir: &Path) -> (A, AppState, axum::Router, FakeGateway) {
    let (a, tar) = server_a(dir).await;
    let fake = FakeGateway::start("neocloud").await;
    let root = dir.join("b");
    std::fs::create_dir_all(&root).unwrap();
    let b = Owner::with_gateway(&root, &fake.url).await;
    let hash = oc_kit::identity::password::hash(B_PASSWORD).unwrap();
    sqlx::query("UPDATE oc_users SET password_hash = ?").bind(hash).execute(b.st.store.pool()).await.unwrap();
    let res = b.upload("/backup/restore/upload", &[("backup.tar", &tar)]).await;
    assert_eq!(res.status(), StatusCode::OK);
    let res = b.post("/backup/restore/start", "name=restore").await;
    assert_eq!(res.status(), StatusCode::OK);
    b.restore_settled().await;
    b.st.store.pool().close().await;

    let cfg = libreboox::config::load(&config_with(&root, &fake.url)).unwrap();
    let applied = apply_pending_with(&cfg, Duration::ZERO).await.unwrap();
    assert!(matches!(applied, Applied::Restored { .. }), "{applied:?}");
    // Before B publishes its own documents at start.
    let docs = fake.state.lock().unwrap().docs.clone();
    assert_eq!(docs.keys().collect::<Vec<_>>(), a.docs.keys().collect::<Vec<_>>(), "the same documents");
    for (id, doc) in &docs {
        let was = &a.docs[id];
        assert_eq!(doc["_rev"], was["_rev"], "{id}");
        assert_eq!(doc["_deleted"], was["_deleted"], "{id}");
        assert_eq!(doc["_attachments"], was["_attachments"], "{id}");
    }
    assert_eq!(docs["gone"]["_deleted"], json!(true));
    assert_eq!(docs["with-attachment"]["_attachments"]["page.png"]["digest"], "sha1-abc");

    let st = open_with(cfg, Duration::ZERO).await.unwrap();
    let app = build(st.clone()).await.unwrap().layer(MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5000))));
    (a, st, app, fake)
}

#[tokio::test]
async fn a_server_restored_from_a_backup_serves_the_same_library_notes_templates_and_ai_settings() {
    let dir = tempfile::tempdir().unwrap();
    let (a, st, app, _fake) = restored(dir.path()).await;
    let pool = st.store.pool();

    assert_eq!(st.store.uid(), a.uid);
    let rows = catalog::page(&st, "", 1, false).await.unwrap().0;
    assert!(rows.iter().any(|r| r.title == "Restored"), "the book is listed: {:?}", rows.len());
    let key = native_key(&a.uid, &a.book_id, "epub");
    assert_eq!(oss::read_key(&st, &key, 1 << 30).await.unwrap().unwrap(), a.book);
    assert!(st.templates.get("Week.pdf").await.unwrap().is_some(), "the template");
    assert_eq!(st.store.secret(&ai_key_id(&a.endpoint)).await.unwrap().as_deref(), Some("sk-test"));
    assert_eq!(st.settings.current().ai.endpoints.len(), 1);
    let prompts: Vec<String> = st.settings.current().ai.prompts.iter().map(|p| p.name.clone()).collect();
    assert_eq!(prompts, ["mine"], "an older backup's engram prompts are dropped");
    assert_eq!(st.store.secret("engram:token").await.unwrap(), None, "and its token");
    assert_eq!(st.store.secret(&libreboox::webdav::secret_id("nc1")).await.unwrap().as_deref(), Some("app-pw"));
    assert_eq!(count(pool, "device").await, 0, "no device of A");
    assert_eq!(count(pool, "gateway_checkpoint").await, 0, "the feeds start over");

    // B's owner signs in with B's password.
    let r = Request::builder()
        .method(Method::POST)
        .uri("/auth/sign-in")
        .header(header::HOST, HOST)
        .header(header::ORIGIN, ORIGIN)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(format!("username=owner&password={B_PASSWORD}&next=/")))
        .unwrap();
    let res = app.oneshot(r).await.unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER, "B's sign-in works after the restore");
}

#[tokio::test]
async fn a_restored_server_rereads_the_feeds_without_duplicates() {
    let dir = tempfile::tempdir().unwrap();
    let (a, st, _app, _fake) = restored(dir.path()).await;
    libreboox::library::tablet_books::sync(&st).await.unwrap();
    libreboox::notes::sync(&st).await.unwrap();
    assert_eq!(count(st.store.pool(), "tablet_book").await, a.tablet_books);
    assert_eq!(count(st.store.pool(), "gateway_note").await, a.notes);
    // A second read changes nothing either.
    libreboox::library::tablet_books::sync(&st).await.unwrap();
    libreboox::notes::sync(&st).await.unwrap();
    assert_eq!(count(st.store.pool(), "tablet_book").await, a.tablet_books);
    assert_eq!(count(st.store.pool(), "gateway_note").await, a.notes);
}
