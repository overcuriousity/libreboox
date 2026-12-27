#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The BOOX AI skeleton: routing and today's answers, device auth, body limits, own-OSS reads, jobs
//! across a restart, retention, conversation storage and the prompt helpers.

mod support;

use std::collections::BTreeSet;
use std::sync::atomic::Ordering;

use axum::body::Body;
use axum::http::{Method, StatusCode};
use libreboox::ai::jobs::{self, FailKind, JobError, JobKind, JobStatus};
use libreboox::ai::prompt::{self, Vars};
use libreboox::app::AppState;
use libreboox::boox::ai::{self as ai, store::ConversationIn};
use libreboox::boox::oss::read_own;
use serde_json::{Value, json};
use support::fake_ai::FakeAi;
use support::harness::{AiHarness, NOW, ORIGIN};

const DAY: i64 = 86_400;
const MIB: usize = 1 << 20;

fn body(b: &[u8]) -> Value {
    serde_json::from_slice(b).unwrap_or(Value::Null)
}

/// Every path `boox::ai::owns` takes, with the answer `docs/endpoints.md` lists as "Today".
const OWNED: &[(&str, &str, u16, &str)] = &[
    ("POST", "/api/1/service/sendMessageWithStream", 501, "unknown"),
    ("POST", "/api/v2/service/ai/reading", 404, "refused"),
    ("POST", "/api/1/service/translateViaStream", 501, "unknown"),
    ("POST", "/api/1/service/translate", 501, "unknown"),
    ("GET", "/api/v2/service/ai/modelConfig", 404, "refused"),
    ("GET", "/api/1/ai/prompt/list", 404, "refused"),
    ("GET", "/api/v2/service/ai/conversation", 404, "refused"),
    ("POST", "/api/v2/service/ai/conversation", 404, "refused"),
    ("DELETE", "/api/v2/service/ai/conversation", 404, "refused"),
    ("PUT", "/api/v2/service/ai/conversation/c1", 404, "refused"),
    ("DELETE", "/api/v2/service/ai/conversation/c1", 404, "refused"),
    ("GET", "/api/v2/service/ai/conversation/c1/record", 404, "refused"),
    ("POST", "/api/v2/service/ai/conversation/c1/interrupt", 404, "refused"),
    ("DELETE", "/api/v2/service/ai/conversation/c1/record/r1", 404, "refused"),
    ("GET", "/api/v2/users/anonymousId", 501, "unknown"),
    ("GET", "/api/v2/bookparse/usageInfo", 404, "refused"),
    ("GET", "/api/v2/bookparse/log", 404, "refused"),
    ("GET", "/api/v2/bookparse/query", 404, "refused"),
    ("GET", "/api/v2/bookparse/record/5e3a91c0aa", 404, "refused"),
    ("POST", "/api/v2/bookparse/activate", 404, "refused"),
    ("POST", "/api/v2/bookparse/async", 404, "refused"),
    ("POST", "/compatible-mode/v1/files", 404, "refused"),
    ("GET", "/api/v2/service/ai/meetings/options", 404, "refused"),
    ("GET", "/api/v2/service/ai/meetings/queryMinutes", 404, "refused"),
    ("POST", "/api/v2/service/ai/meetings/minutes", 404, "refused"),
    ("GET", "/api/1/service/asr/languages", 404, "refused"),
    ("GET", "/api/1/service/asr/token", 404, "refused"),
    ("POST", "/api/1/service/asr/createTask", 404, "refused"),
    ("POST", "/api/1/service/asr/getTask", 404, "refused"),
    ("GET", "/api/1/service/asr/result/5e3a91c0aa", 404, "refused"),
    ("POST", "/api/1/service/ocr", 501, "unknown"),
    ("POST", "/api/1/service/ocr/file", 501, "unknown"),
];

