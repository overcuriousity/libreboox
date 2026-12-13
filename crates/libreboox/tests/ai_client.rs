#![allow(clippy::unwrap_used, clippy::expect_used)]

//! `ai::client` against the in-process fake upstream (`support::fake_ai`).

mod support;

use std::time::Duration;

use axum::Router;
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use futures_util::StreamExt;
use libreboox::ai::client::{AiClient, AiError, ChatRequest, Content, Message, Role, Timings, Upstream};
use serde_json::json;
use support::fake_ai::{FakeAi, Script};

const KEY: &str = "k-123";

fn up(fake: &FakeAi) -> Upstream {
    Upstream::new(fake.url.parse().unwrap(), Some(KEY.into()))
}

fn req() -> ChatRequest {
    ChatRequest {
        model: "m1".into(),
        messages: vec![Message { role: Role::User, content: Content::Text("hi".into()) }],
        max_tokens: None,
    }
}

async fn collect(client: &AiClient, up: &Upstream) -> Result<Vec<String>, AiError> {
    let s = client.chat_stream(up, &req()).await?;
    let items: Vec<Result<String, AiError>> = s.collect().await;
    items.into_iter().collect()
}

#[tokio::test]
async fn stream_joins_sse_deltas() {
    let fake = FakeAi::start();
    fake.script(Script::Sse(vec!["He".into(), "llo".into()], Duration::from_millis(5)));
    let client = AiClient::new(Timings::default());
    let parts = collect(&client, &up(&fake)).await.unwrap();
    assert_eq!(parts.concat(), "Hello");
    let calls = fake.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].path, "/v1/chat/completions");
    assert_eq!(calls[0].body["stream"], true);
    assert_eq!(calls[0].body["model"], "m1");
    assert_eq!(calls[0].body["messages"][0], json!({"role": "user", "content": "hi"}));
    assert_eq!(calls[0].auth.as_deref(), Some("Bearer k-123"));
}

#[tokio::test]
async fn stream_survives_split_utf8_and_comments() {
    let fake = FakeAi::start();
    let event = "data: {\"choices\":[{\"delta\":{\"content\":\"grü\"}}]}\n".as_bytes();
    // Split inside "ü" (two bytes) and inside the line.
    let cut = event.iter().position(|b| *b == 0xC3).unwrap() + 1;
    fake.script(Script::SseRaw(vec![
        b": ping\n\n".to_vec(),
        event[..cut].to_vec(),
        event[cut..].to_vec(),
        b"\r\n: keepalive\r\n".to_vec(),
        b"data: {\"choices\":[{\"delta\":{\"content\":\"n\"}}]}".to_vec(),
    ]));
    let client = AiClient::new(Timings::default());
    assert_eq!(collect(&client, &up(&fake)).await.unwrap().concat(), "grün");
}

#[tokio::test]
async fn stream_ignored_returns_json_once() {
    let fake = FakeAi::start();
    fake.script(Script::Json(json!({"choices": [{"message": {"content": "Hi"}}]})));
    let client = AiClient::new(Timings::default());
    assert_eq!(collect(&client, &up(&fake)).await.unwrap(), ["Hi"]);
}

#[tokio::test]
async fn reasoning_deltas_are_not_text() {
    let fake = FakeAi::start();
    fake.script(Script::SseRaw(vec![
        b"data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"thinking\"}}]}\n\n".to_vec(),
        b"data: {\"choices\":[{\"delta\":{\"content\":null,\"reasoning_content\":\"more\"}}]}\n\n".to_vec(),
        b"data: [DONE]\n\n".to_vec(),
    ]));
    let client = AiClient::new(Timings::default());
    assert_eq!(collect(&client, &up(&fake)).await.unwrap().concat(), "");
}

