#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The chat stream `POST /api/1/service/sendMessageWithStream` (R§1): request mapping, cumulative
//! NDJSON lines, records, upstream failures, keepalives, interrupt and capture.

mod support;

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use libreboox::ai::client::Timings;
use libreboox::ai::prompt::{self, Vars};
use libreboox::settings::{ModelRef, Prompt, TabletModel};
use serde_json::{Value, json};
use support::fake_ai::{FakeAi, Script};
use support::harness::{AiHarness, DEVICE, HOST};
use tower::ServiceExt;

const URI: &str = "/api/1/service/sendMessageWithStream";

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn sse(chunks: &[&str], gap: Duration) -> Script {
    Script::Sse(chunks.iter().map(|s| (*s).to_owned()).collect(), gap)
}

/// A reading request: author, book and page text, German, 100 words.
fn reading(conversation: &str, history: Vec<Value>) -> Value {
    json!({
        "ClusterType": "reading",
        "ConversationId": conversation,
        "CustomPrompt": "",
        "Engine": "onyx",
        "Model": "m1",
        "LatestAiRecordCreatedAt": 0,
        "Options": {"Lang": "de", "WordCount": 100},
        "OutputFormat": "markdown",
        "PromptType": "",
        "RecordId": "",
        "UserRecordId": "",
        "TextList": ["Ann", "Book", "the page text"],
        "HistoryMessages": history,
    })
}

/// Sends `body` with the bearer; status, content type and the NDJSON lines.
async fn chat(h: &AiHarness, body: &Value) -> (StatusCode, String, Vec<Value>) {
    let (s, hd, b) = h.call(Method::POST, URI, true, Some("application/json; charset=utf-8"), body.to_string()).await;
    let ct = hd.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_owned();
    let lines =
        if ct.starts_with("text/plain") { AiHarness::lines(&b) } else { vec![serde_json::from_slice(&b).unwrap()] };
    (s, ct, lines)
}

fn res_list(l: &Value) -> Vec<String> {
    l["data"]["resList"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_owned()).collect()
}

/// The records of `conversation`, oldest first.
async fn records(h: &AiHarness, conversation: &str) -> Vec<Value> {
    let (_, mut list) = h.st.store.ai_records(conversation, None, 100).await.unwrap();
    list.reverse();
    list
}

fn messages(call: &Value) -> Vec<(String, String)> {
    call["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| (m["role"].as_str().unwrap().to_owned(), m["content"].as_str().unwrap().to_owned()))
        .collect()
}

#[tokio::test]
async fn chat_maps_request_to_openai() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    fake.script(sse(&["ok"], ms(10)));
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    let history = vec![json!({"role": "user", "content": "q1"}), json!({"role": "assistant", "content": "a1"})];
    let (s, _, lines) = chat(&h, &reading("c-map", history)).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(lines.last().unwrap()["final"], true, "{lines:?}");
    let calls = fake.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].path, "/v1/chat/completions");
    let body = &calls[0].body;
    assert_eq!(body["model"], "c");
    assert_eq!(body["stream"], true);
    let vars = Vars { author: "Ann", book: "Book", text: "the page text", lang: "de", words: 100 };
    let system = format!("{}\n\nAnswer in de.", prompt::render(prompt::builtin("reading"), &vars));
    assert_eq!(
        messages(body),
        vec![
            ("system".into(), system),
            ("user".into(), "q1".into()),
            ("assistant".into(), "a1".into()),
            ("user".into(), "the page text".into()),
        ]
    );

    // Asking from the reader: the question is the 4th item; a custom prompt joins the system text.
    fake.script(sse(&["ok"], ms(10)));
    let mut b = reading("c-ask", vec![]);
    b["ClusterType"] = json!("asking");
    b["TextList"] = json!(["Ann", "Book", "", "Why?"]);
    b["CustomPrompt"] = json!("Be brief.");
    b["Options"] = json!(null);
    chat(&h, &b).await;
    let m = messages(&fake.calls()[1].body);
    assert_eq!(m[0], ("system".into(), format!("{}\n\nBe brief.", prompt::builtin("asking"))));
    assert_eq!(m[1], ("user".into(), "Why?".into()));
    assert_eq!(m.len(), 2);

    // docProcessing: the 3rd item.
    fake.script(sse(&["ok"], ms(10)));
    let mut b = reading("c-doc", vec![]);
    b["ClusterType"] = json!("docProcessing");
    b["TextList"] = json!(["", "", "the document"]);
    chat(&h, &b).await;
    let m = messages(&fake.calls()[2].body);
    assert_eq!(m.last().unwrap(), &("user".to_owned(), "the document".to_owned()));
}