/// Owned routes whose feature is implemented; each feature's own test file covers them.
const SERVED: &[&str] = &[
    "/api/v2/service/ai/meetings/minutes",
    "/api/1/service/translateViaStream",
    "/api/1/service/translate",
    "/api/1/service/sendMessageWithStream",
    "/api/1/service/asr/createTask",
    "/api/v2/service/ai/reading",
    "/api/v2/bookparse/async",
    "/api/v2/service/ai/conversation",
    "/api/v2/service/ai/conversation/c1",
    "/api/v2/service/ai/conversation/c1/record",
    "/api/v2/service/ai/conversation/c1/interrupt",
    "/api/v2/service/ai/conversation/c1/record/r1",
    "/api/v2/users/anonymousId",
    "/api/1/service/ocr",
    "/api/1/service/ocr/file",
];

#[tokio::test]
async fn stubs_answer_as_today() {
    let dir = tempfile::tempdir().unwrap();
    let h = AiHarness::new(dir.path(), None).await;
    let extra: &[(&str, &str, u16, &str)] = &[
        // Not owned: refused as before.
        ("POST", "/api/1/service/ai/meetings/push", 404, "refused"),
        ("GET", "/api/1/service/volc/speech/LanguageSupport", 404, "refused"),
        ("HEAD", "/api/v2/service/ai/modelConfig", 404, "refused"),
    ];
    for (m, path, status, category) in OWNED.iter().chain(extra) {
        // Routes a feature task has implemented answer per their own tests (ai_<feature>.rs).
        if SERVED.contains(path) {
            continue;
        }
        let method = Method::from_bytes(m.as_bytes()).unwrap();
        let (s, _, b) = h.call(method, path, true, Some("application/json"), "{}").await;
        assert_eq!(s.as_u16(), *status, "{m} {path}");
        if *m != "HEAD" {
            assert_eq!(body(&b)["code"], -1, "{m} {path}");
        }
        let template = libreboox::boox::recorded(path);
        assert_eq!(h.recorded(m, &template).await.as_deref(), Some(*category), "{m} {path}");
    }
}

/// The `boox::ai::ROUTES` row an `OWNED` path is answered by: (method, pattern, open).
fn owned_route(m: &str, path: &str) -> (String, &'static str, bool) {
    let key = ["/api/1", "/api/v2"].iter().find_map(|p| path.strip_prefix(p)).unwrap_or(path);
    let method = Method::from_bytes(m.as_bytes()).unwrap();
    let (pattern, _) = ai::route(&method, key).unwrap_or_else(|| panic!("{m} {path} is no AI route"));
    (m.to_owned(), pattern, ai::open_route(pattern))
}

#[test]
fn owned_lists_every_route() {
    let owned: BTreeSet<(String, &str)> =
        OWNED.iter().map(|(m, p, _, _)| owned_route(m, p)).map(|(m, p, _)| (m, p)).collect();
    let routes: BTreeSet<(String, &str)> = ai::ROUTES.iter().map(|(m, p, _)| ((*m).to_owned(), *p)).collect();
    assert_eq!(owned, routes, "OWNED and boox::ai::ROUTES differ");
    assert_eq!(OWNED.len(), ai::ROUTES.len(), "one OWNED row per route");
}

