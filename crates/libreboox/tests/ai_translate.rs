#![allow(clippy::unwrap_used, clippy::expect_used)]

//! `service/translate` and `service/translateViaStream` against a fake OpenAI-compatible endpoint.

mod support;

use std::time::Duration;

use axum::http::{Method, StatusCode, header};
use serde_json::{Value, json};
use support::fake_ai::{FakeAi, Script};
use support::harness::{AiHarness, NOW};

const PLAIN: &str = "/api/1/service/translate";
const STREAM: &str = "/api/1/service/translateViaStream";

fn body(src: &str, items: &[&str]) -> Value {
    json!({"SourceLanguage": src, "TargetLanguage": "de", "TextList": items, "Options": {"x": 1}})
}

fn reply(text: &str) -> Script {
    Script::Json(json!({"choices": [{"message": {"content": text}}]}))
}

fn texts(v: &Value) -> Vec<String> {
    v["data"]["TranslationList"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["Translation"].as_str().unwrap().to_owned())
        .collect()
}

async fn setup(dir: &std::path::Path) -> (FakeAi, AiHarness) {
    let fake = FakeAi::start();
    let h = AiHarness::new(dir, Some(&fake)).await;
    (fake, h)
}

#[tokio::test]
async fn translate_plain_returns_volc_shape() {
    let dir = tempfile::tempdir().unwrap();
    let (fake, h) = setup(dir.path()).await;
    fake.script(reply("Hallo"));
    let (s, v) = h.json(Method::POST, PLAIN, &body("en", &["Hello"])).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["result_code"], 0);
    assert_eq!(v["message"], "");
    assert_eq!(v["data"]["TranslationList"], json!([{"Translation": "Hallo", "DetectedSourceLanguage": "en"}]));
    assert_eq!(v["data"]["ResponseMetadata"]["Error"], Value::Null);
    let calls = fake.calls();
    assert_eq!(calls.len(), 1);
    let m = &calls[0].body["messages"];
    assert_eq!(m[0]["role"], "system");
    assert_eq!(m[0]["content"], "Translate the user's text from en to de. Return only the translation.");
    assert_eq!(m[1], json!({"role": "user", "content": "Hello"}));
    assert_eq!(calls[0].body["model"], "c");

    // Auto: no source language named, none reported.
    fake.script(reply("Hallo"));
    let (_, v) = h.json(Method::POST, PLAIN, &body("", &["Hello"])).await;
    assert_eq!(v["data"]["TranslationList"][0]["DetectedSourceLanguage"], "");
    assert_eq!(
        fake.calls()[1].body["messages"][0]["content"],
        "Translate the user's text from the detected language to de. Return only the translation."
    );
}

#[tokio::test]
async fn translate_stream_is_cumulative() {
    let dir = tempfile::tempdir().unwrap();
    let (fake, h) = setup(dir.path()).await;
    fake.script(Script::Sse(vec!["Hal".into(), "lo".into()], Duration::from_millis(400)));
    let (s, headers, b) =
        h.call(Method::POST, STREAM, true, Some("application/json"), body("en", &["Hello"]).to_string()).await;
    assert_eq!(s, StatusCode::OK);
    assert!(headers[header::CONTENT_TYPE].to_str().unwrap().starts_with("text/plain"));
    let lines = AiHarness::lines(&b);
    assert!(lines.len() >= 2, "{lines:?}");
    for l in &lines {
        assert_eq!(l["result_code"], 0);
        assert_eq!(l["data"]["TranslationList"].as_array().unwrap().len(), 1, "{l}");
    }
    assert_eq!(texts(lines.last().unwrap()), ["Hallo"]);
    // Cumulative: each line extends the one before.
    let all: Vec<String> = lines.iter().map(|l| texts(l)[0].clone()).collect();
    assert!(all.contains(&"Hal".to_owned()), "{all:?}");
    for w in all.windows(2) {
        assert!(w[1].starts_with(&w[0]), "{all:?}");
    }
}

