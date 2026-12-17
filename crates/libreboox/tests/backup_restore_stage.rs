//! Restore, part 1: an uploaded backup is checked and staged, or refused without a trace.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../src/gateway/fake.rs"]
mod fake;
mod support;

use std::io::Read;

use axum::http::StatusCode;
use http_body_util::BodyExt;
use support::owner::{Owner, text};

use fake::FakeGateway;

const UPLOAD: &str = "/backup/restore/upload";

/// One archive entry as read from a real download.
type Parts = Vec<(String, Vec<u8>)>;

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

/// A valid backup of a seeded server, unpacked.
async fn valid_parts(dir: &std::path::Path) -> Parts {
    let fake = FakeGateway::start("neocloud").await;
    std::fs::create_dir_all(dir.join("src")).unwrap();
    let src = Owner::with_gateway(&dir.join("src"), &fake.url).await;
    seed(&src, &fake).await;
    let res = src.get("/backup/download").await;
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let mut out = Vec::new();
    for e in tar::Archive::new(&bytes[..]).entries().unwrap() {
        let mut e = e.unwrap();
        let name = e.path().unwrap().to_string_lossy().into_owned();
        let mut v = Vec::new();
        e.read_to_end(&mut v).unwrap();
        out.push((name, v));
    }
    out
}

/// A tar entry whose name and type are written as given, which the tar crate's own setters refuse.
fn raw(name: &[u8], kind: u8, link: &[u8], data: &[u8]) -> Vec<u8> {
    let mut h = tar::Header::new_gnu();
    h.set_size(data.len() as u64);
    h.set_mode(0o600);
    h.set_entry_type(tar::EntryType::new(kind));
    {
        let g = h.as_old_mut();
        g.name[..name.len()].copy_from_slice(name);
        g.linkname[..link.len()].copy_from_slice(link);
    }
    h.set_cksum();
    let mut out = h.as_bytes().to_vec();
    out.extend_from_slice(data);
    out.resize(out.len().div_ceil(512) * 512, 0);
    out
}

fn pack(parts: &Parts) -> Vec<u8> {
    let mut out = Vec::new();
    for (n, d) in parts {
        out.extend(raw(n.as_bytes(), b'0', b"", d));
    }
    out.extend(vec![0u8; 1024]);
    out
}

fn with_header(parts: &mut Parts, edit: impl FnOnce(&mut serde_json::Value)) {
    let mut v: serde_json::Value = serde_json::from_slice(&parts[0].1).unwrap();
    edit(&mut v);
    parts[0].1 = serde_json::to_vec(&v).unwrap();
}

async fn send(o: &Owner, tar: &[u8]) -> (StatusCode, String) {
    let res = o.upload(UPLOAD, &[("backup.tar", tar)]).await;
    let status = res.status();
    (status, text(res).await)
}

/// A fresh server in `dir`.
async fn fresh(dir: &std::path::Path) -> Owner {
    std::fs::create_dir_all(dir).unwrap();
    Owner::new(dir, true).await
}

fn restore_dir(o: &Owner) -> std::path::PathBuf {
    o.data.join("restore")
}

#[tokio::test]
async fn a_valid_backup_is_staged_and_summarised() {
    let dir = tempfile::tempdir().unwrap();
    let parts = valid_parts(dir.path()).await;
    let o = fresh(&dir.path().join("dst")).await;
    let (status, html) = send(&o, &pack(&parts)).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("from libreboox.test"), "{html}");
    assert!(html.contains(&format!("libreboox {}", env!("CARGO_PKG_VERSION"))), "{html}");
    assert!(html.contains("1 books, 1 templates, 2 synced documents"), "{html}");
    assert!(html.contains("id=\"backup-restore\""), "{html}");
    assert!(html.contains("Type restore to confirm"), "{html}");
    assert!(html.contains("hx-post=\"/backup/restore/start\""), "{html}");
    assert!(html.contains("hx-post=\"/backup/restore/cancel\""), "{html}");
    let staged = restore_dir(&o).join("staged");
    assert_eq!(std::fs::read(staged.join("files/blobs/b1")).unwrap(), b"book bytes");
    assert!(staged.join("header.json").is_file() && staged.join("manifest.json").is_file());
    assert!(staged.join("libreboox.sqlite").is_file() && staged.join("gateway/docs.jsonl").is_file());
    assert!(!restore_dir(&o).join("upload.tar").exists());
    assert!(o.st.backup.running.try_lock().is_ok(), "the lock is free again");
    let s = libreboox::backup::restore::staged(&o.data).unwrap();
    assert_eq!((s.books, s.templates, s.documents), (1, 1, 2));
}

