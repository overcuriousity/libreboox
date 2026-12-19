#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The reading assistant `POST /api/v2/service/ai/reading` (R§2): `init` enveloped, `chat` and
//! `highlight` streamed as deltas, a final line, follow-up questions and a closing empty final.

mod support;

use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::http::{Method, StatusCode, header};
use libreboox::ai::client::Timings;
use libreboox::settings::Prompt;
use serde_json::{Value, json};
use support::fake_ai::{FakeAi, Script};
use support::harness::{AiHarness, KEY};

const URI: &str = "/api/v2/service/ai/reading";
const MIB: usize = 1 << 20;

fn sse(parts: &[&str]) -> Script {
    Script::Sse(parts.iter().map(|s| (*s).to_owned()).collect(), Duration::from_millis(5))
}

fn completion(text: &str) -> Script {
    Script::Json(json!({"choices": [{"index": 0, "message": {"role": "assistant", "content": text}}]}))
}

fn chat_body(params: Value, message: Value) -> Value {
    json!({
        "Action": "chat",
        "ConversationId": "conv-1",
        "ClusterType": "reading",
        "Engine": "e",
        "Model": "m",
        "Params": params,
        "UserMessage": message,
    })
}

fn ask(text: &str) -> Value {
    json!([{"type": "text", "text": text}])
}

async fn stream(h: &AiHarness, body: &Value) -> Vec<Value> {
    let (s, hd, b) = h.call(Method::POST, URI, true, Some("application/json"), body.to_string()).await;
    assert_eq!(s, StatusCode::OK);
    assert!(hd[header::CONTENT_TYPE].to_str().unwrap().starts_with("text/plain"), "{hd:?}");
    AiHarness::lines(&b)
}

fn res_list(l: &Value) -> Vec<String> {
    l["data"]["resList"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_owned()).collect()
}

/// The messages of the `n`th upstream call.
fn messages(fake: &FakeAi, n: usize) -> Vec<Value> {
    fake.calls()[n].body["messages"].as_array().unwrap().clone()
}

async fn capture_on(h: &AiHarness) {
    let until = h.now.load(Ordering::SeqCst) + 86_400;
    h.st.settings.update(&h.st.store, |i| i.ai.capture_until = Some(until)).await.unwrap();
}

fn captured(h: &AiHarness) -> String {
    let Ok(rd) = std::fs::read_dir(h.data.join("ai-capture")) else { return String::new() };
    rd.map(|f| std::fs::read_to_string(f.unwrap().path()).unwrap()).collect()
}

#[tokio::test]
async fn init_returns_system_prompt_enveloped() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    let body =
        json!({"Action": "init", "Params": {"Author": "Ann Author", "BookName": "Big Book", "BookContent": "x"}});
    let (s, v) = h.json(Method::POST, URI, &body).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!((v["code"].clone(), v["result_code"].clone()), (json!(0), json!(0)), "{v}");
    let p = v["data"]["systemPrompt"].as_str().unwrap();
    assert!(p.contains("Ann Author") && p.contains("Big Book"), "{p}");
    assert!(fake.calls().is_empty());
}

