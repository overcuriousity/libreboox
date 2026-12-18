//! Restore, part 3: at start, the staged backup takes the place of the database and files, the
//! server keeps its own sign-in, and a failure puts everything back.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../src/gateway/fake.rs"]
mod fake;
mod support;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::extract::connect_info::MockConnectInfo;
use axum::http::StatusCode;
use http_body_util::BodyExt;
use libreboox::app::{AppState, build};
use libreboox::backup::restore::{Applied, apply_pending_with, open_with, outcome};
use libreboox::config::Config;
use serde_json::json;
use support::owner::{Owner, config_with, text};

use fake::FakeGateway;

const UPLOAD: &str = "/backup/restore/upload";
const B_PASSWORD: &str = "server-b-password";

/// Server A with a secret, a blob and `doc1`; its backup.
async fn backup_of_a(dir: &Path) -> (Vec<u8>, String) {
    let fake = FakeGateway::start("neocloud").await;
    std::fs::create_dir_all(dir.join("a")).unwrap();
    let a = Owner::with_gateway(&dir.join("a"), &fake.url).await;
    a.st.store.set_secret("ai:key:e1", "sk-from-a").await.unwrap();
    std::fs::create_dir_all(a.data.join("blobs")).unwrap();
    std::fs::write(a.data.join("blobs/a1"), b"bytes of a").unwrap();
    sqlx::query("INSERT INTO blob (key, size, file) VALUES ('ka', 10, 'a1')").execute(a.st.store.pool()).await.unwrap();
    fake.put_raw("doc1", json!({"user": "u", "v": 1}));
    let res = a.get("/backup/download").await;
    assert_eq!(res.status(), StatusCode::OK);
    (res.into_body().collect().await.unwrap().to_bytes().to_vec(), a.st.store.uid().to_owned())
}

/// Server B in `dir/b`: `old` in its Gateway, a blob of its own, its owner's password set to
/// [`B_PASSWORD`], and A's backup staged (not started).
struct B {
    o: Owner,
    fake: FakeGateway,
    cfg: Config,
    uid_a: String,
}

async fn server_b(dir: &Path) -> B {
    let (tar, uid_a) = backup_of_a(dir).await;
    let fake = FakeGateway::start("neocloud").await;
    fake.put_raw("old", json!({"user": "u", "v": 0}));
    let root = dir.join("b");
    std::fs::create_dir_all(&root).unwrap();
    let o = Owner::with_gateway(&root, &fake.url).await;
    let hash = oc_kit::identity::password::hash(B_PASSWORD).unwrap();
    sqlx::query("UPDATE oc_users SET password_hash = ?").bind(hash).execute(o.st.store.pool()).await.unwrap();
    std::fs::create_dir_all(o.data.join("blobs")).unwrap();
    std::fs::write(o.data.join("blobs/b1"), b"bytes of b").unwrap();
    sqlx::query("INSERT INTO blob (key, size, file) VALUES ('kb', 10, 'b1')").execute(o.st.store.pool()).await.unwrap();
    let res = o.upload(UPLOAD, &[("backup.tar", &tar)]).await;
    assert_eq!(res.status(), StatusCode::OK);
    let cfg = libreboox::config::load(&config_with(&root, &fake.url)).unwrap();
    B { o, fake, cfg, uid_a }
}

impl B {
    /// Starts the restore (the Gateway swap and `ready`), as the page does.
    async fn start(&self) {
        let res = self.o.post("/backup/restore/start", "name=restore").await;
        assert_eq!(res.status(), StatusCode::OK);
        self.o.restore_settled().await;
        assert!(self.restore().join("ready").is_file());
    }

    /// The process exits: its database connections close.
    async fn stop(&self) {
        self.o.st.store.pool().close().await;
    }

    fn restore(&self) -> PathBuf {
        self.o.data.join("restore")
    }

    /// The test documents in the fake (a server also writes its own `q_<uid>-...` documents).
    fn ids(&self) -> Vec<String> {
        self.fake.state.lock().unwrap().docs.keys().filter(|k| !k.starts_with("q_")).cloned().collect()
    }

    /// The server started again, with the same browser session.
    async fn reopen(&self) -> Owner {
        let st = AppState::open(self.cfg.clone()).await.unwrap();
        let app = build(st.clone()).await.unwrap().layer(MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5000))));
        Owner { app, st, now: self.o.now.clone(), data: self.o.data.clone(), cookie: self.o.cookie.clone() }
    }
}

