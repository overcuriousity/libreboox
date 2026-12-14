//! Book summary (R§6): the upload with the files key, `bookparse/*`, the summary job.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::path::Path;

use axum::body::{Body, Bytes};
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use libreboox::ai::cloud_config;
use libreboox::ai::extract::Runner;
use libreboox::ai::jobs::JobKind;
use libreboox::devices::{Revoker, revoke};
use libreboox::settings::AI_FILES_KEY;
use md5::{Digest, Md5};
use serde_json::{Value, json};
use support::fake_ai::{FakeAi, Script};
use support::harness::{AiHarness, HOST, KEY, NOW};
use tower::ServiceExt;

const FILES: &str = "/compatible-mode/v1/files";
const BOUNDARY: &str = "b0undary-libreboox-test";

/// The harness, with book text extracted by the built `libreboox extract`.
async fn harness(dir: &Path, fake: &FakeAi) -> AiHarness {
    let h = AiHarness::new(dir, Some(fake)).await;
    let mut b = h.st.ai.books();
    b.extract.exe = Some(env!("CARGO_BIN_EXE_libreboox").into());
    h.st.ai.set_books(b);
    h
}

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ai").join(name)).unwrap()
}

/// A multipart body as the tablet sends it: `purpose`, then `file`.
fn multipart(filename: &str, bytes: &[u8]) -> Vec<u8> {
    let mut b = format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"purpose\"\r\n\r\nfile-extract\r\n--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
    )
    .into_bytes();
    b.extend_from_slice(bytes);
    b.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
    b
}