#[tokio::test]
async fn ai_routes_need_the_device_bearer() {
    let dir = tempfile::tempdir().unwrap();
    let h = AiHarness::new(dir.path(), None).await;
    let opened: Vec<&str> = OWNED.iter().filter(|(m, p, _, _)| owned_route(m, p).2).map(|(_, p, _, _)| *p).collect();
    assert_eq!(
        opened,
        [
            "/api/v2/service/ai/modelConfig",
            "/api/1/ai/prompt/list",
            "/compatible-mode/v1/files",
            "/api/1/service/asr/languages",
            "/api/1/service/asr/token",
            "/api/1/service/asr/result/5e3a91c0aa"
        ]
    );
    for (m, path, _, _) in OWNED {
        let method = Method::from_bytes(m.as_bytes()).unwrap();
        let (s, _, b) = h.call(method, path, false, None, Body::empty()).await;
        if owned_route(m, path).2 {
            assert_ne!(s, StatusCode::UNAUTHORIZED, "{m} {path}");
        } else {
            assert_eq!(s, StatusCode::UNAUTHORIZED, "{m} {path}");
            let v = body(&b);
            assert_eq!((v["code"].clone(), v["result_code"].clone()), (json!(-1), json!(-1)), "{m} {path}");
            assert!(v["message"].is_string(), "{v}");
        }
    }
    // Nothing was recorded for the refused calls: they never reached a feature.
    let template = libreboox::boox::recorded("/api/v2/service/ai/conversation");
    assert_eq!(h.recorded("GET", &template).await, None);

    // A wrong bearer, then a revoked device.
    let mut h = h;
    let good = std::mem::replace(&mut h.bearer, "x".repeat(43));
    let (s, _, _) = h.call(Method::GET, "/api/v2/service/ai/conversation", true, None, Body::empty()).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    h.bearer = good;
    let (s, _, _) = h.call(Method::GET, "/api/v2/service/ai/conversation", true, None, Body::empty()).await;
    assert_eq!(s, StatusCode::OK);
    sqlx::query("UPDATE device SET revoked = 1").execute(h.st.store.pool()).await.unwrap();
    let (s, _, _) = h.call(Method::GET, "/api/v2/service/ai/conversation", true, None, Body::empty()).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, _, _) = h.call(Method::GET, "/api/v2/service/ai/modelConfig", false, None, Body::empty()).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn body_over_limit_is_413() {
    let dir = tempfile::tempdir().unwrap();
    let h = AiHarness::new(dir.path(), None).await;
    capture_on(&h).await;
    let uri = "/api/1/service/sendMessageWithStream";
    let mut big = b"{\"q\":\"v-over-limit\"}".to_vec();
    big.resize(MIB + 1, b' ');
    let (s, _, b) = h.call(Method::POST, uri, true, Some("application/json"), big).await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);
    let v = body(&b);
    assert_eq!((v["code"].clone(), v["result_code"].clone()), (json!(-1), json!(-1)), "{v}");
    // Captured: the request only as its size, and the 413 answer.
    let lines = captured(&h);
    let from: Vec<&Value> = lines.iter().filter(|l| l["dir"] == "from_tablet").collect();
    assert_eq!(from.len(), 1, "{lines:?}");
    assert_eq!(from[0]["body"]["omitted"]["bytes"], json!(MIB + 1), "{lines:?}");
    assert!(lines.iter().any(|l| l["dir"] == "to_tablet" && l["status"] == 413), "{lines:?}");
    let raw = serde_json::to_string(&lines).unwrap();
    assert!(!raw.contains("v-over-limit") && !raw.contains(&h.bearer), "{raw}");
    h.st.settings.update(&h.st.store, |i| i.ai.capture_until = None).await.unwrap();
    // Exactly the limit reaches the feature (1 MiB of spaces is not JSON).
    let (s, _, _) = h.call(Method::POST, uri, true, Some("application/json"), vec![b' '; MIB]).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    // The conversation routes take 256 KiB.
    let uri = "/api/v2/service/ai/conversation";
    let (s, _, _) = h.call(Method::POST, uri, true, Some("application/json"), vec![b' '; 256 * 1024 + 1]).await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);
    // Without the bearer it is 401 before any size check.
    let (s, _, _) = h.call(Method::POST, uri, false, Some("application/json"), vec![b' '; 256 * 1024 + 1]).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert_eq!(libreboox::boox::ai::limit("asr"), 64 * 1024);
    assert_eq!(libreboox::boox::ai::limit("files"), 128 * MIB);
    assert_eq!(libreboox::boox::ai::limit("reading"), 4 * MIB);
}