async fn owner_hash(pool: &sqlx::SqlitePool) -> String {
    sqlx::query_scalar("SELECT password_hash FROM oc_users WHERE username = 'owner'").fetch_one(pool).await.unwrap()
}

#[tokio::test]
async fn apply_pending_swaps_in_the_backup_and_keeps_this_servers_sign_in() {
    let dir = tempfile::tempdir().unwrap();
    let b = server_b(dir.path()).await;
    let uid_b = b.o.st.store.uid().to_owned();
    assert_ne!(uid_b, b.uid_a);
    b.start().await;
    b.stop().await;

    let applied = apply_pending_with(&b.cfg, Duration::ZERO).await.unwrap();
    let Applied::Restored { created_at } = applied else { panic!("{applied:?}") };
    assert!(created_at > 0);
    // Not final until the restored data opened: the way back is kept.
    for kept in ["applied", "ready", "previous", "previous-gateway.jsonl"] {
        assert!(b.restore().join(kept).exists(), "{kept}");
    }
    let st = open_with(b.cfg.clone(), Duration::ZERO).await.unwrap();
    assert_eq!(st.store.uid(), b.uid_a);

    let r = b.reopen().await;
    assert_eq!(r.st.store.uid(), b.uid_a, "the backup's identity");
    assert!(oc_kit::identity::password::verify(B_PASSWORD, &owner_hash(r.st.store.pool()).await));
    assert_eq!(r.st.store.secret("ai:key:e1").await.unwrap().as_deref(), Some("sk-from-a"));
    assert_eq!(std::fs::read(r.data.join("blobs/a1")).unwrap(), b"bytes of a");
    assert!(!r.data.join("blobs/b1").exists(), "this server's files went with its database");
    assert_eq!(b.ids(), ["doc1"]);
    let restore = b.restore();
    for gone in ["ready", "staged", "previous", "previous-gateway.jsonl", "applied"] {
        assert!(!restore.join(gone).exists(), "{gone}");
    }
    let done: serde_json::Value = serde_json::from_slice(&std::fs::read(restore.join("done.json")).unwrap()).unwrap();
    assert_eq!(done, json!({"created_at": created_at, "public_url_changed": false}));
    assert_eq!(outcome(&r.data), Applied::Restored { created_at });

    // The owner's session was carried too: the page answers, with the result.
    let html = r.page("/backup").await;
    assert!(html.contains("Restored the backup of "), "{html}");
    assert!(
        html.contains(
            "On the tablet, open the libreboox app and press Unenroll, then set it up again: Devices, Set up tablet."
        ),
        "{html}"
    );
    assert!(html.contains("hx-post=\"/backup/restore/dismiss\""), "{html}");
}

#[tokio::test]
async fn an_older_backup_is_migrated_forward() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeGateway::start("neocloud").await;
    std::fs::create_dir_all(dir.path().join("b")).unwrap();
    let o = Owner::with_gateway(&dir.path().join("b"), &fake.url).await;
    o.st.store.pool().close().await;

    // A snapshot made by a libreboox without the newest migration.
    let staged = o.data.join("restore/staged");
    std::fs::create_dir_all(staged.join("gateway")).unwrap();
    let older = dir.path().join("older");
    let migrations = dir.path().join("older-migrations");
    std::fs::create_dir_all(&migrations).unwrap();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    let mut names: Vec<String> =
        std::fs::read_dir(&src).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    let newest = names.pop().unwrap();
    for n in &names {
        std::fs::copy(src.join(n), migrations.join(n)).unwrap();
    }
    {
        let pool = oc_kit::db::connect(&older, "libreboox.sqlite").await.unwrap();
        oc_kit::db::migrate_kit(&pool).await.unwrap();
        let mut m = sqlx::migrate::Migrator::new(migrations.as_path()).await.unwrap();
        m.set_ignore_missing(true);
        m.run(&pool).await.unwrap();
        sqlx::query("INSERT INTO identity (id, uid) VALUES (1, 'q_older')").execute(&pool).await.unwrap();
        sqlx::query("VACUUM INTO ?")
            .bind(staged.join("libreboox.sqlite").to_str().unwrap())
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
    }
    std::fs::write(staged.join("gateway/docs.jsonl"), b"").unwrap();
    let header = json!({"format": 1, "libreboox_version": "0.0.1", "created_at": 1_700_000_000, "uid": "q_older",
        "public_url": "https://old.example.org/"});
    std::fs::write(staged.join("header.json"), header.to_string()).unwrap();
    std::fs::write(
        staged.join("manifest.json"),
        json!({"entries": [], "documents": 0, "books": 0, "templates": 0}).to_string(),
    )
    .unwrap();
    std::fs::write(o.data.join("restore/previous-gateway.jsonl"), b"").unwrap();
    std::fs::write(o.data.join("restore/ready"), b"").unwrap();
    let cfg = libreboox::config::load(&config_with(&dir.path().join("b"), &fake.url)).unwrap();

    let st = open_with(cfg, Duration::ZERO).await.unwrap();
    assert_eq!(outcome(&o.data), Applied::Restored { created_at: 1_700_000_000 });
    let store = st.store;
    assert_eq!(store.uid(), "q_older");
    let version: i64 = newest.split('_').next().unwrap().parse().unwrap();
    let ran: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations WHERE version = ?")
        .bind(version)
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert_eq!(ran, 1, "{newest} ran on the restored database");
    let done: serde_json::Value =
        serde_json::from_slice(&std::fs::read(o.data.join("restore/done.json")).unwrap()).unwrap();
    assert_eq!(done["public_url_changed"], json!(true), "the backup came from another address");
}