#[tokio::test]
async fn translate_many_items_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let (fake, h) = setup(dir.path()).await;
    fake.script(reply("A"));
    fake.script(reply("B"));
    let (_, v) = h.json(Method::POST, PLAIN, &body("en", &["a", "b"])).await;
    assert_eq!(texts(&v), ["A", "B"]);
    let users: Vec<_> = fake.calls().iter().map(|c| c.body["messages"][1]["content"].clone()).collect();
    assert_eq!(users, [json!("a"), json!("b")]);

    // The stream: finished items stay, the last line holds both.
    fake.script(Script::Sse(vec!["C".into()], Duration::from_millis(1)));
    fake.script(Script::Sse(vec!["D".into()], Duration::from_millis(1)));
    let (_, _, b) =
        h.call(Method::POST, STREAM, true, Some("application/json"), body("en", &["c", "d"]).to_string()).await;
    let lines = AiHarness::lines(&b);
    assert_eq!(texts(lines.last().unwrap()), ["C", "D"]);
    assert!(lines.iter().any(|l| texts(l) == ["C"]), "{lines:?}");
}

#[tokio::test]
async fn translate_error_sets_response_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let (fake, h) = setup(dir.path()).await;
    fake.script(Script::Status(500));
    let (s, v) = h.json(Method::POST, PLAIN, &body("en", &["Hello"])).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["result_code"], 100_008);
    assert_eq!(v["data"]["ResponseMetadata"]["Error"]["Code"], "100008");
    assert_eq!(v["data"]["ResponseMetadata"]["Error"]["Message"], v["message"]);
    assert_eq!(v["data"]["TranslationList"], json!([]));

    // Second item fails: the first stays, in the stream too.
    fake.script(reply("A"));
    fake.script(Script::Status(500));
    let (_, v) = h.json(Method::POST, PLAIN, &body("en", &["a", "b"])).await;
    assert_eq!(v["result_code"], 100_008);
    assert_eq!(texts(&v), ["A"]);
    fake.script(Script::Sse(vec!["A".into()], Duration::from_millis(1)));
    fake.script(Script::Status(500));
    let (_, _, b) =
        h.call(Method::POST, STREAM, true, Some("application/json"), body("en", &["a", "b"]).to_string()).await;
    let last = AiHarness::lines(&b).pop().unwrap();
    assert_eq!(last["result_code"], 100_008);
    assert_eq!(last["data"]["ResponseMetadata"]["Error"]["Code"], "100008");
    assert_eq!(texts(&last), ["A"]);
}

#[tokio::test]
async fn translate_not_set_up_shape() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let h = AiHarness::new(dir.path(), None).await;
    let (_, v) = h.json(Method::POST, PLAIN, &body("en", &["Hello"])).await;
    assert_eq!(v["result_code"], 100_004);
    assert_eq!(v["message"], "AI is not set up in libreboox.");
    assert_eq!(v["data"]["ResponseMetadata"]["Error"]["Code"], "100004");
    assert_eq!(v["data"]["TranslationList"], json!([]));
    let (_, _, b) =
        h.call(Method::POST, STREAM, true, Some("application/json"), body("en", &["Hello"]).to_string()).await;
    let lines = AiHarness::lines(&b);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["result_code"], 100_004);
    assert_eq!(lines[0]["data"]["ResponseMetadata"]["Error"]["Code"], "100004");
    assert!(fake.calls().is_empty());
}

#[tokio::test]
async fn translate_caps_items_at_50() {
    let dir = tempfile::tempdir().unwrap();
    let (fake, h) = setup(dir.path()).await;
    let many: Vec<&str> = vec!["x"; 51];
    for uri in [PLAIN, STREAM] {
        let (s, v) = h.json(Method::POST, uri, &body("en", &many)).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{uri}");
        assert_eq!(v["code"], -1);
    }
    assert!(fake.calls().is_empty());
    // 50 are fine.
    fake.script(reply("y"));
    let (s, v) = h.json(Method::POST, PLAIN, &body("en", &many[..50])).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(texts(&v).len(), 50);
    assert_eq!(fake.calls().len(), 50);
}

