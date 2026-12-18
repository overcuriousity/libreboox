//! Restore, part 2: the Gateway documents are replaced, tablets are held off, and the process is
//! asked to restart.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../src/gateway/fake.rs"]
mod fake;
mod support;

use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::json;
use support::owner::{Owner, text};

use fake::FakeGateway;

const UPLOAD: &str = "/backup/restore/upload";

/// A backup of a server whose Gateway holds `doc1` and `doc2`.
async fn backup_bytes(dir: &std::path::Path) -> Vec<u8> {
    let fake = FakeGateway::start("neocloud").await;
    std::fs::create_dir_all(dir.join("src")).unwrap();
    let src = Owner::with_gateway(&dir.join("src"), &fake.url).await;
    fake.put_raw("doc1", json!({"user": "u", "v": 1}));
    fake.put_raw("doc2", json!({"user": "u", "v": 2}));
    let res = src.get("/backup/download").await;
    res.into_body().collect().await.unwrap().to_bytes().to_vec()
}

/// A server in `dir/dst` with `old` in its Gateway and the backup staged.
async fn staged(dir: &std::path::Path) -> (Owner, FakeGateway) {
    let tar = backup_bytes(dir).await;
    let fake = FakeGateway::start("neocloud").await;
    fake.put_raw("old", json!({"user": "u", "v": 0}));
    std::fs::create_dir_all(dir.join("dst")).unwrap();
    let o = Owner::with_gateway(&dir.join("dst"), &fake.url).await;
    let res = o.upload(UPLOAD, &[("backup.tar", &tar)]).await;
    assert_eq!(res.status(), StatusCode::OK);
    (o, fake)
}

/// The test documents in the fake (a server also writes its own `q_<uid>-...` documents at start).
fn ids(fake: &FakeGateway) -> Vec<String> {
    fake.state.lock().unwrap().docs.keys().filter(|k| !k.starts_with("q_")).cloned().collect()
}

async fn restart_asked(o: &Owner) -> bool {
    tokio::time::timeout(Duration::from_secs(2), o.st.backup.restart.notified()).await.is_ok()
}

#[tokio::test]
async fn start_replaces_the_gateway_documents_and_asks_for_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let (o, fake) = staged(dir.path()).await;
    let res = o.post("/backup/restore/start", "name=restore").await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()["hx-retarget"], "#restore-staged");
    let html = text(res).await;
    assert!(html.contains("Restoring"), "{html}");
    assert!(html.contains("hx-get=\"/backup/restore/state\""), "{html}");
    assert!(html.contains("hx-trigger=\"every 2s\""), "{html}");
    assert!(html.contains("start it again by hand"), "{html}");
    o.restore_settled().await;
    assert_eq!(ids(&fake), ["doc1", "doc2"], "exactly the archive's documents");
    let own = format!("q_{}-cloudconfig-aliyunAI", o.st.store.uid());
    assert!(fake.doc(&own).is_none(), "the old server's own documents were purged");
    let restore = o.data.join("restore");
    assert!(restore.join("ready").is_file());
    let previous = std::fs::read_to_string(restore.join("previous-gateway.jsonl")).unwrap();
    assert!(previous.contains("\"old\""), "the old documents were exported first");
    assert!(restart_asked(&o).await, "the process was asked to restart");
    assert!(o.st.backup.restoring.load(Ordering::SeqCst));
    assert!(o.st.backup.running.try_lock().is_err(), "the lock is kept until the process exits");
}

#[tokio::test]
async fn start_removes_the_gateway_users_of_this_servers_devices() {
    let dir = tempfile::tempdir().unwrap();
    let (o, fake) = staged(dir.path()).await;
    sqlx::query("INSERT INTO device (id, channels) VALUES ('aa-bb', '[]')").execute(o.st.store.pool()).await.unwrap();
    fake.state.lock().unwrap().users.insert("q_aabb".into(), json!({}));
    fake.state.lock().unwrap().users.insert("q_other".into(), json!({}));
    o.fragment("/backup/restore/start", "name=restore").await;
    o.restore_settled().await;
    assert!(fake.user("q_aabb").is_none());
    assert!(fake.user("q_other").is_some(), "only this server's devices lose their user");
}

