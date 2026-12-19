#![allow(clippy::unwrap_used, clippy::expect_used)]

//! engram from the tablet's chat and reading assistant: the `{notes}` placeholder, the
//! `engram_ask` and `engram_keep` prompt kinds, and what happens while engram is not set up or
//! does not answer. A second `FakeAi` stands in for engram (it records any path).

mod support;

use std::time::Duration;

use axum::http::{Method, StatusCode, header};
use libreboox::settings::{ENGRAM_TOKEN, EngramConn, Prompt, PromptKind};
use serde_json::{Value, json};
use support::fake_ai::{Call, FakeAi, Script};
use support::harness::AiHarness;
use url::Url;

const CHAT: &str = "/api/1/service/sendMessageWithStream";
const READING: &str = "/api/1/service/ai/reading";

fn sse(chunks: &[&str]) -> Script {
    Script::Sse(chunks.iter().map(|s| (*s).to_owned()).collect(), Duration::from_millis(5))
}

fn prompt(name: &str, title: &str, kind: PromptKind, template: &str) -> Prompt {
    Prompt { name: name.into(), title: title.into(), scene: "conversation".into(), template: template.into(), kind }
}

/// A harness whose chat model is `model` and, with `engram`, engram at that fake (token `et-1`).
async fn harness(dir: &std::path::Path, model: &FakeAi, engram: Option<&FakeAi>, prompts: Vec<Prompt>) -> AiHarness {
    let h = AiHarness::new(dir, Some(model)).await;
    let conn = engram.map(|e| EngramConn { url: Url::parse(e.url.trim_end_matches("/v1")).unwrap() });
    if conn.is_some() {
        h.st.store.set_secret(ENGRAM_TOKEN, "et-1").await.unwrap();
    }
    h.st.settings
        .update(&h.st.store, |i| {
            i.ai.engram = conn;
            i.ai.prompts = prompts;
        })
        .await
        .unwrap();
    h
}

/// An asking chat from the AI assistant app with `text` and `history`.
fn chat_body(text: &str, history: Vec<Value>) -> Value {
    json!({
        "ClusterType": "asking",
        "ConversationId": "",
        "CustomPrompt": "",
        "Engine": "onyx",
        "Model": "",
        "Options": {"Lang": ""},
        "PromptType": "",
        "TextList": ["", "", "", text],
        "HistoryMessages": history,
    })
}

async fn lines(h: &AiHarness, uri: &str, body: &Value) -> Vec<Value> {
    let (s, hd, b) = h.call(Method::POST, uri, true, Some("application/json"), body.to_string()).await;
    assert_eq!(s, StatusCode::OK);
    assert!(hd[header::CONTENT_TYPE].to_str().unwrap().starts_with("text/plain"), "{hd:?}");
    AiHarness::lines(&b)
}

/// The final line's text and code.
fn last(lines: &[Value]) -> (String, i64) {
    let l = lines.iter().rev().find(|l| l["final"] == true && !l["data"]["resList"].as_array().unwrap().is_empty());
    let l = l.unwrap_or_else(|| lines.iter().rev().find(|l| l["final"] == true).unwrap());
    let text = l["data"]["resList"].as_array().unwrap().iter().filter_map(Value::as_str).collect::<String>();
    (text, l["result_code"].as_i64().unwrap())
}

fn hit(corpus: &str, title: &str, text: &str) -> Value {
    json!({"artifact_id": format!("a-{corpus}"), "corpus_id": corpus, "title": title, "text": text, "score": 0.9})
}

fn query(c: &Call) -> Vec<(String, String)> {
    url::form_urlencoded::parse(c.query.as_deref().unwrap_or("").as_bytes()).into_owned().collect()
}