#[tokio::test]
async fn idle_upstream_times_out() {
    let fake = FakeAi::start();
    let client = AiClient::new(Timings { idle: Duration::from_millis(200), ..Timings::default() });
    // No answer at all.
    fake.script(Script::Hang);
    let err = collect(&client, &up(&fake)).await.unwrap_err();
    assert!(matches!(err, AiError::Timeout), "{err:?}");
    // Silence between chunks.
    let fake = FakeAi::start();
    fake.script(Script::Sse(vec!["a".into(), "b".into()], Duration::from_millis(600)));
    let mut s = Box::pin(client.chat_stream(&up(&fake), &req()).await.unwrap());
    assert_eq!(s.next().await.unwrap().unwrap(), "a");
    assert!(matches!(s.next().await, Some(Err(AiError::Timeout))));
    assert!(s.next().await.is_none());
    // Slow headers: within `idle` they are waited for, beyond it they time out.
    let fake = FakeAi::start();
    fake.script(Script::Delay(Duration::from_millis(100), Box::new(Script::Sse(vec!["ok".into()], Duration::ZERO))));
    assert_eq!(collect(&client, &up(&fake)).await.unwrap().concat(), "ok");
    let fake = FakeAi::start();
    fake.script(Script::Delay(Duration::from_millis(400), Box::new(Script::Sse(vec!["ok".into()], Duration::ZERO))));
    assert!(matches!(collect(&client, &up(&fake)).await, Err(AiError::Timeout)));
}

#[tokio::test]
async fn upstream_drop_ends_stream_with_error() {
    let fake = FakeAi::start();
    fake.script(Script::DropAfter(vec!["par".into(), "tial".into()]));
    let client = AiClient::new(Timings::default());
    let items: Vec<_> = client.chat_stream(&up(&fake), &req()).await.unwrap().collect().await;
    let text: String = items.iter().filter_map(|i| i.as_ref().ok()).cloned().collect();
    assert_eq!(text, "partial");
    assert!(items.last().unwrap().is_err(), "{items:?}");
}

#[tokio::test]
async fn status_mapping() {
    let client = AiClient::new(Timings::default());
    for (code, want) in
        [(401, AiError::Auth), (403, AiError::Refused(403)), (429, AiError::Busy), (500, AiError::Status(500))]
    {
        let fake = FakeAi::start();
        fake.script(Script::Status(code));
        let got = collect(&client, &up(&fake)).await.unwrap_err();
        assert_eq!(format!("{got:?}"), format!("{want:?}"), "stream {code}");
        let got = client.chat(&up(&fake), &req()).await.unwrap_err();
        assert_eq!(format!("{got:?}"), format!("{want:?}"), "chat {code}");
    }
}

#[tokio::test]
async fn redirect_is_not_followed() {
    let target = FakeAi::start();
    target.script(Script::Json(json!({"choices": [{"message": {"content": "Hi"}}]})));
    let to = format!("{}/chat/completions", target.url);
    let app = Router::new().fallback(move || {
        let to = to.clone();
        async move { (StatusCode::FOUND, [(header::LOCATION, to)]).into_response() }
    });
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let up = Upstream::new(format!("http://{addr}/v1").parse().unwrap(), Some(KEY.into()));
    let client = AiClient::new(Timings::default());
    assert!(matches!(collect(&client, &up).await, Err(AiError::Redirect)));
    assert!(matches!(client.chat(&up, &req()).await, Err(AiError::Redirect)));
    assert!(matches!(client.models(&up).await, Err(AiError::Redirect)));
    assert!(target.calls().is_empty());
}

#[tokio::test]
async fn no_key_sends_no_authorization() {
    let fake = FakeAi::start();
    fake.script(Script::Json(json!({"choices": [{"message": {"content": "Hi"}}]})));
    let client = AiClient::new(Timings::default());
    let reply = client.chat(&Upstream::new(fake.url.parse().unwrap(), None), &req()).await.unwrap();
    assert_eq!(reply.text, "Hi");
    assert_eq!(fake.calls()[0].auth, None);
}