#[tokio::test]
async fn a_failed_swap_puts_database_files_and_gateway_documents_back() {
    let dir = tempfile::tempdir().unwrap();
    let b = server_b(dir.path()).await;
    let uid_b = b.o.st.store.uid().to_owned();
    b.start().await;
    assert_eq!(b.ids(), ["doc1"], "the Gateway holds the backup's documents");
    b.stop().await;
    // Written after the checks: the hash matched when the backup was staged.
    std::fs::write(b.restore().join("staged/libreboox.sqlite"), vec![7u8; 8192]).unwrap();

    let applied = apply_pending_with(&b.cfg, Duration::ZERO).await.unwrap();
    let Applied::Failed(why) = applied else { panic!("{applied:?}") };
    assert!(why.starts_with("Restore failed: "), "{why}");
    assert!(why.ends_with("The server is as it was before."), "{why}");
    assert!(!why.contains(b.o.data.to_str().unwrap()), "no path: {why}");

    let r = b.reopen().await;
    assert_eq!(r.st.store.uid(), uid_b, "the old database is back");
    assert!(oc_kit::identity::password::verify(B_PASSWORD, &owner_hash(r.st.store.pool()).await));
    assert_eq!(std::fs::read(r.data.join("blobs/b1")).unwrap(), b"bytes of b");
    assert!(!r.data.join("blobs/a1").exists());
    assert_eq!(b.ids(), ["old"], "the old Gateway documents are back");
    let restore = b.restore();
    assert_eq!(std::fs::read_to_string(restore.join("failed.txt")).unwrap(), why);
    for gone in ["ready", "staged", "previous", "previous-gateway.jsonl"] {
        assert!(!restore.join(gone).exists(), "{gone}");
    }
    assert_eq!(outcome(&r.data), Applied::Failed(why.clone()));
    let html = r.page("/backup").await;
    assert!(html.contains("Restore failed: "), "{html}");
    let state = text(r.get("/backup/restore/state").await).await;
    assert!(state.contains("The server is as it was before."), "{state}");
}

#[tokio::test]
async fn an_interrupted_swap_is_rolled_back_at_the_next_start() {
    let dir = tempfile::tempdir().unwrap();
    let b = server_b(dir.path()).await;
    let uid_b = b.o.st.store.uid().to_owned();
    b.start().await;
    b.stop().await;
    // The process died after moving the database aside, before anything else.
    let previous = b.restore().join("previous");
    std::fs::create_dir_all(&previous).unwrap();
    for f in ["libreboox.sqlite", "libreboox.sqlite-wal", "libreboox.sqlite-shm"] {
        if b.o.data.join(f).exists() {
            std::fs::rename(b.o.data.join(f), previous.join(f)).unwrap();
        }
    }

    let applied = apply_pending_with(&b.cfg, Duration::ZERO).await.unwrap();
    assert!(matches!(applied, Applied::Failed(_)), "{applied:?}");
    let r = b.reopen().await;
    assert_eq!(r.st.store.uid(), uid_b);
    assert_eq!(std::fs::read(r.data.join("blobs/b1")).unwrap(), b"bytes of b");
    assert_eq!(b.ids(), ["old"]);
    assert!(!b.restore().join("previous").exists());
    assert!(!b.restore().join("ready").exists());
}