#[tokio::test]
async fn keep_from_the_chat_captures_the_text_and_lists_related_notes() {
    let dir = tempfile::tempdir().unwrap();
    let (model, engram) = (FakeAi::start(), FakeAi::start());
    let keep = prompt("keep", "Keep to engram", PromptKind::EngramKeep, "unused");
    let h = harness(dir.path(), &model, Some(&engram), vec![keep]).await;
    engram.script(Script::Json(json!({"id": "c-new", "status": "ready", "duplicate": false})));
    engram.script(Script::Json(json!({"items": [
        hit("c-new", "The quote", "Patience is bitter."),
        hit("c-old", "Stoics", "On patience and its fruit, as Rousseau has it."),
    ], "next": null})));

    // The chip types its title; the owner writes the text after it.
    let out = lines(&h, CHAT, &chat_body("Keep to engram Patience is bitter.", vec![])).await;
    let (text, code) = last(&out);
    assert_eq!(code, 0);
    assert!(text.starts_with("Kept in engram."), "{text}");
    assert!(text.contains("Stoics"), "a related note is listed: {text}");
    assert!(!text.contains("The quote"), "the note just kept is left out: {text}");

    let calls = engram.calls();
    assert_eq!((calls[0].method.as_str(), calls[0].path.as_str()), ("POST", "/api/v1/capture"));
    assert_eq!(calls[0].auth.as_deref(), Some("Bearer et-1"));
    assert_eq!(calls[0].body, json!("Patience is bitter."));
    assert_eq!(calls[1].path, "/api/v1/search");
    assert!(query(&calls[1]).contains(&("q".into(), "Patience is bitter.".into())), "{:?}", calls[1]);
    assert!(model.calls().is_empty(), "keeping calls no chat model");

    // The title alone keeps the last answer in the conversation.
    engram.script(Script::Json(json!({"id": "c-old", "status": "ready", "duplicate": true})));
    engram.script(Script::Json(json!({"items": [], "next": null})));
    let history = vec![json!({"role": "user", "content": "q"}), json!({"role": "ai", "content": "The answer."})];
    let (text, _) = last(&lines(&h, CHAT, &chat_body("Keep to engram", history)).await);
    assert_eq!(engram.calls()[2].body, json!("The answer."));
    assert!(text.starts_with("Already in engram."), "a duplicate is said as such: {text}");
}

#[tokio::test]
async fn ask_from_the_chat_relays_engrams_answer_and_sources() {
    let dir = tempfile::tempdir().unwrap();
    let (model, engram) = (FakeAi::start(), FakeAi::start());
    let ask = prompt("ask", "Ask my notes", PromptKind::EngramAsk, "unused");
    let h = harness(dir.path(), &model, Some(&engram), vec![ask]).await;
    engram.script(Script::Json(json!({
        "answer": "You chose bge-m3 [1].",
        "citations": [hit("c1", "Embedder notes", "bge-m3 stays"), hit("c2", "Embedder notes", "again")],
        "abstained": false,
    })));
    let (text, code) = last(&lines(&h, CHAT, &chat_body("ask my notes: which embedder?", vec![])).await);
    assert_eq!(code, 0);
    assert_eq!(text, "You chose bge-m3 [1].\n\nSources:\n- Embedder notes");
    let calls = engram.calls();
    assert_eq!((calls[0].method.as_str(), calls[0].path.as_str()), ("POST", "/api/v1/ask"));
    assert_eq!(calls[0].body["q"], "which embedder?", "the title and its separator are not part of the question");
    assert!(model.calls().is_empty());

    // An abstention is shown as engram says it, without sources or a fallback to the chat model.
    engram.script(Script::Json(json!({"answer": "Your notes do not say.", "citations": [], "abstained": true})));
    let (text, _) = last(&lines(&h, CHAT, &chat_body("Ask my notes why?", vec![])).await);
    assert_eq!(text, "Your notes do not say.");
    assert!(model.calls().is_empty());
}

#[tokio::test]
async fn notes_placeholder_fills_excerpts_or_refuses_when_engram_fails() {
    let dir = tempfile::tempdir().unwrap();
    let (model, engram) = (FakeAi::start(), FakeAi::start());
    let p = prompt("withnotes", "With notes", PromptKind::Model, "Use these notes:\n{notes}");
    let h = harness(dir.path(), &model, Some(&engram), vec![p]).await;
    engram.script(Script::Json(
        json!({"items": [hit("c1", "T1", "text one"), hit("c2", "T2", "text two")], "next": null}),
    ));
    model.script(sse(&["ok"]));
    let mut body = chat_body("what about X?", vec![]);
    body["PromptType"] = json!("withnotes");
    let (text, _) = last(&lines(&h, CHAT, &body).await);
    assert_eq!(text, "ok");
    assert!(query(&engram.calls()[0]).contains(&("q".into(), "what about X?".into())));
    let system = model.calls()[0].body["messages"][0]["content"].as_str().unwrap().to_owned();
    assert_eq!(system, "Use these notes:\n[1] T1\ntext one\n\n[2] T2\ntext two");

    // engram fails: refused (decision d), and no chat-model call.
    engram.script(Script::Status(502));
    let out = lines(&h, CHAT, &body).await;
    let (text, code) = last(&out);
    assert_eq!(code, 100008);
    assert!(text.is_empty());
    assert!(out.iter().any(|l| l["message"] == "Your notes could not be searched."), "{out:?}");
    assert_eq!(model.calls().len(), 1);

    // A template without {notes} never calls engram.
    let before = engram.calls().len();
    model.script(sse(&["plain"]));
    lines(&h, CHAT, &chat_body("hello", vec![])).await;
    assert_eq!(engram.calls().len(), before);
}