#[tokio::test]
async fn reading_streams_deltas_then_final() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    fake.script(sse(&["a", "b"]));
    let lines = stream(&h, &chat_body(json!({"EnableFollowUp": false}), ask("Why?"))).await;
    let lists: Vec<(bool, Vec<String>)> = lines.iter().map(|l| (l["final"].as_bool().unwrap(), res_list(l))).collect();
    assert_eq!(
        lists,
        vec![
            (false, vec!["a".to_owned()]),
            (false, vec!["b".to_owned()]),
            (true, vec!["ab".to_owned()]),
            (true, vec![]),
        ],
        "{lines:?}"
    );
    for l in &lines {
        assert_eq!(l["result_code"], 0);
        assert_eq!(l["follow_up_start"], false);
        assert_eq!(l["data"]["userRecordId"], lines[0]["data"]["userRecordId"]);
        assert_eq!(l["data"]["aiRecordId"], lines[0]["data"]["aiRecordId"]);
    }
    assert_eq!(fake.calls().len(), 1);
    let call = &fake.calls()[0];
    assert_eq!(call.path, "/v1/chat/completions");
    assert_eq!(call.body["model"], "c");
    assert_eq!(call.body["stream"], true);
    let m = messages(&fake, 0);
    assert_eq!(m[0]["role"], "system");
    assert_eq!(m.last().unwrap()["role"], "user");
    assert_eq!(m.last().unwrap()["content"], "Why?");

    // Both records are stored in the conversation, the AI record with the whole text.
    let (count, records) = h.st.store.ai_records("conv-1", None, 10).await.unwrap();
    assert_eq!(count, 2);
    assert_eq!(records[0]["account"], "ai");
    assert_eq!(records[0]["content"], "ab");
    assert_eq!(records[0]["uniqueId"], lines[0]["data"]["aiRecordId"]);
    assert_eq!(records[1]["account"], "user");
    assert_eq!(records[1]["content"], "Why?");
    assert_eq!(records[1]["uniqueId"], lines[0]["data"]["userRecordId"]);
}

#[tokio::test]
async fn follow_ups_after_final() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    fake.script(sse(&["An", "swer"]));
    fake.script(completion("1. Q1\nQ2\n\n- Q3\nQ4"));
    let lines = stream(&h, &chat_body(json!({"EnableFollowUp": true}), ask("Why?"))).await;
    let n = lines.len();
    assert!(n >= 7, "{lines:?}");
    assert_eq!((lines[n - 6]["final"].clone(), res_list(&lines[n - 6])), (json!(true), vec!["Answer".to_owned()]));
    assert_eq!(lines[n - 5]["follow_up_start"], true, "{lines:?}");
    assert_eq!(lines[n - 5]["final"], false);
    assert!(res_list(&lines[n - 5]).is_empty());
    let qs: Vec<Vec<String>> = lines[n - 4..n - 1].iter().map(res_list).collect();
    assert_eq!(qs, vec![vec!["Q1".to_owned()], vec!["Q2".to_owned()], vec!["Q3".to_owned()]], "{lines:?}");
    for l in &lines[n - 4..n - 1] {
        assert_eq!(l["final"], false);
    }
    assert_eq!((lines[n - 1]["final"].clone(), res_list(&lines[n - 1])), (json!(true), vec![]));

    // The second call is a non-streamed chat call with the question and the answer.
    assert_eq!(fake.calls().len(), 2);
    let second = &fake.calls()[1];
    assert_eq!(second.body["model"], "c");
    assert_eq!(second.body["stream"], false);
    let text = second.body["messages"].to_string();
    assert!(text.contains("Give 3 follow-up questions, one per line") && text.contains("Answer"), "{text}");

    let (_, records) = h.st.store.ai_records("conv-1", None, 10).await.unwrap();
    assert_eq!(records[0]["followUpQuestions"], json!(["Q1", "Q2", "Q3"]));
    assert_eq!(records[0]["content"], "Answer");
}

#[tokio::test]
async fn follow_up_failure_is_silent() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    fake.script(sse(&["ok"]));
    fake.script(Script::Status(500));
    let lines = stream(&h, &chat_body(json!({"EnableFollowUp": true}), ask("Why?"))).await;
    assert!(lines.iter().all(|l| l["result_code"] == 0), "{lines:?}");
    let last = lines.last().unwrap();
    assert_eq!((last["final"].clone(), res_list(last)), (json!(true), vec![]), "{lines:?}");
    assert!(lines.iter().any(|l| l["final"] == true && res_list(l) == ["ok"]), "{lines:?}");
    let (_, records) = h.st.store.ai_records("conv-1", None, 10).await.unwrap();
    assert_eq!(records[0]["content"], "ok");
    assert_eq!(records[0]["followUpQuestions"], json!([]));
}