#[tokio::test]
async fn a_failed_import_puts_the_previous_gateway_documents_back_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (o, fake) = staged(dir.path()).await;
    sqlx::query("INSERT INTO device (id, channels) VALUES ('d1', '[]')").execute(o.st.store.pool()).await.unwrap();
    fake.fail_imports_after(0);
    let logs = support::logs::capture();
    let res = o.post("/backup/restore/start", "name=restore").await;
    assert_eq!(res.status(), StatusCode::OK);
    o.restore_settled().await;
    assert_eq!(ids(&fake), ["old"], "the old documents are back");
    let restore = o.data.join("restore");
    // The reason is kept for the page and shown by the polled state route.
    let why = std::fs::read_to_string(restore.join("failed.txt")).unwrap();
    assert!(why.starts_with("Restore failed while writing the synced documents: "), "{why}");
    assert!(why.contains("The server is as it was before"), "{why}");
    let shown = text(o.get("/backup/restore/state").await).await;
    assert!(shown.contains("Restore failed while writing the synced documents"), "{shown}");
    assert!(!shown.contains("Restoring"), "{shown}");
    assert!(logs.text().contains("Restore failed while replacing the synced documents"), "the step is logged");
    assert!(!restore.join("ready").exists());
    assert!(!restore.join("previous-gateway.jsonl").exists());
    assert!(restore.join("staged").exists(), "the staged backup stays for another try");
    assert!(!o.st.backup.restoring.load(Ordering::SeqCst));
    assert!(o.st.backup.running.try_lock().is_ok());
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM device").fetch_one(o.st.store.pool()).await.unwrap();
    assert_eq!(n, 1, "the database is unchanged");
}

async fn blip(o: &Owner) -> axum::response::Response {
    let r = o
        .req(Method::GET, "/replicate/_blipsync")
        .header(header::AUTHORIZATION, "Basic eDp5")
        .body(Body::empty())
        .unwrap();
    o.send(r).await
}

#[tokio::test]
async fn tablet_routes_answer_503_while_a_restore_runs() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path()).unwrap();
    let o = Owner::new(dir.path(), true).await;
    assert_ne!(blip(&o).await.status(), StatusCode::SERVICE_UNAVAILABLE);
    o.st.backup.restoring.store(true, Ordering::SeqCst);
    let res = blip(&o).await;
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(res.headers()[header::RETRY_AFTER], "60");
    assert_eq!(o.get("/backup").await.status(), StatusCode::OK, "the owner pages still answer");
}

#[tokio::test]
async fn start_without_the_typed_word_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (o, fake) = staged(dir.path()).await;
    for form in ["", "name=Restore", "name=yes"] {
        let res = o.post("/backup/restore/start", form).await;
        assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY, "{form}");
        assert!(text(res).await.contains("Type restore to confirm."));
    }
    assert_eq!(ids(&fake), ["old"]);
    assert!(!o.data.join("restore/ready").exists());
    assert!(!o.st.backup.restoring.load(Ordering::SeqCst));
}

#[tokio::test]
async fn start_without_a_staged_backup_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let o = Owner::new(dir.path(), true).await;
    let res = o.post("/backup/restore/start", "name=restore").await;
    assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn a_second_restore_while_one_runs_is_refused_with_a_sentence_the_page_shows() {
    let dir = tempfile::tempdir().unwrap();
    let (o, fake) = staged(dir.path()).await;
    let _held = o.st.backup.running.try_lock().unwrap();
    let res = o.post("/backup/restore/start", "name=restore").await;
    assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(text(res).await.contains("A backup or a restore is already running."));
    assert_eq!(ids(&fake), ["old"]);
}

#[tokio::test]
async fn the_state_route_shows_the_restoring_block_while_ready_exists() {
    let dir = tempfile::tempdir().unwrap();
    let o = Owner::new(dir.path(), true).await;
    let idle = o.get("/backup/restore/state").await;
    assert_eq!(idle.status(), StatusCode::OK);
    assert!(!text(idle).await.contains("Restoring"));
    std::fs::create_dir_all(o.data.join("restore")).unwrap();
    std::fs::write(o.data.join("restore/ready"), b"").unwrap();
    let busy = text(o.get("/backup/restore/state").await).await;
    assert!(busy.contains("Restoring"), "{busy}");
}

