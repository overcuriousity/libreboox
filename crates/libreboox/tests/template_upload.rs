#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Integrations → Templates: uploads (PDF or PNG, 64 MiB each) that the Template Hub lists, with
//! preview, download, replace (Undo) and delete (Trash, restore), through the finished app.

mod support;

use axum::body::{Body, Bytes};
use axum::http::{StatusCode, header};
use md5::{Digest, Md5};
use oc_kit::trash::SoftDelete;
use serde_json::Value;
use support::owner::{Owner, multipart_frame, text, unescape};
use time::OffsetDateTime;

const PAGE: &str = "/integrations/templates";
const UPLOAD: &str = "/integrations/templates/upload";
const MIB64: usize = 64 * 1024 * 1024;

fn pdf(text: &str) -> Vec<u8> {
    format!("%PDF-1.4\n% {text}\n%%EOF\n").into_bytes()
}

/// A valid PNG, `w` × `h`, grey.
fn png(w: u32, h: u32) -> Vec<u8> {
    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&u32::try_from(data.len()).unwrap().to_be_bytes());
        let mut crc = flate2::Crc::new();
        crc.update(kind);
        crc.update(data);
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        out.extend_from_slice(&crc.sum().to_be_bytes());
    }
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 0, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &ihdr);
    let raw: Vec<u8> = (0..h).flat_map(|_| std::iter::once(0).chain(std::iter::repeat_n(0x80, w as usize))).collect();
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    std::io::Write::write_all(&mut z, &raw).unwrap();
    chunk(&mut out, b"IDAT", &z.finish().unwrap());
    chunk(&mut out, b"IEND", &[]);
    out
}

fn md5_hex(b: &[u8]) -> String {
    hex::encode(Md5::digest(b))
}

/// Each LibraryBean on the hub, decoded from its `data-library` attribute.
fn libraries(html: &str) -> Vec<Value> {
    html.split("data-library=\"")
        .skip(1)
        .map(|s| {
            let raw = s.split('"').next().unwrap();
            let decoded = raw
                .replace("&#38;", "&")
                .replace("&#60;", "<")
                .replace("&#62;", ">")
                .replace("&#34;", "\"")
                .replace("&#39;", "'")
                .replace("&#58;", ":")
                .replace("&#35;", "#")
                .replace("&#61;", "=");
            serde_json::from_str(&decoded).unwrap()
        })
        .collect()
}

async fn hub(o: &Owner) -> Vec<Value> {
    let (s, _, b) = o.fetch("/templates/hub").await;
    assert_eq!(s, StatusCode::OK);
    libraries(&String::from_utf8(b).unwrap())
}

fn named<'a>(libs: &'a [Value], name: &str) -> Option<&'a Value> {
    libs.iter().find(|l| l["name"] == name)
}

/// The first `hx-post` route starting with `prefix` in `html`.
fn route(html: &str, prefix: &str) -> String {
    let at = html.find(prefix).unwrap_or_else(|| panic!("no {prefix} in {html}"));
    html[at..].split('"').next().unwrap().to_owned()
}

async fn upload(o: &Owner, files: &[(&str, &[u8])]) -> String {
    let res = o.upload(UPLOAD, files).await;
    assert_eq!(res.status(), StatusCode::OK);
    unescape(&text(res).await)
}

fn leftovers(o: &Owner) -> Vec<String> {
    std::fs::read_dir(o.data.join("templates"))
        .map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default()
}

#[tokio::test]
async fn upload_pdf_and_png_listed_on_hub_with_matching_md5() {
    let d = tempfile::tempdir().unwrap();
    let o = Owner::new(d.path(), true).await;
    let (lined, grid, lined_png) = (pdf("lined"), png(2, 2), png(3, 1));
    let html = upload(&o, &[("Lined.pdf", &lined), ("Grid.png", &grid), ("Lined.png", &lined_png)]).await;
    assert!(html.contains("Uploaded 3 templates."), "{html}");
    let libs = hub(&o).await;
    assert_eq!(libs.len(), 3);
    for (name, bytes) in [("Lined.pdf", &lined), ("Grid.png", &grid), ("Lined.png", &lined_png)] {
        let lib = named(&libs, name).unwrap();
        let a = &lib["attachments"][0];
        assert_eq!(a["md5"], md5_hex(bytes), "{name}");
        assert_eq!(lib["version"], 1);
        let url = a["value"].as_str().unwrap().replace("https://libreboox.test", "");
        let (s, _, body) = o.fetch(&url).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(md5_hex(&body), a["md5"].as_str().unwrap(), "{name}");
    }
    // The page lists them, newest first, titled without the extension.
    let page = unescape(&o.page(PAGE).await);
    assert!(page.contains("PNG · 2 × 2 ·"), "{page}");
    assert!(page.contains("PDF ·"), "{page}");
    assert!(page.contains(">Grid<"), "{page}");
    assert!(page.contains("Template Hub"), "{page}");
}