/// Uploads `parts` and expects a 422 whose message holds `says`, with nothing left to restore.
async fn refused(parts: Parts, says: &str) {
    let dir = tempfile::tempdir().unwrap();
    let o = fresh(dir.path()).await;
    let (status, body) = send(&o, &pack(&parts)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.contains(says), "{body}");
    assert!(!restore_dir(&o).exists(), "nothing stays behind");
    assert!(!dir.path().join("escape").exists());
}

#[tokio::test]
async fn an_entry_with_dot_dot_is_refused_and_nothing_is_written_outside_restore() {
    let dir = tempfile::tempdir().unwrap();
    let mut parts = valid_parts(dir.path()).await;
    parts.insert(1, ("files/blobs/../../../escape".into(), b"x".to_vec()));
    let o = fresh(&dir.path().join("dst")).await;
    let (status, body) = send(&o, &pack(&parts)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.contains("unsafe"), "{body}");
    assert!(!restore_dir(&o).exists());
    for up in [dir.path().join("escape"), dir.path().join("dst/escape"), dir.path().join("dst/data/escape")] {
        assert!(!up.exists(), "{up:?}");
    }
}

#[tokio::test]
async fn an_absolute_path_a_symlink_or_a_hardlink_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let parts = valid_parts(dir.path()).await;
    let head = raw(parts[0].0.as_bytes(), b'0', b"", &parts[0].1);
    for (name, kind, link, says) in [
        (&b"/etc/cron.d/x"[..], b'0', &b""[..], "unsafe"),
        (b"files/blobs/link", b'2', b"/etc/passwd", "other than plain files"),
        (b"files/blobs/hard", b'1', b"libreboox.sqlite", "other than plain files"),
        (b"files/blobs/dir/", b'5', b"", "other than plain files"),
    ] {
        let o = fresh(&dir.path().join(format!("dst{kind}"))).await;
        let mut tar = head.clone();
        tar.extend(raw(name, kind, link, b""));
        tar.extend(vec![0u8; 1024]);
        let (status, body) = send(&o, &tar).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(body.contains(says), "{name:?}: {body}");
        assert!(!restore_dir(&o).exists());
    }
}

#[tokio::test]
async fn an_unknown_entry_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut parts = valid_parts(dir.path()).await;
    parts.insert(1, ("surprise.txt".into(), b"x".to_vec()));
    refused(parts, "not part of a libreboox backup").await;
}

#[tokio::test]
async fn a_changed_byte_fails_the_hash_check() {
    let dir = tempfile::tempdir().unwrap();
    let mut parts = valid_parts(dir.path()).await;
    let blob = parts.iter_mut().find(|(n, _)| n == "files/blobs/b1").unwrap();
    blob.1[0] ^= 1;
    refused(parts, "does not match").await;
}

#[tokio::test]
async fn a_missing_file_fails_the_check() {
    let dir = tempfile::tempdir().unwrap();
    let mut parts = valid_parts(dir.path()).await;
    parts.retain(|(n, _)| n != "files/templates/t1");
    refused(parts, "does not match").await;
}

#[tokio::test]
async fn a_truncated_upload_is_refused_as_incomplete() {
    let dir = tempfile::tempdir().unwrap();
    let parts = valid_parts(dir.path()).await;
    let tar = pack(&parts);
    let o = fresh(&dir.path().join("dst")).await;
    for cut in [tar.len() / 2, tar.len() - 1500] {
        let (status, body) = send(&o, &tar[..cut]).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(body.contains("The upload is incomplete or not a libreboox backup."), "{body}");
        assert!(!restore_dir(&o).exists());
    }
    let (_, body) = send(&o, b"this is not a tar file at all").await;
    assert!(body.contains("incomplete or not a libreboox backup"), "{body}");
}

