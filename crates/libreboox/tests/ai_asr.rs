#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Transcription of recordings (`service/asr/*`, R§9b) against the fake upstream.

mod support;

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Method, StatusCode};
use libreboox::ai::jobs::{self, JobKind, RETENTION};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use support::fake_ai::{FakeAi, Script};
use support::harness::{AiHarness, KEY, ORIGIN};

const CREATE: &str = "/api/1/service/asr/createTask";
const GET: &str = "/api/1/service/asr/getTask";

fn sha(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

fn audio(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i * 7 % 251) as u8).collect()
}

fn transcription() -> Value {
    json!({
        "text": " Hello there. How are you?",
        "language": "english",
        "duration": 4.25,
        "segments": [
            {"id": 0, "start": 0.0, "end": 1.5, "text": " Hello there."},
            {"id": 1, "start": 1.5, "end": 4.25, "text": " How are you?"},
        ],
    })
}

async fn create(h: &AiHarness, input: Value) -> Value {
    let body = json!({"type": "offline", "operation": "start", "Input": input, "Parameters": {}});
    let (s, v) = h.json(Method::POST, CREATE, &body).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v
}

async fn get_task(h: &AiHarness, id: &str) -> Value {
    let form = format!("taskId={id}");
    let (s, _, b) = h.call(Method::POST, GET, true, Some("application/x-www-form-urlencoded"), form).await;
    assert_eq!(s, StatusCode::OK);
    serde_json::from_slice(&b).unwrap()
}