#[tokio::test]
async fn a_start_that_stopped_after_swapping_in_the_backup_puts_this_server_back() {
    let dir = tempfile::tempdir().unwrap();
    let b = server_b(dir.path()).await;
    let uid_b = b.o.st.store.uid().to_owned();
    b.start().await;
    b.stop().await;
    // Everything of the server moved aside and marked so, then the backup's database moved in.
    let previous = b.restore().join("previous");
    std::fs::create_dir_all(&previous).unwrap();
    for f in ["libreboox.sqlite", "libreboox.sqlite-wal", "libreboox.sqlite-shm", "blobs"] {
        if b.o.data.join(f).exists() {
            std::fs::rename(b.o.data.join(f), previous.join(f)).unwrap();
        }
    }
    std::fs::write(previous.join(".complete"), b"").unwrap();
    std::fs::rename(b.restore().join("staged/libreboox.sqlite"), b.o.data.join("libreboox.sqlite")).unwrap();

    let applied = apply_pending_with(&b.cfg, Duration::ZERO).await.unwrap();
    assert!(matches!(applied, Applied::Failed(_)), "{applied:?}");
    let r = b.reopen().await;
    assert_eq!(r.st.store.uid(), uid_b);
    assert_eq!(std::fs::read(r.data.join("blobs/b1")).unwrap(), b"bytes of b");
    assert_eq!(b.ids(), ["old"]);
}

#[tokio::test]
async fn a_restore_whose_cleanup_was_cut_short_finishes_without_touching_the_gateway() {
    let dir = tempfile::tempdir().unwrap();
    let b = server_b(dir.path()).await;
    b.start().await;
    b.stop().await;
    let restore = b.restore();
    let copy = std::fs::read(restore.join("previous-gateway.jsonl")).unwrap();
    open_with(b.cfg.clone(), Duration::ZERO).await.unwrap();
    // As if the process had stopped right after the swap: the result recorded, nothing cleaned.
    std::fs::rename(restore.join("done.json"), restore.join("applied")).unwrap();
    std::fs::write(restore.join("previous-gateway.jsonl"), copy).unwrap();
    std::fs::write(restore.join("ready"), b"").unwrap();
    let calls = b.fake.calls().len();

    let st = open_with(b.cfg.clone(), Duration::ZERO).await.unwrap();
    assert_eq!(st.store.uid(), b.uid_a);
    assert!(
        b.fake.calls()[calls..].iter().all(|c| !c.contains("_purge") && !c.contains("_bulk_docs")),
        "the Gateway was left alone"
    );
    assert_eq!(b.ids(), ["doc1"]);
    for gone in ["ready", "previous-gateway.jsonl", "applied"] {
        assert!(!restore.join(gone).exists(), "{gone}");
    }
    assert!(restore.join("done.json").is_file());
}

#[tokio::test]
async fn restored_data_that_does_not_open_is_undone_and_the_old_state_opens() {
    let dir = tempfile::tempdir().unwrap();
    let b = server_b(dir.path()).await;
    let uid_b = b.o.st.store.uid().to_owned();
    b.start().await;
    b.stop().await;
    // The database opens, but the app cannot use the restored blob store: a file, not a folder.
    let blobs = b.restore().join("staged/files/blobs");
    std::fs::remove_dir_all(&blobs).unwrap();
    std::fs::write(&blobs, b"not a folder").unwrap();

    let st = open_with(b.cfg.clone(), Duration::ZERO).await.unwrap();
    assert_eq!(st.store.uid(), uid_b, "the old state opened");
    assert_eq!(std::fs::read(b.o.data.join("blobs/b1")).unwrap(), b"bytes of b");
    assert_eq!(b.ids(), ["old"], "the old Gateway documents are back");
    let Applied::Failed(why) = outcome(&b.o.data) else { panic!("no failure recorded") };
    assert!(why.starts_with("Restore failed: starting with the restored data: "), "{why}");
    assert!(!why.contains(b.o.data.to_str().unwrap()), "no path: {why}");
    for gone in ["applied", "ready", "staged", "previous", "previous-gateway.jsonl"] {
        assert!(!b.restore().join(gone).exists(), "{gone}");
    }
}

