#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Meeting minutes: options, the vision job over own-OSS page images, failures, unknown tickets.

mod support;

use std::time::Duration;

use axum::http::Method;
use libreboox::ai::client::Timings;
use serde_json::{Value, json};
use support::fake_ai::{FakeAi, Script};
use support::harness::AiHarness;

const OPTIONS: &str = "/api/v2/service/ai/meetings/options";
const MINUTES: &str = "/api/v2/service/ai/meetings/minutes";
const QUERY: &str = "/api/v2/service/ai/meetings/queryMinutes";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x06\0\0\0";

fn completion(text: &str) -> Script {
    Script::Json(json!({"choices": [{"message": {"role": "assistant", "content": text}}]}))
}

async fn start(h: &AiHarness, body: Value) -> String {
    let (_, v) = h.json(Method::POST, MINUTES, &body).await;
    assert_eq!(v["code"], 0, "{v}");
    assert_eq!(v["data"]["status"], 0);
    assert_eq!(v["data"]["result"], "");
    v["data"]["ticket"].as_str().unwrap().to_owned()
}

async fn finished(h: &AiHarness, ticket: &str) -> Value {
    let uri = format!("{QUERY}?ticket={ticket}");
    let v = h.poll_job(&uri, |v| matches!(v["data"]["status"].as_i64(), Some(1 | 2))).await;
    v["data"].clone()
}

#[tokio::test]
async fn options_list_three_keys() {
    let (dir, fake) = (tempfile::tempdir().unwrap(), FakeAi::start());
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    let (_, v) = h.json(Method::GET, &format!("{OPTIONS}?needHandwritingAnalysis=true"), &Value::Null).await;
    assert_eq!(v["code"], 0);
    assert_eq!(
        v["data"],
        json!([
            {"key": "summary", "desc": "Summary", "enable": true, "selected": true},
            {"key": "todos", "desc": "To-dos", "enable": true, "selected": true},
            {"key": "decisions", "desc": "Decisions", "enable": true, "selected": false},
        ])
    );
}

#[tokio::test]
async fn minutes_job_uses_vision_with_page_images() {
    let (dir, fake) = (tempfile::tempdir().unwrap(), FakeAi::start());
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    let a = h.put_blob("pages/a.png", "image/png", PNG).await;
    let b = h.put_blob("pages/b.png", "image/png", PNG).await;
    fake.script(completion("# Minutes\n- done"));
    let t = start(&h, json!({"content": "Notes", "images": [a, b], "lang": "German", "prompts": ["summary", "todos"]}))
        .await;
    let r = finished(&h, &t).await;
    assert_eq!(r["status"], 1, "{r}");
    assert_eq!(r["result"], "# Minutes\n- done");
    assert_eq!(r["ticket"], t.as_str());
    let calls = fake.calls();
    assert_eq!(calls.len(), 1);
    let body = &calls[0].body;
    assert_eq!(body["model"], "v");
    let sys = body["messages"][0]["content"].as_str().unwrap();
    assert!(sys.contains("To-dos") && sys.contains("Write in German."), "{sys}");
    assert!(!sys.contains("Decisions"));
    let parts = body["messages"][1]["content"].as_array().unwrap();
    assert_eq!(parts.iter().filter(|p| p["type"] == "image_url").count(), 2);
    assert_eq!(parts[0]["text"], "Notes");
}

#[tokio::test]
async fn foreign_page_url_dropped() {
    let (dir, fake) = (tempfile::tempdir().unwrap(), FakeAi::start());
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    let a = h.put_blob("pages/a.png", "image/png", PNG).await;
    fake.script(completion("ok"));
    let t = start(&h, json!({"content": "", "images": ["https://example.org/x.png", a], "prompts": []})).await;
    assert_eq!(finished(&h, &t).await["status"], 1);
    let parts = fake.calls()[0].body["messages"][1]["content"].as_array().unwrap().clone();
    assert_eq!(parts.len(), 1);
    // A foreign URL alone leaves nothing to send: failed, and nothing is fetched or sent.
    let t = start(&h, json!({"content": "", "images": ["https://example.org/x.png"]})).await;
    assert_eq!(finished(&h, &t).await["status"], 2);
    assert_eq!(fake.calls().len(), 1);
}

#[tokio::test]
async fn minutes_without_content_or_images_fails() {
    let (dir, fake) = (tempfile::tempdir().unwrap(), FakeAi::start());
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    let t = start(&h, json!({"content": "  ", "images": [], "prompts": ["summary"]})).await;
    let r = finished(&h, &t).await;
    assert_eq!(r["status"], 2);
    assert_eq!(r["result"], "");
    assert!(fake.calls().is_empty());
}

#[tokio::test]
async fn minutes_upstream_timeout_fails() {
    let (dir, fake) = (tempfile::tempdir().unwrap(), FakeAi::start());
    let t = Timings { total: Duration::from_millis(200), ..Timings::default() };
    let h = AiHarness::with_timings(dir.path(), Some(&fake), t).await;
    fake.script(Script::Hang);
    let t = start(&h, json!({"content": "Notes"})).await;
    assert_eq!(finished(&h, &t).await["status"], 2);
}

/// The bean has no message field: a failed job's sentence goes in the envelope's `message`.
#[tokio::test]
async fn a_failed_job_tells_the_tablet_why_and_a_429_says_rate_limiting() {
    let (dir, fake) = (tempfile::tempdir().unwrap(), FakeAi::start());
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    fake.script(Script::Status(429));
    let t = start(&h, json!({"content": "Notes"})).await;
    let uri = format!("{QUERY}?ticket={t}");
    let v = h.poll_job(&uri, |v| v["data"]["status"] == 2).await;
    assert_eq!((v["code"].clone(), v["data"]["result"].clone()), (json!(0), json!("")), "{v}");
    assert_eq!(v["message"], "The AI endpoint is rate-limiting; try again later.", "{v}");
    let job = h.st.store.ai_job(&t).await.unwrap().unwrap();
    assert_eq!(job.error_kind, Some(libreboox::ai::jobs::FailKind::Upstream));
}

#[tokio::test]
async fn unknown_ticket_status_minus_one() {
    let (dir, fake) = (tempfile::tempdir().unwrap(), FakeAi::start());
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    let (_, v) = h.json(Method::GET, &format!("{QUERY}?ticket=nope"), &Value::Null).await;
    assert_eq!(v["code"], 0);
    assert_eq!(v["data"], json!({"ticket": "nope", "status": -1, "result": ""}));
}

#[tokio::test]
async fn not_set_up_answers_100004() {
    let dir = tempfile::tempdir().unwrap();
    let h = AiHarness::new(dir.path(), None).await;
    let (_, v) = h.json(Method::POST, MINUTES, &json!({"content": "x"})).await;
    assert_eq!(v["code"], 100_004);
}