#[tokio::test]
async fn image_parts_become_data_urls_from_own_oss() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    let png = b"\x89PNG\r\n\x1a\nimage-bytes".to_vec();
    let url = h.put_blob("ai/page.png", "image/png", &png).await;
    fake.script(sse(&["seen"]));
    let msg = json!([{"type": "text", "text": "What is on this page?"},
                     {"type": "image_url", "image_url": {"url": url}},
                     {"type": "text", "text": "And below it?"}]);
    let lines = stream(&h, &chat_body(json!({}), msg)).await;
    assert!(lines.iter().any(|l| l["final"] == true && res_list(l) == ["seen"]), "{lines:?}");
    let call = &fake.calls()[0];
    assert_eq!(call.body["model"], "v");
    let user = messages(&fake, 0).last().unwrap().clone();
    assert_eq!(user["role"], "user");
    let parts = user["content"].as_array().unwrap();
    assert!(parts.iter().any(|p| p["type"] == "text" && p["text"] == "What is on this page?"), "{parts:?}");
    // In the order the tablet sent them.
    let kinds: Vec<&str> = parts.iter().map(|p| p["type"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["text", "image_url", "text"]);
    assert_eq!(parts[2]["text"], "And below it?");
    let img = parts.iter().find(|p| p["type"] == "image_url").unwrap();
    use base64::Engine;
    let expect = format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(&png));
    assert_eq!(img["image_url"]["url"], expect);
}

#[tokio::test]
async fn foreign_image_is_dropped_never_fetched() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    fake.script(sse(&["text only"]));
    let msg = json!([{"type": "text", "text": "Look"},
                     {"type": "image_url", "image_url": {"url": "https://example.org/x.png"}},
                     {"type": "image_url", "image_url": {"url": format!("{}/x.png", fake.url)}}]);
    let lines = stream(&h, &chat_body(json!({}), msg)).await;
    assert!(lines.iter().any(|l| l["final"] == true && res_list(l) == ["text only"]), "{lines:?}");
    // Only the chat call reached the fake; the URL pointing at it was never fetched.
    let calls = fake.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].path, "/v1/chat/completions");
    assert_eq!(calls[0].body["model"], "c");
    let all = calls[0].body.to_string();
    assert!(!all.contains("image_url") && !all.contains("example.org"), "{all}");
}

#[tokio::test]
async fn no_vision_model_with_image_is_not_set_up() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    h.st.settings.update(&h.st.store, |i| i.ai.models.vision = None).await.unwrap();
    let url = h.put_blob("ai/page.png", "image/png", b"\x89PNG\r\n\x1a\nx").await;
    let msg = json!([{"type": "text", "text": "What?"}, {"type": "image_url", "image_url": {"url": url}}]);
    let lines = stream(&h, &chat_body(json!({}), msg)).await;
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0]["result_code"], 100_004);
    assert_eq!(lines[0]["message"], "AI is not set up in libreboox.");
    assert_eq!(lines[0]["final"], true);
    assert!(fake.calls().is_empty());
}

#[tokio::test]
async fn book_content_trimmed_to_context_window() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    fake.script(sse(&["x"]));
    let book = format!("abcdefghij{}", "Z".repeat(90));
    h.st.settings
        .update(&h.st.store, |i| _ = i.ai.builtin.insert("reading".into(), "Own system prompt.".into()))
        .await
        .unwrap();
    let params = json!({"ContextWindow": "10", "BookContent": book, "SystemInfo": "Stale tablet copy."});
    stream(&h, &chat_body(params, ask("Q"))).await;
    let system = messages(&fake, 0)[0]["content"].as_str().unwrap().to_owned();
    assert!(system.starts_with("Own system prompt."), "the owner's reading text, not SystemInfo: {system}");
    assert!(!system.contains("Stale tablet copy."), "{system}");
    assert!(system.contains("abcdefghij") && !system.contains('Z'), "{system}");

    // A missing or non-numeric window keeps 32 000 characters.
    for window in [json!(null), json!("lots")] {
        let book = format!("{}{}", "a".repeat(32_000), "Z".repeat(10));
        let params = json!({"ContextWindow": window, "BookContent": book});
        stream(&h, &chat_body(params, ask("Q"))).await;
        let n = fake.calls().len() - 1;
        let system = messages(&fake, n)[0]["content"].as_str().unwrap().to_owned();
        assert!(system.contains(&"a".repeat(32_000)) && !system.contains('Z'), "{window}");
    }
    // A number works as well.
    stream(&h, &chat_body(json!({"ContextWindow": 3, "BookContent": "abcZ"}), ask("Q"))).await;
    let n = fake.calls().len() - 1;
    let system = messages(&fake, n)[0]["content"].as_str().unwrap().to_owned();
    assert!(system.contains("abc") && !system.contains('Z'), "{system}");
}