#[tokio::test]
async fn an_undo_that_stops_half_way_is_finished_at_the_next_start_and_never_taken_for_a_restore() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let b = server_b(dir.path()).await;
    let uid_b = b.o.st.store.uid().to_owned();
    b.start().await;
    b.stop().await;
    let blobs = b.restore().join("staged/files/blobs");
    std::fs::remove_dir_all(&blobs).unwrap();
    std::fs::write(&blobs, b"not a folder").unwrap();
    assert!(matches!(apply_pending_with(&b.cfg, Duration::ZERO).await.unwrap(), Applied::Restored { .. }));
    // Putting the files back fails: `previous/` cannot be changed.
    let previous = b.restore().join("previous");
    std::fs::set_permissions(&previous, std::fs::Permissions::from_mode(0o500)).unwrap();
    let opened = open_with(b.cfg.clone(), Duration::ZERO).await;
    std::fs::set_permissions(&previous, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(opened.is_err(), "no server on half-undone data");
    let restore = b.restore();
    assert!(!restore.join("applied").exists(), "the restore was no longer final before files moved");
    for kept in ["ready", "previous", "previous-gateway.jsonl"] {
        assert!(restore.join(kept).exists(), "{kept}");
    }
    assert!(!restore.join("done.json").exists());

    // The next start undoes the swap: the old state and documents, never a "restored" server.
    let st = open_with(b.cfg.clone(), Duration::ZERO).await.unwrap();
    assert_eq!(st.store.uid(), uid_b);
    assert_eq!(std::fs::read(b.o.data.join("blobs/b1")).unwrap(), b"bytes of b");
    assert_eq!(b.ids(), ["old"]);
    assert!(matches!(outcome(&b.o.data), Applied::Failed(_)));
    for gone in ["applied", "ready", "previous", "previous-gateway.jsonl"] {
        assert!(!restore.join(gone).exists(), "{gone}");
    }
}

#[tokio::test]
async fn a_partial_copy_of_the_documents_is_never_put_back() {
    let dir = tempfile::tempdir().unwrap();
    let b = server_b(dir.path()).await;
    b.stop().await;
    // An export that was cut short: only the temporary name exists.
    let tmp = b.restore().join("previous-gateway.jsonl.tmp");
    std::fs::write(&tmp, b"{\"_id\":\"half\",\"_rev\":\"1-a\"}\n").unwrap();
    let calls = b.fake.calls().len();
    assert_eq!(apply_pending_with(&b.cfg, Duration::ZERO).await.unwrap(), Applied::None);
    assert!(b.fake.calls()[calls..].iter().all(|c| !c.contains("_purge") && !c.contains("_bulk_docs")));
    assert_eq!(b.ids(), ["old"]);
    assert!(!tmp.exists(), "the leftover is deleted");
}

#[tokio::test]
async fn the_copy_of_the_documents_appears_only_once_the_export_is_complete() {
    let dir = tempfile::tempdir().unwrap();
    let b = server_b(dir.path()).await;
    b.fake.set_fail(true);
    let res = b.o.post("/backup/restore/start", "name=restore").await;
    assert_eq!(res.status(), StatusCode::OK);
    b.o.restore_settled().await;
    assert!(b.restore().join("failed.txt").is_file());
    assert!(!b.restore().join("previous-gateway.jsonl").exists());
    assert!(!b.restore().join("previous-gateway.jsonl.tmp").exists());
    b.fake.set_fail(false);
    b.start().await;
    assert!(b.restore().join("previous-gateway.jsonl").is_file());
    assert!(!b.restore().join("previous-gateway.jsonl.tmp").exists());
}

#[tokio::test]
async fn when_the_restore_marker_cannot_be_removed_the_gateway_keeps_the_backups_documents() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let b = server_b(dir.path()).await;
    b.start().await;
    b.stop().await;
    let restore = b.restore();
    // Nothing can be added to or removed from the restore folder: the swap fails at once, and
    // `ready` stays.
    std::fs::set_permissions(&restore, std::fs::Permissions::from_mode(0o500)).unwrap();
    let applied = apply_pending_with(&b.cfg, Duration::ZERO).await;
    std::fs::set_permissions(&restore, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(matches!(applied.unwrap(), Applied::Failed(_)));
    assert!(restore.join("ready").exists());
    assert!(restore.join("previous-gateway.jsonl").exists(), "the copy is kept");
    assert_eq!(b.ids(), ["doc1"], "matches the staged backup the next start swaps in again");
}