/// Polls `getTask` until the task is no longer `ONGOING` (at most 5 s).
async fn finished(h: &AiHarness, id: &str) -> Value {
    let start = Instant::now();
    loop {
        let v = get_task(h, id).await;
        if v["data"]["taskStatus"] != "ONGOING" {
            return v;
        }
        assert!(start.elapsed() < Duration::from_secs(5), "task not done in 5 s: {v}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn result(h: &AiHarness, id: &str) -> (StatusCode, Value) {
    let uri = format!("/api/1/service/asr/result/{id}");
    let (s, _, b) = h.call(Method::GET, &uri, false, None, Body::empty()).await;
    (s, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

#[tokio::test]
async fn languages_six_entries() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    let (s, _, b) = h.call(Method::GET, "/api/1/service/asr/languages", true, None, Body::empty()).await;
    assert_eq!(s, StatusCode::OK);
    let v: Value = serde_json::from_slice(&b).unwrap();
    let e = |l: &str, n: &str| json!({"appKey": "libreboox", "language": l, "name": n});
    assert_eq!(
        v,
        json!({"code": 0, "result_code": 0, "message": "", "data": [
            e("cn", "Chinese"), e("en", "English"), e("ja", "Japanese"),
            e("ko", "Korean"), e("yue", "Cantonese"), e("multilingual", "Multilingual"),
        ]})
    );
    assert!(fake.calls().is_empty());
}

#[tokio::test]
async fn file_task_completes_with_result_url() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    fake.script(Script::Transcription(transcription()));
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    let bytes = audio(5000);
    let url = h.put_blob("recordings/Meeting 1.mp3", "audio/mpeg", &bytes).await;
    let v = create(&h, json!({"FileUrl": url, "Format": "mp3", "SourceLanguage": "en", "TaskKey": "k-1"})).await;
    assert_eq!(v["code"], 0, "{v}");
    let id = v["data"]["taskId"].as_str().unwrap().to_owned();
    assert_eq!(id.len(), 32);
    assert_eq!(
        v["data"],
        json!({"taskId": id, "taskKey": "k-1", "taskStatus": "ONGOING", "meetingJoinUrl": "", "result": {}})
    );

    let done = finished(&h, &id).await;
    let link = format!("{ORIGIN}/api/1/service/asr/result/{id}");
    assert_eq!(
        done,
        json!({"code": 0, "result_code": 0, "message": "", "data": {
            "taskId": id, "taskKey": "k-1", "taskStatus": "COMPLETED", "meetingJoinUrl": "",
            "result": {"transcription": link},
        }})
    );

    let (s, r) = result(&h, &id).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        r,
        json!({"TaskId": id, "Transcription": {
            "AudioInfo": {"Duration": 4250, "Language": "en", "SampleRate": 16000, "Size": 5000},
            "Paragraphs": [
                {"ParagraphId": "1", "SpeakerId": "1", "Words": [{"Start": 0, "End": 1500, "Text": "Hello there."}]},
                {"ParagraphId": "2", "SpeakerId": "1", "Words": [{"Start": 1500, "End": 4250, "Text": "How are you?"}]},
            ],
        }})
    );

    let calls = fake.calls();
    assert_eq!(calls.len(), 1);
    let c = &calls[0];
    assert_eq!((c.method.as_str(), c.path.as_str()), ("POST", "/v1/audio/transcriptions"));
    assert_eq!(c.auth.as_deref(), Some(format!("Bearer {KEY}").as_str()));
    assert_eq!(c.body["model"], "w");
    assert_eq!(c.body["language"], "en");
    assert_eq!(c.body["response_format"], "verbose_json");
    let file = &c.body["file"];
    assert!(file["filename"].as_str().unwrap().ends_with(".mp3"), "{file}");
    assert_eq!(file["len"], 5000);
    assert_eq!(file["sha256"], sha(&bytes), "the recording reached upstream byte for byte");
    assert_eq!(file["content_type"], "audio/mpeg");
}

/// What `asr.rs` sends for PCM: a 44-byte WAV header (16-bit mono at `rate`) and the samples.
fn wav(pcm: &[u8], rate: u32) -> Vec<u8> {
    let n = pcm.len() as u32;
    let mut w = b"RIFF".to_vec();
    w.extend((36 + n).to_le_bytes());
    w.extend(b"WAVEfmt ");
    w.extend(16u32.to_le_bytes());
    w.extend(1u16.to_le_bytes());
    w.extend(1u16.to_le_bytes());
    w.extend(rate.to_le_bytes());
    w.extend((rate * 2).to_le_bytes());
    w.extend(2u16.to_le_bytes());
    w.extend(16u16.to_le_bytes());
    w.extend(b"data");
    w.extend(n.to_le_bytes());
    w.extend(pcm);
    w
}

#[tokio::test]
async fn pcm_is_wrapped_as_wav() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    fake.script(Script::Transcription(json!({"text": "Hi"})));
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    let pcm = audio(32_000);
    let url = h.put_blob("rec.pcm", "application/octet-stream", &pcm).await;
    let v = create(
        &h,
        json!({"FileUrl": url, "Format": "pcm", "SampleRate": 16000, "SourceLanguage": "multilingual", "TaskKey": "t"}),
    )
    .await;
    let id = v["data"]["taskId"].as_str().unwrap().to_owned();
    assert_eq!(finished(&h, &id).await["data"]["taskStatus"], "COMPLETED");
    let c = &fake.calls()[0];
    let file = &c.body["file"];
    assert!(file["filename"].as_str().unwrap().ends_with(".wav"), "{file}");
    assert_eq!(file["content_type"], "audio/wav");
    let expected = wav(&pcm, 16000);
    assert_eq!(&expected[..4], b"RIFF");
    assert_eq!(file["len"], expected.len());
    assert_eq!(file["sha256"], sha(&expected), "RIFF header, then the samples unchanged");
    assert!(c.body.get("language").is_none(), "multilingual lets the endpoint detect: {}", c.body);
    // Text only: one paragraph over the recording (1 s of 16 kHz 16-bit samples).
    let (_, r) = result(&h, &id).await;
    assert_eq!(r["Transcription"]["AudioInfo"]["Duration"], 1000);
    assert_eq!(
        r["Transcription"]["Paragraphs"],
        json!([{"ParagraphId": "1", "SpeakerId": "1", "Words": [{"Start": 0, "End": 1000, "Text": "Hi"}]}])
    );
}

#[tokio::test]
async fn live_request_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    for input in [json!({"Format": "pcm", "SampleRate": 16000, "TaskKey": "t"}), json!({"FileUrl": ""})] {
        let v = create(&h, input).await;
        assert_eq!(
            v,
            json!({"code": -1, "result_code": -1, "message": "Live transcription is not available.", "data": null})
        );
    }
    assert!(fake.calls().is_empty());
    assert_eq!(h.st.store.ai_jobs(JobKind::Asr, 1, 10).await.unwrap().0, 0);
}