#[tokio::test]
async fn scene_and_highlight_pick_the_template() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    h.st.settings
        .update(&h.st.store, |i| {
            i.ai.prompts.push(Prompt {
                kind: Default::default(),
                name: "deep_read".into(),
                title: "Deep read".into(),
                scene: "reading".into(),
                template: "Deep-read {book} by {author}.".into(),
            })
        })
        .await
        .unwrap();
    fake.script(sse(&["x"]));
    let body = json!({
        "Action": "highlight",
        "ConversationId": "conv-2",
        "Params": {"AuthorName": "Ann", "BookName": "Book", "HighlightType": "deep_read",
                   "HighlightText": "the marked passage", "EnableFollowUp": false},
        "UserMessage": ask("Explain"),
    });
    stream(&h, &body).await;
    let m = messages(&fake, 0);
    assert_eq!(m[0]["content"], "Deep-read Book by Ann.");
    let user = m.last().unwrap()["content"].to_string();
    assert!(user.contains("Explain") && user.contains("the marked passage"), "{user}");

    // An unknown scene falls back to the built-in reading prompt.
    let body = chat_body(json!({"Scene": "summary", "AuthorName": "Ann", "BookName": "Book"}), ask("Q"));
    stream(&h, &body).await;
    let system = messages(&fake, 1)[0]["content"].as_str().unwrap().to_owned();
    assert!(system.contains("reading assistant") && system.contains("\"Book\" by Ann"), "{system}");
}

#[tokio::test]
async fn upstream_drop_mid_stream_keeps_text_and_ends() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    fake.script(Script::DropAfter(vec!["Hel".into()]));
    fake.script(completion("Q1"));
    let lines = stream(&h, &chat_body(json!({"EnableFollowUp": true}), ask("Q"))).await;
    assert!(lines.iter().all(|l| l["follow_up_start"] == false), "no follow-ups after a break: {lines:?}");
    assert_eq!(fake.calls().len(), 1);
    assert!(lines.iter().all(|l| l["result_code"] == 0), "{lines:?}");
    let n = lines.len();
    assert_eq!((lines[n - 2]["final"].clone(), res_list(&lines[n - 2])), (json!(true), vec!["Hel".to_owned()]));
    assert_eq!((lines[n - 1]["final"].clone(), res_list(&lines[n - 1])), (json!(true), vec![]));
    let (_, records) = h.st.store.ai_records("conv-1", None, 10).await.unwrap();
    assert_eq!(records[0]["content"], "Hel");
}

#[tokio::test]
async fn upstream_error_before_text_is_100008() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    fake.script(Script::Status(401));
    let lines = stream(&h, &chat_body(json!({"EnableFollowUp": true}), ask("Q"))).await;
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0]["result_code"], 100_008);
    assert_eq!(lines[0]["message"], "The AI endpoint refused the request.");
    assert_eq!(lines[0]["final"], true);
    assert_eq!(fake.calls().len(), 1, "no follow-up call after a failure");
}