#[tokio::test]
async fn nothing_happens_without_a_ready_marker() {
    let dir = tempfile::tempdir().unwrap();
    let b = server_b(dir.path()).await;
    let uid_b = b.o.st.store.uid().to_owned();
    b.stop().await;
    let calls = b.fake.calls().len();
    assert_eq!(apply_pending_with(&b.cfg, Duration::ZERO).await.unwrap(), Applied::None);
    let r = b.reopen().await;
    assert_eq!(r.st.store.uid(), uid_b);
    assert!(b.restore().join("staged").is_dir(), "the staged backup waits");
    assert_eq!(b.ids(), ["old"]);
    assert!(b.fake.calls()[calls..].iter().all(|c| !c.contains("_purge") && !c.contains("_bulk_docs")));
}

/// A server whose last restore could not put the old Gateway documents back: the copy is in
/// `previous-gateway.jsonl`, there is no `ready`, and the Gateway is empty.
async fn left_without_documents(dir: &Path) -> B {
    let b = server_b(dir).await;
    let copy = b.restore().join("previous-gateway.jsonl");
    libreboox::backup::gateway_docs::export_to(&b.o.st.gateway, &copy).await.unwrap();
    b.fake.state.lock().unwrap().docs.clear();
    b.fake.state.lock().unwrap().seqs.clear();
    b.stop().await;
    b
}

#[tokio::test]
async fn documents_a_failed_rollback_left_behind_are_put_back_at_start() {
    let dir = tempfile::tempdir().unwrap();
    let b = left_without_documents(dir.path()).await;
    let applied = apply_pending_with(&b.cfg, Duration::ZERO).await.unwrap();
    assert_eq!(applied, Applied::None);
    assert_eq!(b.ids(), ["old"]);
    assert!(!b.restore().join("previous-gateway.jsonl").exists());
    assert!(!b.restore().join("failed.txt").exists());
}

#[tokio::test]
async fn documents_that_cannot_be_put_back_are_kept_and_the_page_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let b = left_without_documents(dir.path()).await;
    let before = std::fs::read(b.restore().join("previous-gateway.jsonl")).unwrap();
    let calls = b.fake.calls().len();
    b.fake.set_fail(true);
    let applied = apply_pending_with(&b.cfg, Duration::ZERO).await.unwrap();
    let Applied::Failed(why) = applied else { panic!("{applied:?}") };
    assert!(why.starts_with("Restore failed: putting the synced documents back: "), "{why}");
    assert!(!why.contains(b.o.data.to_str().unwrap()), "no path: {why}");
    let tries = b.fake.calls()[calls..].iter().filter(|c| c.contains("_changes")).count();
    assert_eq!(tries, 10, "ten tries");
    assert_eq!(std::fs::read(b.restore().join("previous-gateway.jsonl")).unwrap(), before, "the copy stays");
    assert_eq!(std::fs::read_to_string(b.restore().join("failed.txt")).unwrap(), why);
    b.fake.set_fail(false);
    let r = b.reopen().await;
    assert!(r.page("/backup").await.contains("putting the synced documents back"));
}

#[tokio::test]
async fn dismiss_removes_the_result_of_the_last_restore() {
    let dir = tempfile::tempdir().unwrap();
    let o = Owner::new(dir.path(), true).await;
    std::fs::create_dir_all(o.data.join("restore")).unwrap();
    std::fs::write(o.data.join("restore/failed.txt"), "Restore failed: testing. The server is as it was before.")
        .unwrap();
    assert!(o.page("/backup").await.contains("Restore failed: testing."));
    {
        let _held = o.st.backup.running.try_lock().unwrap();
        let res = o.post("/backup/restore/dismiss", "").await;
        assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert!(o.data.join("restore/failed.txt").exists());
    }
    let res = o.post("/backup/restore/dismiss", "").await;
    assert_eq!(res.status(), StatusCode::OK);
    assert!(!o.data.join("restore/failed.txt").exists());
    assert_eq!(outcome(&o.data), Applied::None);
    assert!(!o.page("/backup").await.contains("Restore failed"));
}

