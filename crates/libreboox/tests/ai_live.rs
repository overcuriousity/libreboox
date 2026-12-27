#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Live dictation (`/replicate/speech/<key>`) over real TCP, against the fake upstream. The client
//! speaks the protocol as Alibaba's published SDKs do.

mod support;

use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, StatusCode};
use futures_util::{SinkExt, StreamExt};
use libreboox::ai::cloud_config::rotate_key;
use libreboox::settings::AI_SPEECH_KEY;
use serde_json::{Value, json};
use support::fake_ai::{FakeAi, Script};
use support::harness::{AiHarness, HOST};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::{self, Message, client::IntoClientRequest};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

const SPEECH: &str = "speech-key-1";

/// The harness with a known speech key, served over TCP; the address.
async fn serve(dir: &std::path::Path, fake: Option<&FakeAi>) -> (AiHarness, String) {
    let h = AiHarness::new(dir, fake).await;
    h.st.store.set_secret(AI_SPEECH_KEY, SPEECH).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let app = h.app.clone();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (h, addr)
}

struct Client(WebSocketStream<MaybeTlsStream<TcpStream>>);

impl Client {
    async fn open(addr: &str, key: &str, host: &str) -> Result<Client, StatusCode> {
        let mut req = format!("ws://{addr}/replicate/speech/{key}").into_client_request().unwrap();
        req.headers_mut().insert("host", host.parse().unwrap());
        req.headers_mut().insert("x-nls-token", "libreboox".parse().unwrap());
        match tokio_tungstenite::connect_async(req).await {
            Ok((ws, _)) => Ok(Client(ws)),
            Err(tungstenite::Error::Http(res)) => Err(res.status()),
            Err(e) => panic!("{e}"),
        }
    }

    async fn command(&mut self, namespace: &str, name: &str, payload: Value) {
        let msg = json!({
            "header": {"message_id": "m", "task_id": "t1", "namespace": namespace, "name": name, "appkey": "libreboox-de"},
            "payload": payload,
        });
        self.0.send(Message::Text(msg.to_string().into())).await.unwrap();
    }

    /// Sends audio in pieces of 101 bytes less than a tenth of a second (so samples are split).
    async fn say(&mut self, samples: &[i16]) {
        let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        for c in bytes.chunks(3099) {
            self.0.send(Message::Binary(c.to_vec().into())).await.unwrap();
        }
    }

    /// The next event; its name and the whole message. `None` once the server has closed.
    async fn event(&mut self) -> Option<(String, Value)> {
        loop {
            match tokio::time::timeout(Duration::from_secs(5), self.0.next()).await.expect("an event in 5 s") {
                Some(Ok(Message::Text(t))) => {
                    let v: Value = serde_json::from_str(&t).unwrap();
                    assert_eq!(v["header"]["task_id"], "t1");
                    assert_eq!(v["header"]["message_id"].as_str().unwrap().len(), 32);
                    return Some((v["header"]["name"].as_str().unwrap().to_owned(), v));
                }
                Some(Ok(Message::Close(_)) | Err(_)) | None => return None,
                Some(Ok(_)) => {}
            }
        }
    }

    async fn expect(&mut self, name: &str) -> Value {
        let (n, v) = self.event().await.unwrap();
        assert_eq!(n, name, "{v}");
        if name != "TaskFailed" {
            assert_eq!(v["header"]["status"], 20_000_000);
        }
        v["payload"].clone()
    }
}

fn voice(ms: usize) -> Vec<i16> {
    let tone = |i: usize| if (i / 40).is_multiple_of(2) { 3000 } else { -3000 };
    (0..16 * ms).map(|i| if i / 16 % 200 >= 160 { 0 } else { tone(i) }).collect()
}

fn silence(ms: usize) -> Vec<i16> {
    vec![0; 16 * ms]
}

fn text(t: &str) -> Script {
    Script::Transcription(json!({"text": t}))
}

fn start(interim: bool, vad: bool) -> Value {
    json!({
        "format": "pcm", "sample_rate": 16000, "enable_intermediate_result": interim,
        "enable_punctuation_prediction": true, "enable_voice_detection": vad,
        "max_start_silence": 10000, "max_end_silence": 800,
    })
}