#[tokio::test]
async fn read_own_accepts_three_url_forms() {
    let dir = tempfile::tempdir().unwrap();
    let h = AiHarness::new(dir.path(), None).await;
    let png = b"\x89PNG\r\n\x1a\nfake".to_vec();
    let url = h.put_blob("ai/2026/page #1.png", "image/png", &png).await;
    let (uid, bucket) = (h.uid(), h.st.store.bucket());
    let key = format!("{uid}/ai/2026/page #1.png");
    assert_eq!(url, format!("{ORIGIN}/{uid}/ai/2026/page%20%231.png"));
    let rest = url.strip_prefix(ORIGIN).unwrap();
    for u in [
        url.clone(),
        format!("{ORIGIN}/{bucket}{rest}"),
        format!("https://{bucket}.libreboox.test{rest}"),
        format!("{url}?OSSAccessKeyId=QSx&Expires=1&Signature=a%2Fb"),
        format!("https://{bucket}.libreboox.test{rest}?Expires=1#frag"),
    ] {
        let blob = read_own(&h.st, &u, 1024).await.unwrap().unwrap_or_else(|| panic!("{u}"));
        assert_eq!(blob.key, key);
        assert_eq!(blob.content_type, "image/png");
        assert_eq!(blob.bytes, png);
    }
    // Over the cap, or not stored: nothing.
    assert!(read_own(&h.st, &url, 4).await.unwrap().is_none());
    assert!(read_own(&h.st, &format!("{ORIGIN}/{uid}/ai/none.png"), 1024).await.unwrap().is_none());
    // `images` keeps own images only, as data parts.
    let parts = libreboox::boox::ai::images(&h.st, &[url.clone(), "https://example.org/x.png".into()]).await;
    assert_eq!(parts.len(), 1);
    assert!(
        matches!(&parts[0], libreboox::ai::client::Part::Image { mime, bytes } if mime == "image/png" && *bytes == png)
    );
}

#[tokio::test]
async fn read_own_refuses_foreign_and_other_uid() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    let url = h.put_blob("ai/x.png", "image/png", b"png").await;
    let (uid, bucket) = (h.uid(), h.st.store.bucket());
    assert!(read_own(&h.st, &url, 1024).await.unwrap().is_some());
    for u in [
        format!("https://example.org/{uid}/ai/x.png"),
        format!("http://libreboox.test/{uid}/ai/x.png"),
        format!("https://libreboox.test:8443/{uid}/ai/x.png"),
        format!("https://libreboox.test.example.org/{uid}/ai/x.png"),
        format!("https://evil.libreboox.test/{uid}/ai/x.png"),
        format!("https://other-bucket.libreboox.test/{uid}/ai/x.png"),
        format!("https://user:pw@libreboox.test/{uid}/ai/x.png"),
        format!("https://example.org/?u={ORIGIN}/{uid}/ai/x.png"),
        format!("https://example.org/{ORIGIN}/{uid}/ai/x.png"),
        "https://libreboox.test/q_other/x".to_owned(),
        format!("https://libreboox.test/{bucket}/q_other/x"),
        format!("https://libreboox.test/{uid}/../x"),
        format!("https://libreboox.test/{uid}/ai/%2e%2e/%2e%2e/x"),
        format!("https://libreboox.test/{uid}%2fai%2fx.png"),
        format!("https://libreboox.test/{uid}/ai%2Fx.png"),
        format!("https://libreboox.test/{uid}/ai//x.png"),
        format!("https://libreboox.test/{uid}"),
        format!("https://libreboox.test/{bucket}"),
        "file:///etc/passwd".to_owned(),
        "not a url".to_owned(),
        String::new(),
    ] {
        assert!(read_own(&h.st, &u, 1024).await.unwrap().is_none(), "{u}");
    }
    let urls: Vec<String> = vec!["https://example.org/a.png".into(), "https://libreboox.test/q_other/x".to_owned()];
    assert!(libreboox::boox::ai::images(&h.st, &urls).await.is_empty());
    assert_eq!(fake.calls().len(), 0);
}