#[tokio::test]
async fn chat_uses_owner_prompt_and_tablet_model() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    fake.script(sse(&["ok"], ms(10)));
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    h.st.settings
        .update(&h.st.store, |i| {
            i.ai.prompts.push(Prompt {
                name: "sum".into(),
                title: "Summary".into(),
                scene: "conversation".into(),
                template: "Summarise {book} by {author} in {lang}: {text}".into(),
            });
            i.ai.tablet_models.push(TabletModel {
                id: "0a1b2c3d".into(),
                name: "Big".into(),
                upstream: ModelRef::new("default", "big-model"),
                default: true,
            });
        })
        .await
        .unwrap();
    let mut b = reading("c-owner", vec![]);
    b["PromptType"] = json!("sum");
    b["Model"] = json!("0a1b2c3d");
    b["Options"] = json!({"Lang": "", "WordCount": 0});
    chat(&h, &b).await;
    let body = &fake.calls()[0].body;
    assert_eq!(body["model"], "big-model");
    assert_eq!(messages(body)[0], ("system".into(), "Summarise Book by Ann in : the page text".into()));

    // A chip types only its title: the prompt is picked by it.
    let mut chip = reading("c-chip", vec![]);
    chip["ClusterType"] = json!("asking");
    chip["TextList"] = json!(["", "", "", "summary: of what?"]);
    chip["Options"] = json!({});
    chat(&h, &chip).await;
    assert_eq!(messages(&fake.calls()[1].body)[0].1, "Summarise  by  in : summary: of what?");

    // An unknown prompt name and model id: the built-in prompt and the chat model.
    b["PromptType"] = json!("nope");
    b["Model"] = json!("ffffffff");
    chat(&h, &b).await;
    let body = &fake.calls()[2].body;
    assert_eq!(body["model"], "c");
    let vars = Vars { author: "Ann", book: "Book", text: "the page text", lang: "", words: 0 };
    assert_eq!(messages(body)[0].1, prompt::render(prompt::builtin("reading"), &vars));
}

#[tokio::test]
async fn chat_lines_are_cumulative_and_final() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    fake.script(sse(&["Hel", "lo"], ms(50)));
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    let (s, ct, lines) = chat(&h, &reading("c-lines", vec![])).await;
    assert_eq!(s, StatusCode::OK);
    assert!(ct.starts_with("text/plain"), "{ct}");
    let lists: Vec<Vec<String>> = lines.iter().map(res_list).collect();
    assert_eq!(lists, vec![vec!["Hel".to_owned()], vec!["Hello".to_owned()]], "{lines:?}");
    assert_eq!(lines[0]["final"], false);
    let last = lines.last().unwrap();
    assert_eq!(last["final"], true);
    assert_eq!(last["result_code"], 0);
    assert_eq!(last["data"]["totalWord"], 5);
    let (u, a) = (&lines[0]["data"]["userRecordId"], &lines[0]["data"]["aiRecordId"]);
    assert!(u.as_str().is_some_and(|s| !s.is_empty()) && a.as_str().is_some_and(|s| !s.is_empty()));
    assert_ne!(u, a);
    for l in &lines {
        assert_eq!((&l["data"]["userRecordId"], &l["data"]["aiRecordId"]), (u, a), "{l}");
    }

    // Many fast deltas: at most one line per 250 ms, the last one complete.
    let chunks: Vec<String> = (0..30).map(|i| format!("{i} ")).collect();
    fake.script(Script::Sse(chunks.clone(), ms(20)));
    let start = Instant::now();
    let (_, _, lines) = chat(&h, &reading("c-lines", vec![])).await;
    let took = start.elapsed().as_millis();
    let max = took / 250 + 2;
    assert!(lines.len() as u128 <= max, "{} lines in {took} ms", lines.len());
    assert_eq!(res_list(lines.last().unwrap()), vec![chunks.concat()]);
    // Cumulative: each line's text extends the one before.
    for w in lines.windows(2) {
        assert!(res_list(&w[1])[0].starts_with(&res_list(&w[0])[0]));
    }
}