/// POSTs `body` to the upload route with `Authorization: <key>` (raw); status and parsed answer.
async fn upload_body(h: &AiHarness, key: Option<&str>, body: Body) -> (StatusCode, Value) {
    let mut r = Request::builder()
        .method(Method::POST)
        .uri(FILES)
        .header(header::HOST, HOST)
        .header(header::CONTENT_TYPE, format!("multipart/form-data; boundary={BOUNDARY}"));
    if let Some(k) = key {
        r = r.header(header::AUTHORIZATION, k);
    }
    let res = h.app.clone().oneshot(r.body(body).unwrap()).await.unwrap();
    let status = res.status();
    let b = res.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

async fn upload(h: &AiHarness, filename: &str, bytes: &[u8]) -> Value {
    let key = cloud_config::files_key(&h.st).await.unwrap();
    let (s, v) = upload_body(h, Some(&key), Body::from(multipart(filename, bytes))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v
}

/// A chat completion answering `text`, with usage.
fn completion(text: &str, tokens: u64) -> Script {
    Script::Json(json!({
        "choices": [{"index": 0, "message": {"role": "assistant", "content": text}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": tokens, "completion_tokens": 1, "total_tokens": tokens + 1},
    }))
}

const SUMMARY: &str = r#"```json
{"summary": "A keeper tends a lighthouse.", "key_points": ["Fog", "A ship"],
 "chapters": [{"title": "Chapter One", "chapter_summary": "The lamp is lit."}, {"title": "Chapter Two", "chapter_summary": "A ship answers."}],
 "follow_up_questions": ["Who is the keeper?", "Why the fog?", "Which ship?"]}
```"#;

/// Starts a summary of the uploaded file; the record id.
async fn start(h: &AiHarness, file: &Value, format: &str) -> String {
    let body = json!({"fileId": file["id"], "name": file["filename"], "format": format,
                      "size": file["bytes"], "lang": "English", "docType": 1});
    let (s, v) = h.json(Method::POST, "/api/v2/bookparse/async", &body).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["code"], 0, "{v}");
    let d = &v["data"];
    assert_eq!(d["status"], 0);
    assert_eq!((d["content"].clone(), d["errorCode"].clone()), (json!(""), json!(0)));
    assert_eq!(d["usage"], json!({"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0}));
    d["recordId"].as_str().unwrap().to_owned()
}

async fn finished(h: &AiHarness, id: &str) -> Value {
    let v = h.poll_job(&format!("/api/v2/bookparse/record/{id}"), |v| v["data"]["status"] != 0).await;
    assert_eq!(v["code"], 0, "{v}");
    assert_eq!(v["data"]["recordId"], id);
    v["data"].clone()
}

#[tokio::test]
async fn upload_streams_and_returns_openai_file() {
    let fake = FakeAi::start();
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &fake).await;
    let book = fixture("book.epub");
    let v = upload(&h, "The Quiet Lighthouse.epub", &book).await;
    let id = v["id"].as_str().unwrap();
    assert!(id.starts_with("file-") && id.len() == 37 && id[5..].chars().all(|c| c.is_ascii_hexdigit()), "{v}");
    assert_eq!(v["object"], "file");
    assert_eq!(v["bytes"], book.len());
    assert_eq!(v["filename"], "The Quiet Lighthouse.epub");
    assert_eq!((v["purpose"].clone(), v["status"].clone()), (json!("file-extract"), json!("processed")));
    assert_eq!(v["created_at"], NOW);
    let f = h.st.store.ai_file(id).await.unwrap().unwrap();
    assert_eq!(f.md5, hex::encode(Md5::digest(&book)));
    assert_eq!(f.size, book.len() as i64);
    let stored = h.data.join("ai-files").join(&f.file);
    assert_eq!(std::fs::read(&stored).unwrap(), book);
    // A body without a declared length, in small chunks, is streamed the same way.
    let key = cloud_config::files_key(&h.st).await.unwrap();
    let body = multipart("b.txt", &fixture("book.txt"));
    let chunks: Vec<Result<Bytes, std::io::Error>> = body.chunks(7).map(|c| Ok(Bytes::copy_from_slice(c))).collect();
    let (s, v) = upload_body(&h, Some(&key), Body::from_stream(futures_util::stream::iter(chunks))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["bytes"], fixture("book.txt").len());
    let names: Vec<String> = std::fs::read_dir(h.data.join("ai-files"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names.len(), 2, "{names:?}");
    assert!(names.iter().all(|n| !n.starts_with("tmp-")), "{names:?}");
    assert!(fake.calls().is_empty());
}

#[tokio::test]
async fn upload_wrong_key_401_over_limit_413() {
    let fake = FakeAi::start();
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &fake).await;
    let key = cloud_config::files_key(&h.st).await.unwrap();
    let body = || Body::from(multipart("a.txt", b"words"));
    for wrong in [None, Some("wrong"), Some(""), Some(&*format!("{key}x")), Some(KEY)] {
        let (s, v) = upload_body(&h, wrong, body()).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED, "{wrong:?}");
        assert_eq!(v, json!({"error": {"message": "Invalid API key."}}));
    }
    // The device bearer is not the files key either.
    let (s, _) = upload_body(&h, Some(&format!("Bearer {}", h.bearer)), body()).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    // Over 128 MiB, declared: refused before reading.
    let r = Request::builder()
        .method(Method::POST)
        .uri(FILES)
        .header(header::HOST, HOST)
        .header(header::AUTHORIZATION, &key)
        .header(header::CONTENT_TYPE, format!("multipart/form-data; boundary={BOUNDARY}"))
        .header(header::CONTENT_LENGTH, (128 * 1024 * 1024 + 1).to_string())
        .body(Body::empty())
        .unwrap();
    assert_eq!(h.app.clone().oneshot(r).await.unwrap().status(), StatusCode::PAYLOAD_TOO_LARGE);
    // Over 128 MiB, chunked: cut off while streaming, and the partial file is removed.
    let mut head = multipart("big.txt", b"");
    head.truncate(head.len() - format!("\r\n--{BOUNDARY}--\r\n").len());
    let mib = Bytes::from(vec![b'x'; 1024 * 1024]);
    let chunks = std::iter::once(Ok::<_, std::io::Error>(Bytes::from(head)))
        .chain(std::iter::repeat_n(mib, 129).map(Ok))
        .chain(std::iter::once(Ok(Bytes::from(format!("\r\n--{BOUNDARY}--\r\n")))));
    let (s, v) = upload_body(&h, Some(&key), Body::from_stream(futures_util::stream::iter(chunks))).await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE, "{v}");
    assert_eq!(v["code"], -1);
    let left = std::fs::read_dir(h.data.join("ai-files")).map(|d| d.count()).unwrap_or(0);
    assert_eq!(left, 0, "nothing stays on disk");
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM ai_file").fetch_one(h.st.store.pool()).await.unwrap();
    assert_eq!(rows, 0);
    // No file part: 400.
    let only_purpose = format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"purpose\"\r\n\r\nfile-extract\r\n--{BOUNDARY}--\r\n"
    );
    let (s, _) = upload_body(&h, Some(&key), Body::from(only_purpose)).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn revoke_rotates_files_key() {
    let fake = FakeAi::start();
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &fake).await;
    let old = cloud_config::files_key(&h.st).await.unwrap();
    let (s, _) = upload_body(&h, Some(&old), Body::from(multipart("a.txt", b"words"))).await;
    assert_eq!(s, StatusCode::OK);
    let device = h.st.store.list_devices().await.unwrap().remove(0);
    assert!(revoke(&h.st, &device.id, Revoker::Owner).await.unwrap());
    let new = h.st.store.secret(AI_FILES_KEY).await.unwrap().unwrap();
    assert_ne!(new, old);
    let (s, _) = upload_body(&h, Some(&old), Body::from(multipart("a.txt", b"words"))).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "the revoked tablet's key still works");
    let (s, _) = upload_body(&h, Some(&new), Body::from(multipart("a.txt", b"words"))).await;
    assert_eq!(s, StatusCode::OK);
}

#[tokio::test]
async fn query_by_md5_hits_after_upload() {
    let fake = FakeAi::start();
    fake.script(completion(SUMMARY, 3));
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &fake).await;
    let book = fixture("book.epub");
    let md5 = hex::encode(Md5::digest(&book));
    let uri = format!("/api/v2/bookparse/query?md5={md5}");
    let (s, v) = h.json(Method::GET, &uri, &Value::Null).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v, json!({"code": 0, "result_code": 0, "message": "", "data": null}));
    let f = upload(&h, "Lighthouse.EPUB", &book).await;
    let upper = format!("/api/v2/bookparse/query?md5={}", md5.to_uppercase());
    let (_, v) = h.json(Method::GET, &upper, &Value::Null).await;
    assert_eq!(
        v["data"],
        json!({"fileId": f["id"], "name": "Lighthouse.EPUB", "format": "epub", "size": book.len(), "docType": null, "status": 1})
    );
    // After a summary the tablet's own format and docType come back.
    let id = start(&h, &f, "epub").await;
    finished(&h, &id).await;
    let (_, v) = h.json(Method::GET, &uri, &Value::Null).await;
    assert_eq!((v["data"]["format"].clone(), v["data"]["docType"].clone()), (json!("epub"), json!(1)));
    let (_, v) = h.json(Method::GET, "/api/v2/bookparse/query?md5=00", &Value::Null).await;
    assert_eq!(v["data"], Value::Null);
}

#[tokio::test]
async fn async_then_record_done() {
    let fake = FakeAi::start();
    fake.script(completion(SUMMARY, 10));
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &fake).await;
    let f = upload(&h, "Lighthouse.epub", &fixture("book.epub")).await;
    let id = start(&h, &f, "epub").await;
    let d = finished(&h, &id).await;
    assert_eq!(d["status"], 1, "{d}");
    assert_eq!((d["errorCode"].clone(), d["errorMessage"].clone()), (json!(0), json!("")));
    assert_eq!(d["usage"], json!({"prompt_tokens": 10, "completion_tokens": 1, "total_tokens": 11}));
    let content: Value = serde_json::from_str(d["content"].as_str().unwrap()).unwrap();
    assert_eq!(content["follow_up_questions"], json!(["Who is the keeper?", "Why the fog?", "Which ship?"]));
    let analysis: Value = serde_json::from_str(content["analysis"].as_str().unwrap()).unwrap();
    assert_eq!(analysis["summary"], "A keeper tends a lighthouse.");
    assert_eq!(analysis["key_points"], json!(["Fog", "A ship"]));
    assert_eq!(analysis["chapters"][1], json!({"title": "Chapter Two", "chapter_summary": "A ship answers."}));
    // One call, with the book's text, the summary model and the language.
    let calls = fake.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].path, "/v1/chat/completions");
    assert_eq!(calls[0].auth.as_deref(), Some(&*format!("Bearer {KEY}")));
    let req = &calls[0].body;
    assert_eq!(req["model"], "c");
    assert!(req["messages"][0]["content"].as_str().unwrap().contains("Answer in English."), "{req}");
    let user = req["messages"][1]["content"].as_str().unwrap();
    assert!(user.contains("The keeper climbed the stairs & lit the lamp.") && !user.contains("<p>"), "{user}");
    // The log lists it.
    let (_, v) = h.json(Method::GET, "/api/v2/bookparse/log?page=1&pageSize=10", &Value::Null).await;
    let d = &v["data"];
    assert_eq!(d["count"], 1);
    assert_eq!(
        d["rows"],
        json!([{"createdAt": "2027-01-15 08:00:00", "docName": "Lighthouse.epub", "docType": 1, "remainingQuota": 999_999}])
    );
    assert_eq!(d["usageInfo"]["remainingQuota"], 999_999);
    // An unknown record.
    let (_, v) = h.json(Method::GET, "/api/v2/bookparse/record/0123456789abcdef", &Value::Null).await;
    assert_eq!(v["code"], -1);
}

#[tokio::test]
async fn long_book_maps_then_reduces() {
    let fake = FakeAi::start();
    for i in 1..=3 {
        fake.script(completion(&format!("Part summary {i}"), 1));
    }
    fake.script(completion(SUMMARY, 1));
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &fake).await;
    let text = "abcd ".repeat(20_000);
    assert_eq!(text.chars().count(), 100_000);
    let f = upload(&h, "long.txt", text.as_bytes()).await;
    let d = finished(&h, &start(&h, &f, "txt").await).await;
    assert_eq!(d["status"], 1, "{d}");
    assert_eq!(d["usage"]["total_tokens"], 8);
    let calls = fake.calls();
    assert_eq!(calls.len(), 4);
    for (i, c) in calls[..3].iter().enumerate() {
        let user = c.body["messages"][1]["content"].as_str().unwrap();
        assert!(user.contains(&format!("Part {} of 3:", i + 1)), "{user}");
        assert_eq!(c.body["max_tokens"], 1024, "a part summary is bounded");
    }
    let reduce = calls[3].body["messages"][1]["content"].as_str().unwrap();
    assert!(reduce.contains("Part summary 1") && reduce.contains("Part summary 3"), "{reduce}");
    assert!(!reduce.contains("abcd abcd"), "the reduce call gets the summaries only");
    assert!(calls[3].body.get("max_tokens").is_none());
    // Over 40 chunks: refused without a call.
    let f = upload(&h, "huge.txt", "x".repeat(48_000 * 40 + 1).as_bytes()).await;
    let d = finished(&h, &start(&h, &f, "txt").await).await;
    assert_eq!(
        (d["status"].clone(), d["errorCode"].clone(), d["errorMessage"].clone()),
        (json!(2), json!(-1), json!("This book is too long to summarise."))
    );
    assert_eq!(fake.calls().len(), 4);
}

#[tokio::test]
async fn unreadable_format_fails_job() {
    let fake = FakeAi::start();
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &fake).await;
    let f = upload(&h, "book.mobi", b"MOBI data").await;
    let d = finished(&h, &start(&h, &f, "mobi").await).await;
    assert_eq!(d["status"], 2);
    assert_eq!((d["errorCode"].clone(), d["errorMessage"].clone()), (json!(-1), json!("This format cannot be read.")));
    assert_eq!(d["content"], "");
    let f = upload(&h, "empty.txt", b" \n ").await;
    let d = finished(&h, &start(&h, &f, "txt").await).await;
    assert_eq!(d["errorMessage"], "No text found in this file.");
    assert!(fake.calls().is_empty());
    // An unknown file id is refused at once.
    let (_, v) =
        h.json(Method::POST, "/api/v2/bookparse/async", &json!({"fileId": "file-nope", "format": "txt"})).await;
    assert_eq!(v["code"], -1);
}

#[tokio::test]
async fn upstream_failure_fails_job_with_100008() {
    let fake = FakeAi::start();
    fake.script(Script::Status(500));
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &fake).await;
    let f = upload(&h, "book.pdf", &fixture("book.pdf")).await;
    let d = finished(&h, &start(&h, &f, "pdf").await).await;
    assert_eq!(d["status"], 2);
    assert_eq!(
        (d["errorCode"].clone(), d["errorMessage"].clone()),
        (json!(100_008), json!("The AI endpoint did not answer."))
    );
    fake.script(Script::Status(401));
    let d = finished(&h, &start(&h, &f, "pdf").await).await;
    assert_eq!(
        (d["errorCode"].clone(), d["errorMessage"].clone()),
        (json!(100_008), json!("The AI endpoint refused the request."))
    );
    // The PDF's text reached the endpoint.
    let user = fake.calls()[0].body["messages"][1]["content"].as_str().unwrap().to_owned();
    assert!(user.contains("The lighthouse keeper wrote in his log."), "{user}");
}

#[tokio::test]
async fn quota_and_activate() {
    let fake = FakeAi::start();
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &fake).await;
    let (_, v) = h.json(Method::GET, "/api/v2/bookparse/usageInfo", &Value::Null).await;
    let ms = NOW * 1000;
    assert_eq!(
        v["data"],
        json!({"totalQuota": 999_999, "remainingQuota": 999_999, "resetInterval": 0, "activeTime": ms,
               "expirationTime": ms + 10 * 365 * 86_400 * 1000, "refreshTime": ms, "accountLimitExceeded": false})
    );
    let (_, v) = h.json(Method::POST, "/api/v2/bookparse/activate", &json!({})).await;
    assert_eq!(v, json!({"code": 0, "result_code": 0, "message": "", "data": "ok"}));
    let (_, v) = h.json(Method::GET, "/api/v2/bookparse/log", &Value::Null).await;
    assert_eq!((v["data"]["count"].clone(), v["data"]["rows"].clone()), (json!(0), json!([])));
}

#[tokio::test]
async fn bookparse_not_set_up() {
    let fake = FakeAi::start();
    let dir = tempfile::tempdir().unwrap();
    let h = AiHarness::new(dir.path(), None).await;
    let (s, v) = h.json(Method::POST, "/api/v2/bookparse/async", &json!({"fileId": "file-x"})).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        v,
        json!({"code": 100_004, "result_code": 100_004, "message": "AI is not set up in libreboox.", "data": null})
    );
    for (m, uri) in [
        (Method::GET, "/api/v2/bookparse/usageInfo"),
        (Method::GET, "/api/v2/bookparse/log"),
        (Method::GET, "/api/v2/bookparse/query?md5=00"),
        (Method::GET, "/api/v2/bookparse/record/0123"),
        (Method::POST, "/api/v2/bookparse/activate"),
    ] {
        let (s, v) = h.json(m, uri, &json!({})).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{uri}");
        assert_eq!(v["code"], -1, "{uri}");
    }
    let (s, _) = upload_body(&h, Some("any"), Body::from(multipart("a.txt", b"w"))).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(h.st.store.secret(AI_FILES_KEY).await.unwrap(), None, "no key is made while off");
    assert!(fake.calls().is_empty());
}

#[tokio::test]
async fn bookparse_never_logs_secrets() {
    let fake = FakeAi::start();
    fake.script(completion(SUMMARY, 1));
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &fake).await;
    let until = NOW + 3600;
    h.st.settings.update(&h.st.store, |i| i.ai.capture_until = Some(until)).await.unwrap();
    let logs = support::logs::capture();
    let key = cloud_config::files_key(&h.st).await.unwrap();
    let (s, _) = upload_body(&h, Some("wrong-key-value"), Body::from(multipart("a.txt", b"w"))).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let f = upload(&h, "Secret Title.epub", &fixture("book.epub")).await;
    let id = start(&h, &f, "epub").await;
    assert_eq!(finished(&h, &id).await["status"], 1);
    fake.script(Script::Status(500));
    let id = start(&h, &f, "epub").await;
    assert_eq!(finished(&h, &id).await["status"], 2);
    // A PDF, and a broken one: the parser's log output never reaches libreboox's log.
    fake.script(completion(SUMMARY, 1));
    let pdf = upload(&h, "Secret Title.pdf", &fixture("book.pdf")).await;
    assert_eq!(finished(&h, &start(&h, &pdf, "pdf").await).await["status"], 1);
    let broken = upload(&h, "Secret Title broken.pdf", &fixture("book.pdf")[..300]).await;
    assert_eq!(finished(&h, &start(&h, &broken, "pdf").await).await["status"], 2);
    let mut captured = String::new();
    for e in std::fs::read_dir(h.data.join("ai-capture")).unwrap() {
        captured.push_str(&std::fs::read_to_string(e.unwrap().path()).unwrap());
    }
    assert!(captured.contains(FILES), "the upload is captured: {captured}");
    assert!(captured.contains("multipart/form-data"), "{captured}");
    let log = logs.text();
    for secret in [KEY, h.bearer.as_str(), key.as_str(), "wrong-key-value"] {
        assert!(!log.contains(secret), "log holds a secret: {log}");
        assert!(!captured.contains(secret), "capture holds a secret: {captured}");
    }
    for private in ["Secret Title", "keeper climbed", "A keeper tends", "lighthouse keeper wrote", "Helvetica"] {
        assert!(!log.contains(private), "log holds {private:?}: {log}");
    }
}

#[tokio::test]
async fn broken_pdf_and_epub_fail_the_job_cleanly() {
    let fake = FakeAi::start();
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &fake).await;
    let pdf = fixture("book.pdf");
    for (name, bytes, format) in [
        ("cut.pdf", pdf[..pdf.len() / 2].to_vec(), "pdf"),
        ("garbage.pdf", b"%PDF-1.4\n1 0 obj << /Length 99999999 >> stream\nxx".to_vec(), "pdf"),
        ("noise.pdf", (0..4096u32).map(|i| (i * 7919 % 251) as u8).collect(), "pdf"),
        ("cut.epub", fixture("book.epub")[..900].to_vec(), "epub"),
    ] {
        let f = upload(&h, name, &bytes).await;
        let d = finished(&h, &start(&h, &f, format).await).await;
        assert_eq!(d["status"], 2, "{name}");
        assert_eq!(
            (d["errorCode"].clone(), d["errorMessage"].clone()),
            (json!(-1), json!("This file could not be read.")),
            "{name}"
        );
    }
    assert!(fake.calls().is_empty());
    // The server is still there.
    let (s, _) = h.json(Method::GET, "/api/v2/bookparse/usageInfo", &Value::Null).await;
    assert_eq!(s, StatusCode::OK);
}

#[tokio::test]
async fn extraction_timeout_kills_the_child() {
    use std::os::unix::fs::PermissionsExt;
    let fake = FakeAi::start();
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &fake).await;
    // A stand-in extractor that records its pid and hangs.
    let pid_file = dir.path().join("pid");
    let exe = dir.path().join("hang.sh");
    std::fs::write(&exe, format!("#!/bin/sh\necho $$ > {}\nexec sleep 30\n", pid_file.display())).unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut b = h.st.ai.books();
    b.extract = Runner { exe: Some(exe), limit: std::time::Duration::from_millis(300) };
    h.st.ai.set_books(b);
    let f = upload(&h, "book.pdf", &fixture("book.pdf")).await;
    let started = std::time::Instant::now();
    let d = finished(&h, &start(&h, &f, "pdf").await).await;
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    assert_eq!((d["status"].clone(), d["errorMessage"].clone()), (json!(2), json!("This file could not be read.")));
    let pid = std::fs::read_to_string(&pid_file).unwrap().trim().to_owned();
    assert!(!Path::new(&format!("/proc/{pid}")).exists(), "the child {pid} still runs");
}

#[tokio::test]
async fn uploads_are_refused_when_the_room_is_used_up() {
    let fake = FakeAi::start();
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &fake).await;
    let mut b = h.st.ai.books();
    b.files_max = 100;
    h.st.ai.set_books(b);
    let key = cloud_config::files_key(&h.st).await.unwrap();
    upload(&h, "a.txt", &[b'a'; 60]).await;
    // 60 + 60 > 100: cut off while streaming.
    let (s, v) = upload_body(&h, Some(&key), Body::from(multipart("b.txt", &[b'b'; 60]))).await;
    assert_eq!(s, StatusCode::INSUFFICIENT_STORAGE, "{v}");
    assert_eq!(v, json!({"error": {"message": "libreboox has no room for more books."}}));
    upload(&h, "c.txt", &[b'c'; 40]).await;
    // Full: refused before reading.
    let (s, _) = upload_body(&h, Some(&key), Body::from(multipart("d.txt", b"d"))).await;
    assert_eq!(s, StatusCode::INSUFFICIENT_STORAGE);
    assert_eq!(std::fs::read_dir(h.data.join("ai-files")).unwrap().count(), 2, "no partial file stays");
}

#[tokio::test]
async fn stray_files_are_swept_after_an_hour() {
    let fake = FakeAi::start();
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &fake).await;
    let kept = upload(&h, "a.txt", b"words").await;
    let files = h.data.join("ai-files");
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 3600);
    let age = |name: &str, when| {
        let f = std::fs::File::options().write(true).open(files.join(name)).unwrap();
        f.set_modified(when).unwrap();
    };
    for name in ["tmp-old", "orphan-old", "orphan-new", "tmp-new"] {
        std::fs::write(files.join(name), b"x").unwrap();
    }
    age("tmp-old", old);
    age("orphan-old", old);
    let stored = h.st.store.ai_file(kept["id"].as_str().unwrap()).await.unwrap().unwrap().file;
    age(&stored, old);
    assert_eq!(h.st.store.ai_files_sweep(libreboox::ai::jobs::ORPHAN_AGE).await.unwrap(), 2);
    let mut left: Vec<String> =
        std::fs::read_dir(&files).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    left.sort();
    let mut want = vec!["orphan-new".to_owned(), "tmp-new".to_owned(), stored];
    want.sort();
    assert_eq!(left, want);
}

/// The child limits itself: reading its own `/proc/self/limits` as text shows them.
#[test]
fn extract_child_limits_itself() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_libreboox"))
        .args(["extract", "--format", "txt", "/proc/self/limits"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(out.stderr.is_empty());
    let limits = String::from_utf8(out.stdout).unwrap();
    let line =
        |name: &str| limits.lines().find(|l| l.starts_with(name)).unwrap().split_whitespace().collect::<Vec<_>>();
    assert_eq!(line("Max address space")[3..5], ["1073741824", "1073741824"]);
    assert_eq!(line("Max cpu time")[3..5], ["150", "150"]);
}

/// A child that dies from a signal, with or without output, never counts as text or as "no text".
#[tokio::test]
async fn a_child_killed_by_a_signal_is_unreadable() {
    use std::os::unix::fs::PermissionsExt;
    let fake = FakeAi::start();
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &fake).await;
    let f = upload(&h, "book.pdf", &fixture("book.pdf")).await;
    for (name, script) in [
        ("segv.sh", "#!/bin/sh\nkill -SEGV $$\n"),
        ("half.sh", "#!/bin/sh\nprintf 'Half of the text'\nkill -SEGV $$\n"),
        ("abort.sh", "#!/bin/sh\nprintf 'Some text'\nkill -ABRT $$\n"),
    ] {
        let exe = dir.path().join(name);
        std::fs::write(&exe, script).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut b = h.st.ai.books();
        b.extract = Runner { exe: Some(exe), limit: std::time::Duration::from_secs(10) };
        h.st.ai.set_books(b);
        let d = finished(&h, &start(&h, &f, "pdf").await).await;
        assert_eq!(
            (d["status"].clone(), d["errorMessage"].clone()),
            (json!(2), json!("This file could not be read.")),
            "{name}"
        );
    }
    assert!(fake.calls().is_empty());
}

#[tokio::test]
async fn failed_jobs_keep_their_code() {
    let fake = FakeAi::start();
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &fake).await;
    let code = |id: String| {
        let h = &h;
        async move {
            let (_, v) = h.json(Method::GET, &format!("/api/v2/bookparse/record/{id}"), &Value::Null).await;
            (v["data"]["status"].clone(), v["data"]["errorCode"].clone(), v["data"]["errorMessage"].clone())
        }
    };
    // A job whose endpoint was removed while it waited: not set up. The code follows the stored
    // kind, whatever the words.
    let off = h.st.store.ai_job_create(JobKind::BookParse, &json!({"name": "a"})).await.unwrap();
    sqlx::query("UPDATE ai_job SET status = 'failed', error = ?1, error_kind = 'not_set_up' WHERE id = ?2")
        .bind("AI is not set up in libreboox.")
        .bind(&off)
        .execute(h.st.store.pool())
        .await
        .unwrap();
    assert_eq!(code(off).await, (json!(2), json!(100_004), json!("AI is not set up in libreboox.")));
    // A job cut short by a restart: anything else.
    let cut = h.st.store.ai_job_create(JobKind::BookParse, &json!({"name": "b"})).await.unwrap();
    h.st.store.ai_jobs_fail_unfinished().await.unwrap();
    assert_eq!(code(cut).await, (json!(2), json!(-1), json!("libreboox restarted.")));
}