#[tokio::test]
async fn chat_returns_text_and_usage() {
    let fake = FakeAi::start();
    fake.script(Script::Json(json!({
        "choices": [{"message": {"role": "assistant", "content": "Sum"}}],
        "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
    })));
    let client = AiClient::new(Timings::default());
    let mut r = req();
    r.max_tokens = Some(64);
    r.messages.insert(0, Message { role: Role::System, content: Content::Text("be brief".into()) });
    r.messages.push(Message {
        role: Role::User,
        content: Content::Parts(vec![
            libreboox::ai::client::Part::Text("what".into()),
            libreboox::ai::client::Part::Image { mime: "image/png".into(), bytes: vec![1, 2, 3] },
        ]),
    });
    let reply = client.chat(&up(&fake), &r).await.unwrap();
    assert_eq!(reply.text, "Sum");
    assert_eq!((reply.usage.prompt_tokens, reply.usage.completion_tokens, reply.usage.total_tokens), (3, 2, 5));
    let body = &fake.calls()[0].body;
    assert_eq!(body["stream"], false);
    assert_eq!(body["max_tokens"], 64);
    assert_eq!(body["messages"][0], json!({"role": "system", "content": "be brief"}));
    assert_eq!(
        body["messages"][2]["content"],
        json!([
            {"type": "text", "text": "what"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AQID"}}
        ])
    );
}

#[tokio::test]
async fn transcribe_maps_segments_to_ms() {
    let fake = FakeAi::start();
    fake.script(Script::Transcription(json!({
        "text": "a b", "language": "en", "duration": 2.5,
        "segments": [{"start": 0.0, "end": 1.2, "text": "a"}]
    })));
    let client = AiClient::new(Timings::default());
    let t = client.transcribe(&up(&fake), "whisper-1", vec![0; 10], "note.m4a", Some("en")).await.unwrap();
    assert_eq!(t.text, "a b");
    assert_eq!(t.language.as_deref(), Some("en"));
    assert_eq!(t.duration_ms, Some(2500));
    assert_eq!((t.segments[0].start_ms, t.segments[0].end_ms, t.segments[0].text.as_str()), (0, 1200, "a"));
    let call = &fake.calls()[0];
    assert_eq!(call.path, "/v1/audio/transcriptions");
    assert_eq!(call.auth.as_deref(), Some("Bearer k-123"));
    assert_eq!(call.body["model"], "whisper-1");
    assert_eq!(call.body["response_format"], "verbose_json");
    assert_eq!(call.body["timestamp_granularities[]"], "segment");
    assert_eq!(call.body["language"], "en");
    assert_eq!(call.method, "POST");
    assert_eq!(
        call.body["file"],
        json!({
            "filename": "note.m4a",
            "len": 10,
            "content_type": "audio/mp4",
            // sha256 of ten zero bytes
            "sha256": "01d448afd928065458cf670b60f5a594d735af0172c8d67f22a81680132681ca"
        })
    );

    // An endpoint that answers `{text}` only.
    let fake = FakeAi::start();
    fake.script(Script::Transcription(json!({"text": "plain"})));
    let t = client.transcribe(&up(&fake), "w", vec![1], "a.wav", None).await.unwrap();
    assert_eq!((t.text.as_str(), t.language, t.duration_ms, t.segments.len()), ("plain", None, None, 0));
    assert!(fake.calls()[0].body.get("language").is_none());
}

#[tokio::test]
async fn models_404_is_none() {
    let client = AiClient::new(Timings::default());
    let fake = FakeAi::start();
    fake.script(Script::Status(404));
    assert_eq!(client.models(&up(&fake)).await.unwrap(), None);
    assert_eq!(fake.calls()[0].path, "/v1/models");
    assert_eq!(fake.calls()[0].method, "GET");
    let fake = FakeAi::start();
    fake.script(Script::Models(vec!["m1"]));
    assert_eq!(client.models(&up(&fake)).await.unwrap(), Some(vec!["m1".to_owned()]));
    let fake = FakeAi::start();
    fake.script(Script::Status(401));
    assert!(matches!(client.models(&up(&fake)).await, Err(AiError::Auth)));
}

#[tokio::test]
async fn models_follow_pages() {
    let client = AiClient::new(Timings::default());
    let fake = FakeAi::start();
    fake.script(Script::Json(json!({"data": [{"id": "m1"}, {"id": "m2"}], "has_more": true, "last_id": "m2"})));
    fake.script(Script::Json(json!({"data": [{"id": "m3"}], "has_more": false, "last_id": "m3"})));
    let ids = client.models(&up(&fake)).await.unwrap().unwrap();
    assert_eq!(ids, ["m1", "m2", "m3"]);
    let calls = fake.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].query, None);
    assert_eq!(calls[1].query.as_deref(), Some("after_id=m2"));

    // A page that repeats its cursor ends the list instead of looping.
    let fake = FakeAi::start();
    fake.script(Script::Json(json!({"data": [{"id": "a"}], "has_more": true, "last_id": "a"})));
    let ids = client.models(&up(&fake)).await.unwrap().unwrap();
    assert_eq!(ids, ["a"]);
    assert_eq!(fake.calls().len(), 2);
}