#[tokio::test]
async fn foreign_file_url_refused_no_fetch() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let foreign = FakeAi::start();
    foreign.script(Script::Json(json!({})));
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    let own = h.put_blob("rec.mp3", "audio/mpeg", &audio(100)).await;
    let uid = h.uid();
    let urls = [
        format!("{}/rec.mp3", foreign.url),
        format!("https://evil.test/{uid}/rec.mp3"),
        own.replace("https://", "http://"),
        format!("{ORIGIN}/{uid}/missing.mp3"),
        format!("{ORIGIN}/other-uid/rec.mp3"),
        format!("https://evil.test/x?u={own}"),
        "file:///etc/passwd".to_owned(),
    ];
    for url in urls {
        let v = create(&h, json!({"FileUrl": url, "Format": "mp3", "TaskKey": "t"})).await;
        assert_eq!(v["code"], -1, "{url}: {v}");
        assert_eq!(v["data"], Value::Null);
    }
    assert!(foreign.calls().is_empty(), "nothing fetched");
    assert!(fake.calls().is_empty());
    assert_eq!(h.st.store.ai_jobs(JobKind::Asr, 1, 10).await.unwrap().0, 0);
}

#[tokio::test]
async fn result_unknown_id_404() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    fake.script(Script::Transcription(transcription()));
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    for id in [jobs::new_id(), "x".to_owned(), "..".to_owned(), "A".repeat(32)] {
        assert_eq!(result(&h, &id).await.0, StatusCode::NOT_FOUND, "{id}");
    }
    // Another feature's finished job is not served here.
    let other = h.st.store.ai_job_create(JobKind::Minutes, &json!({})).await.unwrap();
    jobs::spawn(&h.st, other.clone(), async { Ok(json!({"secret": "minutes"})) });
    let start = Instant::now();
    while h.st.store.ai_job(&other).await.unwrap().unwrap().status != jobs::JobStatus::Done {
        assert!(start.elapsed() < Duration::from_secs(5));
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(result(&h, &other).await.0, StatusCode::NOT_FOUND);
    let v = get_task(&h, &other).await;
    assert_eq!(v["code"], -1, "{v}");
    // A transcription is served until it is pruned (7 days).
    let url = h.put_blob("rec.mp3", "audio/mpeg", &audio(100)).await;
    let v = create(&h, json!({"FileUrl": url, "Format": "mp3"})).await;
    let id = v["data"]["taskId"].as_str().unwrap().to_owned();
    finished(&h, &id).await;
    assert_eq!(result(&h, &id).await.0, StatusCode::OK);
    h.now.fetch_add(RETENTION + 1, Ordering::SeqCst);
    h.st.store.ai_prune(h.st.store.now() - RETENTION).await.unwrap();
    assert_eq!(result(&h, &id).await.0, StatusCode::NOT_FOUND);
    assert_eq!(get_task(&h, &id).await["code"], -1);
}

#[tokio::test]
async fn transcription_failure_marks_failed() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    fake.script(Script::Status(413));
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    let url = h.put_blob("rec.m4a", "audio/mp4", &audio(100)).await;
    let v = create(&h, json!({"FileUrl": url, "Format": "m4a", "TaskKey": "k"})).await;
    let id = v["data"]["taskId"].as_str().unwrap().to_owned();
    let done = finished(&h, &id).await;
    assert_eq!(done["code"], 0);
    assert_eq!(
        done["data"],
        json!({"taskId": id, "taskKey": "k", "taskStatus": "FAILED", "meetingJoinUrl": "", "result": {}})
    );
    // `AliTaskInfo` has no message field: the sentence is the envelope's.
    assert_eq!(done["message"], "The AI endpoint refused the request.");
    assert_eq!(result(&h, &id).await.0, StatusCode::NOT_FOUND);
    let job = h.st.store.ai_job(&id).await.unwrap().unwrap();
    assert_eq!(job.error.as_deref(), Some("The AI endpoint refused the request."));
}