#[tokio::test]
async fn invalid_file_refused_by_name_others_kept() {
    let d = tempfile::tempdir().unwrap();
    let o = Owner::new(d.path(), true).await;
    let html = upload(&o, &[("notes.txt", b"hello"), ("fake.pdf", b"not a pdf"), ("Grid.png", &png(2, 2))]).await;
    assert!(html.contains("notes.txt: Not a PDF or PNG file."), "{html}");
    assert!(html.contains("fake.pdf: Not a PDF or PNG file."), "{html}");
    assert!(html.contains("Uploaded 1 template."), "{html}");
    let libs = hub(&o).await;
    assert_eq!(libs.len(), 1);
    assert!(named(&libs, "Grid.png").is_some());
    let html = upload(&o, &[(".hidden.pdf", &pdf("x"))]).await;
    assert!(html.contains(".hidden.pdf: The file name cannot be used."), "{html}");
    assert!(leftovers(&o).iter().all(|n| !n.starts_with("tmp-")), "{:?}", leftovers(&o));
}

#[tokio::test]
async fn oversize_upload_leaves_nothing() {
    let d = tempfile::tempdir().unwrap();
    let o = Owner::new(d.path(), true).await;
    let (head, tail) = multipart_frame("Big.pdf");
    let mut first = head;
    first.extend_from_slice(b"%PDF-1.4\n");
    let rest = MIB64 + 1 - 9;
    let chunks = std::iter::once(Bytes::from(first))
        .chain((0..rest.div_ceil(1 << 20)).map(move |i| Bytes::from(vec![b'x'; (1 << 20).min(rest - i * (1 << 20))])))
        .chain(std::iter::once(Bytes::from(tail)))
        .map(Ok::<_, std::io::Error>);
    let res = o.upload_body(UPLOAD, Body::from_stream(futures_util::stream::iter(chunks))).await;
    assert_eq!(res.status(), StatusCode::OK);
    let html = unescape(&text(res).await);
    assert!(html.contains("Big.pdf: Larger than 64 MiB."), "{html}");
    assert!(hub(&o).await.is_empty());
    assert!(o.st.templates.list().await.unwrap().is_empty());
    assert!(leftovers(&o).is_empty(), "{:?}", leftovers(&o));
}

#[tokio::test]
async fn replace_bumps_version_and_undo_restores() {
    let d = tempfile::tempdir().unwrap();
    let o = Owner::new(d.path(), true).await;
    let (one, two) = (pdf("one"), pdf("two"));
    upload(&o, &[("Lined.pdf", &one)]).await;
    let html = upload(&o, &[("Lined.pdf", &two)]).await;
    assert!(html.contains("Replaced 'Lined'"), "{html}");
    assert!(html.contains(">Undo<"), "{html}");
    let lib = named(&hub(&o).await, "Lined.pdf").cloned().unwrap();
    assert_eq!(lib["version"], 2);
    assert_eq!(lib["attachments"][0]["md5"], md5_hex(&two));
    let undo = route(&html, "/integrations/templates/undo-replace/");
    let res = o.post(&undo, "").await;
    assert_eq!(res.status(), StatusCode::OK);
    let lib = named(&hub(&o).await, "Lined.pdf").cloned().unwrap();
    assert_eq!(lib["attachments"][0]["md5"], md5_hex(&one));
    assert_eq!(lib["version"], 1);
    let (_, _, body) = o.fetch("/templates/files/Lined.pdf").await;
    assert_eq!(body, one);
    // An undo token works once; the replaced file is gone.
    assert_eq!(o.post(&undo, "").await.status(), StatusCode::NOT_FOUND);
    assert_eq!(leftovers(&o).len(), 1, "{:?}", leftovers(&o));
}