#[tokio::test]
async fn chat_saves_records() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    fake.script(sse(&["Hel", "lo"], ms(10)));
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    let (_, _, lines) = chat(&h, &reading("c-rec", vec![])).await;
    let r = records(&h, "c-rec").await;
    assert_eq!(r.len(), 2, "{r:?}");
    assert_eq!(r[0]["account"], "user");
    assert_eq!(r[0]["content"], "the page text");
    assert_eq!(r[0]["action"], "chat");
    assert_eq!(r[0]["scene"], "reading");
    assert_eq!(r[0]["engine"], "onyx");
    assert_eq!(r[0]["model"], "m1");
    assert_eq!(r[0]["recordType"], 0);
    assert_eq!(r[1]["account"], "ai");
    assert_eq!(r[1]["content"], "Hello");
    assert_eq!(r[1]["status"], 0);
    assert_eq!(r[1]["userRecord"], r[0]["uniqueId"]);
    let last = lines.last().unwrap();
    assert_eq!(last["data"]["userRecordId"], r[0]["uniqueId"]);
    assert_eq!(last["data"]["aiRecordId"], r[1]["uniqueId"]);
    let (_, convs) = h.st.store.ai_conversations(None, 10, "").await.unwrap();
    assert_eq!(convs.len(), 1);
    assert_eq!(convs[0]["uniqueId"], "c-rec");
    assert_eq!(convs[0]["name"], "the page text");

    // A conversation the tablet did not name gets a new id; the name is the first 40 characters.
    fake.script(sse(&["x"], ms(10)));
    let mut b = reading("", vec![]);
    b["TextList"] = json!(["", "", "", "ä".repeat(50)]);
    b["ClusterType"] = json!("asking");
    chat(&h, &b).await;
    let (_, convs) = h.st.store.ai_conversations(None, 10, "").await.unwrap();
    assert_eq!(convs.len(), 2);
    let new = convs.iter().find(|c| c["uniqueId"] != "c-rec").unwrap();
    assert_eq!(new["name"], "ä".repeat(40));
}

#[tokio::test]
async fn upstream_drop_mid_stream_keeps_text_and_ends() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    fake.script(Script::DropAfter(vec!["Hel".into()]));
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    let (s, _, lines) = tokio::time::timeout(Duration::from_secs(10), chat(&h, &reading("c-drop", vec![])))
        .await
        .expect("the stream ends");
    assert_eq!(s, StatusCode::OK);
    let last = lines.last().unwrap();
    assert_eq!(last["final"], true, "{lines:?}");
    assert_eq!(last["result_code"], 0);
    assert_eq!(res_list(last), vec!["Hel".to_owned()]);
    assert_eq!(lines.iter().filter(|l| l["final"] == true).count(), 1);
    let r = records(&h, "c-drop").await;
    assert_eq!(r[1]["content"], "Hel");
}

