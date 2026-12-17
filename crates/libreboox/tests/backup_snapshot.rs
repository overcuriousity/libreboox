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

#[tokio::test]
async fn referenced_files_names_each_file_once_and_refuses_paths_that_leave_the_data_dir() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).await.unwrap();
    let p = store.pool();
    for n in ["a.png", "b.png"] {
        sqlx::query("INSERT INTO template_file (name, file, size, md5, uploaded_at) VALUES (?, 'same', 1, 'm', 1)")
            .bind(n)
            .execute(p)
            .await
            .unwrap();
    }
    sqlx::query("INSERT INTO blob (key, file) VALUES ('k', 'ab/abcdef')").execute(p).await.unwrap();
    let out = dir.path().join("snap.sqlite");
    snapshot::snapshot(&store, &out).await.unwrap();
    let got = snapshot::referenced_files(&out).await.unwrap();
    assert_eq!(got.iter().filter(|f| f.archive == "files/templates/same").count(), 1);
    assert!(got.iter().any(|f| f.archive == "files/blobs/ab/abcdef"));

    for bad in ["../../etc/passwd", "/etc/passwd", "a/../../b", ""] {
        for (table, sql) in [
            ("blob", "UPDATE blob SET file = ?"),
            ("template_file", "UPDATE template_file SET file = ?"),
            ("template_file", "UPDATE template_file SET replaced_file = ?"),
        ] {
            let case = tempfile::tempdir().unwrap();
            let st = Store::open(case.path()).await.unwrap();
            sqlx::query("INSERT INTO blob (key, file) VALUES ('k', 'ok')").execute(st.pool()).await.unwrap();
            sqlx::query("INSERT INTO template_file (name, file, size, md5, uploaded_at) VALUES ('t', 'ok', 1, 'm', 1)")
                .execute(st.pool())
                .await
                .unwrap();
            sqlx::query(sql).bind(bad).execute(st.pool()).await.unwrap();
            let snap = case.path().join("s.sqlite");
            snapshot::snapshot(&st, &snap).await.unwrap();
            let err = snapshot::referenced_files(&snap).await.unwrap_err().to_string();
            assert!(err.contains(table) && !err.contains("passwd"), "{bad:?} in {sql}: {err}");
        }
    }
    let case = tempfile::tempdir().unwrap();
    let st = Store::open(case.path()).await.unwrap();
    sqlx::query("INSERT INTO ai_file (id, name, size, md5, file, created_at) VALUES ('a', 'n', 1, 'm', '../x', 1)")
        .execute(st.pool())
        .await
        .unwrap();
    let snap = case.path().join("s.sqlite");
    snapshot::snapshot(&st, &snap).await.unwrap();
    assert!(snapshot::referenced_files(&snap).await.unwrap_err().to_string().contains("ai_file"));
}

#[tokio::test]
async fn a_failed_snapshot_leaves_no_copy_of_the_database() {
    let dir = tempfile::tempdir().unwrap();
    let o = Owner::new(dir.path(), true).await;
    let out = dir.path().join("snap.sqlite");
    // VACUUM INTO makes the full copy; the emptying step then fails on a table that cannot be deleted from.
    sqlx::query("VACUUM INTO ?").bind(out.to_str().unwrap()).execute(o.st.store.pool()).await.unwrap();
    let mut c = sqlx::sqlite::SqliteConnectOptions::new().filename(&out);
    c = c.create_if_missing(false);
    let pool = sqlx::SqlitePool::connect_with(c).await.unwrap();
    sqlx::query("CREATE TABLE boom (x)").execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO boom VALUES (1)").execute(&pool).await.unwrap();
    sqlx::query("CREATE TRIGGER no_delete BEFORE DELETE ON boom BEGIN SELECT RAISE(ABORT, 'no'); END")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    assert!(snapshot::empty_or_remove(&out, &["oc_users", "boom"]).await.is_err());
    assert!(!out.exists());
}

#[tokio::test]
async fn import_batches_split_at_the_document_count_and_at_the_byte_limit() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("docs.jsonl");
    let mut lines = String::new();
    for i in 0..5 {
        lines
            .push_str(&json!({"_id": format!("d{i}"), "_rev": "1-a", "user": "u", "pad": "x".repeat(100)}).to_string());
        lines.push('\n');
    }
    std::fs::write(&file, &lines).unwrap();
    let bulk = |f: &FakeGateway| f.calls().iter().filter(|c| c.ends_with("_bulk_docs")).count();

    let by_count = FakeGateway::start("neocloud").await;
    gateway_docs::import_batched(&client(&by_count), &file, 2, usize::MAX).await.unwrap();
    assert_eq!(bulk(&by_count), 3);

    let line = lines.lines().next().unwrap().len();
    let by_bytes = FakeGateway::start("neocloud").await;
    gateway_docs::import_batched(&client(&by_bytes), &file, 100, line * 2 + 1).await.unwrap();
    assert_eq!(bulk(&by_bytes), 3);

    let alone = FakeGateway::start("neocloud").await;
    assert_eq!(gateway_docs::import_batched(&client(&alone), &file, 100, 10).await.unwrap(), 5);
    assert_eq!(bulk(&alone), 5, "an oversized document travels alone");
    assert!(alone.doc("d4").is_some());
}

#[tokio::test]
async fn replace_with_ticks_before_the_purge_and_each_import_batch() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("docs.jsonl");
    let mut lines = String::new();
    for i in 0..250 {
        lines.push_str(&json!({"_id": format!("d{i}"), "_rev": "1-a", "user": "u"}).to_string());
        lines.push('\n');
    }
    std::fs::write(&file, &lines).unwrap();
    let fake = FakeGateway::start("neocloud").await;
    let mut ticks = 0;
    assert_eq!(gateway_docs::replace_with_ticks(&client(&fake), &file, || ticks += 1).await.unwrap(), 250);
    // The purge, then three batches of at most 100.
    assert_eq!(ticks, 4);
}