#[tokio::test]
async fn remove_offers_undo_keeps_the_template_30_days_and_restores() {
    let d = tempfile::tempdir().unwrap();
    let o = Owner::new(d.path(), true).await;
    let lined = pdf("lined");
    let page = upload(&o, &[("Lined.pdf", &lined)]).await;
    let delete = route(&page, "/integrations/templates/Lined.pdf/remove");
    let html = unescape(&o.fragment(&delete, "").await);
    assert!(html.contains("Removed 'Lined'") && html.contains(">Undo<"), "{html}");
    assert!(html.contains("Removed (1)") && !html.contains("Delete"), "{html}");
    assert!(hub(&o).await.is_empty());
    assert_eq!(o.fetch("/templates/files/Lined.pdf").await.0, StatusCode::NOT_FOUND);
    let restore = route(&html, "/integrations/templates/restore/");
    o.fragment(&restore, "").await;
    let lib = named(&hub(&o).await, "Lined.pdf").cloned().unwrap();
    assert_eq!(lib["attachments"][0]["md5"], md5_hex(&lined));
    // Removed again, then purged once it is older than 30 days: row and file go.
    o.fragment(&delete, "").await;
    let trashed = o.st.templates.trashed().await.unwrap();
    assert_eq!(trashed.len(), 1);
    let purged = o.st.templates.purge_older_than(OffsetDateTime::now_utc() + time::Duration::days(31)).await.unwrap();
    assert_eq!(purged, 1);
    assert!(o.st.templates.trashed().await.unwrap().is_empty());
    assert!(leftovers(&o).is_empty(), "{:?}", leftovers(&o));
    // A name in Trash is replaced by a new upload of that name.
    upload(&o, &[("Lined.pdf", &lined)]).await;
    o.fragment(&delete, "").await;
    upload(&o, &[("Lined.pdf", &pdf("new"))]).await;
    assert!(o.st.templates.trashed().await.unwrap().is_empty());
    assert_eq!(named(&hub(&o).await, "Lined.pdf").unwrap()["attachments"][0]["md5"], md5_hex(&pdf("new")));
}

#[tokio::test]
async fn preview_inline_download_attachment() {
    let d = tempfile::tempdir().unwrap();
    let o = Owner::new(d.path(), true).await;
    upload(&o, &[("Grüße a.pdf", &pdf("x"))]).await;
    let file = "/integrations/templates/Gr%C3%BC%C3%9Fe%20a.pdf/file";
    let (s, h, body) = o.fetch(&format!("{file}?disposition=inline")).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body, pdf("x"));
    assert_eq!(h[header::CONTENT_TYPE], "application/pdf");
    assert!(h[header::CONTENT_DISPOSITION].to_str().unwrap().starts_with("inline"));
    let (s, h, _) = o.fetch(file).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(h[header::CONTENT_DISPOSITION], "attachment; filename*=UTF-8''Gr%C3%BC%C3%9Fe%20a.pdf");
    assert_eq!(o.fetch("/integrations/templates/missing.pdf/file").await.0, StatusCode::NOT_FOUND);
    // Signed out: sign in first.
    let d2 = tempfile::tempdir().unwrap();
    let out = Owner::new(d2.path(), false).await;
    for uri in [PAGE.to_owned(), format!("{file}?disposition=inline"), file.to_owned()] {
        let res = out.get(&uri).await;
        assert!(res.status().is_redirection(), "{uri}: {}", res.status());
        assert!(res.headers()[header::LOCATION].to_str().unwrap().contains("sign-in"), "{uri}");
    }
    assert!(!out.upload(UPLOAD, &[("a.pdf", &pdf("x"))]).await.status().is_success());
}

#[tokio::test]
async fn old_template_source_dropped_on_start() {
    let d = tempfile::tempdir().unwrap();
    let data = d.path().join("data");
    std::fs::create_dir_all(data.join("templates-cache/local")).unwrap();
    std::fs::write(data.join("templates-cache/index.json"), b"{}").unwrap();
    {
        let st = libreboox::app::AppState::open(libreboox::config::load(&support::owner::config(d.path())).unwrap())
            .await
            .unwrap();
        sqlx::query("INSERT OR REPLACE INTO setting (key, value, updated_at) VALUES ('templates', ?, 0)")
            .bind(r#"{"kind":"local","path":"/x"}"#)
            .execute(st.store.pool())
            .await
            .unwrap();
        std::fs::create_dir_all(data.join("templates-cache/local")).unwrap();
    }
    let o = Owner::new(d.path(), true).await;
    let row: Option<String> = sqlx::query_scalar("SELECT value FROM setting WHERE key = 'templates'")
        .fetch_optional(o.st.store.pool())
        .await
        .unwrap();
    assert_eq!(row, None);
    assert!(!data.join("templates-cache").exists());
    let page = o.page(PAGE).await;
    assert!(page.contains("No templates yet"), "{page}");
}
