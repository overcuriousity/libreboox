#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The Template Hub page, its script, the `LibraryBean` each button hands to the notes app, and the
//! template files (the owner's uploads).

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::http::{Method, StatusCode, header};
use http_body_util::BodyExt;
use libreboox::app::{AppState, build};
use md5::{Digest, Md5};
use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use serde_json::Value;
use tower::ServiceExt;

const HOST: &str = "libreboox.test";
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'";

struct App {
    router: axum::Router,
    st: AppState,
}

/// A libreboox app; `tweak` adjusts the state (uploads) before it is built.
async fn app_with(dir: &Path, tweak: impl AsyncFnOnce(&AppState)) -> App {
    let path = dir.join("libreboox.toml");
    let mut toml = format!("public_url = \"https://{HOST}\"\ndata_dir = {:?}\n", dir.join("data"));
    toml.push_str("[app.gateway]\npublic_url = \"http://127.0.0.1:4984\"\nadmin_url = \"http://127.0.0.1:4985\"\n");
    std::fs::write(&path, toml).unwrap();
    let cfg = libreboox::config::load(&path).unwrap();
    let mut st = AppState::open(cfg).await.unwrap();
    let now = Arc::new(AtomicI64::new(1_800_000_000));
    let clock = now.clone();
    st.store = st.store.clone().with_clock(Arc::new(move || clock.load(Ordering::SeqCst)));
    tweak(&st).await;
    let router = build(st.clone()).await.unwrap();
    App { router, st }
}

/// `bytes` made a valid upload for `name`: a PDF header or PNG signature in front, unless there.
fn valid(name: &str, bytes: &[u8]) -> Vec<u8> {
    let png = name.to_ascii_lowercase().ends_with(".png");
    let head: &[u8] = if png { b"\x89PNG\r\n\x1a\n" } else { b"%PDF-1.4\n" };
    let has = if png { bytes.starts_with(head) } else { bytes.starts_with(b"%PDF-") };
    if has { bytes.to_vec() } else { [head, bytes].concat() }
}

/// Uploads `name` as the owner does; the bytes must already be valid.
async fn put(st: &AppState, name: &str, bytes: &[u8]) {
    let body = futures_util::stream::iter([Ok::<_, std::io::Error>(Bytes::from(bytes.to_vec()))]);
    st.templates.put(st, name, body).await.unwrap();
}

/// An app with these uploads (each made [`valid`]).
async fn app_full(dir: &Path, files: &[(&str, &[u8])]) -> App {
    let files: Vec<(String, Vec<u8>)> = files.iter().map(|(n, b)| ((*n).to_owned(), valid(n, b))).collect();
    app_with(dir, async move |st: &AppState| {
        for (n, b) in &files {
            put(st, n, b).await;
        }
    })
    .await
}

async fn app(dir: &Path, files: &[(&str, &[u8])]) -> axum::Router {
    app_full(dir, files).await.router
}

fn req(method: Method, path: &str, lang: Option<&str>) -> Request<Body> {
    let mut b = Request::builder().method(method).uri(path).header(header::HOST, HOST);
    if let Some(l) = lang {
        b = b.header(header::ACCEPT_LANGUAGE, l);
    }
    b.body(Body::empty()).unwrap()
}

async fn send(app: &axum::Router, r: Request<Body>) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let res = app.clone().oneshot(r).await.unwrap();
    let (p, body) = res.into_parts();
    (p.status, p.headers, body.collect().await.unwrap().to_bytes().to_vec())
}

async fn fetch(app: &axum::Router, path: &str, lang: Option<&str>) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    send(app, req(Method::GET, path, lang)).await
}

async fn hub(app: &axum::Router) -> String {
    let (s, _, b) = fetch(app, "/templates/hub", None).await;
    assert_eq!(s, StatusCode::OK);
    text(b)
}

fn text(b: Vec<u8>) -> String {
    String::from_utf8(b).unwrap()
}

fn md5_hex(b: &[u8]) -> String {
    hex::encode(Md5::digest(b))
}

/// What a browser does to an attribute value before `dataset` returns it.
fn attr_decode(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let end = after.find(';').unwrap();
        let ent = &after[..end];
        let c = match ent {
            "amp" => '&',
            "quot" => '"',
            "lt" => '<',
            "gt" => '>',
            "apos" => '\'',
            _ if ent.starts_with("#x") => char::from_u32(u32::from_str_radix(&ent[2..], 16).unwrap()).unwrap(),
            _ if ent.starts_with('#') => char::from_u32(ent[1..].parse().unwrap()).unwrap(),
            _ => panic!("unknown entity {ent}"),
        };
        out.push(c);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

/// Every button's `data-library`, parsed as the app would parse it.
fn libraries(html: &str) -> Vec<Value> {
    html.split("data-library=\"")
        .skip(1)
        .map(|s| serde_json::from_str(&attr_decode(s.split('"').next().unwrap())).unwrap())
        .collect()
}

fn library<'a>(libs: &'a [Value], name: &str) -> &'a Value {
    libs.iter().find(|l| l["name"] == name).unwrap_or_else(|| panic!("{name} not in {libs:?}"))
}