#[tokio::test]
async fn slow_upstream_gets_keepalives_then_100008() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let t = Timings { keepalive: Duration::from_millis(100), idle: Duration::from_millis(350), ..Timings::default() };
    let h = AiHarness::with_timings(dir.path(), Some(&fake), t).await;
    fake.script(Script::Hang);
    let lines = stream(&h, &chat_body(json!({}), ask("Q"))).await;
    let n = lines.len();
    assert!(n >= 3, "{lines:?}");
    for l in &lines[..n - 1] {
        assert_eq!((l["result_code"].clone(), l["final"].clone()), (json!(0), json!(false)), "{l}");
        assert!(res_list(l).is_empty(), "{l}");
    }
    assert_eq!(lines[n - 1]["result_code"], 100_008);
    assert_eq!(lines[n - 1]["final"], true);
}

#[tokio::test]
async fn reading_body_over_4_mib_is_413() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    let mut big = chat_body(json!({}), ask("Q")).to_string().into_bytes();
    big.resize(4 * MIB + 1, b' ');
    let (s, _, b) = h.call(Method::POST, URI, true, Some("application/json"), big).await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(serde_json::from_slice::<Value>(&b).unwrap()["code"], -1);
    // A chunked body without a declared length is cut off too.
    let mut big = chat_body(json!({}), ask("Q")).to_string().into_bytes();
    big.resize(4 * MIB + 1, b' ');
    let chunks: Vec<Result<Vec<u8>, std::io::Error>> = big.chunks(MIB).map(|c| Ok(c.to_vec())).collect();
    let body = axum::body::Body::from_stream(futures_util::stream::iter(chunks));
    let (s, _, _) = h.call(Method::POST, URI, true, Some("application/json"), body).await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(fake.calls().is_empty());
}

#[tokio::test]
async fn reading_not_set_up() {
    let dir = tempfile::tempdir().unwrap();
    let h = AiHarness::new(dir.path(), None).await;
    let (s, v) =
        h.json(Method::POST, URI, &json!({"Action": "init", "Params": {"Author": "A", "BookName": "B"}})).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        v,
        json!({"code": 100_004, "result_code": 100_004, "message": "AI is not set up in libreboox.", "data": null})
    );
    let lines = stream(&h, &chat_body(json!({}), ask("Q"))).await;
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(
        lines[0],
        json!({"result_code": 100_004, "message": "AI is not set up in libreboox.", "final": true,
               "follow_up_start": false,
               "data": {"resList": [], "totalWord": 0, "userRecordId": "", "aiRecordId": ""}})
    );
    let (count, _) = h.st.store.ai_records("conv-1", None, 10).await.unwrap();
    assert_eq!(count, 0);
}

/// Plain `#[tokio::test]` (current thread): the log capture sees every event.
#[tokio::test]
async fn reading_never_logs_secrets() {
    let logs = support::logs::capture();
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    capture_on(&h).await;
    fake.script(sse(&["Hel", "lo"]));
    fake.script(Script::Status(401));
    let msg = json!([{"type": "text", "text": "the question"},
                     {"type": "image_url", "image_url": {"url": "https://example.org/x.png?k=1"}}]);
    let lines = stream(&h, &chat_body(json!({"EnableFollowUp": true}), msg)).await;
    assert!(lines.iter().any(|l| res_list(l) == ["Hello"]), "{lines:?}");
    fake.script(Script::Status(500));
    stream(&h, &chat_body(json!({}), ask("again"))).await;
    // The key did travel upstream, as the bearer.
    assert_eq!(fake.calls()[0].auth.as_deref(), Some(format!("Bearer {KEY}").as_str()));
    let text = logs.text();
    for secret in [KEY, h.bearer.as_str(), "the question", "Hello", "example.org"] {
        assert!(!text.contains(secret), "log holds {secret:?}: {text}");
    }
    let cap = captured(&h);
    assert!(!cap.is_empty());
    assert!(!cap.contains(KEY) && !cap.contains(&h.bearer), "{cap}");
}