#[tokio::test]
async fn asr_not_set_up() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    let url = h.put_blob("rec.mp3", "audio/mpeg", &audio(100)).await;
    // The endpoint is set, but transcription has no model.
    h.st.settings.update(&h.st.store, |i| i.ai.models.transcription = None).await.unwrap();
    let v = create(&h, json!({"FileUrl": url, "Format": "mp3"})).await;
    assert_eq!(
        v,
        json!({"code": 100_004, "result_code": 100_004, "message": "AI is not set up in libreboox.", "data": null})
    );
    let (s, _, _) = h.call(Method::GET, "/api/1/service/asr/languages", true, None, Body::empty()).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let form = format!("taskId={}", jobs::new_id());
    let (s, _, _) = h.call(Method::POST, GET, true, Some("application/x-www-form-urlencoded"), form).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(result(&h, &jobs::new_id()).await.0, StatusCode::NOT_FOUND);
    assert_eq!(h.recorded("POST", "/api/1/service/asr/getTask").await.as_deref(), Some("refused"));
    assert!(fake.calls().is_empty());
}

#[tokio::test]
async fn asr_never_logs_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    fake.script(Script::Transcription(transcription()));
    fake.script(Script::Status(500));
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    let until = h.now.load(Ordering::SeqCst) + 86_400;
    h.st.settings.update(&h.st.store, |i| i.ai.capture_until = Some(until)).await.unwrap();
    let logs = support::logs::capture();
    let url = h.put_blob("secret-name.mp3", "audio/mpeg", &audio(100)).await;
    for _ in 0..2 {
        let v = create(&h, json!({"FileUrl": url, "Format": "mp3", "TaskKey": "k"})).await;
        let id = v["data"]["taskId"].as_str().unwrap().to_owned();
        finished(&h, &id).await;
        result(&h, &id).await;
    }
    create(&h, json!({"FileUrl": "https://evil.test/x.mp3"})).await;
    let log = logs.text();
    assert!(log.contains("AI endpoint call failed"), "the failure is logged: {log}");
    let mut captured = String::new();
    for f in std::fs::read_dir(h.data.join("ai-capture")).unwrap() {
        captured.push_str(&std::fs::read_to_string(f.unwrap().path()).unwrap());
    }
    assert!(captured.contains("createTask"), "capture is on: {captured}");
    for text in [&log, &captured] {
        assert!(!text.contains(KEY));
        assert!(!text.contains(&h.bearer));
    }
    assert!(!log.contains("secret-name") && !log.contains("evil.test"), "no URL in the log: {log}");
}

#[tokio::test]
async fn fourth_queued_task_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    fake.script(Script::Hang);
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    let url = h.put_blob("rec.mp3", "audio/mpeg", &audio(100)).await;
    for _ in 0..3 {
        let v = create(&h, json!({"FileUrl": url, "Format": "mp3"})).await;
        assert_eq!(v["data"]["taskStatus"], "ONGOING", "{v}");
    }
    let v = create(&h, json!({"FileUrl": url, "Format": "mp3"})).await;
    assert_eq!(v["code"], -1, "{v}");
    assert_eq!(v["message"], "Too many transcriptions are waiting. Try again later.");
    assert_eq!(h.st.store.ai_jobs(JobKind::Asr, 1, 10).await.unwrap().0, 3);
}

/// The recording is read when the job runs: gone by then, the task fails without an upstream call.
#[tokio::test]
async fn recording_gone_before_the_job_runs_fails() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeAi::start();
    fake.script(Script::Transcription(transcription()));
    let h = AiHarness::new(dir.path(), Some(&fake)).await;
    let url = h.put_blob("rec.mp3", "audio/mpeg", &audio(100)).await;
    let held = h.st.ai.jobs.clone().acquire_owned().await.unwrap();
    let v = create(&h, json!({"FileUrl": url, "Format": "mp3"})).await;
    let id = v["data"]["taskId"].as_str().unwrap().to_owned();
    // Every stored object's file goes (the blob rows stay).
    let mut dirs = vec![h.data.join("blobs")];
    let mut removed = 0;
    while let Some(d) = dirs.pop() {
        for e in std::fs::read_dir(d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                dirs.push(p);
            } else {
                std::fs::remove_file(p).unwrap();
                removed += 1;
            }
        }
    }
    assert!(removed > 0);
    drop(held);
    assert_eq!(finished(&h, &id).await["data"]["taskStatus"], "FAILED");
    let job = h.st.store.ai_job(&id).await.unwrap().unwrap();
    assert_eq!(job.error.as_deref(), Some("The recording could not be read."));
    assert!(fake.calls().is_empty());
}
