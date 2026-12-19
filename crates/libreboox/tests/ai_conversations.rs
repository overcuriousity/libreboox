#![allow(clippy::unwrap_used, clippy::expect_used)]

//! B1: conversation storage routes, `users/anonymousId`, `modelConfig` and the prompt list.

mod support;

use std::sync::atomic::Ordering;

use axum::http::{Method, StatusCode};
use libreboox::settings::{ModelRef, Prompt, TabletModel};
use serde_json::{Value, json};
use support::fake_ai::FakeAi;
use support::harness::{AiHarness, KEY};

const CONV: &str = "/api/v2/service/ai/conversation";

async fn get(h: &AiHarness, uri: &str) -> (StatusCode, Value) {
    let (s, _, b) = h.call(Method::GET, uri, true, None, "").await;
    (s, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

async fn send(h: &AiHarness, method: Method, uri: &str) -> (StatusCode, Value) {
    let (s, _, b) = h.call(method, uri, true, None, "").await;
    (s, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

fn model(id: &str, name: &str, upstream: &str, default: bool) -> TabletModel {
    TabletModel { id: id.into(), name: name.into(), upstream: ModelRef::new("default", upstream), default }
}

fn prompt(name: &str, title: &str, scene: &str) -> Prompt {
    Prompt {
        kind: Default::default(),
        name: name.into(),
        title: title.into(),
        scene: scene.into(),
        template: "{text}".into(),
    }
}

#[tokio::test]
async fn anonymous_id_is_the_uid() {
    let dir = tempfile::tempdir().unwrap();
    let h = AiHarness::new(dir.path(), None).await;
    let (s, v) = get(&h, "/api/v2/users/anonymousId").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!((v["code"].clone(), v["data"]["anonymousId"].clone()), (json!(0), json!(h.uid())));
    // The bearer is needed.
    let (s, _, _) = h.call(Method::GET, "/api/v2/users/anonymousId", false, None, "").await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn create_list_rename_delete_conversation() {
    let dir = tempfile::tempdir().unwrap();
    let h = AiHarness::new(dir.path(), None).await;
    let bean = json!({"uniqueId": "c1", "name": "A", "bookInfo": {"bookName": "B"}, "createAt": 5, "selected": true});
    let (s, v) = h.json(Method::POST, CONV, &bean).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["code"], 0);
    assert_eq!((v["data"]["uniqueId"].clone(), v["data"]["name"].clone()), (json!("c1"), json!("A")));
    assert_eq!(v["data"]["bookInfo"]["bookName"], "B");

    let (_, v) = get(&h, CONV).await;
    assert_eq!((v["data"]["count"].clone(), v["data"]["list"][0]["name"].clone()), (json!(1), json!("A")));

    let (s, v) = h.json(Method::PUT, &format!("{CONV}/c1"), &json!({"name": "Z"})).await;
    assert_eq!((s, v["code"].clone(), v["data"].clone()), (StatusCode::OK, json!(0), json!("ok")));
    let (_, v) = get(&h, CONV).await;
    assert_eq!(v["data"]["list"][0]["name"], "Z");
    assert_eq!(v["data"]["list"][0]["bookInfo"]["bookName"], "B", "a rename keeps bookInfo");

    // Query: name contains.
    let (_, v) = get(&h, &format!("{CONV}?query=z")).await;
    assert_eq!(v["data"]["count"], 1);
    let (_, v) = get(&h, &format!("{CONV}?query=nothing")).await;
    assert_eq!((v["data"]["count"].clone(), v["data"]["list"].clone()), (json!(0), json!([])));

    let (_, v) = send(&h, Method::DELETE, &format!("{CONV}/c1")).await;
    assert_eq!((v["code"].clone(), v["data"].clone()), (json!(0), json!("ok")));
    let (_, v) = get(&h, CONV).await;
    assert_eq!(v["data"]["count"], 0);

    // Delete all.
    for id in ["a", "b"] {
        h.json(Method::POST, CONV, &json!({"uniqueId": id, "name": id})).await;
    }
    let (_, v) = send(&h, Method::DELETE, CONV).await;
    assert_eq!(v["data"], "ok");
    let (_, v) = get(&h, CONV).await;
    assert_eq!(v["data"]["count"], 0);
}

#[tokio::test]
async fn conversation_list_pages_with_a_cursor_and_clamps_the_size() {
    let dir = tempfile::tempdir().unwrap();
    let h = AiHarness::new(dir.path(), None).await;
    for (i, id) in ["a", "b", "c"].into_iter().enumerate() {
        h.now.store(1_800_000_000 + i as i64, Ordering::SeqCst);
        h.json(Method::POST, CONV, &json!({"uniqueId": id, "name": id})).await;
    }
    let (_, v) = get(&h, &format!("{CONV}?pageSize=2")).await;
    let ids: Vec<_> = v["data"]["list"].as_array().unwrap().iter().map(|c| c["uniqueId"].clone()).collect();
    assert_eq!((v["data"]["count"].clone(), ids), (json!(3), vec![json!("c"), json!("b")]));
    let (_, v) = get(&h, &format!("{CONV}?pageSize=2&recordId=b")).await;
    assert_eq!((v["data"]["count"].clone(), v["data"]["list"][0]["uniqueId"].clone()), (json!(3), json!("a")));
    // Junk and out-of-range sizes fall back to the default or the limits.
    for q in ["pageSize=x", "pageSize=0", "pageSize=100000", "pageSize=-4"] {
        let (s, v) = get(&h, &format!("{CONV}?{q}")).await;
        assert_eq!((s, v["data"]["count"].clone()), (StatusCode::OK, json!(3)), "{q}");
    }
}

/// Fills `c1` with records r1..r5 (oldest first); the ids.
async fn fill(h: &AiHarness) -> Vec<String> {
    h.json(Method::POST, CONV, &json!({"uniqueId": "c1", "name": "A"})).await;
    let mut ids = vec![];
    for (i, text) in ["one apple", "two", "three Apple", "four", "five"].into_iter().enumerate() {
        let account = if i % 2 == 0 { "user" } else { "ai" };
        ids.push(h.st.store.ai_record_add("c1", account, text, &json!({"scene": "conversation"})).await.unwrap());
    }
    ids
}

#[tokio::test]
async fn records_listed_newest_first_with_cursor() {
    let dir = tempfile::tempdir().unwrap();
    let h = AiHarness::new(dir.path(), None).await;
    let ids = fill(&h).await;
    let uri = format!("{CONV}/c1/record");
    let (s, v) = get(&h, &format!("{uri}?pageSize=2")).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["data"]["count"], 5);
    let got: Vec<_> = v["data"]["list"].as_array().unwrap().iter().map(|r| r["content"].clone()).collect();
    assert_eq!(got, vec![json!("five"), json!("four")]);
    assert_eq!(v["data"]["list"][0]["conversation"], "c1");
    assert_eq!(v["data"]["list"][0]["scene"], "conversation");
    // Older than the last one seen.
    let (_, v) = get(&h, &format!("{uri}?pageSize=2&recordId={}", ids[3])).await;
    let got: Vec<_> = v["data"]["list"].as_array().unwrap().iter().map(|r| r["content"].clone()).collect();
    assert_eq!(got, vec![json!("three Apple"), json!("two")]);
    assert_eq!(v["data"]["count"], 5);
    // Default page size 20 returns all; an unknown conversation lists nothing.
    let (_, v) = get(&h, &uri).await;
    assert_eq!(v["data"]["list"].as_array().unwrap().len(), 5);
    let (_, v) = get(&h, &format!("{CONV}/nope/record")).await;
    assert_eq!((v["data"]["count"].clone(), v["data"]["list"].clone()), (json!(0), json!([])));
    // `query` is content contains, case ignored; count is all matching.
    let (_, v) = get(&h, &format!("{uri}?query=apple&pageSize=1")).await;
    assert_eq!(v["data"]["count"], 2);
    assert_eq!(v["data"]["list"].as_array().unwrap().len(), 1);
    assert_eq!(v["data"]["list"][0]["content"], "three Apple");
    let (_, v) = get(&h, &format!("{uri}?query=apple&recordId={}", ids[2])).await;
    assert_eq!((v["data"]["count"].clone(), v["data"]["list"][0]["content"].clone()), (json!(2), json!("one apple")));
}

#[tokio::test]
async fn delete_one_record() {
    let dir = tempfile::tempdir().unwrap();
    let h = AiHarness::new(dir.path(), None).await;
    let ids = fill(&h).await;
    let (s, v) = send(&h, Method::DELETE, &format!("{CONV}/c1/record/{}", ids[1])).await;
    assert_eq!((s, v["code"].clone(), v["data"].clone()), (StatusCode::OK, json!(0), json!("ok")));
    let (_, v) = get(&h, &format!("{CONV}/c1/record")).await;
    assert_eq!(v["data"]["count"], 4);
    // Another conversation's id removes nothing.
    h.json(Method::POST, CONV, &json!({"uniqueId": "c2", "name": "B"})).await;
    send(&h, Method::DELETE, &format!("{CONV}/c2/record/{}", ids[0])).await;
    let (_, v) = get(&h, &format!("{CONV}/c1/record")).await;
    assert_eq!(v["data"]["count"], 4);
}

#[tokio::test]
async fn interrupt_cancels_a_registered_stream() {
    let dir = tempfile::tempdir().unwrap();
    let h = AiHarness::new(dir.path(), None).await;
    let guard = h.st.ai.register("c1");
    assert!(!guard.token().is_cancelled());
    let (s, v) = send(&h, Method::POST, &format!("{CONV}/c1/interrupt")).await;
    assert_eq!((s, v["code"].clone(), v["data"].clone()), (StatusCode::OK, json!(0), json!("ok")));
    assert!(guard.token().is_cancelled());
    // Nothing running is not an error.
    let (s, v) = send(&h, Method::POST, &format!("{CONV}/other/interrupt")).await;
    assert_eq!((s, v["data"].clone()), (StatusCode::OK, json!("ok")));
}

#[tokio::test]
async fn model_config_without_bearer_lists_owner_models() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    h.st.settings
        .update(&h.st.store, |i| {
            i.ai.tablet_models =
                vec![model("0a1b2c3d", "Fast", "gpt-fast", false), model("4e5f6a7b", "Deep", "gpt-deep", true)];
        })
        .await
        .unwrap();
    let (s, _, b) = h.call(Method::GET, "/api/v2/service/ai/modelConfig?page=1&pageSize=20", false, None, "").await;
    assert_eq!(s, StatusCode::OK);
    let v: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(v["code"], 0);
    assert_eq!(v["data"]["count"], 2);
    let list = v["data"]["list"].as_array().unwrap();
    assert_eq!(list.len(), 2);
    for (row, (id, name, normal)) in list.iter().zip([("0a1b2c3d", "Fast", false), ("4e5f6a7b", "Deep", true)]) {
        assert_eq!(row["uniqueId"], id);
        assert_eq!(row["model"], id);
        assert_eq!(row["name"], name);
        assert_eq!(row["engine"], "libreboox");
        assert_eq!(row["isNormal"], normal);
        assert_eq!(row["isShow"], true);
        assert_eq!(row["level"], 0);
        assert!(row["createdAt"].is_i64() && row["updatedAt"].is_i64());
    }
    // Paging is honoured; the count stays the total.
    let (_, _, b) = h.call(Method::GET, "/api/v2/service/ai/modelConfig?page=2&pageSize=1", false, None, "").await;
    let v: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!((v["data"]["count"].clone(), v["data"]["list"][0]["name"].clone()), (json!(2), json!("Deep")));
    assert_eq!(fake.calls().len(), 0, "no upstream call");
}

#[tokio::test]
async fn model_config_default_row_when_empty() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    let (_, _, b) = h.call(Method::GET, "/api/v2/service/ai/modelConfig", false, None, "").await;
    let v: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(v["data"]["count"], 1);
    let row = &v["data"]["list"][0];
    assert_eq!(
        (row["uniqueId"].clone(), row["name"].clone(), row["engine"].clone(), row["model"].clone()),
        (json!("default"), json!("libreboox"), json!("libreboox"), json!("default"))
    );
    assert_eq!((row["isNormal"].clone(), row["isShow"].clone()), (json!(true), json!(true)));
}

#[tokio::test]
async fn prompt_list_is_not_enveloped_as_ok() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    h.st.settings
        .update(&h.st.store, |i| {
            i.ai.prompts = vec![
                prompt("ask", "Ask", "conversation"),
                prompt("summarize", "Summarize", "conversation"),
                prompt("proof", "Proofread", "writing"),
            ];
        })
        .await
        .unwrap();
    let (s, v) = get(&h, "/api/1/ai/prompt/list?page=1&pageSize=20&scene=conversation").await;
    assert_eq!(s, StatusCode::OK);
    let o = v.as_object().unwrap();
    assert!(!o.contains_key("code"), "{v}");
    assert_eq!((v["result_code"].clone(), v["message"].clone()), (json!(0), json!("")));
    let d = &v["data"];
    assert_eq!(
        d["rows"],
        json!([
            {"key": "ask", "desc": "Ask", "scene": "conversation"},
            {"key": "summarize", "desc": "Summarize", "scene": "conversation"},
        ])
    );
    assert_eq!((d["rowCount"].clone(), d["pageCount"].clone(), d["pageSize"].clone()), (json!(2), json!(1), json!(20)));
    assert_eq!((d["unloginCacheDays"].clone(), d["wordCount"].clone()), (json!(30), json!(100_000)));
    // Another scene; the default scene is "conversation".
    let (_, v) = get(&h, "/api/1/ai/prompt/list?scene=writing").await;
    assert_eq!(v["data"]["rows"], json!([{"key": "proof", "desc": "Proofread", "scene": "writing"}]));
    assert_eq!(v["data"]["pageSize"], 20);
    let (_, v) = get(&h, "/api/1/ai/prompt/list").await;
    assert_eq!(v["data"]["rowCount"], 2);
}