#[tokio::test]
async fn upstream_error_before_text_is_100008() {
    let logs = support::logs::capture();
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    fake.script(Script::Status(500));
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    let (s, ct, lines) = chat(&h, &reading("c-500", vec![])).await;
    assert_eq!(s, StatusCode::OK);
    assert!(ct.starts_with("text/plain"));
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0]["result_code"], 100_008);
    assert_eq!(lines[0]["final"], true);
    assert_eq!(lines[0]["message"], "The AI endpoint did not answer.");
    let r = records(&h, "c-500").await;
    assert_eq!(r[1]["content"], "");

    // The endpoint refuses the key.
    fake.script(Script::Status(401));
    let (_, _, lines) = chat(&h, &reading("c-401", vec![])).await;
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0]["result_code"], 100_008);
    assert_eq!(lines[0]["message"], "The AI endpoint refused the request.");

    // Logs carry no prompt, page text, key or bearer.
    let log = logs.text();
    for s in ["the page text", "Ann", support::harness::KEY, &h.bearer] {
        assert!(!log.contains(s), "{s} in {log}");
    }
}

#[tokio::test]
async fn not_set_up_is_100004() {
    let dir = tempfile::tempdir().unwrap();
    let h = AiHarness::new(dir.path(), None).await;
    let (s, ct, lines) = chat(&h, &reading("c-off", vec![])).await;
    assert_eq!(s, StatusCode::OK);
    // The tablet reads this route line by line: one final line, as `service/ai/reading` answers.
    assert!(ct.starts_with("text/plain"), "{ct}");
    assert_eq!(
        lines,
        vec![json!({"result_code": 100_004, "message": "AI is not set up in libreboox.", "final": true,
                    "follow_up_start": false,
                    "data": {"resList": [], "totalWord": 0, "userRecordId": "", "aiRecordId": ""}})]
    );
    assert!(records(&h, "c-off").await.is_empty());
    let (s, _, _) = h.call(Method::POST, URI, true, Some("application/json"), "not json").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn slow_upstream_gets_keepalives_then_100008() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    fake.script(Script::Hang);
    let t = Timings { keepalive: ms(100), idle: ms(350), ..Timings::default() };
    let h = AiHarness::with_timings(dir.path(), Some(&fake), t).await;
    let (_, _, lines) = chat(&h, &reading("c-slow", vec![])).await;
    let (keep, last) = lines.split_at(lines.len() - 1);
    assert!(keep.len() >= 2, "{lines:?}");
    for k in keep {
        assert_eq!(k["result_code"], 0);
        assert_eq!(k["final"], false);
        assert_eq!(res_list(k), Vec::<String>::new());
    }
    assert_eq!(last[0]["result_code"], 100_008);
    assert_eq!(last[0]["final"], true);

    // Silence after some text (1 s gap, idle limit 350 ms): keepalives repeat the last line, then
    // the text so far ends the answer.
    fake.script(sse(&["Hi", " there"], ms(1000)));
    let (_, _, lines) = chat(&h, &reading("c-slow3", vec![])).await;
    let last = lines.last().unwrap();
    assert_eq!(last["final"], true, "{lines:?}");
    assert_eq!(last["result_code"], 0);
    assert_eq!(res_list(last), vec!["Hi".to_owned()]);
    let repeats = lines.iter().filter(|l| l["final"] == false && res_list(l) == vec!["Hi".to_owned()]).count();
    assert!(repeats >= 2, "{lines:?}");
    assert_eq!(records(&h, "c-slow3").await[1]["content"], "Hi");
}

#[tokio::test]
async fn keepalives_while_waiting_for_headers_and_permit() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    fake.script(Script::Delay(ms(450), Box::new(sse(&["ok"], ms(10)))));
    let t = Timings { keepalive: ms(100), ..Timings::default() };
    let h = AiHarness::with_timings(dir.path(), Some(&fake), t).await;
    let (_, _, lines) = chat(&h, &reading("c-late", vec![])).await;
    let (keep, last) = lines.split_at(lines.len() - 1);
    let empty = keep.iter().filter(|k| k["final"] == false && res_list(k).is_empty()).count();
    assert!(empty >= 2, "keepalives before the headers: {lines:?}");
    assert_eq!(res_list(&last[0]), vec!["ok".to_owned()]);

    // Every upstream permit taken: keepalives while waiting, the answer once one is free. Held
    // well past two keepalives, so a slow start of the request on a busy runner (the permits were
    // once free before the answer asked for one) still leaves keepalives to see.
    let permits = h.st.ai.upstream.clone().acquire_many_owned(4).await.unwrap();
    fake.script(sse(&["ok"], ms(10)));
    let release = async {
        tokio::time::sleep(ms(1500)).await;
        drop(permits);
    };
    let body = reading("c-busy", vec![]);
    let ((_, _, lines), ()) = tokio::join!(chat(&h, &body), release);
    let (keep, last) = lines.split_at(lines.len() - 1);
    let empty = keep.iter().filter(|k| k["final"] == false && res_list(k).is_empty()).count();
    assert!(empty >= 2, "keepalives while waiting for a permit: {lines:?}");
    assert_eq!(res_list(&last[0]), vec!["ok".to_owned()]);
}

