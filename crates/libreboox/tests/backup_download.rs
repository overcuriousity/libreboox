//! The backup download: the page, the archive's content and order, and its failure modes.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../src/gateway/fake.rs"]
mod fake;
mod support;

use std::collections::HashMap;
use std::io::Read;

use axum::http::{StatusCode, header};
use http_body_util::BodyExt;
use libreboox::backup::archive::{Header, Manifest};
use sha2::{Digest, Sha256};
use support::owner::Owner;

use fake::FakeGateway;

/// Seeds a blob, a template, a book row, and one Gateway document.
async fn seed(o: &Owner, fake: &FakeGateway) {
    let p = o.st.store.pool();
    std::fs::create_dir_all(o.data.join("blobs")).unwrap();
    std::fs::create_dir_all(o.data.join("templates")).unwrap();
    std::fs::write(o.data.join("blobs/b1"), b"book bytes").unwrap();
    std::fs::write(o.data.join("templates/t1"), b"png bytes").unwrap();
    sqlx::query("INSERT INTO blob (key, size, file) VALUES ('k', 10, 'b1')").execute(p).await.unwrap();
    sqlx::query("INSERT INTO template_file (name, file, size, md5, uploaded_at) VALUES ('t.png', 't1', 9, 'm', 1)")
        .execute(p)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO library_book (book_id, sha256, fingerprint, size, ext, name, account, path, state, created_at, updated_at) \
         VALUES ('b', 's', 'f', 10, 'epub', 'n', 'a', 'p', 'stored', 1, 1)",
    )
    .execute(p)
    .await
    .unwrap();
    fake.put_raw("doc1", serde_json::json!({"user": "u", "v": 1}));
}

async fn download(o: &Owner) -> Result<Vec<u8>, String> {
    let res = o.get("/backup/download").await;
    assert_eq!(res.status(), StatusCode::OK);
    res.into_body().collect().await.map(|b| b.to_bytes().to_vec()).map_err(|e| e.to_string())
}

#[tokio::test]
async fn the_backup_page_shows_the_download_and_passes_oc_check() {
    let dir = tempfile::tempdir().unwrap();
    let o = Owner::new(dir.path(), true).await;
    let html = o.page("/backup").await;
    assert!(html.contains("Download a backup"));
    assert!(html.contains("href=\"/backup/download\""));
    assert!(html.contains("including AI keys and WebDAV passwords"));
}

#[tokio::test]
async fn a_backup_holds_header_snapshot_documents_files_and_a_manifest_with_hashes() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeGateway::start("neocloud").await;
    let o = Owner::with_gateway(dir.path(), &fake.url).await;
    seed(&o, &fake).await;

    let res = o.get("/backup/download").await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()[header::CONTENT_TYPE], "application/x-tar");
    assert_eq!(res.headers()[header::CACHE_CONTROL], "no-store");
    let disp = res.headers()[header::CONTENT_DISPOSITION].to_str().unwrap().to_owned();
    assert!(disp.starts_with("attachment; filename=\"libreboox-backup-") && disp.ends_with(".tar\""), "{disp}");
    let bytes = res.into_body().collect().await.unwrap().to_bytes();

    let mut names = Vec::new();
    let mut data: HashMap<String, Vec<u8>> = HashMap::new();
    for e in tar::Archive::new(&bytes[..]).entries().unwrap() {
        let mut e = e.unwrap();
        let name = e.path().unwrap().to_string_lossy().into_owned();
        let mut v = Vec::new();
        e.read_to_end(&mut v).unwrap();
        names.push(name.clone());
        data.insert(name, v);
    }
    assert_eq!(
        names,
        [
            "header.json",
            "libreboox.sqlite",
            "gateway/docs.jsonl",
            "files/blobs/b1",
            "files/templates/t1",
            "manifest.json"
        ]
    );
    let header: Header = serde_json::from_slice(&data["header.json"]).unwrap();
    assert_eq!(header.format, 1);
    assert_eq!(header.uid, o.st.store.uid());
    assert_eq!(header.public_url, "https://libreboox.test/");
    let manifest: Manifest = serde_json::from_slice(&data["manifest.json"]).unwrap();
    // The seeded document and libreboox's own startup document.
    assert_eq!((manifest.documents, manifest.books, manifest.templates), (2, 1, 1));
    assert_eq!(manifest.entries.len(), 4);
    for e in &manifest.entries {
        assert_eq!(e.size, data[&e.path].len() as u64, "{}", e.path);
        assert_eq!(e.sha256, hex::encode(Sha256::digest(&data[&e.path])), "{}", e.path);
    }
    let docs = String::from_utf8(data["gateway/docs.jsonl"].clone()).unwrap();
    assert_eq!(docs.lines().count() as u64, manifest.documents);
    assert!(docs.contains("doc1"));
    assert_eq!(data["files/blobs/b1"], b"book bytes");
}