#[tokio::test]
async fn prompt_list_default_row() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    for (uri, scene) in [
        ("/api/1/ai/prompt/list?scene=conversation", "conversation"),
        ("/api/1/ai/prompt/list?scene=unknown", "unknown"),
    ] {
        let (_, v) = get(&h, uri).await;
        assert_eq!(v["data"]["rows"], json!([{"key": "default", "desc": "Ask", "scene": scene}]), "{uri}");
        assert_eq!(v["data"]["rowCount"], 1);
    }
}

#[tokio::test]
async fn conversation_body_over_256k_is_413() {
    let dir = tempfile::tempdir().unwrap();
    let h = AiHarness::new(dir.path(), None).await;
    let big = json!({"uniqueId": "c1", "name": "x".repeat(300 * 1024)}).to_string();
    let (s, _, b) = h.call(Method::POST, CONV, true, Some("application/json"), big.clone()).await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(serde_json::from_slice::<Value>(&b).unwrap()["code"], -1);
    let (s, _, _) = h.call(Method::PUT, &format!("{CONV}/c1"), true, Some("application/json"), big).await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);
    let (_, v) = get(&h, CONV).await;
    assert_eq!(v["data"]["count"], 0);
    // Not JSON: 400.
    let (s, _, _) = h.call(Method::POST, CONV, true, Some("application/json"), "[1").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn prompt_list_without_bearer() {
    // ksync's getPromptList sends no token; a 401 here left the tablet with no permission and
    // every question refused as "Insufficient remaining quota".
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    let (s, _, b) =
        h.call(Method::GET, "/api/1/ai/prompt/list?page=1&pageSize=20&scene=conversation", false, None, "").await;
    assert_eq!(s, StatusCode::OK);
    let v: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(v["result_code"], 0);
    assert!(!v["data"]["rows"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn lists_are_today_s_answer_when_not_set_up() {
    let dir = tempfile::tempdir().unwrap();
    let h = AiHarness::new(dir.path(), None).await;
    let (s, _, _) = h.call(Method::GET, "/api/v2/service/ai/modelConfig", false, None, "").await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _, _) = h.call(Method::GET, "/api/1/ai/prompt/list", true, None, "").await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    // Conversations and the anonymous id are storage: served without an endpoint.
    let (s, v) = get(&h, "/api/v2/users/anonymousId").await;
    assert_eq!((s, v["code"].clone()), (StatusCode::OK, json!(0)));
}

#[tokio::test]
async fn conversations_never_log_secrets() {
    let logs = support::logs::capture();
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    let until = h.now.load(Ordering::SeqCst) + 86_400;
    h.st.settings.update(&h.st.store, |i| i.ai.capture_until = Some(until)).await.unwrap();
    h.json(Method::POST, CONV, &json!({"uniqueId": "c1", "name": "A"})).await;
    h.st.store.ai_record_add("c1", "user", "secret question", &json!({})).await.unwrap();
    get(&h, &format!("{CONV}/c1/record?query=secret")).await;
    get(&h, "/api/v2/service/ai/modelConfig").await;
    get(&h, "/api/1/ai/prompt/list").await;
    send(&h, Method::POST, &format!("{CONV}/c1/interrupt")).await;
    let mut all = logs.text();
    for f in std::fs::read_dir(h.data.join("ai-capture")).unwrap() {
        all.push_str(&std::fs::read_to_string(f.unwrap().path()).unwrap());
    }
    for s in [KEY, h.bearer.as_str()] {
        assert!(!all.contains(s), "a secret reached a log or the capture file");
    }
    assert!(!logs.text().contains("secret question"), "{}", logs.text());
}

#[tokio::test]
async fn record_query_crosses_scan_steps() {
    let dir = tempfile::tempdir().unwrap();
    let h = AiHarness::new(dir.path(), None).await;
    h.json(Method::POST, CONV, &json!({"uniqueId": "c1", "name": "A"})).await;
    let mut ids = vec![];
    for i in 0..1200 {
        let text = if i % 3 == 0 { format!("Needle {i}") } else { format!("hay {i}") };
        ids.push(h.st.store.ai_record_add("c1", "user", &text, &json!({})).await.unwrap());
    }
    let uri = format!("{CONV}/c1/record?query=NEEDLE&pageSize=3");
    let (_, v) = get(&h, &uri).await;
    assert_eq!(v["data"]["count"], 400);
    assert_eq!(v["data"]["list"][0]["content"], "Needle 1197");
    // The cursor (record 150, newest-first position 1049) lies in the second step; its own
    // match is excluded and the page continues with the next older matches.
    let (_, v) = get(&h, &format!("{uri}&recordId={}", ids[150])).await;
    let got: Vec<_> = v["data"]["list"].as_array().unwrap().iter().map(|r| r["content"].clone()).collect();
    assert_eq!(v["data"]["count"], 400);
    assert_eq!(got, vec![json!("Needle 147"), json!("Needle 144"), json!("Needle 141")]);
    // A cursor that is not a record starts from the newest.
    let (_, v) = get(&h, &format!("{uri}&recordId=nope")).await;
    assert_eq!(v["data"]["list"][0]["content"], "Needle 1197");
}