#[tokio::test]
async fn interrupt_ends_stream_status_5() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    fake.script(sse(&["Hel", "lo"], Duration::from_secs(5)));
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    let start = Instant::now();
    let body = reading("c-int", vec![]);
    let call = chat(&h, &body);
    let interrupt = async {
        tokio::time::sleep(ms(500)).await;
        assert!(h.st.ai.interrupt("c-int"), "the stream is registered");
    };
    let ((_, _, lines), ()) = tokio::join!(call, interrupt);
    assert!(start.elapsed() < Duration::from_secs(4), "ended by the interrupt");
    let last = lines.last().unwrap();
    assert_eq!(last["final"], true, "{lines:?}");
    assert_eq!(res_list(last), vec!["Hel".to_owned()]);
    let r = records(&h, "c-int").await;
    assert_eq!(r[1]["status"], 5);
    assert_eq!(r[1]["content"], "Hel");
    assert!(!h.st.ai.interrupt("c-int"), "unregistered when the stream ends");
}

#[tokio::test]
async fn history_roles_filtered_and_capped() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    fake.script(sse(&["ok"], ms(10)));
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    let roles = ["user", "assistant", "system"];
    let history: Vec<Value> = (0..60).map(|i| json!({"role": roles[i % 3], "content": format!("h{i}")})).collect();
    chat(&h, &reading("c-hist", history)).await;
    let m = messages(&fake.calls()[0].body);
    assert_eq!(m.len(), 42, "{m:?}");
    assert_eq!(m[0].0, "system");
    let hist = &m[1..41];
    assert!(hist.iter().all(|(r, _)| r == "user" || r == "assistant"), "{hist:?}");
    // The last 40 of the 40 kept are forwarded, in order: h0, h1, h3, h4, … h58.
    let kept: Vec<String> = (0..60).filter(|i| i % 3 != 2).map(|i| format!("h{i}")).collect();
    let got: Vec<String> = hist.iter().map(|(_, c)| c.clone()).collect();
    assert_eq!(got, kept[kept.len() - 40..].to_vec());
    assert_eq!(m[41], ("user".to_owned(), "the page text".to_owned()));
}

/// The tablet names a turn by the record's owner: `ai` for answers (ksync `convertToHistoryMessage`).
#[tokio::test]
async fn history_ai_role_is_the_assistant() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    fake.script(sse(&["ok"], ms(10)));
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    let history = vec![json!({"role": "user", "content": "q1"}), json!({"role": "ai", "content": "a1"})];
    chat(&h, &reading("c-ai", history)).await;
    let m = messages(&fake.calls()[0].body);
    assert_eq!(m[1..3], [("user".to_owned(), "q1".to_owned()), ("assistant".to_owned(), "a1".to_owned())]);
}

