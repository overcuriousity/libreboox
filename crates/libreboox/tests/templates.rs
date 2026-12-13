#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The Template Hub page, its script, the `LibraryBean` each button hands to the notes app, and the
//! template files (from a local folder or a cached Nextcloud folder).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::Request;
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use http_body_util::BodyExt;
use libreboox::app::{AppState, build};
use libreboox::settings::{NextcloudAccount, TemplateSource};
use md5::{Digest, Md5};
use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use serde_json::Value;
use tower::ServiceExt;

const HOST: &str = "libreboox.test";
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'";

struct App {
    router: axum::Router,
    st: AppState,
    now: Arc<AtomicI64>,
}

/// A libreboox app; `tweak` adjusts the state (template source, accounts) before it is built.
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
    App { router, st, now }
}

async fn app(dir: &Path, templates: Option<&Path>) -> axum::Router {
    let t = templates.map(Path::to_path_buf);
    app_with(dir, async move |st: &AppState| {
        if let Some(t) = t {
            st.settings.update(&st.store, |i| i.templates = TemplateSource::Local(t)).await.unwrap();
        }
    })
    .await
    .router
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

fn local(d: &Path, files: &[(&str, &[u8])]) -> std::path::PathBuf {
    let t = d.join("t");
    std::fs::create_dir_all(&t).unwrap();
    for (n, b) in files {
        std::fs::write(t.join(n), b).unwrap();
    }
    t
}

#[tokio::test]
async fn hub_lists_templates_escaped() {
    let d = tempfile::tempdir().unwrap();
    let t = local(d.path(), &[("<b>.pdf", b"x"), ("Dots.PNG", b"x"), ("notes.txt", b"x")]);
    std::fs::create_dir(t.join("sub.pdf")).unwrap();
    let app = app(d.path(), Some(&t)).await;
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
    let t = local(d.path(), &[("a.pdf", b"x")]);
    let app = app(d.path(), Some(&t)).await;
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
    let t = local(d.path(), &[("a b.pdf", b"x"), ("c.png", b"y")]);
    let app = app(d.path(), Some(&t)).await;
    let html = hub(&app).await;
    let tag = html.split("<script").nth(1).unwrap();
    assert!(tag.split_once('>').unwrap().1.starts_with("</script>"), "the script element has a body: {html}");
    assert!(!html.contains("style=") && !html.contains("<style"), "{html}");
    let findings = oc_check::check_html_for(&html, &format!("https://{HOST}"));
    assert!(findings.is_empty(), "{findings:?}");
    // The empty page too.
    let d2 = tempfile::tempdir().unwrap();
    let none = self::app(d2.path(), None).await;
    let html = hub(&none).await;
    assert!(html.contains("No templates configured."), "{html}");
    assert!(oc_check::check_html_for(&html, &format!("https://{HOST}")).is_empty());
}

#[tokio::test]
async fn hub_stylesheet_is_served_from_self() {
    let d = tempfile::tempdir().unwrap();
    let app = app(d.path(), None).await;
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
    let app = app(d.path(), None).await;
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
    let t = local(d.path(), &[("Weekly plan.pdf", b"%PDF-1.7 weekly"), ("Dots.PNG", b"\x89PNG dots")]);
    let app = app(d.path(), Some(&t)).await;
    let libs = libraries(&hub(&app).await);
    assert_eq!(libs.len(), 2);
    for (name, bytes, format, title) in [
        ("Weekly plan.pdf", &b"%PDF-1.7 weekly"[..], "pdf", "Weekly plan"),
        ("Dots.PNG", b"\x89PNG dots", "png", "Dots"),
    ] {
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
    let t = local(d.path(), &[("big.pdf", &big), ("small.png", b"png")]);
    let app = app(d.path(), Some(&t)).await;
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
    let t = local(d.path(), &[("Week.pdf", b"first"), ("Other.pdf", b"same")]);
    let app = app(d.path(), Some(&t)).await;
    let first = libraries(&hub(&app).await);
    assert_eq!(library(&first, "Week.pdf")["version"], 1);
    // Unchanged: same version on every open.
    let again = libraries(&hub(&app).await);
    assert_eq!(library(&again, "Week.pdf")["version"], 1);
    // Replaced under the same name (different size, so a different cache key).
    std::fs::write(t.join("Week.pdf"), b"second version").unwrap();
    let second = libraries(&hub(&app).await);
    let w = library(&second, "Week.pdf");
    assert_eq!(w["attachments"][0]["md5"], md5_hex(b"second version"));
    assert_eq!(w["version"], 2);
    assert_eq!(library(&second, "Other.pdf")["version"], 1);
    let body = fetch(&app, &path_of(w), None).await.2;
    assert_eq!(body, b"second version");
    // Replaced again with the same size: the mtime differs, so the MD5 is recomputed.
    std::thread::sleep(Duration::from_millis(20));
    std::fs::write(t.join("Week.pdf"), b"third  version").unwrap();
    let third = libraries(&hub(&app).await);
    let w = library(&third, "Week.pdf");
    assert_eq!(w["attachments"][0]["md5"], md5_hex(b"third  version"));
    assert_eq!(w["version"], 3);
}

#[tokio::test]
async fn german_accept_language_gets_german_copy() {
    let d = tempfile::tempdir().unwrap();
    let t = local(d.path(), &[]);
    let a = app(d.path(), Some(&t)).await;
    let html = text(fetch(&a, "/templates/hub", Some("de-DE,de;q=0.9,en;q=0.8")).await.2);
    assert!(html.contains("<html lang=\"de\">"), "{html}");
    assert!(html.contains("<h1>Vorlagen</h1>"), "{html}");
    assert!(html.contains("Keine Vorlagen eingerichtet."), "{html}");
    assert!(html.contains("Öffne diese Seite in Notizen auf dem Tablet."), "{html}");
    std::fs::write(t.join("a.pdf"), b"x").unwrap();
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
    let files: Vec<(&str, Vec<u8>)> = names.iter().map(|n| (*n, format!("bytes of {n}").into_bytes())).collect();
    let refs: Vec<(&str, &[u8])> = files.iter().map(|(n, b)| (*n, b.as_slice())).collect();
    let t = local(d.path(), &refs);
    let app = app(d.path(), Some(&t)).await;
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
    let t = local(d.path(), &[("Größe a.pdf", b"%PDF-1"), ("dots.PNG", b"png")]);
    let app = app(d.path(), Some(&t)).await;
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
    let t = local(d.path(), &[("ok.pdf", b"x"), ("notes.txt", b"x")]);
    std::fs::write(d.path().join("secret.pdf"), b"s").unwrap();
    std::os::unix::fs::symlink(d.path().join("secret.pdf"), t.join("link.pdf")).unwrap();
    let app = app(d.path(), Some(&t)).await;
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
    // Symlinks are not listed either.
    let html = hub(&app).await;
    assert!(!html.contains("link.pdf"), "{html}");
    // No source configured: nothing to serve.
    let d2 = tempfile::tempdir().unwrap();
    let none = self::app(d2.path(), None).await;
    assert_eq!(fetch(&none, "/templates/files/ok.pdf", None).await.0, StatusCode::NOT_FOUND);
}

// ---- Nextcloud source ----

const ROOT: &str = "/remote.php/dav/files/ann/";
const MIB64: u64 = 64 * 1024 * 1024;

#[derive(Default)]
struct Fake {
    /// name -> (bytes, etag, listed size override)
    files: BTreeMap<String, (Vec<u8>, String, Option<u64>)>,
    down: bool,
    propfinds: usize,
    gets: Vec<String>,
    get_delay: Duration,
}

type Shared = Arc<Mutex<Fake>>;

fn multistatus(f: &Fake) -> String {
    let enc = |s: &str| utf8_percent_encode(s, NON_ALPHANUMERIC).to_string();
    let mut body = format!(
        "<d:response><d:href>{ROOT}Templates/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"
    );
    for (name, (bytes, etag, size)) in &f.files {
        let len = size.unwrap_or(bytes.len() as u64);
        body.push_str(&format!(
            "<d:response><d:href>{ROOT}Templates/{}</d:href><d:propstat><d:prop><d:resourcetype/><d:getcontentlength>{len}</d:getcontentlength><d:getetag>&quot;{etag}&quot;</d:getetag></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
            enc(name)
        ));
    }
    format!(r#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:">{body}</d:multistatus>"#)
}

async fn nc_handler(fake: Shared, req: Request) -> Response {
    let want = format!("Basic {}", base64::Engine::encode(&base64::engine::general_purpose::STANDARD, "ann:app-pw"));
    if req.headers().get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) != Some(want.as_str()) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let (down, delay) = {
        let f = fake.lock().unwrap();
        (f.down, f.get_delay)
    };
    if down {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    match req.method().as_str() {
        "PROPFIND" => {
            let mut f = fake.lock().unwrap();
            f.propfinds += 1;
            (StatusCode::MULTI_STATUS, multistatus(&f)).into_response()
        }
        "GET" => {
            tokio::time::sleep(delay).await;
            let path = percent_decode_str(req.uri().path()).decode_utf8().unwrap().into_owned();
            let Some(name) = path.strip_prefix(&format!("{ROOT}Templates/")) else {
                return StatusCode::NOT_FOUND.into_response();
            };
            let mut f = fake.lock().unwrap();
            f.gets.push(name.to_owned());
            match f.files.get(name) {
                Some((b, _, _)) => (StatusCode::OK, b.clone()).into_response(),
                None => StatusCode::NOT_FOUND.into_response(),
            }
        }
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

async fn nextcloud(files: &[(&str, &[u8])]) -> (Shared, String) {
    let mut f = Fake::default();
    for (i, (n, b)) in files.iter().enumerate() {
        f.files.insert((*n).to_owned(), (b.to_vec(), format!("e{i}"), None));
    }
    let fake: Shared = Arc::new(Mutex::new(f));
    let app = axum::Router::new().fallback({
        let fake = fake.clone();
        move |req: Request| nc_handler(fake.clone(), req)
    });
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (fake, format!("http://{addr}{ROOT}"))
}

async fn nc_app(dir: &Path, url: &str) -> App {
    let url = url.to_owned();
    app_with(dir, async move |st: &AppState| {
        st.store.set_secret(&libreboox::webdav::secret_id("nc1"), "app-pw").await.unwrap();
        let acc =
            NextcloudAccount { id: "nc1".into(), label: "Home".into(), url: url.parse().unwrap(), user: "ann".into() };
        st.settings
            .update(&st.store, |i| {
                i.nextcloud.push(acc);
                i.templates = TemplateSource::Nextcloud { account: "nc1".into(), dir: "Templates".into() };
            })
            .await
            .unwrap();
    })
    .await
}

const STALE: &str = "The WebDAV server could not be read. This is the last list.";

#[tokio::test]
async fn nextcloud_source_serves_cached_bytes() {
    let d = tempfile::tempdir().unwrap();
    let (fake, url) = nextcloud(&[("Week #1.pdf", b"week one"), ("Dots.png", b"dots"), ("notes.txt", b"t")]).await;
    let a = nc_app(d.path(), &url).await;
    let html = hub(&a.router).await;
    assert!(!html.contains(STALE), "{html}");
    let libs = libraries(&html);
    assert_eq!(libs.len(), 2, "{libs:?}");
    let w = library(&libs, "Week #1.pdf");
    assert_eq!(w["attachments"][0]["md5"], md5_hex(b"week one"));
    assert_eq!(w["attachments"][0]["size"], 8);
    assert_eq!(w["version"], 1);
    assert_eq!(fake.lock().unwrap().gets.len(), 2, "each template fetched once, the .txt never");

    // Served from the cache: Nextcloud's copy changes without a new etag, the cached bytes stay.
    fake.lock().unwrap().files.get_mut("Week #1.pdf").unwrap().0 = b"changed!".to_vec();
    let (s, h, body) = fetch(&a.router, &path_of(w), None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body, b"week one");
    assert_eq!(h[header::CONTENT_LENGTH], "8");
    assert_eq!(h[header::CONTENT_TYPE], "application/pdf");

    // Within 60 s nothing is asked again.
    a.now.fetch_add(59, Ordering::SeqCst);
    hub(&a.router).await;
    assert_eq!(fake.lock().unwrap().propfinds, 1);

    // Replaced under the same name: a new etag, a new download, a new MD5 and a higher version.
    fake.lock().unwrap().files.insert("Week #1.pdf".into(), (b"week two!!".to_vec(), "new".into(), None));
    a.now.fetch_add(2, Ordering::SeqCst);
    let libs = libraries(&hub(&a.router).await);
    let w = library(&libs, "Week #1.pdf");
    assert_eq!(w["attachments"][0]["md5"], md5_hex(b"week two!!"));
    assert_eq!(w["version"], 2);
    assert_eq!(library(&libs, "Dots.png")["version"], 1);
    assert_eq!(fetch(&a.router, &path_of(w), None).await.2, b"week two!!");
    assert_eq!(fake.lock().unwrap().gets.len(), 3, "Dots.png was not fetched again");

    // Cache files are named by hash, never by the remote name; the old copy is gone.
    let cache = d.path().join("data").join("templates-cache");
    let entries: Vec<String> =
        std::fs::read_dir(&cache).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    assert!(entries.iter().all(|e| !e.contains("Week") && !e.contains("Dots")), "{entries:?}");
    assert!(!entries.iter().any(|e| e.contains(&md5_hex(b"week one"))), "{entries:?}");

    // A file over 64 MiB is skipped and never fetched.
    fake.lock().unwrap().files.insert("huge.pdf".into(), (b"x".to_vec(), "h".into(), Some(MIB64 + 1)));
    a.now.fetch_add(61, Ordering::SeqCst);
    let html = hub(&a.router).await;
    assert!(!html.contains("huge"), "{html}");
    assert!(!fake.lock().unwrap().gets.iter().any(|g| g == "huge.pdf"));

    // A name Nextcloud does not list is not served, even if it was cached under another source.
    assert_eq!(fetch(&a.router, "/templates/files/notes.txt", None).await.0, StatusCode::NOT_FOUND);
    assert_eq!(fetch(&a.router, "/templates/files/huge.pdf", None).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn nextcloud_down_uses_last_index_and_says_so() {
    let d = tempfile::tempdir().unwrap();
    let (fake, url) = nextcloud(&[("Week.pdf", b"week")]).await;
    let a = nc_app(d.path(), &url).await;
    let first = libraries(&hub(&a.router).await);
    assert_eq!(first.len(), 1);

    fake.lock().unwrap().down = true;
    a.now.fetch_add(61, Ordering::SeqCst);
    let html = hub(&a.router).await;
    assert!(html.contains(STALE), "{html}");
    assert_eq!(libraries(&html), first);
    assert_eq!(fetch(&a.router, &path_of(&first[0]), None).await.2, b"week");
    assert!(oc_check::check_html_for(&html, &format!("https://{HOST}")).is_empty());
    // The Integrations page sees the failure.
    assert!(matches!(a.st.accounts.health("nc1"), Some(libreboox::web::Health::Failing { .. })));
    let de = text(fetch(&a.router, "/templates/hub", Some("de")).await.2);
    assert!(de.contains("Der WebDAV-Server konnte nicht gelesen werden. Dies ist die letzte Liste."), "{de}");

    // A restart while Nextcloud is down still has the last list (the index is on disk).
    let b = app_with(d.path(), async |_: &AppState| {}).await;
    b.now.store(a.now.load(Ordering::SeqCst), Ordering::SeqCst);
    let html = hub(&b.router).await;
    assert!(html.contains(STALE), "{html}");
    assert_eq!(libraries(&html), first);
    assert_eq!(fetch(&b.router, &path_of(&first[0]), None).await.2, b"week");

    // Back up: the line goes away after the next refresh.
    fake.lock().unwrap().down = false;
    b.now.fetch_add(61, Ordering::SeqCst);
    let html = hub(&b.router).await;
    assert!(!html.contains(STALE), "{html}");
    assert_eq!(libraries(&html), first);

    // Down with no last list: an empty hub that says why.
    let d2 = tempfile::tempdir().unwrap();
    let (fake2, url2) = nextcloud(&[("x.pdf", b"x")]).await;
    fake2.lock().unwrap().down = true;
    let c = nc_app(d2.path(), &url2).await;
    let html = hub(&c.router).await;
    assert!(html.contains(STALE), "{html}");
    assert!(libraries(&html).is_empty());
}

#[tokio::test]
async fn concurrent_hub_opens_refresh_once() {
    let d = tempfile::tempdir().unwrap();
    let (fake, url) = nextcloud(&[("a.pdf", b"a"), ("b.pdf", b"b")]).await;
    fake.lock().unwrap().get_delay = Duration::from_millis(150);
    let a = nc_app(d.path(), &url).await;
    let (x, y, z) = tokio::join!(hub(&a.router), hub(&a.router), hub(&a.router));
    let f = fake.lock().unwrap();
    assert_eq!(f.propfinds, 1);
    assert_eq!(f.gets.len(), 2, "{:?}", f.gets);
    for h in [x, y, z] {
        assert_eq!(libraries(&h).len(), 2);
    }
}

#[tokio::test]
async fn head_over_a_real_socket_keeps_content_length() {
    let d = tempfile::tempdir().unwrap();
    let t = local(d.path(), &[("a.pdf", &[7u8; 5000][..])]);
    let router = app(d.path(), Some(&t)).await;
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

#[tokio::test]
async fn local_rewrite_in_place_keeps_serving_the_advertised_bytes() {
    use std::io::Write;
    let d = tempfile::tempdir().unwrap();
    let t = local(d.path(), &[("Week.pdf", b"aaaaaaaa")]);
    let app = app(d.path(), Some(&t)).await;
    let libs = libraries(&hub(&app).await);
    let w = library(&libs, "Week.pdf");
    assert_eq!(w["attachments"][0]["md5"], md5_hex(b"aaaaaaaa"));
    // Rewritten in place (same size, no rename) after the hub opened.
    let mut f = std::fs::OpenOptions::new().write(true).open(t.join("Week.pdf")).unwrap();
    f.write_all(b"bbbbbbbb").unwrap();
    drop(f);
    let (s, h, body) = fetch(&app, &path_of(w), None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body, b"aaaaaaaa", "the snapshot the MD5 was computed over");
    assert_eq!(h[header::CONTENT_LENGTH], "8");
    // The next hub open takes a new snapshot; the old one is pruned.
    std::thread::sleep(Duration::from_millis(20));
    std::fs::write(t.join("Week.pdf"), b"cccccccc").unwrap();
    let libs = libraries(&hub(&app).await);
    let w = library(&libs, "Week.pdf");
    assert_eq!(w["attachments"][0]["md5"], md5_hex(b"cccccccc"));
    assert_eq!(fetch(&app, &path_of(w), None).await.2, b"cccccccc");
    let snaps: Vec<_> = std::fs::read_dir(d.path().join("data/templates-cache/local")).unwrap().collect();
    assert_eq!(snaps.len(), 1, "{snaps:?}");
}

#[tokio::test]
async fn hub_does_not_wait_for_a_running_refresh() {
    let d = tempfile::tempdir().unwrap();
    let (fake, url) = nextcloud(&[("a.pdf", b"a")]).await;
    let a = nc_app(d.path(), &url).await;
    let first = libraries(&hub(&a.router).await);
    // A slow refresh: a new etag and a GET that takes 2 s.
    {
        let mut f = fake.lock().unwrap();
        f.files.insert("a.pdf".into(), (b"A".to_vec(), "new".into(), None));
        f.get_delay = Duration::from_secs(2);
    }
    a.now.fetch_add(61, Ordering::SeqCst);
    let slow = tokio::spawn({
        let r = a.router.clone();
        async move { hub(&r).await }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let started = std::time::Instant::now();
    let html = hub(&a.router).await;
    assert!(started.elapsed() < Duration::from_millis(1000), "waited {:?}", started.elapsed());
    assert_eq!(libraries(&html), first, "the last index while the refresh runs");
    let after = libraries(&slow.await.unwrap());
    assert_eq!(library(&after, "a.pdf")["attachments"][0]["md5"], md5_hex(b"A"));
}