#[tokio::test]
async fn errors_and_logs_never_hold_the_key() {
    let logs = support::logs::capture();
    let fake = FakeAi::start();
    let client = AiClient::new(Timings {
        idle: Duration::from_millis(100),
        total: Duration::from_millis(500),
        ..Timings::default()
    });
    let upstream = up(&fake);
    assert!(!format!("{upstream:?}").contains(KEY));
    assert!(format!("{upstream:?}").contains(&fake.url));

    let mut seen = Vec::new();
    for s in [
        Script::Status(401),
        Script::Status(403),
        Script::Status(429),
        Script::Status(500),
        Script::Json(json!({"nothing": true})),
        Script::Hang,
    ] {
        fake.script(s);
        seen.push(collect(&client, &upstream).await.unwrap_err());
        seen.push(client.chat(&upstream, &req()).await.unwrap_err());
    }
    fake.script(Script::DropAfter(vec!["x".into()]));
    seen.extend(
        client
            .chat_stream(&upstream, &req())
            .await
            .unwrap()
            .filter_map(|i| async { i.err() })
            .collect::<Vec<_>>()
            .await,
    );
    // Nothing listens on this port any more.
    let closed = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}/v1?key={KEY}", l.local_addr().unwrap())
    };
    let gone = Upstream::new(closed.parse().unwrap(), Some(KEY.into()));
    seen.push(client.chat(&gone, &req()).await.unwrap_err());
    seen.push(client.models(&gone).await.unwrap_err());

    let all = [
        AiError::Auth,
        AiError::Refused(403),
        AiError::Busy,
        AiError::Status(500),
        AiError::Timeout,
        AiError::Unreachable,
        AiError::Redirect,
        AiError::Parse,
        AiError::TooLarge,
    ];
    for e in seen.iter().chain(all.iter()) {
        let text = e.to_string();
        assert!(!text.contains(KEY) && !text.contains(&fake.url) && !text.contains("127.0.0.1"), "{text}");
        assert!(text.starts_with("The AI endpoint") && text.ends_with('.'), "{text}");
        assert_eq!(e.code(), 100008);
    }
    assert!(seen.iter().any(|e| matches!(e, AiError::Unreachable)), "{seen:?}");
    assert!(seen.iter().any(|e| matches!(e, AiError::Parse)), "{seen:?}");
    assert!(seen.iter().any(|e| matches!(e, AiError::Timeout)), "{seen:?}");

    let text = logs.text();
    assert!(text.contains("AI endpoint"), "nothing logged: {text}");
    assert!(!text.contains(KEY), "{text}");
    assert!(!text.contains(&fake.url), "{text}");
    assert!(!text.contains(&closed), "{text}");
}

#[tokio::test]
async fn fake_records_unreadable_multipart() {
    let fake = FakeAi::start();
    fake.script(Script::Status(400));
    reqwest::Client::new()
        .post(format!("{}/audio/transcriptions", fake.url))
        .header("content-type", "multipart/form-data; boundary=xyz")
        .body("not multipart at all")
        .send()
        .await
        .unwrap();
    let body = &fake.calls()[0].body;
    assert!(body["_multipart_error"].as_str().is_some_and(|e| !e.is_empty()), "{body}");
}