#[tokio::test]
async fn streamed_lines_are_captured_without_the_bearer() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    fake.script(sse(&["Hel", "lo"], ms(10)));
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    let until = h.now.load(Ordering::SeqCst) + 86_400;
    h.st.settings.update(&h.st.store, |i| i.ai.capture_until = Some(until)).await.unwrap();
    chat(&h, &reading("c-cap", vec![])).await;
    let start = Instant::now();
    let lines = loop {
        let lines = captured(&h);
        let finals =
            lines.iter().filter(|l| l["dir"] == "to_tablet" && l["body"].to_string().contains("Hello")).count();
        if finals > 0 || start.elapsed() > Duration::from_secs(3) {
            break lines;
        }
        tokio::time::sleep(ms(20)).await;
    };
    let to: Vec<&Value> =
        lines.iter().filter(|l| l["dir"] == "to_tablet" && l["route"] == "/service/sendMessageWithStream").collect();
    assert!(to.len() >= 2, "{lines:?}");
    assert!(to.last().unwrap()["body"].to_string().contains("Hello"), "{lines:?}");
    assert!(lines.iter().any(|l| l["dir"] == "from_tablet"), "the request is captured too");
    let raw = serde_json::to_string(&lines).unwrap();
    assert!(!raw.contains(&h.bearer) && !raw.contains(support::harness::KEY), "{raw}");
    h.st.settings.update(&h.st.store, |i| i.ai.capture_until = None).await.unwrap();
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
async fn writing_sends_the_custom_prompt_as_the_question() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    fake.script(sse(&[], ms(10)));
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    let mut b = reading("c-write", vec![]);
    b["ClusterType"] = json!("writing");
    b["TextList"] = json!([]);
    b["CustomPrompt"] = json!("Write a poem about tea.");
    b["Options"] = json!({});
    let (_, _, lines) = chat(&h, &b).await;
    let m = messages(&fake.calls()[0].body);
    assert_eq!(
        m,
        vec![
            ("system".to_owned(), prompt::builtin("writing").to_owned()),
            ("user".to_owned(), "Write a poem about tea.".to_owned()),
        ]
    );
    assert_eq!(records(&h, "c-write").await[0]["content"], "Write a poem about tea.");
    // An empty answer: the final line has no text, as a keepalive.
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0]["final"], true);
    assert_eq!(lines[0]["result_code"], 0);
    assert_eq!(res_list(&lines[0]), Vec::<String>::new());
}

#[tokio::test]
async fn tablet_hang_up_stops_the_upstream_and_marks_interrupted() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    fake.script(sse(&["Hel", "lo"], Duration::from_secs(30)));
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    let r = Request::builder()
        .method(Method::POST)
        .uri(URI)
        .header(header::HOST, HOST)
        .header("DeviceUniqueId", DEVICE)
        .header(header::AUTHORIZATION, format!("Bearer {}", h.bearer))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(reading("c-gone", vec![]).to_string()))
        .unwrap();
    let res = h.app.clone().oneshot(r).await.unwrap();
    let mut body = res.into_body();
    let first = body.frame().await.unwrap().unwrap().into_data().unwrap();
    assert!(String::from_utf8_lossy(&first).contains("Hel"));
    assert_eq!(h.st.ai.upstream.available_permits(), 3, "the upstream call holds a permit");
    drop(body);
    let start = Instant::now();
    loop {
        let r = records(&h, "c-gone").await;
        if r[1]["status"] == 5 {
            assert_eq!(r[1]["content"], "Hel");
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(3), "not marked interrupted: {r:?}");
        tokio::time::sleep(ms(20)).await;
    }
    while h.st.ai.upstream.available_permits() < 4 {
        assert!(start.elapsed() < Duration::from_secs(3), "the permit is not back");
        tokio::time::sleep(ms(20)).await;
    }
    // The guard goes last, after the record and the permit: wait for it too.
    while h.st.ai.interrupt("c-gone") {
        assert!(start.elapsed() < Duration::from_secs(3), "still registered");
        tokio::time::sleep(ms(20)).await;
    }
}

#[tokio::test]
async fn store_failure_is_one_final_line() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    sqlx::query("DROP TABLE ai_record").execute(h.st.store.pool()).await.unwrap();
    let (s, ct, lines) = chat(&h, &reading("c-broken", vec![])).await;
    assert_eq!(s, StatusCode::OK);
    assert!(ct.starts_with("text/plain"), "{ct}");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(
        (lines[0]["result_code"].clone(), lines[0]["message"].clone(), lines[0]["final"].clone()),
        (json!(-1), json!("libreboox could not answer."), json!(true))
    );
    assert!(fake.calls().is_empty());
}