#[tokio::test]
async fn a_backup_from_a_newer_libreboox_is_refused_with_update_first() {
    let dir = tempfile::tempdir().unwrap();
    let mut parts = valid_parts(dir.path()).await;
    with_header(&mut parts, |v| v["libreboox_version"] = "9999.0.0".into());
    refused(parts, "This backup comes from a newer libreboox (9999.0.0). Update this server first.").await;
}

#[tokio::test]
async fn a_backup_with_an_unknown_format_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut parts = valid_parts(dir.path()).await;
    with_header(&mut parts, |v| v["format"] = 2.into());
    refused(parts, "This backup's format is not known to this libreboox.").await;
}

#[tokio::test]
async fn an_archive_that_does_not_start_with_its_header_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut parts = valid_parts(dir.path()).await;
    parts.swap(0, 1);
    refused(parts, "incomplete or not a libreboox backup").await;
}

#[tokio::test]
async fn a_snapshot_that_is_not_a_database_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut parts = valid_parts(dir.path()).await;
    // The manifest is rebuilt so only the snapshot is wrong.
    let junk = b"not sqlite".to_vec();
    let mut m: serde_json::Value = serde_json::from_slice(&parts.last().unwrap().1).unwrap();
    for e in m["entries"].as_array_mut().unwrap() {
        if e["path"] == "libreboox.sqlite" {
            e["size"] = junk.len().into();
            e["sha256"] = hex::encode(sha2::Sha256::digest(&junk)).into();
        }
    }
    use sha2::Digest;
    parts.last_mut().unwrap().1 = serde_json::to_vec(&m).unwrap();
    parts.iter_mut().find(|(n, _)| n == "libreboox.sqlite").unwrap().1 = junk;
    refused(parts, "incomplete or not a libreboox backup").await;
}

#[tokio::test]
async fn a_staged_backup_is_shown_again_after_a_reload() {
    let dir = tempfile::tempdir().unwrap();
    let parts = valid_parts(dir.path()).await;
    let o = fresh(&dir.path().join("dst")).await;
    let before = o.page("/backup").await;
    assert!(!before.contains("id=\"backup-restore\""));
    assert_eq!(send(&o, &pack(&parts)).await.0, StatusCode::OK);
    let html = o.page("/backup").await;
    assert!(html.contains("1 books, 1 templates, 2 synced documents"), "{html}");
    assert!(html.contains("id=\"backup-restore\""), "{html}");
}

#[tokio::test]
async fn cancel_deletes_the_staged_backup() {
    let dir = tempfile::tempdir().unwrap();
    let parts = valid_parts(dir.path()).await;
    let o = fresh(&dir.path().join("dst")).await;
    assert_eq!(send(&o, &pack(&parts)).await.0, StatusCode::OK);
    std::fs::write(restore_dir(&o).join("done.json"), b"{}").unwrap();
    let html = o.fragment("/backup/restore/cancel", "").await;
    assert!(!html.contains("backup-restore"), "{html}");
    assert!(!restore_dir(&o).join("staged").exists());
    assert!(restore_dir(&o).join("done.json").exists(), "the last result stays");
    assert!(!o.page("/backup").await.contains("id=\"backup-restore\""));
}

#[tokio::test]
async fn an_upload_while_a_backup_runs_answers_409() {
    let dir = tempfile::tempdir().unwrap();
    let parts = valid_parts(dir.path()).await;
    let o = fresh(&dir.path().join("dst")).await;
    let _held = o.st.backup.running.try_lock().unwrap();
    let (status, body) = send(&o, &pack(&parts)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
}

#[tokio::test]
async fn a_second_upload_replaces_the_first() {
    let dir = tempfile::tempdir().unwrap();
    let parts = valid_parts(dir.path()).await;
    let o = fresh(&dir.path().join("dst")).await;
    assert_eq!(send(&o, &pack(&parts)).await.0, StatusCode::OK);
    std::fs::write(restore_dir(&o).join("staged/stale"), b"x").unwrap();
    assert_eq!(send(&o, &pack(&parts)).await.0, StatusCode::OK);
    assert!(!restore_dir(&o).join("staged/stale").exists());
}
