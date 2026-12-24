#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Upgrades from 2026.12.25 and 2026.12.26, which had an engram integration: its address, prompts
//! and token go when settings load, and `{notes}` in an ordinary prompt fills in nothing.

mod support;

use std::time::Duration;

use axum::http::{Method, StatusCode};
use libreboox::settings::Settings;
use libreboox::store::Store;
use serde_json::{Value, json};
use support::fake_ai::{FakeAi, Script};
use support::harness::AiHarness;

const TOKEN: &str = "engram:token";
const CHAT: &str = "/api/1/service/sendMessageWithStream";
const READING: &str = "/api/1/service/ai/reading";

/// An `ai` row as 2026.12.26 stored it, its Chat model at `url`.
fn old_row(url: &str) -> Value {
    let prompt = |name: &str, title: &str, kind: &str, template: &str| json!({"name": name, "title": title, "scene": "conversation", "template": template, "kind": kind});
    json!({
        "endpoints": [{"id": "default", "name": "", "url": url}],
        "models": {"chat": {"endpoint": "default", "model": "c"}, "vision": null, "translation": null,
                   "summary": null, "minutes": null, "transcription": null},
        "tablet_models": [],
        "prompts": [
            prompt("ask-engram", "Ask engram", "engram_ask", ""),
            prompt("plain", "Plain", "model", "Say {text}"),
            prompt("keep-to-engram", "Keep to engram", "engram_keep", ""),
            prompt("with-notes", "With notes", "model", "Use these.\n{notes}"),
            prompt("only-notes", "Only notes", "model", "{notes}"),
        ],
        "builtin": {"reading": "{notes}"},
        "capture_until": null,
        "engram": {"url": "https://notes.example.org/"},
    })
}

async fn put_ai(store: &Store, row: &Value) {
    sqlx::query(
        "INSERT INTO setting (key, value, updated_at) VALUES ('ai', ?, 1) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(row.to_string())
    .execute(store.pool())
    .await
    .unwrap();
}

async fn stored_ai(store: &Store) -> String {
    sqlx::query_scalar("SELECT value FROM setting WHERE key = 'ai'").fetch_one(store.pool()).await.unwrap()
}

fn names(s: &Settings) -> Vec<String> {
    s.current().ai.prompts.iter().map(|p| p.name.clone()).collect()
}

#[tokio::test]
async fn the_address_the_prompts_and_the_token_go_when_settings_load() {
    let logs = support::logs::capture();
    let dir = tempfile::tempdir().unwrap();
    let h = AiHarness::new(dir.path(), None).await;
    let store = &h.st.store;
    put_ai(store, &old_row("http://127.0.0.1:9/v1")).await;
    store.set_secret(TOKEN, "made-up-token").await.unwrap();
    store.set_secret("ai:key:default", "sk-made-up").await.unwrap();

    let s = Settings::load(store).await.unwrap();
    assert!(s.unreadable().is_empty());
    assert_eq!(names(&s), ["plain", "with-notes", "only-notes"]);
    assert_eq!(s.current().ai.endpoints.len(), 1, "the rest stays");
    assert_eq!(s.current().ai.models.chat.as_ref().unwrap().model, "c");
    assert_eq!(store.secret(TOKEN).await.unwrap(), None);
    assert_eq!(store.secret("ai:key:default").await.unwrap().as_deref(), Some("sk-made-up"));
    let row = stored_ai(store).await;
    assert!(!row.contains("engram") && !row.contains("notes.example.org"), "{row}");

    // Every later start finds nothing to do.
    let again = Settings::load(store).await.unwrap();
    assert_eq!(again.current().ai, s.current().ai);
    assert_eq!(stored_ai(store).await, row);
    let text = logs.text();
    assert!(!text.contains("made-up") && !text.contains("notes.example.org"), "{text}");
    assert_eq!(text.matches("engram").count(), 2, "said once, for the settings and for the token: {text}");
}

#[tokio::test]
async fn the_token_goes_without_ai_settings_and_with_an_unreadable_row() {
    let dir = tempfile::tempdir().unwrap();
    let h = AiHarness::new(dir.path(), None).await;
    let store = &h.st.store;
    sqlx::query("DELETE FROM setting WHERE key = 'ai'").execute(store.pool()).await.unwrap();
    store.set_secret(TOKEN, "made-up-token").await.unwrap();
    Settings::load(store).await.unwrap();
    assert_eq!(store.secret(TOKEN).await.unwrap(), None);

    // Absent is fine too, and an unreadable row stays as it is.
    let broken = json!({"endpoints": 5, "engram": {"url": "https://notes.example.org/"}});
    put_ai(store, &broken).await;
    store.set_secret(TOKEN, "made-up-token").await.unwrap();
    let s = Settings::load(store).await.unwrap();
    assert_eq!(s.unreadable(), ["ai"]);
    assert_eq!(store.secret(TOKEN).await.unwrap(), None);
    assert_eq!(stored_ai(store).await, broken.to_string());
}

/// The settings as loaded can be saved again, and no `{notes}` reaches the model.
#[tokio::test]
async fn notes_in_an_ordinary_prompt_fills_in_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    put_ai(&h.st.store, &old_row(&fake.url)).await;
    let old = Settings::load(&h.st.store).await.unwrap().current().ai.clone();
    h.st.settings.update(&h.st.store, |i| i.ai = old).await.expect("every prompt is still valid");

    let sse = || Script::Sse(vec!["ok".into()], Duration::from_millis(5));
    let send = async |uri: &str, body: Value| {
        fake.script(sse());
        let (s, _, _) = h.call(Method::POST, uri, true, Some("application/json"), body.to_string()).await;
        assert_eq!(s, StatusCode::OK);
        fake.calls().last().unwrap().body["messages"].clone()
    };
    let chat = |name: &str, text: &str| {
        json!({"ClusterType": "asking", "ConversationId": "", "CustomPrompt": "", "Engine": "onyx", "Model": "",
               "Options": {"Lang": ""}, "PromptType": name, "TextList": ["", "", "", text], "HistoryMessages": []})
    };
    let m = send(CHAT, chat("with-notes", "q")).await;
    assert_eq!(m[0]["role"], "system");
    assert_eq!(m[0]["content"].as_str().unwrap().trim(), "Use these.");
    let m = send(CHAT, chat("only-notes", "q")).await;
    assert_eq!(m, json!([{"role": "user", "content": "q"}]), "an empty system text is not sent");
    // A chip of a dropped prompt that the tablet still shows is an ordinary message.
    let m = send(CHAT, chat("", "Ask engram why?")).await;
    assert_eq!(m[1]["content"], "Ask engram why?");

    // The reading assistant, with the owner's `{notes}` in the built-in text.
    let m = send(
        READING,
        json!({"Action": "chat", "ConversationId": "c1", "ClusterType": "reading", "Engine": "e", "Model": "m",
               "Params": {"BookName": "Book", "EnableFollowUp": false},
               "UserMessage": [{"type": "text", "text": "Why?"}]}),
    )
    .await;
    assert_eq!(m, json!([{"role": "user", "content": "Why?"}]));
}