#[tokio::test]
async fn translate_stream_lines_are_captured_without_the_bearer() {
    let dir = tempfile::tempdir().unwrap();
    let (fake, h) = setup(dir.path()).await;
    h.st.settings.update(&h.st.store, |i| i.ai.capture_until = Some(NOW + 3600)).await.unwrap();
    h.st.ai.capture.turned_on().await;
    fake.script(Script::Sse(vec!["Hal".into(), "lo".into()], Duration::from_millis(1)));
    let (_, _, b) =
        h.call(Method::POST, STREAM, true, Some("application/json"), body("en", &["Hello"]).to_string()).await;
    assert_eq!(texts(AiHarness::lines(&b).last().unwrap()), ["Hallo"]);
    let folder = h.data.join("ai-capture");
    let mut raw = String::new();
    for _ in 0..100 {
        raw = std::fs::read_dir(&folder)
            .map(|rd| rd.flatten().map(|e| std::fs::read_to_string(e.path()).unwrap_or_default()).collect())
            .unwrap_or_default();
        if raw.contains("Hallo") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(raw.contains("Hallo"), "{raw}");
    assert!(raw.contains("TranslationList"), "{raw}");
    assert!(!raw.contains(&h.bearer), "{raw}");
}

fn quick(keepalive_ms: u64, idle_ms: u64) -> libreboox::ai::client::Timings {
    libreboox::ai::client::Timings {
        keepalive: Duration::from_millis(keepalive_ms),
        idle: Duration::from_millis(idle_ms),
        ..Default::default()
    }
}

#[tokio::test]
async fn translate_stream_keeps_alive_while_waiting_for_the_upstream() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let h = AiHarness::with_timings(dir.path(), Some(&fake), quick(100, 5000)).await;
    fake.script(Script::Delay(
        Duration::from_millis(700),
        Box::new(Script::Sse(vec!["Hallo".into()], Duration::from_millis(1))),
    ));
    let (_, _, b) =
        h.call(Method::POST, STREAM, true, Some("application/json"), body("en", &["Hello"]).to_string()).await;
    let lines = AiHarness::lines(&b);
    let first = lines.iter().position(|l| texts(l) == ["Hallo"]).unwrap();
    assert!(first >= 2, "keepalive lines come before the first token: {lines:?}");
    for l in &lines[..first] {
        assert_eq!(l["result_code"], 0);
        assert_eq!(texts(l), [""]);
    }
    assert_eq!(texts(lines.last().unwrap()), ["Hallo"]);
}

#[tokio::test]
async fn translate_stream_upstream_silence_is_100008() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let h = AiHarness::with_timings(dir.path(), Some(&fake), quick(100, 400)).await;
    fake.script(Script::Hang);
    let (_, _, b) =
        h.call(Method::POST, STREAM, true, Some("application/json"), body("en", &["Hello"]).to_string()).await;
    let last = AiHarness::lines(&b).pop().unwrap();
    assert_eq!(last["result_code"], 100_008);
    assert_eq!(last["data"]["ResponseMetadata"]["Error"]["Code"], "100008");
}

#[tokio::test]
async fn translate_stream_hang_up_stops_the_upstream_call() {
    use tower::ServiceExt;
    let dir = tempfile::tempdir().unwrap();
    let (fake, h) = setup(dir.path()).await;
    fake.script(Script::Hang);
    let r = axum::http::Request::builder()
        .method(Method::POST)
        .uri(STREAM)
        .header(header::HOST, support::harness::HOST)
        .header(header::AUTHORIZATION, format!("Bearer {}", h.bearer))
        .header(header::CONTENT_TYPE, "application/json")
        .body(axum::body::Body::from(body("en", &["Hello"]).to_string()))
        .unwrap();
    let res = h.app.clone().oneshot(r).await.unwrap();
    for _ in 0..100 {
        if h.st.ai.upstream.available_permits() < 4 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(h.st.ai.upstream.available_permits(), 3, "the call holds a permit");
    drop(res);
    for _ in 0..100 {
        if h.st.ai.upstream.available_permits() == 4 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the upstream call kept its permit after the tablet hung up");
}

#[tokio::test]
async fn translate_blank_items_are_answered_empty_without_a_call() {
    let dir = tempfile::tempdir().unwrap();
    let (fake, h) = setup(dir.path()).await;
    fake.script(reply("B"));
    let (_, v) = h.json(Method::POST, PLAIN, &body("en", &["", "b", "  "])).await;
    assert_eq!(texts(&v), ["", "B", ""]);
    assert_eq!(fake.calls().len(), 1);
    let (_, _, b) =
        h.call(Method::POST, STREAM, true, Some("application/json"), body("en", &["", " "]).to_string()).await;
    assert_eq!(texts(AiHarness::lines(&b).last().unwrap()), ["", ""]);
    assert_eq!(fake.calls().len(), 1);
}