#[tokio::test]
async fn images_cap_count_and_size() {
    let dir = tempfile::tempdir().unwrap();
    let h = AiHarness::new(dir.path(), None).await;
    let mut urls = Vec::new();
    for i in 0..12 {
        urls.push(h.put_blob(&format!("ai/{i}.jpg"), "image/jpeg", &[i as u8; 3]).await);
    }
    let big = h.put_blob("ai/big.png", "image/png", &vec![0u8; 10 * MIB + 1]).await;
    urls.insert(0, big);
    let parts = libreboox::boox::ai::images(&h.st, &urls).await;
    assert_eq!(parts.len(), 10);
    assert!(matches!(&parts[0], libreboox::ai::client::Part::Image { bytes, .. } if *bytes == vec![0u8; 3]));
}

#[tokio::test]
async fn unfinished_jobs_fail_at_start() {
    let dir = tempfile::tempdir().unwrap();
    let h = AiHarness::new(dir.path(), None).await;
    let store = h.st.store.clone();
    let running = store.ai_job_create(JobKind::Minutes, &json!({"a": 1})).await.unwrap();
    let waiting = store.ai_job_create(JobKind::Asr, &json!({})).await.unwrap();
    let done = store.ai_job_create(JobKind::BookParse, &json!({})).await.unwrap();
    assert_eq!(running.len(), 32);
    assert!(running.chars().all(|c| c.is_ascii_hexdigit()));
    sqlx::query("UPDATE ai_job SET status = 'running' WHERE id = ?")
        .bind(&running)
        .execute(store.pool())
        .await
        .unwrap();
    sqlx::query("UPDATE ai_job SET status = 'done', result = '{\"x\":1}' WHERE id = ?")
        .bind(&done)
        .execute(store.pool())
        .await
        .unwrap();
    drop(h);

    let cfg = libreboox::config::load(&dir.path().join("libreboox.toml")).unwrap();
    let st = AppState::open(cfg).await.unwrap();
    for id in [&running, &waiting] {
        let j = st.store.ai_job(id).await.unwrap().unwrap();
        assert_eq!(j.status, JobStatus::Failed, "{id}");
        assert_eq!(j.error.as_deref(), Some("libreboox restarted."));
    }
    let j = st.store.ai_job(&done).await.unwrap().unwrap();
    assert_eq!((j.status, j.result), (JobStatus::Done, Some(json!({"x": 1}))));
    assert_eq!(j.kind, JobKind::BookParse);
    let r = st.store.ai_job(&running).await.unwrap().unwrap();
    assert_eq!((r.kind, r.input), (JobKind::Minutes, json!({"a": 1})));
}

