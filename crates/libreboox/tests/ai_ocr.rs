#![allow(clippy::unwrap_used, clippy::expect_used)]

//! NeoReader's online OCR: the uploaded page and the page sent along, through a scripted Tesseract;
//! what stays in the store; failures. The last test uses the real Tesseract when it is installed.

mod support;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use axum::http::{Method, StatusCode};
use libreboox::ai::ocr::{Runner, languages, read_page};
use libreboox::boox::oss::read_key;
use serde_json::{Value, json};
use support::harness::{AiHarness, NOW};

const OCR: &str = "/api/1/service/ocr";
const OCR_FILE: &str = "/api/1/service/ocr/file?type=auto&approximate_pixel=0&mode=default&filter_thresh=80";
const FORM: &str = "application/x-www-form-urlencoded";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x64\0\0\0\x64\x08\0\0\0\0";

/// A `tesseract` that keeps its arguments and input next to itself and prints one line, "Hi yo".
fn fake(dir: &Path) -> Runner {
    let exe = dir.join("tesseract");
    let cinfo = |c: &str, x: i32| {
        format!("<span class='ocrx_cinfo' title='x_bboxes {x} 10 {} 30; x_conf 90'>{c}</span>", x + 8)
    };
    let word = |a: &str, b: &str, x: i32| format!("<span class='ocrx_word'>{}{}</span>", cinfo(a, x), cinfo(b, x + 10));
    let hocr = format!("<html><span class='ocr_line'>{}{}</span></html>", word("H", "i", 5), word("y", "o", 40));
    let script = format!(
        "#!/bin/sh\nd={:?}\necho \"$@\" > \"$d/args\"\ncat > \"$d/input\"\n[ -e \"$d/fail\" ] && exit 1\nprintf '%s' \"{hocr}\"\n",
        dir.display().to_string()
    );
    std::fs::write(&exe, script).unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    Runner { exe: exe.into(), limit: Duration::from_secs(20) }
}

async fn harness(dir: &Path, langs: &[&str]) -> AiHarness {
    let h = AiHarness::new(dir, None).await;
    h.st.ai.set_ocr(fake(dir));
    let langs: Vec<String> = langs.iter().map(|l| (*l).to_owned()).collect();
    h.st.settings.update(&h.st.store, |i| i.ai.ocr = langs).await.unwrap();
    h
}

/// Stores a page as the tablet does; its key.
async fn upload(h: &AiHarness, name: &str) -> String {
    h.put_blob(&format!("AI/ocr/{name}"), "image/png", PNG).await;
    format!("{}/AI/ocr/{name}", h.st.store.uid())
}

async fn stored(h: &AiHarness, key: &str) -> bool {
    read_key(&h.st, key, 1024 * 1024).await.unwrap().is_some()
}

async fn ask(h: &AiHarness, bucket: &str, key: &str) -> Value {
    let form = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs([("image_base64", ""), ("type", "auto"), ("approximate_pixel", "0"), ("mode", "default")])
        .extend_pairs([("filter_thresh", "80"), ("bucket", bucket), ("resourceKey", key)])
        .finish();
    let (s, _, b) = h.call(Method::POST, OCR, true, Some(FORM), form).await;
    assert_eq!(s, StatusCode::OK);
    serde_json::from_slice(&b).unwrap()
}

fn assert_hi_yo(v: &Value) {
    assert_eq!((v["resultCode"].clone(), v["data"]["code"].clone()), (json!(0), json!(10_000)), "{v}");
    let d = &v["data"]["data"];
    assert_eq!(d["line_texts"], json!(["Hi yo "]));
    assert_eq!(d["line_rects"], json!([{"x": 5, "y": 10, "width": 55, "height": 20}]));
    let line = d["chars"][0].as_array().unwrap();
    let text: String = line.iter().map(|c| c["char"].as_str().unwrap()).collect();
    assert_eq!(text, "Hi yo ");
    let first = &line[0];
    assert_eq!((first["x"].clone(), first["y"].clone()), (json!(5), json!(10)));
    assert_eq!((first["width"].clone(), first["height"].clone()), (json!(8), json!(20)));
}