#[tokio::test]
async fn a_missing_blob_file_fails_the_backup_instead_of_skipping_it() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeGateway::start("neocloud").await;
    let o = Owner::with_gateway(dir.path(), &fake.url).await;
    seed(&o, &fake).await;
    std::fs::remove_file(o.data.join("blobs/b1")).unwrap();
    let err = download(&o).await.unwrap_err();
    assert!(!err.is_empty());
    // The lock is free again for the next try.
    assert!(o.st.backup.running.try_lock().is_ok());
}

#[tokio::test]
async fn a_second_download_while_one_runs_answers_409() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeGateway::start("neocloud").await;
    let o = Owner::with_gateway(dir.path(), &fake.url).await;
    let _held = o.st.backup.running.try_lock().unwrap();
    let res = o.get("/backup/download").await;
    assert_eq!(res.status(), StatusCode::CONFLICT);
    let body = support::owner::text(res).await;
    assert!(body.contains("A backup is already running."), "{body}");
}

#[tokio::test]
async fn the_backup_tmp_dir_is_gone_after_the_download() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeGateway::start("neocloud").await;
    let o = Owner::with_gateway(dir.path(), &fake.url).await;
    seed(&o, &fake).await;
    download(&o).await.unwrap();
    let left: Vec<_> = std::fs::read_dir(&o.data)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("backup-tmp-"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

#[tokio::test]
async fn signed_out_the_download_redirects_to_sign_in() {
    let dir = tempfile::tempdir().unwrap();
    let o = Owner::new(dir.path(), false).await;
    let res = o.get("/backup/download").await;
    assert!(res.status().is_redirection(), "{}", res.status());
    assert!(res.headers()[header::LOCATION].to_str().unwrap().starts_with("/auth/sign-in"));
}

#[tokio::test]
async fn the_download_is_not_compressed_even_when_the_browser_accepts_it() {
    use axum::body::Body;
    use axum::http::{Method, Request};
    use tower::ServiceExt;
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeGateway::start("neocloud").await;
    let o = Owner::with_gateway(dir.path(), &fake.url).await;
    let r = o
        .req(Method::GET, "/backup/download")
        .header(header::ACCEPT_ENCODING, "gzip, br")
        .body(Body::empty())
        .map(|r: Request<Body>| r)
        .unwrap();
    let res = o.app.clone().oneshot(r).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let enc = res.headers().get(header::CONTENT_ENCODING).map(|v| v.to_str().unwrap().to_owned());
    assert!(matches!(enc.as_deref(), None | Some("identity")), "{enc:?}");
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(tar::Archive::new(&bytes[..]).entries().unwrap().count(), 4);
}

#[tokio::test]
async fn leftover_backup_tmp_dirs_are_removed_at_start() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir_all(data.join("backup-tmp-old")).unwrap();
    std::fs::write(data.join("backup-tmp-old/libreboox.sqlite"), b"x").unwrap();
    let _o = Owner::new(dir.path(), true).await;
    assert!(!data.join("backup-tmp-old").exists());
}

#[tokio::test]
async fn the_download_asks_the_proxy_not_to_buffer_it() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeGateway::start("neocloud").await;
    let o = Owner::with_gateway(dir.path(), &fake.url).await;
    let res = o.get("/backup/download").await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()["x-accel-buffering"], "no");
}

#[tokio::test]
async fn a_gateway_failure_after_the_headers_ends_the_body_with_an_error_and_frees_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeGateway::start("neocloud").await;
    let o = Owner::with_gateway(dir.path(), &fake.url).await;
    seed(&o, &fake).await;
    fake.set_fail(true);
    // The headers go out before the export: the failure can only end the body.
    let err = download(&o).await.unwrap_err();
    assert!(!err.is_empty());
    assert!(o.st.backup.running.try_lock().is_ok());
    let left = std::fs::read_dir(&o.data)
        .unwrap()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().starts_with("backup-tmp-"));
    assert!(!left, "the temporary directory went with the failure");
}