#[tokio::test]
async fn spawned_job_runs_one_at_a_time_and_records_the_outcome() {
    let dir = tempfile::tempdir().unwrap();
    let h = AiHarness::new(dir.path(), None).await;
    let st = &h.st;
    let a = st.store.ai_job_create(JobKind::Minutes, &json!({})).await.unwrap();
    let b = st.store.ai_job_create(JobKind::Minutes, &json!({})).await.unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    jobs::spawn(st, a.clone(), async move {
        rx.await.ok();
        Ok(json!({"text": "done"}))
    });
    jobs::spawn(st, b.clone(), async { Err(JobError::new(FailKind::Upstream, "The AI endpoint did not answer.")) });
    let wait = |id: String, want: JobStatus| async move {
        for _ in 0..250 {
            if st.store.ai_job(&id).await.unwrap().unwrap().status == want {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("{id} never {want:?}");
    };
    wait(a.clone(), JobStatus::Running).await;
    // One permit: the second job waits.
    assert_eq!(st.store.ai_job(&b).await.unwrap().unwrap().status, JobStatus::Waiting);
    tx.send(()).unwrap();
    wait(a.clone(), JobStatus::Done).await;
    wait(b.clone(), JobStatus::Failed).await;
    assert_eq!(st.store.ai_job(&a).await.unwrap().unwrap().result, Some(json!({"text": "done"})));
    let failed = st.store.ai_job(&b).await.unwrap().unwrap();
    assert_eq!(failed.error.as_deref(), Some("The AI endpoint did not answer."));
    assert_eq!(failed.error_kind, Some(FailKind::Upstream));
    let started = st.store.ai_job(&a).await.unwrap().unwrap();
    assert!(started.started_at.is_some() && started.finished_at.is_some(), "{started:?}");
    let (n, list) = st.store.ai_jobs(JobKind::Minutes, 1, 1).await.unwrap();
    assert_eq!((n, list.len()), (2, 1));
    let (n, list) = st.store.ai_jobs(JobKind::Asr, 1, 10).await.unwrap();
    assert_eq!((n, list.len()), (0, 0));
}

#[tokio::test]
async fn prune_drops_old_jobs_and_files() {
    let dir = tempfile::tempdir().unwrap();
    let h = AiHarness::new(dir.path(), None).await;
    let store = &h.st.store;
    let files = jobs::files_dir(&h.data);
    std::fs::create_dir_all(&files).unwrap();
    let mut made = Vec::new();
    for (age, name) in [(8 * DAY, "old"), (6 * DAY, "new")] {
        h.now.store(NOW - age, Ordering::SeqCst);
        let job = store.ai_job_create(JobKind::BookParse, &json!({})).await.unwrap();
        std::fs::write(files.join(name), b"book").unwrap();
        sqlx::query("INSERT INTO ai_file (id, name, size, md5, file, created_at) VALUES (?, 'b.epub', 4, 'x', ?, ?)")
            .bind(format!("file-{name}"))
            .bind(name)
            .bind(NOW - age)
            .execute(store.pool())
            .await
            .unwrap();
        made.push(job);
    }
    h.now.store(NOW, Ordering::SeqCst);
    assert_eq!(store.ai_prune(NOW - 7 * DAY).await.unwrap(), 2);
    assert!(store.ai_job(&made[0]).await.unwrap().is_none());
    assert!(store.ai_job(&made[1]).await.unwrap().is_some());
    assert!(!files.join("old").exists());
    assert!(files.join("new").exists());
    let ids: Vec<String> = sqlx::query_scalar("SELECT id FROM ai_file").fetch_all(store.pool()).await.unwrap();
    assert_eq!(ids, ["file-new"]);
}

#[tokio::test]
async fn records_page_older_than_cursor() {
    let dir = tempfile::tempdir().unwrap();
    let h = AiHarness::new(dir.path(), None).await;
    let store = &h.st.store;
    store.ai_conversation_ensure("c1", "First question").await.unwrap();
    let mut ids = Vec::new();
    for i in 1..=30 {
        let account = if i % 2 == 1 { "user" } else { "ai" };
        ids.push(store.ai_record_add("c1", account, &format!("r{i}"), &json!({"scene": "asking"})).await.unwrap());
    }
    let (n, page) = store.ai_records("c1", Some(&ids[20]), 10).await.unwrap();
    assert_eq!(n, 30);
    let got: Vec<&str> = page.iter().map(|r| r["uniqueId"].as_str().unwrap()).collect();
    let want: Vec<&str> = ids[10..20].iter().rev().map(String::as_str).collect();
    assert_eq!(got, want);
    let (_, first) = store.ai_records("c1", None, 3).await.unwrap();
    assert_eq!(first[0]["content"], "r30");
    let r = &first[0];
    assert_eq!(r["account"], "ai");
    assert_eq!(r["conversation"], "c1");
    assert_eq!(r["scene"], "asking");
    assert_eq!(r["status"], 0);
    assert_eq!(r["user"], h.uid());
    assert_eq!(r["dbId"], "");
    assert_eq!(r["createdAt"], NOW * 1000);
    assert_eq!(r["followUpQuestions"], json!([]));
    // Finish: content, status and follow-ups.
    store.ai_record_finish(&ids[29], "done text", 5, &["Q1".into(), "Q2".into()]).await.unwrap();
    let (_, first) = store.ai_records("c1", None, 1).await.unwrap();
    assert_eq!((first[0]["content"].clone(), first[0]["status"].clone()), (json!("done text"), json!(5)));
    assert_eq!(first[0]["followUpQuestions"], json!(["Q1", "Q2"]));
    // Delete one; an unknown cursor gives the newest page.
    store.ai_record_delete("c1", &ids[29]).await.unwrap();
    let (n, page) = store.ai_records("c1", Some("unknown"), 100).await.unwrap();
    assert_eq!((n, page.len()), (29, 29));
    assert_eq!(page[0]["content"], "r29");
    // Records of another conversation are not deleted through this one.
    store.ai_conversation_ensure("c2", "x").await.unwrap();
    store.ai_record_delete("c2", &ids[0]).await.unwrap();
    assert_eq!(store.ai_records("c1", None, 100).await.unwrap().0, 29);
}

#[tokio::test]
async fn conversations_put_list_and_query() {
    let dir = tempfile::tempdir().unwrap();
    let h = AiHarness::new(dir.path(), None).await;
    let store = &h.st.store;
    let c = ConversationIn {
        unique_id: "c1".into(),
        name: "A".into(),
        book_info: json!({"bookName": "B"}),
        ..Default::default()
    };
    let m = store.ai_conversation_put(None, &c).await.unwrap();
    assert_eq!(m["uniqueId"], "c1");
    assert_eq!(m["name"], "A");
    assert_eq!(m["bookInfo"]["bookName"], "B");
    assert_eq!(m["user"], h.uid());
    assert_eq!(m["createdAt"], NOW * 1000);
    // A bean from the tablet (serde names of ConversationInfoBean).
    let bean: ConversationIn =
        serde_json::from_value(json!({"uniqueId": "", "name": "Other", "docId": "d", "createAt": 1, "selected": true}))
            .unwrap();
    h.now.store(NOW + 5, Ordering::SeqCst);
    let generated = store.ai_conversation_put(None, &bean).await.unwrap();
    let gid = generated["uniqueId"].as_str().unwrap().to_owned();
    assert_eq!(gid.len(), 32);
    assert_eq!(generated["docId"], "d");
    // Rename keeps bookInfo; the renamed one is now newest.
    h.now.store(NOW + 10, Ordering::SeqCst);
    let renamed = ConversationIn { name: "Z".into(), ..Default::default() };
    let m = store.ai_conversation_put(Some("c1"), &renamed).await.unwrap();
    assert_eq!((m["name"].clone(), m["bookInfo"]["bookName"].clone()), (json!("Z"), json!("B")));
    assert_eq!(m["updatedAt"], (NOW + 10) * 1000);
    let (n, list) = store.ai_conversations(None, 20, "").await.unwrap();
    assert_eq!(n, 2);
    assert_eq!(list[0]["uniqueId"], "c1");
    let (n, list) = store.ai_conversations(Some("c1"), 20, "").await.unwrap();
    assert_eq!((n, list.len()), (2, 1));
    assert_eq!(list[0]["uniqueId"], gid.as_str());
    let (n, list) = store.ai_conversations(None, 20, "oth").await.unwrap();
    assert_eq!((n, list.len()), (1, 1));
    // `ensure` leaves a known conversation alone.
    store.ai_conversation_ensure("c1", "ignored").await.unwrap();
    assert_eq!(store.ai_conversations(None, 1, "").await.unwrap().1[0]["name"], "Z");
}

#[tokio::test]
async fn delete_all_conversations_cascades() {
    let dir = tempfile::tempdir().unwrap();
    let h = AiHarness::new(dir.path(), None).await;
    let store = &h.st.store;
    for c in ["c1", "c2", "c3"] {
        store.ai_conversation_ensure(c, c).await.unwrap();
        store.ai_record_add(c, "user", "q", &json!({})).await.unwrap();
        store.ai_record_add(c, "ai", "a", &json!({})).await.unwrap();
    }
    store.ai_conversation_delete(Some("c1")).await.unwrap();
    let count = || async {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM ai_record").fetch_one(store.pool()).await.unwrap()
    };
    assert_eq!(count().await, 4);
    assert_eq!(store.ai_conversations(None, 20, "").await.unwrap().0, 2);
    store.ai_conversation_delete(None).await.unwrap();
    assert_eq!(store.ai_conversations(None, 20, "").await.unwrap().0, 0);
    assert_eq!(count().await, 0);
}

#[test]
fn prompt_render_and_hints() {
    let v = Vars { author: "A", book: "B", text: "T {author}", lang: "de", words: 100 };
    assert_eq!(prompt::render("{book} by {author}", &v), "B by A");
    // Values are inserted once, never expanded again; unknown braces stay.
    assert_eq!(prompt::render("{text}|{lang}|{words}|{other}|{", &v), "T {author}|de|100|{other}|{");
    assert_eq!(prompt::lang_hint("de"), "Answer in de.");
    assert_eq!(prompt::lang_hint(" "), "");
    assert_eq!(prompt::lang_hint(""), "");
    assert_eq!(prompt::builtin("x"), prompt::builtin("asking"));
    for c in ["reading", "writing", "asking", "docProcessing"] {
        assert!(!prompt::builtin(c).is_empty());
    }
    assert_ne!(prompt::builtin("reading"), prompt::builtin("asking"));
    let r = prompt::render(prompt::builtin("reading"), &v);
    assert!(r.contains('A') && r.contains('B'), "{r}");
}

/// Turns capture on through the settings (the AI page's form does the same).
async fn capture_on(h: &AiHarness) {
    let until = h.now.load(Ordering::SeqCst) + DAY;
    h.st.settings.update(&h.st.store, |i| i.ai.capture_until = Some(until)).await.unwrap();
}

/// Every captured line so far.
fn captured(h: &AiHarness) -> Vec<Value> {
    let Ok(rd) = std::fs::read_dir(h.data.join("ai-capture")) else { return vec![] };
    let mut out = vec![];
    for f in rd {
        for l in std::fs::read_to_string(f.unwrap().path()).unwrap().lines() {
            out.push(serde_json::from_str(l).unwrap());
        }
    }
    out
}

#[tokio::test]
async fn stub_answers_are_captured_without_the_bearer() {
    let dir = tempfile::tempdir().unwrap();
    let h = AiHarness::new(dir.path(), None).await;
    let uri = "/api/v2/service/ai/conversation";
    h.call(Method::POST, uri, true, Some("application/json"), "{}").await;
    assert!(captured(&h).is_empty(), "off by default");
    capture_on(&h).await;
    let (s, _, _) = h.call(Method::POST, uri, true, Some("application/json"), "{}").await;
    let lines = captured(&h);
    let to: Vec<&Value> = lines.iter().filter(|l| l["dir"] == "to_tablet").collect();
    assert_eq!(to.len(), 1, "{lines:?}");
    assert_eq!(to[0]["status"], s.as_u16());
    assert_eq!(to[0]["body"]["code"], 0, "{lines:?}");
    assert!(to[0]["route"].as_str().unwrap().contains("conversation"), "{lines:?}");
    let raw = serde_json::to_string(&lines).unwrap();
    assert!(!raw.contains(&h.bearer), "{raw}");
}

#[tokio::test]
async fn store_failures_answer_one_way() {
    let dir = tempfile::tempdir().unwrap();
    let h = AiHarness::new(dir.path(), None).await;
    sqlx::query("DROP TABLE ai_record").execute(h.st.store.pool()).await.unwrap();
    sqlx::query("DROP TABLE ai_conversation").execute(h.st.store.pool()).await.unwrap();
    let internal = json!({"code": -1, "result_code": -1, "message": "libreboox could not answer.", "data": null});
    for (m, path) in [
        (Method::GET, "/api/v2/service/ai/conversation"),
        (Method::DELETE, "/api/v2/service/ai/conversation/c1"),
        (Method::GET, "/api/v2/service/ai/conversation/c1/record"),
    ] {
        let (s, _, b) = h.call(m.clone(), path, true, None, Body::empty()).await;
        assert_eq!((s, body(&b)), (StatusCode::OK, internal.clone()), "{m} {path}");
    }
}