fn path_of(lib: &Value) -> String {
    let v = lib["attachments"][0]["value"].as_str().unwrap();
    v.strip_prefix(&format!("https://{HOST}")).unwrap().to_owned()
}

fn script_src(html: &str) -> String {
    let tag = html.split("<script").nth(1).unwrap();
    tag.split("src=\"").nth(1).unwrap().split('"').next().unwrap().to_owned()
}

#[tokio::test]
async fn hub_lists_templates_escaped() {
    let d = tempfile::tempdir().unwrap();
    let app = app(d.path(), &[("<b>.pdf", b"x"), ("Dots.PNG", b"x")]).await;
    let (s, h, b) = fetch(&app, "/templates/hub", None).await;
    assert_eq!(s, StatusCode::OK);
    assert!(h[header::CONTENT_TYPE].to_str().unwrap().starts_with("text/html"));
    assert_eq!(h[header::CACHE_CONTROL], "no-store");
    let html = text(b);
    assert!(html.contains("&#60;b&#62;"), "{html}");
    assert!(!html.contains("<b>"), "{html}");
    assert!(html.contains("Dots"), "{html}");
    assert!(!html.contains("notes.txt") && !html.contains("sub.pdf"), "{html}");
    let libs = libraries(&html);
    let names: Vec<_> = libs.iter().map(|l| l["name"].as_str().unwrap()).collect();
    // Sorted by name: "<" sorts before "D".
    assert_eq!(names, ["<b>.pdf", "Dots.PNG"]);
    assert!(html.contains("<h1>Templates</h1>"), "{html}");
    assert!(html.contains(">Add<"), "{html}");
    assert!(html.contains("Open this page from Notes on the tablet."), "{html}");
    assert!(html.contains("<html lang=\"en\">"), "{html}");
}