#[tokio::test]
async fn one_sentence_ends_at_the_pause() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    fake.script(text(" Guten Tag."));
    let (_h, addr) = serve(dir.path(), Some(&fake)).await;
    let mut c = Client::open(&addr, SPEECH, HOST).await.unwrap();
    c.command("SpeechRecognizer", "StartRecognition", start(false, true)).await;
    c.expect("RecognitionStarted").await;
    c.say(&[silence(500), voice(900), silence(1000)].concat()).await;
    assert_eq!(c.expect("RecognitionCompleted").await["result"], "Guten Tag. ");

    let calls = fake.calls();
    assert_eq!(calls.len(), 1);
    let b = &calls[0].body;
    assert_eq!((&b["model"], &b["language"]), (&json!("w"), &json!("de")));
    assert_eq!(b["file"]["filename"], "dictation.wav");
    // The lead-in, the speech and a short tail; not the whole recording (76 800 bytes).
    let len = b["file"]["len"].as_u64().unwrap();
    assert!((35_000..=52_000).contains(&len), "{len}");

    // A late stop is ignored, and the same connection takes the next task.
    c.command("SpeechRecognizer", "StopRecognition", json!({})).await;
    c.command("SpeechRecognizer", "StartRecognition", start(false, false)).await;
    c.expect("RecognitionStarted").await;
}

#[tokio::test]
async fn without_voice_detection_one_sentence_runs_until_stop() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    fake.script(text("One."));
    fake.script(text("Two."));
    let (_h, addr) = serve(dir.path(), Some(&fake)).await;
    let mut c = Client::open(&addr, SPEECH, HOST).await.unwrap();
    c.command("SpeechRecognizer", "StartRecognition", start(false, false)).await;
    c.expect("RecognitionStarted").await;
    c.say(&[voice(900), silence(1000), voice(900)].concat()).await;
    c.command("SpeechRecognizer", "StopRecognition", json!({})).await;
    assert_eq!(c.expect("RecognitionCompleted").await["result"], "One. Two. ");
}

#[tokio::test]
async fn open_end_sends_interim_text_and_each_sentence() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    fake.script(text("Hello"));
    fake.script(text(" Hello\n there.\n")); // as whisper.cpp writes its segments
    fake.script(text("")); // a cough
    fake.script(text("Bye."));
    let (_h, addr) = serve(dir.path(), Some(&fake)).await;
    let mut c = Client::open(&addr, SPEECH, HOST).await.unwrap();
    c.command("SpeechTranscriber", "StartTranscription", start(true, true)).await;
    c.expect("TranscriptionStarted").await;
    c.say(&voice(1400)).await;
    assert_eq!(c.expect("SentenceBegin").await["index"], 1);
    let p = c.expect("TranscriptionResultChanged").await;
    assert_eq!((&p["index"], &p["result"]), (&json!(1), &json!("Hello")));
    c.say(&silence(1000)).await;
    let p = c.expect("SentenceEnd").await;
    assert_eq!((&p["index"], &p["begin_time"], &p["result"]), (&json!(1), &json!(0), &json!("Hello there. ")));
    assert!((1400..=1800).contains(&p["time"].as_u64().unwrap()), "{p}");

    c.say(&[voice(150), silence(1000), voice(900)].concat()).await;
    c.command("SpeechTranscriber", "StopTranscription", json!({})).await;
    assert_eq!(c.expect("SentenceBegin").await["index"], 2);
    let p = c.expect("SentenceEnd").await;
    assert_eq!((&p["index"], &p["result"]), (&json!(2), &json!("Bye. ")));
    c.expect("TranscriptionCompleted").await;
}

/// Clients close a connection whose pings stay unanswered, and the last text can take long.
#[tokio::test]
async fn pings_are_answered_while_the_last_text_is_awaited() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    fake.script(Script::Delay(Duration::from_secs(2), Box::new(text("Hello."))));
    let (_h, addr) = serve(dir.path(), Some(&fake)).await;
    let mut c = Client::open(&addr, SPEECH, HOST).await.unwrap();
    c.command("SpeechTranscriber", "StartTranscription", start(false, false)).await;
    c.expect("TranscriptionStarted").await;
    c.say(&voice(900)).await;
    c.command("SpeechTranscriber", "StopTranscription", json!({})).await;
    c.0.send(Message::Ping("p".into())).await.unwrap();
    let next = tokio::time::timeout(Duration::from_secs(1), c.0.next()).await.expect("a pong before the text");
    assert!(matches!(next, Some(Ok(Message::Pong(_)))));
    c.expect("SentenceBegin").await;
    assert_eq!(c.expect("SentenceEnd").await["result"], "Hello. ");
    c.expect("TranscriptionCompleted").await;
}