#[tokio::test]
async fn streamed_lines_are_captured_without_the_bearer() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    capture_on(&h).await;
    fake.script(sse(&["cap", "tured"]));
    stream(&h, &chat_body(json!({"EnableFollowUp": false}), ask("Q"))).await;
    // The capture task writes the queued lines in its own time.
    let mut cap = String::new();
    let mut lines: Vec<Value> = vec![];
    for _ in 0..200 {
        cap = captured(&h);
        lines = cap.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        if lines.iter().filter(|l| l["dir"] == "to_tablet").count() >= 4 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let to: Vec<&Value> = lines.iter().filter(|l| l["dir"] == "to_tablet").collect();
    assert_eq!(to.len(), 4, "{lines:?}");
    let to_text = serde_json::to_string(&to).unwrap();
    assert!(to_text.contains("tured") && to_text.contains("captured"), "{to_text}");
    assert!(lines.iter().any(|l| l["dir"] == "from_tablet"), "{lines:?}");
    assert!(!cap.contains(&h.bearer) && !cap.contains(KEY), "{cap}");
}

#[tokio::test]
async fn interrupt_ends_stream_status_5() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    fake.script(Script::Sse(vec!["a".into(), "b".into()], Duration::from_secs(5)));
    // Interrupt once the upstream call has reached the fake: an interrupt in the moment between
    // registering the stream and sending the call would end it with no call at all.
    let stop = async {
        while fake.calls().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(h.st.ai.interrupt("conv-1"), "the stream is registered");
    };
    let started = std::time::Instant::now();
    let body = chat_body(json!({"EnableFollowUp": true}), ask("Q"));
    let (lines, ()) = tokio::join!(stream(&h, &body), stop);
    assert!(started.elapsed() < Duration::from_secs(4), "{lines:?}");
    let n = lines.len();
    assert!(lines.iter().all(|l| l["result_code"] == 0), "{lines:?}");
    assert_eq!(lines[n - 1]["final"], true);
    assert!(res_list(&lines[n - 1]).is_empty());
    assert!(lines.iter().all(|l| l["follow_up_start"] == false), "{lines:?}");
    let (_, records) = h.st.store.ai_records("conv-1", None, 10).await.unwrap();
    assert_eq!(records[0]["status"], 5);
    assert_eq!(fake.calls().len(), 1);
}

#[tokio::test]
async fn keepalives_while_waiting_for_the_answer_headers() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let t = Timings { keepalive: Duration::from_millis(100), ..Timings::default() };
    let h = AiHarness::with_timings(dir.path(), Some(&fake), t).await;
    fake.script(Script::Delay(Duration::from_millis(450), Box::new(sse(&["late"]))));
    let lines = stream(&h, &chat_body(json!({"EnableFollowUp": false}), ask("Q"))).await;
    let first = lines.iter().position(|l| !res_list(l).is_empty()).unwrap();
    assert!(first >= 2, "{lines:?}");
    for l in &lines[..first] {
        assert_eq!((l["result_code"].clone(), l["final"].clone()), (json!(0), json!(false)), "{l}");
    }
    assert_eq!(res_list(&lines[first]), ["late"]);
    let n = lines.len();
    assert_eq!((lines[n - 2]["final"].clone(), res_list(&lines[n - 2])), (json!(true), vec!["late".to_owned()]));
}

#[tokio::test]
async fn history_roles_filtered_and_capped() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    fake.script(sse(&["x"]));
    let mut hist: Vec<Value> = (0..90)
        .map(|i| {
            let role = ["user", "assistant", "system"][i % 3];
            json!({"role": role, "content": format!("h{i}")})
        })
        .collect();
    hist.push(json!({"role": "tool", "content": "t"}));
    h.st.settings.update(&h.st.store, |i| _ = i.ai.builtin.insert("reading".into(), "S".into())).await.unwrap();
    let mut body = chat_body(json!({}), ask("now"));
    body["HistoryMessages"] = Value::Array(hist);
    stream(&h, &body).await;
    let m = messages(&fake, 0);
    assert_eq!(m[0], json!({"role": "system", "content": "S"}));
    assert_eq!(m.last().unwrap(), &json!({"role": "user", "content": "now"}));
    let between = &m[1..m.len() - 1];
    assert_eq!(between.len(), 40);
    assert!(between.iter().all(|x| x["role"] == "user" || x["role"] == "assistant"), "{between:?}");
    // 60 user/assistant items were sent; the newest 40 are kept, in order.
    assert_eq!(between[0]["content"], "h30");
    assert_eq!(between[39]["content"], "h88");
}