#[tokio::test]
async fn start_answers_the_polling_block_before_the_swap_finishes() {
    let dir = tempfile::tempdir().unwrap();
    let (o, fake) = staged(dir.path()).await;
    fake.delay_imports(300);
    let res = tokio::time::timeout(Duration::from_millis(200), o.post("/backup/restore/start", "name=restore"))
        .await
        .expect("the answer does not wait for the import");
    assert_eq!(res.status(), StatusCode::OK);
    assert!(text(res).await.contains("hx-get=\"/backup/restore/state\""));
    assert!(!o.data.join("restore/ready").exists(), "the swap is still running");
    assert!(text(o.get("/backup/restore/state").await).await.contains("Restoring"));
    assert!(restart_asked(&o).await, "the swap finished after the answer");
    assert_eq!(ids(&fake), ["doc1", "doc2"]);
    assert!(o.data.join("restore/ready").is_file());
    assert!(o.st.backup.is_restoring());
}

#[tokio::test]
async fn a_swap_that_fails_after_the_answer_still_rolls_back() {
    let dir = tempfile::tempdir().unwrap();
    let (o, fake) = staged(dir.path()).await;
    fake.delay_imports(300);
    fake.fail_imports_after(0);
    let res = o.post("/backup/restore/start", "name=restore").await;
    assert_eq!(res.status(), StatusCode::OK);
    o.restore_settled().await;
    assert_eq!(ids(&fake), ["old"]);
    assert!(!o.st.backup.is_restoring(), "the tablets are let back in");
    assert!(o.st.backup.running.try_lock().is_ok());
    assert!(!o.data.join("restore/ready").exists());
}

#[tokio::test]
async fn when_the_old_documents_cannot_be_put_back_the_copy_is_kept_and_a_new_restore_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (o, fake) = staged(dir.path()).await;
    fake.fail_imports_after_times(0, 2);
    let res = o.post("/backup/restore/start", "name=restore").await;
    assert_eq!(res.status(), StatusCode::OK);
    o.restore_settled().await;
    let why = std::fs::read_to_string(o.data.join("restore/failed.txt")).unwrap();
    assert!(why.contains("failed too"), "{why}");
    assert!(text(o.get("/backup/restore/state").await).await.contains("failed too"));
    let kept = o.data.join("restore/previous-gateway.jsonl");
    let before = std::fs::read(&kept).unwrap();
    assert!(String::from_utf8_lossy(&before).contains("\"old\""));
    assert!(!o.data.join("restore/ready").exists());
    // A second try is refused and leaves the copy alone.
    let res = o.post("/backup/restore/start", "name=restore").await;
    assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(text(res).await.contains("could not put the synced documents back"));
    assert_eq!(std::fs::read(&kept).unwrap(), before);
    // So is cancelling or uploading again.
    o.fragment("/backup/restore/cancel", "").await;
    assert_eq!(std::fs::read(&kept).unwrap(), before, "cancel keeps the only copy");
}

#[tokio::test]
async fn a_cloud_config_publish_writes_nothing_while_a_restore_runs() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeGateway::start("neocloud").await;
    std::fs::create_dir_all(dir.path()).unwrap();
    let o = Owner::with_gateway(dir.path(), &fake.url).await;
    let before = fake.calls().len();
    o.st.backup.begin_restore();
    libreboox::ai::cloud_config::publish(&o.st).await.unwrap();
    assert_eq!(fake.calls().len(), before, "no call reached the Gateway");
}

#[tokio::test]
async fn a_library_pass_does_nothing_while_a_restore_runs() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeGateway::start("neocloud").await;
    std::fs::create_dir_all(dir.path()).unwrap();
    let o = Owner::with_gateway(dir.path(), &fake.url).await;
    let before = fake.calls().len();
    o.st.backup.begin_restore();
    let r = libreboox::library::pass(&o.st).await;
    assert_eq!(r, libreboox::library::PassReport::default());
    assert_eq!(fake.calls().len(), before);
}