#[tokio::test]
async fn hub_csp_allows_only_same_origin_script() {
    let d = tempfile::tempdir().unwrap();
    let app = app(d.path(), &[("a.pdf", b"x")]).await;
    let (s, h, b) = fetch(&app, "/templates/hub", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(h[header::CONTENT_SECURITY_POLICY], CSP);
    assert_eq!(h[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert!(h.contains_key(header::STRICT_TRANSPORT_SECURITY));
    let html = text(b);
    assert_eq!(html.matches("<script").count(), 1, "{html}");
    let src = script_src(&html);
    assert!(src.starts_with("/_libreboox/") && src.ends_with("/hub.js"), "{src}");
    let (s, h, js) = fetch(&app, &src, None).await;
    assert_eq!(s, StatusCode::OK);
    assert!(h[header::CONTENT_TYPE].to_str().unwrap().starts_with("text/javascript"));
    assert!(h[header::CACHE_CONTROL].to_str().unwrap().contains("max-age"));
    assert!(!js.is_empty());
    // Every other reference on the page is same-origin too.
    for part in html.split(['"', '\'']).filter(|p| p.contains("//")) {
        assert!(part.contains("&#58;//") || !part.contains("://"), "off-origin reference {part}");
    }
}

#[tokio::test]
async fn hub_has_no_inline_script_or_style() {
    let d = tempfile::tempdir().unwrap();
    let app = app(d.path(), &[("a b.pdf", b"x"), ("c.png", b"y")]).await;
    let html = hub(&app).await;
    let tag = html.split("<script").nth(1).unwrap();
    assert!(tag.split_once('>').unwrap().1.starts_with("</script>"), "the script element has a body: {html}");
    assert!(!html.contains("style=") && !html.contains("<style"), "{html}");
    let findings = oc_check::check_html_for(&html, &format!("https://{HOST}"));
    assert!(findings.is_empty(), "{findings:?}");
    // The empty page too.
    let d2 = tempfile::tempdir().unwrap();
    let none = self::app(d2.path(), &[]).await;
    let html = hub(&none).await;
    assert!(html.contains("No templates configured."), "{html}");
    assert!(oc_check::check_html_for(&html, &format!("https://{HOST}")).is_empty());
}

#[tokio::test]
async fn hub_stylesheet_is_served_from_self() {
    let d = tempfile::tempdir().unwrap();
    let app = app(d.path(), &[]).await;
    let html = hub(&app).await;
    let href = html.split("href=\"").nth(1).unwrap().split('"').next().unwrap().to_owned();
    assert!(href.starts_with('/') && !href.starts_with("//"), "{href}");
    let (s, h, b) = fetch(&app, &href, None).await;
    assert_eq!(s, StatusCode::OK);
    assert!(h[header::CONTENT_TYPE].to_str().unwrap().starts_with("text/css"));
    assert!(h[header::CACHE_CONTROL].to_str().unwrap().contains("max-age"));
    assert!(!b.is_empty());
}

#[tokio::test]
async fn hub_js_never_asks_for_login_or_token() {
    let d = tempfile::tempdir().unwrap();
    let app = app(d.path(), &[]).await;
    let src = script_src(&hub(&app).await);
    let js = text(fetch(&app, &src, None).await.2);
    assert!(js.contains("downloadLibrary"), "{js}");
    assert!(js.contains("refreshProgress"), "{js}");
    assert!(js.contains("checkLocalLibraries"), "{js}");
    for banned in ["promptUserToLogin", "getToken", "getHeaders", "http:", "https:"] {
        assert!(!js.contains(banned), "hub.js contains {banned}");
    }
    // Nothing that loads or navigates.
    for banned in ["fetch(", "XMLHttpRequest", "location", "import(", "src=", "open("] {
        assert!(!js.contains(banned), "hub.js contains {banned}");
    }
    // The source file in the repo is the served one.
    let repo = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/assets/hub.js")).unwrap();
    assert_eq!(js, repo);
}

#[tokio::test]
async fn library_json_matches_the_bean_shape() {
    let d = tempfile::tempdir().unwrap();
    let dots = valid("Dots.PNG", b"dots");
    let app = app(d.path(), &[("Weekly plan.pdf", b"%PDF-1.7 weekly"), ("Dots.PNG", &dots)]).await;
    let libs = libraries(&hub(&app).await);
    assert_eq!(libs.len(), 2);
    for (name, bytes, format, title) in
        [("Weekly plan.pdf", &b"%PDF-1.7 weekly"[..], "pdf", "Weekly plan"), ("Dots.PNG", &dots, "png", "Dots")]
    {
        let lib = library(&libs, name);
        let id = format!("libreboox-{}", &hex::encode(sha2::Sha256::digest(name.as_bytes()))[..16]);
        let keys: Vec<_> = lib.as_object().unwrap().keys().cloned().collect();
        let mut want = ["id", "name", "type", "resourceType", "version", "groupName", "deleted", "attachments"];
        want.sort_unstable();
        let mut keys = keys;
        keys.sort_unstable();
        assert_eq!(keys, want);
        assert_eq!(lib["id"], id);
        assert_eq!(lib["name"], name);
        assert_eq!(lib["type"], 2);
        assert_eq!(lib["resourceType"], "TEMPLATE");
        assert_eq!(lib["version"], 1);
        assert_eq!(lib["groupName"], serde_json::json!([{"locale": "en", "value": "libreboox"}]));
        assert_eq!(lib["deleted"], false);
        let atts = lib["attachments"].as_array().unwrap();
        assert_eq!(atts.len(), 1);
        let a = &atts[0];
        let mut keys: Vec<_> = a.as_object().unwrap().keys().cloned().collect();
        keys.sort_unstable();
        let mut want = ["uniqueId", "name", "value", "md5", "size", "format", "displayName"];
        want.sort_unstable();
        assert_eq!(keys, want);
        assert_eq!(a["uniqueId"], id);
        assert_eq!(a["name"], name);
        // RFC 3986 unreserved characters stay; everything else is escaped.
        const UNRESERVED: &percent_encoding::AsciiSet =
            &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');
        let enc = utf8_percent_encode(name, UNRESERVED).to_string();
        assert_eq!(a["value"], format!("https://{HOST}/templates/files/{enc}"));
        assert_eq!(a["md5"], md5_hex(bytes));
        assert_eq!(a["size"], bytes.len());
        assert_eq!(a["format"], format);
        assert_eq!(a["displayName"], serde_json::json!([{"locale": "en", "value": title}]));
        // The button carries the library id the app reports progress with.
        assert!(hub(&app).await.contains(&format!("id=\"{id}\"")));
    }
}

#[tokio::test]
async fn md5_matches_served_bytes() {
    let d = tempfile::tempdir().unwrap();
    let big: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let app = app(d.path(), &[("big.pdf", &big), ("small.png", b"png")]).await;
    let libs = libraries(&hub(&app).await);
    assert_eq!(libs.len(), 2);
    for lib in &libs {
        let a = &lib["attachments"][0];
        let (s, h, body) = fetch(&app, &path_of(lib), None).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(a["md5"], md5_hex(&body));
        assert_eq!(a["size"], body.len());
        assert_eq!(h[header::CONTENT_LENGTH], body.len().to_string().as_str());
        // HEAD: same length, no body.
        let (s, h, body) = send(&app, req(Method::HEAD, &path_of(lib), None)).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(h[header::CONTENT_LENGTH], a["size"].to_string().as_str());
        assert!(body.is_empty());
    }
}

#[tokio::test]
async fn replaced_file_gets_new_md5_and_higher_version() {
    let d = tempfile::tempdir().unwrap();
    let a = app_full(d.path(), &[("Week.pdf", b"first"), ("Other.pdf", b"same")]).await;
    let app = a.router.clone();
    let first = libraries(&hub(&app).await);
    assert_eq!(library(&first, "Week.pdf")["version"], 1);
    // Unchanged: same version on every open.
    let again = libraries(&hub(&app).await);
    assert_eq!(library(&again, "Week.pdf")["version"], 1);
    // Replaced under the same name.
    put(&a.st, "Week.pdf", &valid("Week.pdf", b"second version")).await;
    let second = libraries(&hub(&app).await);
    let w = library(&second, "Week.pdf");
    assert_eq!(w["attachments"][0]["md5"], md5_hex(&valid("Week.pdf", b"second version")));
    assert_eq!(w["version"], 2);
    assert_eq!(library(&second, "Other.pdf")["version"], 1);
    let body = fetch(&app, &path_of(w), None).await.2;
    assert_eq!(body, valid("Week.pdf", b"second version"));
    // Replaced again with the same size.
    put(&a.st, "Week.pdf", &valid("Week.pdf", b"third  version")).await;
    let third = libraries(&hub(&app).await);
    let w = library(&third, "Week.pdf");
    assert_eq!(w["attachments"][0]["md5"], md5_hex(&valid("Week.pdf", b"third  version")));
    assert_eq!(w["version"], 3);
}

#[tokio::test]
async fn german_accept_language_gets_german_copy() {
    let d = tempfile::tempdir().unwrap();
    let full = app_full(d.path(), &[]).await;
    let a = full.router.clone();
    let html = text(fetch(&a, "/templates/hub", Some("de-DE,de;q=0.9,en;q=0.8")).await.2);
    assert!(html.contains("<html lang=\"de\">"), "{html}");
    assert!(html.contains("<h1>Vorlagen</h1>"), "{html}");
    assert!(html.contains("Keine Vorlagen eingerichtet."), "{html}");
    assert!(html.contains("Öffne diese Seite in Notizen auf dem Tablet."), "{html}");
    put(&full.st, "a.pdf", &valid("a.pdf", b"x")).await;
    let html = text(fetch(&a, "/templates/hub", Some("de")).await.2);
    assert!(html.contains(">Hinzufügen<"), "{html}");
    // Only the first preference counts; anything else is English.
    for l in ["en-US,de;q=0.9", "fr", "", "dutch", "*"] {
        let html = text(fetch(&a, "/templates/hub", Some(l)).await.2);
        assert!(html.contains("<h1>Templates</h1>"), "{l}: {html}");
    }
}

#[tokio::test]
async fn odd_names_round_trip() {
    let d = tempfile::tempdir().unwrap();
    let names = ["a b.pdf", "Grüße.pdf", "#1 plan.pdf", "100%.png", "say \"hi\".pdf", "it's.pdf", "a&b<c>.pdf"];
    let files: Vec<(&str, Vec<u8>)> =
        names.iter().map(|n| (*n, valid(n, format!("bytes of {n}").as_bytes()))).collect();
    let refs: Vec<(&str, &[u8])> = files.iter().map(|(n, b)| (*n, b.as_slice())).collect();
    let app = app(d.path(), &refs).await;
    let html = hub(&app).await;
    assert!(oc_check::check_html_for(&html, &format!("https://{HOST}")).is_empty(), "{html}");
    let libs = libraries(&html);
    assert_eq!(libs.len(), names.len());
    for (n, b) in &files {
        let lib = library(&libs, n);
        let p = path_of(lib);
        let seg = &p["/templates/files/".len()..];
        assert!(!seg.contains(['/', ' ', '#', '"', '\'', '?', '&', '<']), "{p}");
        assert_eq!(percent_decode_str(seg).decode_utf8().unwrap(), *n);
        let (s, _, body) = fetch(&app, &p, None).await;
        assert_eq!(s, StatusCode::OK, "{n}");
        assert_eq!(body, *b, "{n}");
        assert_eq!(lib["attachments"][0]["md5"], md5_hex(b));
    }
    // One listed file per name.
    let mut ids: Vec<_> = libs.iter().map(|l| l["id"].as_str().unwrap().to_owned()).collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), names.len());
}

#[tokio::test]
async fn file_is_served_as_attachment() {
    let d = tempfile::tempdir().unwrap();
    let app = app(d.path(), &[("Größe a.pdf", b"%PDF-1"), ("dots.PNG", b"png")]).await;
    let (s, h, b) = fetch(&app, "/templates/files/Gr%C3%B6%C3%9Fe%20a.pdf", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(b, b"%PDF-1");
    assert_eq!(h[header::CONTENT_TYPE], "application/pdf");
    assert_eq!(h[header::CONTENT_LENGTH], "6");
    assert_eq!(h[header::CONTENT_DISPOSITION], "attachment; filename*=UTF-8''Gr%C3%B6%C3%9Fe%20a.pdf");
    let (s, h, _) = fetch(&app, "/templates/files/dots.PNG", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(h[header::CONTENT_TYPE], "image/png");
    // Neither hub nor file answers other methods.
    let (s, h, _) = send(&app, req(Method::POST, "/templates/files/dots.PNG", None)).await;
    assert_eq!(s, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(h[header::ALLOW], "GET, HEAD");
}

#[tokio::test]
async fn file_traversal_404() {
    let d = tempfile::tempdir().unwrap();
    let app = app(d.path(), &[("ok.pdf", b"x")]).await;
    std::fs::write(d.path().join("secret.pdf"), b"s").unwrap();
    for p in [
        "/templates/files/..%2Fsecret.pdf",
        "/templates/files/../secret.pdf",
        "/templates/files/%2e%2e/secret.pdf",
        "/templates/files/sub/ok.pdf",
        "/templates/files/%2Fetc%2Fpasswd",
        "/templates/files/notes.txt",
        "/templates/files/link.pdf",
        "/templates/files/missing.pdf",
        "/templates/files/",
        "/templates/files/ok.pdf%00",
    ] {
        assert_eq!(fetch(&app, p, None).await.0, StatusCode::NOT_FOUND, "{p}");
    }
    assert_eq!(fetch(&app, "/templates/files/ok.pdf", None).await.0, StatusCode::OK);
    // Nothing uploaded: nothing to serve.
    let d2 = tempfile::tempdir().unwrap();
    let none = self::app(d2.path(), &[]).await;
    assert_eq!(fetch(&none, "/templates/files/ok.pdf", None).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn head_over_a_real_socket_keeps_content_length() {
    let d = tempfile::tempdir().unwrap();
    let router = app(d.path(), &[("a.pdf", &valid("a.pdf", &[7u8; 4991])[..])]).await;
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
    let c = reqwest::Client::new();
    let url = format!("http://{addr}/templates/files/a.pdf");
    let r = c.head(&url).header(header::HOST, HOST).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()[header::CONTENT_LENGTH], "5000");
    let r = c.get(&url).header(header::HOST, HOST).send().await.unwrap();
    assert_eq!(r.headers()[header::CONTENT_LENGTH], "5000");
    assert_eq!(r.bytes().await.unwrap().len(), 5000);
}

/// Uploads while another connection writes: the upload's transaction must not fail with
/// `SQLITE_BUSY_SNAPSHOT` (a read-then-write transaction whose snapshot another write outdated).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn uploads_succeed_while_other_writes_run() {
    let d = tempfile::tempdir().unwrap();
    let a = app_full(d.path(), &[("Week.pdf", b"0")]).await;
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writers: Vec<_> = (0..3)
        .map(|w| {
            let (st, stop) = (a.st.clone(), stop.clone());
            tokio::spawn(async move {
                let mut i = 0u64;
                while !stop.load(Ordering::SeqCst) {
                    i += 1;
                    st.store.template_version(&format!("other-{w}"), &i.to_string()).await.unwrap();
                }
            })
        })
        .collect();
    for i in 0..200 {
        let body = valid("Week.pdf", format!("version {i}").as_bytes());
        let stream = futures_util::stream::iter([Ok::<_, std::io::Error>(Bytes::from(body))]);
        let r = a.st.templates.put(&a.st, "Week.pdf", stream).await;
        assert!(r.is_ok(), "upload {i} failed: {:?}", r.err());
    }
    stop.store(true, Ordering::SeqCst);
    for w in writers {
        w.await.unwrap();
    }
}