/// The tablet's reading history: the owner's role (`ai` for answers) and `content` as parts.
#[tokio::test]
async fn history_ai_role_and_parts() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    fake.script(sse(&["x"]));
    h.st.settings.update(&h.st.store, |i| _ = i.ai.builtin.insert("reading".into(), "S".into())).await.unwrap();
    let mut body = chat_body(json!({}), ask("now"));
    body["HistoryMessages"] = json!([
        {"role": "user", "content": [
            {"type": "text", "text": "q1"},
            {"type": "image_url", "image_url": {"url": "https://example.invalid/i.png"}},
            {"type": "text", "text": "q2"},
        ]},
        {"role": "ai", "content": [{"type": "text", "text": "a1"}]},
    ]);
    stream(&h, &body).await;
    let m = messages(&fake, 0);
    assert_eq!(m[1], json!({"role": "user", "content": "q1\nq2"}));
    assert_eq!(m[2], json!({"role": "assistant", "content": "a1"}));
}

#[tokio::test]
async fn empty_answer_ends_with_empty_lists() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    fake.script(sse(&[]));
    let lines = stream(&h, &chat_body(json!({"EnableFollowUp": true}), ask("Q"))).await;
    assert_eq!(lines.len(), 2, "{lines:?}");
    for l in &lines {
        assert_eq!((l["result_code"].clone(), l["final"].clone()), (json!(0), json!(true)), "{l}");
        assert!(res_list(l).is_empty(), "{l}");
    }
    assert_eq!(fake.calls().len(), 1);
}

#[tokio::test]
async fn owner_reading_text_and_scene_prompts_are_used_and_names_recorded() {
    use libreboox::ai::seen::{self, Kind};
    use libreboox::settings::Prompt;
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    h.st.settings
        .update(&h.st.store, |i| {
            i.ai.builtin.insert("reading".into(), "Mine: {book} by {author}.".into());
            i.ai.prompts.push(Prompt {
                kind: Default::default(),
                name: "explain".into(),
                title: "Explain".into(),
                scene: "conversation".into(),
                template: "Explain {text} from {book}.".into(),
            });
        })
        .await
        .unwrap();
    // init hands out the owner's reading text.
    let (_, v) =
        h.json(Method::POST, URI, &json!({"Action": "init", "Params": {"Author": "A", "BookName": "B"}})).await;
    assert_eq!(v["data"]["systemPrompt"], "Mine: B by A.");

    // A question with a scene the owner named a prompt after gets that prompt.
    fake.script(sse(&["x"]));
    let params = json!({"Scene": "explain", "BookName": "B", "EnableFollowUp": false});
    stream(&h, &chat_body(params, ask("Q"))).await;
    let system = messages(&fake, 0)[0]["content"].as_str().unwrap().to_owned();
    assert!(system.starts_with("Explain  from B."), "{system}");
    // Highlight type names a prompt that does not exist: the owner's reading text.
    fake.script(sse(&["x"]));
    let mut body = chat_body(json!({"HighlightType": "bad name!", "BookName": "B", "EnableFollowUp": false}), ask("Q"));
    body["Action"] = json!("highlight");
    stream(&h, &body).await;
    let system = messages(&fake, 1)[0]["content"].as_str().unwrap().to_owned();
    assert!(system.starts_with("Mine: B by ."), "{system}");

    let scenes = seen::list(&h.st.store, Kind::ReadingScene).await.unwrap();
    assert_eq!(scenes.iter().map(|(v, _)| v.as_str()).collect::<Vec<_>>(), ["explain"]);
    assert!(seen::list(&h.st.store, Kind::Highlight).await.unwrap().is_empty(), "unfit names are not kept");
}