#[tokio::test]
async fn an_uploaded_page_is_read_and_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &["deu", "eng"]).await;
    let key = upload(&h, &format!("a.png#{}", NOW * 1000)).await;
    assert!(stored(&h, &key).await);
    assert_hi_yo(&ask(&h, &h.st.store.bucket(), &key).await);
    assert!(!stored(&h, &key).await);
    let args = std::fs::read_to_string(dir.path().join("args")).unwrap();
    assert_eq!(args.trim(), "stdin stdout -l deu+eng -c hocr_char_boxes=1 hocr");
    assert_eq!(std::fs::read(dir.path().join("input")).unwrap(), PNG);
}

#[tokio::test]
async fn a_page_sent_along_is_read() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &["deu"]).await;
    let part = |name: &str| {
        [
            format!("--b\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"p.png\"\r\nContent-Type: image/*\r\n\r\n")
                .as_bytes(),
            PNG,
            b"\r\n--b--\r\n",
        ]
        .concat()
    };
    let ct = Some("multipart/form-data; boundary=b");
    let (_, _, b) = h.call(Method::POST, OCR_FILE, true, ct, part("file")).await;
    assert_hi_yo(&serde_json::from_slice(&b).unwrap());
    let (_, _, b) = h.call(Method::POST, OCR_FILE, true, ct, part("other")).await;
    assert_eq!(serde_json::from_slice::<Value>(&b).unwrap()["resultCode"], -1);
    let (s, _, _) = h.call(Method::POST, OCR_FILE, true, ct, "--b\r\nbroken").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn only_the_ocr_folder_is_touched() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &["deu"]).await;
    h.put_blob("notes/n.png", "image/png", PNG).await;
    let note = format!("{}/notes/n.png", h.st.store.uid());
    let bucket = h.st.store.bucket();
    let sly = format!("{}/AI/ocr/../../notes/n.png", h.st.store.uid());
    let page = upload(&h, "b.png#1").await;
    for (bucket, key) in [(bucket.as_str(), note.as_str()), (&bucket, &sly), ("other", &page), (&bucket, "")] {
        let v = ask(&h, bucket, key).await;
        assert_eq!((v["resultCode"].clone(), v["data"].clone()), (json!(-1), Value::Null), "{key}");
    }
    assert!(stored(&h, &note).await);
}

#[tokio::test]
async fn abandoned_uploads_go_after_an_hour() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &["deu"]).await;
    let old = upload(&h, &format!("old.png#{}", (NOW - 3700) * 1000)).await;
    let new = upload(&h, &format!("new.png#{}", (NOW - 60) * 1000)).await;
    let key = upload(&h, &format!("a.png#{}", NOW * 1000)).await;
    assert_hi_yo(&ask(&h, &h.st.store.bucket(), &key).await);
    assert!(!stored(&h, &old).await);
    assert!(stored(&h, &new).await);
}

#[tokio::test]
async fn failures_carry_a_sentence_and_leave_no_image() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), &[]).await;
    let bucket = h.st.store.bucket();
    let key = upload(&h, "a.png#1").await;
    let v = ask(&h, &bucket, &key).await;
    assert_eq!(v["resultCode"], 100_004);
    assert_eq!(v["message"], "OCR is not set up in libreboox.");
    assert!(!stored(&h, &key).await);
    h.st.settings.update(&h.st.store, |i| i.ai.ocr = vec!["deu".into()]).await.unwrap();
    std::fs::write(dir.path().join("fail"), "").unwrap();
    let key = upload(&h, "b.png#1").await;
    let v = ask(&h, &bucket, &key).await;
    assert_eq!(
        (v["resultCode"].clone(), v["message"].clone()),
        (json!(-1), json!("libreboox could not read the page."))
    );
    assert!(!stored(&h, &key).await);
}

/// A page with "Hello reader" on it, read by the real Tesseract: the arguments and the output format
/// hold. Skipped where Tesseract is not installed.
#[tokio::test]
async fn the_real_tesseract_answers() {
    let runner = Runner::default();
    let Ok(langs) = languages(&runner).await else {
        eprintln!("skipped: no tesseract");
        return;
    };
    let Some(lang) = langs.first() else { return };
    let page = include_bytes!("fixtures/ocr-page.png");
    let lines = read_page(&runner, page, std::slice::from_ref(lang)).await.unwrap();
    let text: String = lines.iter().map(libreboox::ai::ocr::Line::text).collect();
    assert!(text.contains("Hello reader"), "{lang}: {text}");
    let c = &lines[0].chars[0];
    assert!(c.x > 0 && c.y > 0 && c.width > 5 && c.height > 10, "{c:?}");
}