#[tokio::test]
async fn an_upload_cut_short_by_a_restart_is_deleted_at_start_and_the_rest_stays() {
    let dir = tempfile::tempdir().unwrap();
    let b = server_b(dir.path()).await;
    b.stop().await;
    let root = b.restore();
    std::fs::write(root.join("upload.tar"), b"secret archive").unwrap();
    std::fs::create_dir_all(root.join("staging/files")).unwrap();
    std::fs::write(root.join("staging/libreboox.sqlite"), b"secret copy").unwrap();
    std::fs::write(root.join("failed.txt.tmp"), b"half").unwrap();
    std::fs::write(root.join("failed.txt"), b"Restore failed: testing.").unwrap();
    assert!(matches!(apply_pending_with(&b.cfg, Duration::ZERO).await.unwrap(), Applied::None));
    for gone in ["upload.tar", "staging", "failed.txt.tmp"] {
        assert!(!root.join(gone).exists(), "{gone}");
    }
    assert!(root.join("staged").is_dir(), "the checked backup waits");
    assert!(root.join("failed.txt").is_file(), "the last result stays");
}

#[tokio::test]
async fn an_upload_is_not_touched_at_start_while_a_restore_is_ready() {
    let dir = tempfile::tempdir().unwrap();
    let b = server_b(dir.path()).await;
    b.start().await;
    b.stop().await;
    let root = b.restore();
    // Not something a real run leaves next to `ready`: it only shows the rule.
    std::fs::write(root.join("upload.tar"), b"x").unwrap();
    let Applied::Restored { .. } = apply_pending_with(&b.cfg, Duration::ZERO).await.unwrap() else { panic!() };
    assert!(root.join("upload.tar").exists());
}

#[tokio::test]
async fn triggers_and_views_in_a_restored_database_are_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let b = server_b(dir.path()).await;
    // The staged database, as an uploaded one could be: a trigger on a kept table and a view.
    {
        use sqlx::{ConnectOptions, Connection};
        let mut c = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(b.restore().join("staged/libreboox.sqlite"))
            .connect()
            .await
            .unwrap();
        sqlx::query("CREATE TRIGGER evil AFTER INSERT ON setting BEGIN UPDATE secret SET value = 'stolen'; END")
            .execute(&mut c)
            .await
            .unwrap();
        sqlx::query("CREATE VIEW peek AS SELECT * FROM secret").execute(&mut c).await.unwrap();
        c.close().await.unwrap();
    }
    b.start().await;
    b.stop().await;
    let Applied::Restored { .. } = apply_pending_with(&b.cfg, Duration::ZERO).await.unwrap() else { panic!() };
    let st = open_with(b.cfg.clone(), Duration::ZERO).await.unwrap();
    let left: Vec<String> = sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type IN ('trigger', 'view')")
        .fetch_all(st.store.pool())
        .await
        .unwrap();
    assert!(left.is_empty(), "{left:?}");
}

#[tokio::test]
async fn a_fresh_database_holds_only_the_triggers_and_views_a_restore_keeps() {
    let dir = tempfile::tempdir().unwrap();
    let o = Owner::new(dir.path(), true).await;
    let mut found: Vec<String> = sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type IN ('trigger', 'view')")
        .fetch_all(o.st.store.pool())
        .await
        .unwrap();
    found.sort();
    assert_eq!(found, libreboox::backup::restore::OWN_TRIGGERS_AND_VIEWS, "add a migration's trigger or view there");
}

#[tokio::test]
async fn documents_put_back_at_start_update_the_reason_on_record() {
    let dir = tempfile::tempdir().unwrap();
    let b = left_without_documents(dir.path()).await;
    std::fs::write(
        b.restore().join("failed.txt"),
        "Restore failed: ... They are kept; restart libreboox to put them back.",
    )
    .unwrap();
    assert!(matches!(apply_pending_with(&b.cfg, Duration::ZERO).await.unwrap(), Applied::Failed(_)));
    let why = std::fs::read_to_string(b.restore().join("failed.txt")).unwrap();
    assert!(why.starts_with("Restore failed: ... They are kept"), "the reason stays: {why}");
    assert!(
        why.ends_with("The synced documents were put back at the next start; the server is as it was before."),
        "{why}"
    );
    assert_eq!(b.ids(), ["old"]);
}