#[tokio::test]
async fn without_engram_notes_is_empty_and_engram_kinds_are_not_set_up() {
    let dir = tempfile::tempdir().unwrap();
    let model = FakeAi::start();
    let prompts = vec![
        prompt("withnotes", "With notes", PromptKind::Model, "Notes: {notes}."),
        prompt("keep", "Keep to engram", PromptKind::EngramKeep, "unused"),
    ];
    let h = harness(dir.path(), &model, None, prompts).await;
    model.script(sse(&["ok"]));
    let mut body = chat_body("q", vec![]);
    body["PromptType"] = json!("withnotes");
    lines(&h, CHAT, &body).await;
    assert_eq!(model.calls()[0].body["messages"][0]["content"], "Notes: .");

    let (_, code) = last(&lines(&h, CHAT, &chat_body("Keep to engram this", vec![])).await);
    assert_eq!(code, 100004);
    assert_eq!(model.calls().len(), 1, "a kept text never goes to the chat model");
}

#[tokio::test]
async fn keep_from_a_highlight_records_the_book() {
    let dir = tempfile::tempdir().unwrap();
    let (model, engram) = (FakeAi::start(), FakeAi::start());
    let keep = Prompt { scene: "example".into(), ..prompt("example", "example", PromptKind::EngramKeep, "unused") };
    let h = harness(dir.path(), &model, Some(&engram), vec![keep]).await;
    engram.script(Script::Json(json!({"id": "c-new", "status": "ready", "duplicate": false})));
    engram.script(Script::Json(json!({"items": [], "next": null})));
    let body = json!({
        "Action": "highlight",
        "ConversationId": "conv-1",
        "ClusterType": "reading",
        "Engine": "e",
        "Model": "m",
        "Params": {"AuthorName": "Ann", "BookName": "Book", "HighlightType": "example",
                   "HighlightText": "A fine passage.", "EnableFollowUp": true},
        "UserMessage": [{"type": "text", "text": "Zum Beispiel"}],
    });
    let (text, code) = last(&lines(&h, READING, &body).await);
    assert_eq!(code, 0);
    assert_eq!(text, "Kept in engram.");
    assert_eq!(engram.calls()[0].body, json!("From \"Book\" by Ann\n\nA fine passage."));
    assert!(model.calls().is_empty(), "no follow-up questions either");
}

#[tokio::test]
async fn the_token_reaches_no_log_line() {
    let logs = support::logs::capture();
    let dir = tempfile::tempdir().unwrap();
    let (model, engram) = (FakeAi::start(), FakeAi::start());
    let p = prompt("withnotes", "With notes", PromptKind::Model, "{notes}");
    let keep = prompt("keep", "Keep to engram", PromptKind::EngramKeep, "");
    let h = harness(dir.path(), &model, Some(&engram), vec![p, keep]).await;
    for s in [Script::Status(401), Script::Status(500), Script::Json(json!({"nothing": true}))] {
        engram.script(s.clone());
        let mut body = chat_body("q", vec![]);
        body["PromptType"] = json!("withnotes");
        lines(&h, CHAT, &body).await;
        engram.script(s);
        lines(&h, CHAT, &chat_body("Keep to engram text", vec![])).await;
    }
    let text = logs.text();
    assert!(text.contains("engram_search") && text.contains("engram_capture"), "the failures are logged: {text}");
    assert!(!text.contains("et-1"), "{text}");
    assert!(!text.contains(engram.url.trim_end_matches("/v1")), "no URL in a log line: {text}");
}