#[tokio::test]
async fn silence_reaches_no_model() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let (_h, addr) = serve(dir.path(), Some(&fake)).await;
    let mut c = Client::open(&addr, SPEECH, HOST).await.unwrap();
    let mut p = start(true, true);
    p["max_start_silence"] = json!(2000);
    c.command("SpeechRecognizer", "StartRecognition", p).await;
    c.expect("RecognitionStarted").await;
    c.say(&silence(2100)).await;
    assert_eq!(c.expect("RecognitionCompleted").await["result"], "");
    assert!(fake.calls().is_empty());
}

#[tokio::test]
async fn failures_name_the_reason_and_close() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    fake.script(Script::Status(401));
    let (_h, addr) = serve(dir.path(), Some(&fake)).await;

    let mut c = Client::open(&addr, SPEECH, HOST).await.unwrap();
    c.command("SpeechRecognizer", "StartRecognition", start(false, true)).await;
    c.expect("RecognitionStarted").await;
    c.say(&[voice(900), silence(1000)].concat()).await;
    let (n, v) = c.event().await.unwrap();
    assert_eq!((n.as_str(), &v["header"]["status"]), ("TaskFailed", &json!(50_000_000)));
    assert_eq!(v["header"]["status_text"], "The AI endpoint refused the request.");
    assert!(c.event().await.is_none());

    let mut c = Client::open(&addr, SPEECH, HOST).await.unwrap();
    c.command("SpeechRecognizer", "StartRecognition", json!({"format": "opus", "sample_rate": 16000})).await;
    c.expect("TaskFailed").await;
    assert!(c.event().await.is_none());
}

#[tokio::test]
async fn only_the_key_in_the_address_opens_it() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    fake.script(text("Hello."));
    let (h, addr) = serve(dir.path(), Some(&fake)).await;
    for key in ["", "wrong", "speech-key-1/x"] {
        assert_eq!(Client::open(&addr, key, HOST).await.err(), Some(StatusCode::FORBIDDEN), "{key}");
    }
    assert_eq!(Client::open(&addr, SPEECH, "other.test").await.err(), Some(StatusCode::MISDIRECTED_REQUEST));
    assert!(Client::open(&addr, SPEECH, &format!("{HOST}:443")).await.is_ok(), "the default port may be named");

    // A revoke replaces the key; dictation under way ends with its sentence.
    let mut c = Client::open(&addr, SPEECH, HOST).await.unwrap();
    c.command("SpeechTranscriber", "StartTranscription", start(false, false)).await;
    c.expect("TranscriptionStarted").await;
    rotate_key(&h.st).await.unwrap();
    c.say(&[voice(900), silence(1000)].concat()).await;
    c.expect("TaskFailed").await;
    assert_eq!(Client::open(&addr, SPEECH, HOST).await.err(), Some(StatusCode::FORBIDDEN));
}

#[tokio::test]
async fn off_without_a_transcription_model() {
    let dir = tempfile::tempdir().unwrap();
    let (h, addr) = serve(dir.path(), None).await;
    assert_eq!(Client::open(&addr, SPEECH, HOST).await.err(), Some(StatusCode::NOT_FOUND));
    let (s, ..) = h.call(Method::GET, "/api/v2/service/asr/token", false, None, Body::empty()).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

/// The speech service sends no bearer with these two (see `boox::ai::live`).
#[tokio::test]
async fn token_and_languages_need_no_bearer() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    let get = async |uri: &str| -> Value {
        let (s, _, b) = h.call(Method::GET, uri, false, None, Body::empty()).await;
        assert_eq!(s, StatusCode::OK);
        serde_json::from_slice::<Value>(&b).unwrap()["data"].clone()
    };
    let t = get("/api/v2/service/asr/token").await;
    assert_eq!((&t["Id"], &t["Duration"]), (&json!("libreboox"), &json!(86_400)));
    let l = get("/api/v2/service/asr/languages").await;
    let l = l.as_array().unwrap();
    assert_eq!(l[0], json!({"appKey": "libreboox-multilingual", "language": "multilingual", "name": "Automatic"}));
    assert!(l.contains(&json!({"appKey": "libreboox-de", "language": "de", "name": "Deutsch"})));
    assert!(l.iter().any(|e| e["language"] == "en"), "the language the tablet starts with");
}
