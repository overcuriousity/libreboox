//! The backup snapshot and the Gateway document file, on real SQLite and the fake Gateway.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../src/gateway/fake.rs"]
mod fake;
mod support;

use std::path::Path;

use libreboox::backup::gateway_docs;
use libreboox::backup::snapshot::{self, FileRef};
use libreboox::config::GatewayConfig;
use libreboox::gateway::Client;
use libreboox::store::Store;
use serde_json::json;
use sqlx::Row;
use support::owner::Owner;

use fake::FakeGateway;

#[tokio::test]
async fn every_table_is_classified_as_kept_or_emptied() {
    let dir = tempfile::tempdir().unwrap();
    let o = Owner::new(dir.path(), true).await;
    let left = snapshot::unclassified(o.st.store.pool()).await.unwrap();
    assert!(left.is_empty(), "tables nobody classified for the backup: {left:?}");
}

async fn count(pool: &sqlx::SqlitePool, table: &str) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}"))).fetch_one(pool).await.unwrap()
}

async fn open(path: &Path) -> sqlx::SqlitePool {
    sqlx::SqlitePool::connect(&format!("sqlite://{}?mode=ro", path.display())).await.unwrap()
}

#[tokio::test]
async fn the_snapshot_keeps_identity_secrets_and_settings_and_drops_sign_in_and_devices() {
    let dir = tempfile::tempdir().unwrap();
    let o = Owner::new(dir.path(), true).await;
    let st = &o.st.store;
    st.set_secret("ai:key:x", "sk-test").await.unwrap();
    sqlx::query("INSERT INTO setting (key, value, updated_at) VALUES ('k', 'v', 1)").execute(st.pool()).await.unwrap();
    sqlx::query("INSERT INTO device (id, channels) VALUES ('d1', '[]')").execute(st.pool()).await.unwrap();
    sqlx::query("INSERT INTO grants (id, device_id, kind) VALUES ('g1', 'd1', 'oss')")
        .execute(st.pool())
        .await
        .unwrap();
    let out = dir.path().join("snap.sqlite");
    snapshot::snapshot(st, &out).await.unwrap();

    let snap = open(&out).await;
    let row = sqlx::query("SELECT uid, device_key FROM identity WHERE id = 1").fetch_one(&snap).await.unwrap();
    assert_eq!(row.get::<String, _>("uid"), st.uid());
    let live = sqlx::query("SELECT device_key FROM identity WHERE id = 1").fetch_one(st.pool()).await.unwrap();
    assert_eq!(row.get::<String, _>("device_key"), live.get::<String, _>("device_key"));
    let secret: String =
        sqlx::query_scalar("SELECT value FROM secret WHERE id = 'ai:key:x'").fetch_one(&snap).await.unwrap();
    assert_eq!(secret, "sk-test");
    assert_eq!(count(&snap, "setting").await, count(st.pool(), "setting").await);
    for t in ["oc_users", "device", "grants", "gateway_checkpoint"] {
        assert_eq!(count(&snap, t).await, 0, "{t}");
    }
    assert_eq!(count(st.pool(), "device").await, 1, "the live database is untouched");
}

#[tokio::test]
async fn the_snapshot_file_holds_no_password_hash() {
    let dir = tempfile::tempdir().unwrap();
    let o = Owner::new(dir.path(), true).await;
    let hash: String =
        sqlx::query_scalar("SELECT password_hash FROM oc_users").fetch_one(o.st.store.pool()).await.unwrap();
    assert!(hash.len() > 20);
    let out = dir.path().join("snap.sqlite");
    snapshot::snapshot(&o.st.store, &out).await.unwrap();
    let bytes = std::fs::read(&out).unwrap();
    assert!(!bytes.windows(hash.len()).any(|w| w == hash.as_bytes()));
}

#[tokio::test]
async fn referenced_files_lists_blobs_templates_and_ai_files() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).await.unwrap();
    let p = store.pool();
    sqlx::query("INSERT INTO blob (key, file) VALUES ('k', 'b1')").execute(p).await.unwrap();
    sqlx::query(
        "INSERT INTO template_file (name, file, size, md5, uploaded_at, replaced_file) VALUES ('t.png', 't1', 1, 'm', 1, 't0')",
    )
    .execute(p)
    .await
    .unwrap();
    sqlx::query("INSERT INTO ai_file (id, name, size, md5, file, created_at) VALUES ('a', 'n', 1, 'm', 'a1', 1)")
        .execute(p)
        .await
        .unwrap();
    let out = dir.path().join("snap.sqlite");
    snapshot::snapshot(&store, &out).await.unwrap();
    let mut got = snapshot::referenced_files(&out).await.unwrap();
    got.sort_by(|a, b| a.archive.cmp(&b.archive));
    let f = |a: &str, d: &str| FileRef { archive: a.into(), disk: d.into() };
    assert_eq!(
        got,
        vec![
            f("files/ai-files/a1", "ai-files/a1"),
            f("files/blobs/b1", "blobs/b1"),
            f("files/templates/t0", "templates/t0"),
            f("files/templates/t1", "templates/t1"),
        ]
    );
}

fn client(fake: &FakeGateway) -> Client {
    let cfg = GatewayConfig {
        public_url: "http://127.0.0.1:4984".parse().unwrap(),
        admin_url: fake.url.parse().unwrap(),
        database: fake.db.clone(),
        admin_credential_file: None,
    };
    Client::new(&cfg, "uid-1").unwrap()
}

async fn revs(gw: &Client) -> Vec<(String, String)> {
    let (mut r, _) = gw.doc_revs("", 500).await.unwrap();
    r.sort_by(|a, b| a.id.cmp(&b.id));
    r.into_iter().map(|d| (d.id, d.rev)).collect()
}

#[tokio::test]
async fn replace_with_leaves_exactly_the_imported_documents() {
    let dir = tempfile::tempdir().unwrap();
    let source = FakeGateway::start("neocloud").await;
    source.put_raw("B", json!({"user": "u", "v": "b2"}));
    source.put_raw("C", json!({"user": "u", "v": "c"}));
    let file = dir.path().join("docs.jsonl");
    let n = gateway_docs::export_to(&client(&source), &file).await.unwrap();
    assert_eq!(n, 2);
    let want = revs(&client(&source)).await;

    let target = FakeGateway::start("neocloud").await;
    target.put_raw("A", json!({"user": "u", "v": "a"}));
    target.put_raw("B", json!({"user": "u", "v": "b1"}));
    let gw = client(&target);
    assert_eq!(gateway_docs::replace_with(&gw, &file).await.unwrap(), 2);
    assert_eq!(revs(&gw).await, want);
    assert!(target.doc("A").is_none());
}
