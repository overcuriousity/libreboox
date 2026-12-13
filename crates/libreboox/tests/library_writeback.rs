#![allow(clippy::unwrap_used, clippy::expect_used, clippy::cast_possible_truncation, clippy::cast_sign_loss)]

//! Write-back: the tablet's handwriting written into PDFs on WebDAV, against a fake WebDAV server
//! (PUT with `If-Match`, 412) and the fake Sync Gateway. Every PDF and stroke here is synthetic.

#[path = "../src/gateway/fake.rs"]
mod fake;

use std::collections::BTreeMap;
use std::io::Write;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use axum::extract::Request;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use fake::FakeGateway;
use libreboox::app::AppState;
use libreboox::library::annotate::{FAILED, page_key};
use libreboox::library::pass;
use libreboox::library::writeback::{CHANGED, FORBIDDEN, NO_ETAG, QUIET_SECS, tick};
use libreboox::library::writeback::{STAT_PENDING, UNFINISHED};
use libreboox::settings::{LibraryDir, LibraryMode, NextcloudAccount};
use libreboox::store::library::InkNote;
use libreboox::store::library::{BookRow, WriteRow};
use lopdf::{Document, Object, Stream, dictionary};
use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use sha2::Digest;

const ROOT: &str = "/remote.php/dav/files/ann/";
const NOW: i64 = 1_800_000_000;

// ---- A WebDAV server holding files, with PUT and If-Match ----

#[derive(Default)]
struct Dav {
    /// path below the root -> (bytes, etag)
    files: BTreeMap<String, (Vec<u8>, String)>,
    /// The listing gives no ETag.
    no_etag: bool,
    gets: Vec<String>,
    /// Every PUT: path and its If-Match header.
    puts: Vec<(String, Option<String>)>,
    /// Methods other than PROPFIND, GET and PUT.
    other: Vec<String>,
    /// While set, each PUT is logged, then waits for a permit before it is handled.
    put_gate: Option<Arc<tokio::sync::Semaphore>>,
    next_etag: u64,
    /// A PUT answers without an `ETag` header.
    put_no_etag: bool,
    /// A PROPFIND at Depth 0 answers 500.
    stat_fails: bool,
    /// The PUT answer's ETag differs in form from the listing's.
    put_etag_other_form: bool,
    /// The listing gives weak ETags (`W/"…"`).
    weak_etag: bool,
    /// While set, every PUT is answered with this status and changes nothing.
    put_status: Option<u16>,
    /// A PROPFIND at Depth 0 lists a size one byte larger than the file's (a server still
    /// settling); the Depth 1 listing is right.
    stat_wrong_size: bool,
}

type Shared = Arc<Mutex<Dav>>;

fn enc(path: &str) -> String {
    path.split('/').map(|s| utf8_percent_encode(s, NON_ALPHANUMERIC).to_string()).collect::<Vec<_>>().join("/")
}

fn resp(href: &str, props: &str) -> String {
    format!(
        "<d:response><d:href>{ROOT}{href}</d:href><d:propstat><d:prop>{props}</d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"
    )
}

fn file_props(d: &Dav, bytes: &[u8], etag: &str) -> String {
    let tag = if d.no_etag {
        String::new()
    } else if d.weak_etag {
        format!("<d:getetag>W/&quot;{etag}&quot;</d:getetag>")
    } else {
        format!("<d:getetag>&quot;{etag}&quot;</d:getetag>")
    };
    format!("<d:resourcetype/><d:getcontentlength>{}</d:getcontentlength>{tag}", bytes.len())
}

fn multistatus(body: &str) -> Response {
    let xml = format!(r#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:">{body}</d:multistatus>"#);
    (StatusCode::MULTI_STATUS, xml).into_response()
}

fn propfind(d: &Dav, rel: &str, depth: &str) -> Response {
    if depth == "0" && d.stat_fails {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    if let Some((bytes, etag)) = d.files.get(rel) {
        if depth == "0" && d.stat_wrong_size {
            let mut longer = bytes.clone();
            longer.push(0);
            return multistatus(&resp(&enc(rel), &file_props(d, &longer, etag)));
        }
        return multistatus(&resp(&enc(rel), &file_props(d, bytes, etag)));
    }
    if depth == "0" {
        return StatusCode::NOT_FOUND.into_response();
    }
    let prefix = if rel.is_empty() { String::new() } else { format!("{}/", rel.trim_end_matches('/')) };
    let collection = "<d:resourcetype><d:collection/></d:resourcetype>";
    let mut body = resp(&enc(&prefix), collection);
    let mut any = false;
    for (k, (bytes, etag)) in &d.files {
        let Some(rest) = k.strip_prefix(&prefix) else { continue };
        any = true;
        if !rest.contains('/') {
            body.push_str(&resp(&enc(k), &file_props(d, bytes, etag)));
        }
    }
    if !any {
        return StatusCode::NOT_FOUND.into_response();
    }
    multistatus(&body)
}

async fn dav_handler(dav: Shared, req: Request) -> Response {
    let want = format!("Basic {}", base64::Engine::encode(&base64::engine::general_purpose::STANDARD, "ann:app-pw"));
    if req.headers().get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) != Some(want.as_str()) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let path = percent_decode_str(req.uri().path()).decode_utf8().unwrap().into_owned();
    let Some(rel) = path.strip_prefix(ROOT).map(|r| r.trim_end_matches('/').to_owned()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let method = req.method().as_str().to_owned();
    match method.as_str() {
        "PROPFIND" => {
            let depth = req.headers().get("depth").and_then(|v| v.to_str().ok()).unwrap_or("1").to_owned();
            propfind(&dav.lock().unwrap(), &rel, &depth)
        }
        "GET" => {
            let mut d = dav.lock().unwrap();
            d.gets.push(rel.clone());
            match d.files.get(&rel) {
                Some((b, _)) => (StatusCode::OK, b.clone()).into_response(),
                None => StatusCode::NOT_FOUND.into_response(),
            }
        }
        "PUT" => {
            let if_match = req.headers().get(header::IF_MATCH).and_then(|v| v.to_str().ok()).map(str::to_owned);
            let gate = {
                let mut d = dav.lock().unwrap();
                d.puts.push((rel.clone(), if_match.clone()));
                d.put_gate.clone()
            };
            if let Some(g) = gate {
                g.acquire().await.unwrap().forget();
            }
            let body = axum::body::to_bytes(req.into_body(), usize::MAX).await.unwrap().to_vec();
            let mut d = dav.lock().unwrap();
            if let Some(code) = d.put_status {
                return StatusCode::from_u16(code).unwrap().into_response();
            }
            let Some((_, etag)) = d.files.get(&rel) else {
                return StatusCode::NOT_FOUND.into_response();
            };
            let Some(m) = if_match else {
                return StatusCode::PRECONDITION_REQUIRED.into_response();
            };
            if m != format!("\"{etag}\"") {
                return StatusCode::PRECONDITION_FAILED.into_response();
            }
            d.next_etag += 1;
            let etag = format!("w{}", d.next_etag);
            let header = if d.put_no_etag {
                None
            } else if d.put_etag_other_form {
                Some(format!("\"{etag}-put\""))
            } else {
                Some(format!("\"{etag}\""))
            };
            d.files.insert(rel, (body, etag));
            match header {
                Some(h) => (StatusCode::NO_CONTENT, [(header::ETAG, h)]).into_response(),
                None => StatusCode::NO_CONTENT.into_response(),
            }
        }
        other => {
            dav.lock().unwrap().other.push(other.to_owned());
            StatusCode::METHOD_NOT_ALLOWED.into_response()
        }
    }
}

async fn dav_server(files: &[(&str, Vec<u8>)], opts: impl FnOnce(&mut Dav)) -> (Shared, String) {
    let mut d = Dav::default();
    opts(&mut d);
    for (i, (n, b)) in files.iter().enumerate() {
        d.files.insert((*n).to_owned(), (b.clone(), format!("e{i}")));
    }
    let dav: Shared = Arc::new(Mutex::new(d));
    let app = axum::Router::new().fallback({
        let dav = dav.clone();
        move |req: Request| dav_handler(dav.clone(), req)
    });
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (dav, format!("http://{addr}{ROOT}"))
}

// ---- Synthetic books and strokes ----

/// A one-page PDF; `tag` makes the bytes differ.
fn pdf(tag: &str) -> Vec<u8> {
    let mut doc = Document::with_version("1.7");
    let pages_id = doc.new_object_id();
    let content = doc.add_object(Stream::new(dictionary! {}, format!("% {tag}\n0 0 m 100 100 l S").into_bytes()));
    let page = doc.add_object(dictionary! { "Type" => "Page", "Parent" => pages_id, "Contents" => content });
    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages", "Kids" => vec![page.into()], "Count" => 1,
            "MediaBox" => vec![0.into(), 0.into(), 600.into(), 800.into()],
        }),
    );
    let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
    doc.trailer.set("Root", catalog);
    let mut out = Vec::new();
    doc.save_to(&mut out).unwrap();
    out
}

/// The page key of [`pdf`]'s one page.
fn key_of(bytes: &[u8]) -> String {
    let doc = Document::load_mem(bytes).unwrap();
    let (obj, generation) = *doc.get_pages().get(&1).unwrap();
    page_key(&format!("pdf-{obj}-{generation}"))
}

/// The `/NM` names of the ink annotations of the PDF's first page.
fn annotations(bytes: &[u8]) -> Vec<String> {
    let doc = Document::load_mem(bytes).unwrap();
    let page = *doc.get_pages().get(&1).unwrap();
    let Ok(annots) = doc.get_page_annotations(page) else { return Vec::new() };
    let mut names: Vec<String> =
        annots.iter().map(|a| String::from_utf8_lossy(a.get(b"NM").unwrap().as_str().unwrap()).into_owned()).collect();
    names.sort();
    names
}

fn epub() -> Vec<u8> {
    let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let o = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    z.start_file("mimetype", o).unwrap();
    z.write_all(b"application/epub+zip").unwrap();
    z.start_file("content.txt", o).unwrap();
    z.write_all("words ".repeat(200).as_bytes()).unwrap();
    z.finish().unwrap().into_inner()
}

fn varint(o: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        o.push((v as u8) | 0x80);
        v >>= 7;
    }
    o.push(v as u8);
}

fn field_bytes(o: &mut Vec<u8>, num: u64, b: &[u8]) {
    varint(o, num << 3 | 2);
    varint(o, b.len() as u64);
    o.extend_from_slice(b);
}

fn field_varint(o: &mut Vec<u8>, num: u64, v: i64) {
    varint(o, num << 3);
    varint(o, v as u64);
}

/// A shape archive with one pen stroke (ReaderShapeDocProto numbering); `status` 1 removes it.
fn shape_zip(id: &str, page_key: &str, rev: &str, updated: i64, status: Option<i32>) -> Vec<u8> {
    let mut o = Vec::new();
    field_bytes(&mut o, 1, id.as_bytes());
    field_varint(&mut o, 3, 1000);
    field_varint(&mut o, 4, updated);
    field_bytes(&mut o, 5, b"sp");
    field_varint(&mut o, 9, -16_777_216);
    varint(&mut o, 12 << 3 | 5);
    o.extend_from_slice(&2.0f32.to_le_bytes());
    field_varint(&mut o, 15, 2);
    field_bytes(&mut o, 25, rev.as_bytes());
    if let Some(s) = status {
        field_varint(&mut o, 27, i64::from(s));
    }
    field_bytes(&mut o, 34, page_key.as_bytes());
    let mut list = Vec::new();
    field_bytes(&mut list, 1, &o);
    let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    z.start_file("shapes.pb", zip::write::SimpleFileOptions::default()).unwrap();
    z.write_all(&list).unwrap();
    z.finish().unwrap().into_inner()
}

/// A V1 point file with one stroke.
fn point_file(id: &str, pts: &[(f32, f32)]) -> Vec<u8> {
    let mut o = vec![0u8; 76];
    let offset = o.len() as u32;
    o.extend_from_slice(&[0; 4]);
    for (x, y) in pts {
        o.extend_from_slice(&x.to_be_bytes());
        o.extend_from_slice(&y.to_be_bytes());
        o.extend_from_slice(&[0, 1, 0, 9, 0, 0, 0, 0]);
    }
    let len = o.len() as u32 - offset;
    let at = o.len() as u32;
    let mut name = id.as_bytes().to_vec();
    name.resize(36, 0);
    o.extend_from_slice(&name);
    o.extend_from_slice(&offset.to_be_bytes());
    o.extend_from_slice(&len.to_be_bytes());
    o.extend_from_slice(&at.to_be_bytes());
    o
}

// ---- The app ----

struct T {
    st: AppState,
    dav: Shared,
    clock: Arc<AtomicI64>,
    _gw: FakeGateway,
    _dir: tempfile::TempDir,
}

fn dir(id: &str, path: &str, mode: LibraryMode) -> LibraryDir {
    LibraryDir { id: id.into(), account: "nc1".into(), path: path.into(), subfolders: false, mode }
}

fn wb(id: &str, path: &str) -> LibraryDir {
    dir(id, path, LibraryMode::WriteBack)
}

async fn setup_with(files: &[(&str, Vec<u8>)], dirs: Vec<LibraryDir>, opts: impl FnOnce(&mut Dav)) -> T {
    let gw = FakeGateway::start("neocloud").await;
    let (dav, url) = dav_server(files, opts).await;
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("libreboox.toml");
    let toml = format!(
        "public_url = \"https://libreboox.test\"\ndata_dir = {:?}\n[app.gateway]\npublic_url = \"http://127.0.0.1:4984\"\nadmin_url = \"{}\"\n",
        d.path().join("data"),
        gw.url
    );
    std::fs::write(&path, toml).unwrap();
    let mut st = AppState::open(libreboox::config::load(&path).unwrap()).await.unwrap();
    let clock = Arc::new(AtomicI64::new(NOW));
    let c = clock.clone();
    st.store = st.store.clone().with_clock(Arc::new(move || c.load(Ordering::SeqCst)));
    let mut b = st.ai.books();
    b.extract.exe = Some(env!("CARGO_BIN_EXE_libreboox").into());
    st.ai.set_books(b);
    st.store.set_secret(&libreboox::webdav::secret_id("nc1"), "app-pw").await.unwrap();
    let acc =
        NextcloudAccount { id: "nc1".into(), label: "Home".into(), url: url.parse().unwrap(), user: "ann".into() };
    st.settings
        .update(&st.store, |i| {
            i.nextcloud.push(acc);
            i.library.dirs = dirs;
        })
        .await
        .unwrap();
    let t = T { st, dav, clock, _gw: gw, _dir: d };
    pass(&t.st).await;
    t
}

async fn setup(files: &[(&str, Vec<u8>)], dirs: Vec<LibraryDir>) -> T {
    setup_with(files, dirs, |_| {}).await
}

impl T {
    fn advance(&self, secs: i64) {
        self.clock.fetch_add(secs, Ordering::SeqCst);
    }

    async fn books(&self) -> Vec<BookRow> {
        let mut b = self.st.store.recent_books(100).await.unwrap();
        b.reverse();
        b
    }

    async fn book(&self, path: &str) -> String {
        self.books().await.into_iter().find(|b| b.path == path).unwrap().book_id
    }

    fn puts(&self) -> Vec<String> {
        self.dav.lock().unwrap().puts.iter().map(|(p, _)| p.clone()).collect()
    }

    fn gets(&self) -> Vec<String> {
        self.dav.lock().unwrap().gets.clone()
    }

    fn file(&self, path: &str) -> Vec<u8> {
        self.dav.lock().unwrap().files[path].0.clone()
    }

    fn set_file(&self, path: &str, bytes: Vec<u8>, etag: &str) {
        self.dav.lock().unwrap().files.insert(path.into(), (bytes, etag.into()));
    }

    async fn blob(&self, book: &str, rel: &str, bytes: &[u8]) {
        let key = format!("{}/reader/{book}/{rel}", self.st.store.uid());
        let src = libreboox::boox::oss::tmp_path(&self.st);
        std::fs::write(&src, bytes).unwrap();
        libreboox::boox::oss::store_own_file(&self.st, &key, &src, "application/octet-stream").await.unwrap();
    }

    /// The tablet draws stroke `n` on the book's page `key`.
    async fn stroke(&self, book: &str, key: &str, n: u32) {
        let (id, rev) = (format!("s{n}"), format!("r{n}"));
        self.blob(book, &format!("shape/{key}#{rev}#{}.zip", 1000 + n), &shape_zip(&id, key, &rev, 1000, None)).await;
        self.blob(book, &format!("point/{key}#{rev}#points"), &point_file(&id, &[(10.0, 10.0), (50.0, 40.0)])).await;
    }

    /// The tablet erases stroke `n`.
    async fn erase(&self, book: &str, key: &str, n: u32) {
        let (id, rev) = (format!("s{n}"), format!("r{n}"));
        self.blob(book, &format!("shape/{key}#{rev}#{}.zip", 9000 + n), &shape_zip(&id, key, &rev, 5000, Some(1)))
            .await;
    }

    /// Ticks until the quiet time has passed: one tick sees the ink, a second one after the quiet
    /// time writes.
    async fn settle(&self) {
        tick(&self.st).await;
        self.advance(QUIET_SECS);
        tick(&self.st).await;
    }

    async fn write_state(&self, path: &str) -> Option<(String, Option<String>)> {
        self.st.store.library_write("nc1", path).await.unwrap().map(|w| (w.state, w.error))
    }

    async fn set_mode(&self, id: &str, mode: LibraryMode) {
        self.st
            .settings
            .update(&self.st.store, |i| {
                for d in &mut i.library.dirs {
                    if d.id == id {
                        d.mode = mode;
                    }
                }
            })
            .await
            .unwrap();
    }
}

// ---- Tests ----

#[tokio::test]
async fn writes_after_quiet_time_only() {
    let doc = pdf("one");
    let key = key_of(&doc);
    let t = setup(&[("wb/one.pdf", doc.clone())], vec![wb("w", "wb")]).await;
    let book = t.book("wb/one.pdf").await;
    t.stroke(&book, &key, 1).await;

    tick(&t.st).await;
    assert!(t.puts().is_empty(), "the ink was only seen");
    t.advance(QUIET_SECS - 1);
    tick(&t.st).await;
    assert!(t.puts().is_empty(), "not quiet long enough");
    // New ink restarts the quiet time.
    t.stroke(&book, &key, 2).await;
    // A stroke on a page this PDF does not have is left out, and counted for the status.
    t.stroke(&book, "12345", 3).await;
    t.advance(1);
    tick(&t.st).await;
    t.advance(QUIET_SECS - 1);
    tick(&t.st).await;
    assert!(t.puts().is_empty());
    t.advance(1);
    let r = tick(&t.st).await;
    assert_eq!(r.written, 1);
    assert_eq!(t.puts(), ["wb/one.pdf"]);
    assert_eq!(t.dav.lock().unwrap().puts[0].1.as_deref(), Some("\"e0\""));
    assert_eq!(annotations(&t.file("wb/one.pdf")), ["libreboox:s1", "libreboox:s2"]);
    let w = t.st.store.library_write("nc1", "wb/one.pdf").await.unwrap().unwrap();
    assert_eq!(
        (w.state.as_str(), w.book_id.as_str(), w.written_at),
        ("written", book.as_str(), Some(NOW * 1000 + 360_000))
    );
    let ink = t.st.store.ink_state(&book).await.unwrap().unwrap();
    assert_eq!(ink.sig, w.written_sig);
    let notes = t.st.store.ink_notes().await.unwrap();
    assert_eq!(notes, [(book.clone(), InkNote { side_notes: 0, other: 0, unplaced: 1 })]);

    // Nothing new: nothing more is written.
    t.advance(QUIET_SECS * 2);
    tick(&t.st).await;
    assert_eq!(t.puts().len(), 1);
    let tmp = t._dir.path().join("data/blobs/tmp");
    assert_eq!(std::fs::read_dir(tmp).unwrap().count(), 0, "no temporary file is left behind");
}

#[tokio::test]
async fn read_only_copy_never_written() {
    let doc = pdf("shared");
    let key = key_of(&doc);
    let t = setup(
        &[("ro/sheet.pdf", doc.clone()), ("wb/sheet.pdf", doc.clone())],
        vec![dir("r", "ro", LibraryMode::ReadOnly), wb("w", "wb")],
    )
    .await;
    assert_eq!(t.books().await.len(), 1, "same bytes, one book");
    let book = t.books().await[0].book_id.clone();
    t.stroke(&book, &key, 1).await;
    t.settle().await;
    t.stroke(&book, &key, 2).await;
    t.settle().await;
    assert_eq!(t.puts(), ["wb/sheet.pdf", "wb/sheet.pdf"]);
    assert_eq!(t.file("ro/sheet.pdf"), doc);
    assert!(t.write_state("ro/sheet.pdf").await.is_none());
    assert!(t.dav.lock().unwrap().other.is_empty());
}

#[tokio::test]
async fn all_writable_copies_written() {
    let doc = pdf("twice");
    let key = key_of(&doc);
    let t = setup(&[("wb/a.pdf", doc.clone()), ("wb/b.pdf", doc.clone())], vec![wb("w", "wb")]).await;
    let book = t.books().await[0].book_id.clone();
    t.stroke(&book, &key, 1).await;
    t.settle().await;
    let mut puts = t.puts();
    puts.sort();
    assert_eq!(puts, ["wb/a.pdf", "wb/b.pdf"]);
    for p in ["wb/a.pdf", "wb/b.pdf"] {
        assert_eq!(annotations(&t.file(p)), ["libreboox:s1"]);
        assert_eq!(t.write_state(p).await, Some(("written".into(), None)));
    }
}

#[tokio::test]
async fn own_write_not_a_new_book() {
    let doc = pdf("own");
    let key = key_of(&doc);
    let t = setup(&[("wb/own.pdf", doc.clone())], vec![wb("w", "wb")]).await;
    let book = t.book("wb/own.pdf").await;
    let before = t.st.store.library_file("nc1", "wb/own.pdf").await.unwrap().unwrap();
    t.stroke(&book, &key, 1).await;
    t.settle().await;
    assert_eq!(t.puts().len(), 1);
    let after = t.st.store.library_file("nc1", "wb/own.pdf").await.unwrap().unwrap();
    assert_eq!(after.sha256, before.sha256, "the row keeps the original's hash");
    assert_eq!(after.etag.as_deref(), Some("\"w1\""));
    assert_eq!(after.size, t.file("wb/own.pdf").len() as i64);

    let gets = t.gets().len();
    let r = pass(&t.st).await;
    assert_eq!(r.new_books, 0);
    assert_eq!(t.gets().len(), gets, "no download");
    assert_eq!(t.books().await.len(), 1);
    assert_eq!(t.write_state("wb/own.pdf").await, Some(("written".into(), None)));
}

#[tokio::test]
async fn concurrent_stroke_rewritten_next_tick() {
    let doc = pdf("busy");
    let key = key_of(&doc);
    let t = setup(&[("wb/busy.pdf", doc.clone())], vec![wb("w", "wb")]).await;
    let book = t.book("wb/busy.pdf").await;
    t.stroke(&book, &key, 1).await;
    tick(&t.st).await;
    t.advance(QUIET_SECS);
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    t.dav.lock().unwrap().put_gate = Some(gate.clone());
    let running = tokio::spawn({
        let st = t.st.clone();
        async move { tick(&st).await }
    });
    for _ in 0..250 {
        if !t.puts().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(t.puts().len(), 1, "the upload is in flight");
    // The tablet syncs a stroke while the upload runs.
    t.stroke(&book, &key, 2).await;
    gate.add_permits(100);
    running.await.unwrap();
    assert_eq!(annotations(&t.file("wb/busy.pdf")), ["libreboox:s1"]);

    // The next tick sees the new signature; after the quiet time the file is written again.
    tick(&t.st).await;
    assert_eq!(t.puts().len(), 1);
    t.advance(QUIET_SECS);
    tick(&t.st).await;
    assert_eq!(t.puts().len(), 2);
    assert_eq!(annotations(&t.file("wb/busy.pdf")), ["libreboox:s1", "libreboox:s2"]);
    let ink = t.st.store.ink_state(&book).await.unwrap().unwrap();
    assert_eq!(ink.sig, ink.seen_sig);
}

#[tokio::test]
async fn foreign_change_conflict() {
    let doc = pdf("theirs");
    let key = key_of(&doc);
    let t = setup(&[("wb/theirs.pdf", doc.clone())], vec![wb("w", "wb")]).await;
    let book = t.book("wb/theirs.pdf").await;
    // The owner edits the file on the server after the mirror saw it.
    let edited = pdf("theirs, edited");
    t.set_file("wb/theirs.pdf", edited.clone(), "x1");
    t.stroke(&book, &key, 1).await;
    let mut r = tick(&t.st).await;
    t.advance(QUIET_SECS);
    r.conflicts += tick(&t.st).await.conflicts;
    assert_eq!(r.conflicts, 1);
    assert_eq!(t.puts().len(), 1, "one attempt, refused with 412");
    assert_eq!(t.file("wb/theirs.pdf"), edited, "not overwritten");
    assert_eq!(t.write_state("wb/theirs.pdf").await, Some(("conflict".into(), Some(CHANGED.into()))));

    // No further PUT, even with new ink.
    t.stroke(&book, &key, 2).await;
    t.settle().await;
    t.advance(QUIET_SECS);
    tick(&t.st).await;
    assert_eq!(t.puts().len(), 1);

    // The mirror adds the changed file as a new book.
    let r = pass(&t.st).await;
    assert_eq!(r.new_books, 1);
    assert_eq!(t.books().await.len(), 2);
    tick(&t.st).await;
    t.advance(QUIET_SECS);
    tick(&t.st).await;
    assert_eq!(t.puts().len(), 1, "the edited file has no ink: nothing to write");
    assert_eq!(t.file("wb/theirs.pdf"), edited);
}

/// The new book made from an edited file is a book of its own: its handwriting is written back to
/// that path, with its own ETag. The old book is never written there again.
#[tokio::test]
async fn conflict_new_version_written_back() {
    let doc = pdf("v1");
    let key = key_of(&doc);
    let t = setup(&[("wb/v.pdf", doc.clone())], vec![wb("w", "wb")]).await;
    let a = t.book("wb/v.pdf").await;
    let edited = pdf("v2, edited elsewhere");
    t.set_file("wb/v.pdf", edited.clone(), "x1");
    t.stroke(&a, &key, 1).await;
    t.settle().await;
    assert_eq!(t.puts().len(), 1, "refused with 412");
    assert_eq!(t.write_state("wb/v.pdf").await, Some(("conflict".into(), Some(CHANGED.into()))));

    assert_eq!(pass(&t.st).await.new_books, 1);
    let b = t.books().await.into_iter().find(|x| x.book_id != a).unwrap().book_id;
    t.stroke(&b, &key_of(&edited), 7).await;
    // More ink on the old book changes nothing at that path.
    t.stroke(&a, &key, 2).await;
    t.settle().await;
    assert_eq!(t.puts().len(), 2);
    assert_eq!(t.dav.lock().unwrap().puts[1].1.as_deref(), Some("\"x1\""), "If-Match of the new version");
    assert_eq!(annotations(&t.file("wb/v.pdf")), ["libreboox:s7"]);
    let w = t.st.store.library_write("nc1", "wb/v.pdf").await.unwrap().unwrap();
    assert_eq!((w.state.as_str(), w.book_id.as_str()), ("written", b.as_str()));
    // Still B's: the mirror sees it unchanged, and no third PUT comes from A.
    assert_eq!(pass(&t.st).await.new_books, 0);
    t.advance(QUIET_SECS);
    tick(&t.st).await;
    assert_eq!(t.puts().len(), 2);
}

#[tokio::test]
async fn changed_listing_after_write_conflict() {
    let doc = pdf("later");
    let key = key_of(&doc);
    let t = setup(&[("wb/later.pdf", doc.clone())], vec![wb("w", "wb")]).await;
    let book = t.book("wb/later.pdf").await;
    t.stroke(&book, &key, 1).await;
    t.settle().await;
    assert_eq!(t.puts().len(), 1);
    // The owner edits the written file; the next listing shows another ETag.
    t.set_file("wb/later.pdf", pdf("later, edited"), "x2");
    let r = pass(&t.st).await;
    assert_eq!(r.new_books, 1);
    assert_eq!(t.write_state("wb/later.pdf").await, Some(("conflict".into(), Some(CHANGED.into()))));
    t.stroke(&book, &key, 2).await;
    t.settle().await;
    assert_eq!(t.puts().len(), 1);
}

#[tokio::test]
async fn erased_strokes_restore_original() {
    let doc = pdf("erase");
    let key = key_of(&doc);
    let t = setup(&[("wb/erase.pdf", doc.clone())], vec![wb("w", "wb")]).await;
    let book = t.book("wb/erase.pdf").await;
    t.stroke(&book, &key, 1).await;
    t.settle().await;
    assert_eq!(annotations(&t.file("wb/erase.pdf")), ["libreboox:s1"]);
    t.erase(&book, &key, 1).await;
    t.settle().await;
    assert_eq!(t.puts().len(), 2);
    assert_eq!(t.file("wb/erase.pdf"), doc, "the stored original, byte for byte");
    assert_eq!(t.write_state("wb/erase.pdf").await, Some(("written".into(), None)));
}

#[tokio::test]
async fn never_inked_book_not_written() {
    let doc = pdf("clean");
    let t = setup(&[("wb/clean.pdf", doc.clone())], vec![wb("w", "wb")]).await;
    let book = t.book("wb/clean.pdf").await;
    t.settle().await;
    t.advance(QUIET_SECS);
    tick(&t.st).await;
    assert!(t.puts().is_empty());
    let ink = t.st.store.ink_state(&book).await.unwrap().unwrap();
    assert!(ink.sig.is_some(), "the empty signature counts as written");
}

#[tokio::test]
async fn no_etag_never_written() {
    let doc = pdf("noetag");
    let key = key_of(&doc);
    let t = setup_with(&[("wb/noetag.pdf", doc.clone())], vec![wb("w", "wb")], |d| d.no_etag = true).await;
    let book = t.book("wb/noetag.pdf").await;
    t.stroke(&book, &key, 1).await;
    t.settle().await;
    t.advance(QUIET_SECS);
    tick(&t.st).await;
    assert!(t.puts().is_empty());
    assert_eq!(t.write_state("wb/noetag.pdf").await, Some(("error".into(), Some(NO_ETAG.into()))));
}

#[tokio::test]
async fn epub_never_written() {
    let t = setup(&[("wb/book.epub", epub())], vec![wb("w", "wb")]).await;
    let book = t.book("wb/book.epub").await;
    t.stroke(&book, "123", 1).await;
    t.settle().await;
    t.advance(QUIET_SECS);
    tick(&t.st).await;
    assert!(t.puts().is_empty());
    assert!(t.write_state("wb/book.epub").await.is_none());
}

#[tokio::test]
async fn mode_switched_to_read_only_stops() {
    let doc = pdf("switch");
    let key = key_of(&doc);
    let t = setup(&[("wb/switch.pdf", doc.clone())], vec![wb("w", "wb")]).await;
    let book = t.book("wb/switch.pdf").await;
    t.stroke(&book, &key, 1).await;
    t.settle().await;
    assert_eq!(t.puts().len(), 1);
    let written = t.file("wb/switch.pdf");
    t.set_mode("w", LibraryMode::ReadOnly).await;
    t.stroke(&book, &key, 2).await;
    t.settle().await;
    t.advance(QUIET_SECS);
    tick(&t.st).await;
    assert_eq!(t.puts().len(), 1);
    assert_eq!(t.file("wb/switch.pdf"), written, "the last written state stays");
}

#[tokio::test]
async fn render_failure_not_retried_until_new_ink() {
    let doc = pdf("fails");
    let key = key_of(&doc);
    let t = setup(&[("wb/fails.pdf", doc.clone())], vec![wb("w", "wb")]).await;
    let book = t.book("wb/fails.pdf").await;
    // Drawing fails: here the child cannot start at all.
    let mut b = t.st.ai.books();
    b.extract.exe = Some("/nonexistent/libreboox".into());
    t.st.ai.set_books(b);
    t.stroke(&book, &key, 1).await;
    t.settle().await;
    assert!(t.puts().is_empty());
    assert_eq!(t.write_state("wb/fails.pdf").await, Some(("error".into(), Some(FAILED.into()))));

    // Drawing would work now, but the same ink is not tried again.
    let mut b = t.st.ai.books();
    b.extract.exe = Some(env!("CARGO_BIN_EXE_libreboox").into());
    t.st.ai.set_books(b);
    for _ in 0..3 {
        t.advance(60);
        tick(&t.st).await;
    }
    assert!(t.puts().is_empty());

    // New ink is tried.
    t.stroke(&book, &key, 2).await;
    t.settle().await;
    assert_eq!(t.puts(), ["wb/fails.pdf"]);
    assert_eq!(annotations(&t.file("wb/fails.pdf")), ["libreboox:s1", "libreboox:s2"]);
    assert_eq!(t.write_state("wb/fails.pdf").await, Some(("written".into(), None)));
}

fn sha(bytes: &[u8]) -> String {
    hex::encode(sha2::Sha256::digest(bytes))
}

#[tokio::test]
async fn stat_failure_after_put_no_duplicate() {
    let doc = pdf("stat");
    let key = key_of(&doc);
    let t = setup(&[("wb/stat.pdf", doc.clone())], vec![wb("w", "wb")]).await;
    let book = t.book("wb/stat.pdf").await;
    {
        let mut d = t.dav.lock().unwrap();
        d.put_no_etag = true;
        d.stat_fails = true;
    }
    t.stroke(&book, &key, 1).await;
    t.settle().await;
    assert_eq!(t.puts().len(), 1);
    assert_eq!(t.write_state("wb/stat.pdf").await, Some(("error".into(), Some(STAT_PENDING.into()))));
    // While the state cannot be read, nothing is uploaded again.
    t.advance(60);
    tick(&t.st).await;
    assert_eq!(t.puts().len(), 1);

    // A readable state is not trusted either: no upload, the copy waits for the mirror.
    t.dav.lock().unwrap().stat_fails = false;
    t.advance(60);
    tick(&t.st).await;
    assert_eq!(t.puts().len(), 1);
    assert_eq!(t.write_state("wb/stat.pdf").await, Some(("error".into(), Some(STAT_PENDING.into()))));
    // The mirror downloads the file and knows its own bytes.
    assert_eq!(pass(&t.st).await.new_books, 0);
    assert_eq!(t.write_state("wb/stat.pdf").await, Some(("written".into(), None)));
    let row = t.st.store.library_file("nc1", "wb/stat.pdf").await.unwrap().unwrap();
    assert_eq!(row.etag.as_deref(), Some("\"w1\""));
    let gets = t.gets().len();
    assert_eq!(pass(&t.st).await.new_books, 0);
    assert_eq!(t.gets().len(), gets, "settled: no download");

    // Again, but the mirror passes before the state can be read: it knows its own bytes.
    t.dav.lock().unwrap().stat_fails = true;
    t.stroke(&book, &key, 2).await;
    t.settle().await;
    assert_eq!(t.puts().len(), 2);
    assert_eq!(t.write_state("wb/stat.pdf").await, Some(("error".into(), Some(STAT_PENDING.into()))));
    assert_eq!(pass(&t.st).await.new_books, 0);
    assert_eq!(t.books().await.len(), 1);
    assert_eq!(t.write_state("wb/stat.pdf").await, Some(("written".into(), None)));
    let row = t.st.store.library_file("nc1", "wb/stat.pdf").await.unwrap().unwrap();
    assert_eq!((row.etag.as_deref(), row.sha256.as_deref()), (Some("\"w2\""), Some(sha(&doc).as_str())));
    t.advance(60);
    tick(&t.st).await;
    assert_eq!(t.puts().len(), 2);
}

#[tokio::test]
async fn crash_after_put_adopted_on_next_pass() {
    let doc = pdf("crash");
    let key = key_of(&doc);
    let t = setup(&[("wb/crash.pdf", doc.clone())], vec![wb("w", "wb")]).await;
    let book = t.book("wb/crash.pdf").await;

    // libreboox stops after the PUT, before its result is stored: the rows are as journalled.
    let crash = async |before_file, before_write: Option<WriteRow>| {
        t.st.store.upsert_library_file(&before_file).await.unwrap();
        let w = WriteRow {
            account: "nc1".into(),
            path: "wb/crash.pdf".into(),
            book_id: book.clone(),
            state: "writing".into(),
            error: None,
            written_sig: Some("sig".into()),
            written_at: before_write.as_ref().and_then(|w| w.written_at),
            pending_sha256: Some(sha(&t.file("wb/crash.pdf"))),
            written_sha256: before_write.as_ref().and_then(|w| w.written_sha256.clone()),
            attempts: 0,
            retry_at: None,
        };
        t.st.store.upsert_library_write(&w).await.unwrap();
    };

    for n in 1..=2 {
        let before_file = t.st.store.library_file("nc1", "wb/crash.pdf").await.unwrap().unwrap();
        let before_write = t.st.store.library_write("nc1", "wb/crash.pdf").await.unwrap();
        assert_eq!(before_write.is_some(), n == 2, "a first write, then a repeated one");
        t.stroke(&book, &key, n).await;
        t.settle().await;
        assert_eq!(t.puts().len(), n as usize);
        crash(before_file, before_write).await;

        let r = pass(&t.st).await;
        assert_eq!(r.new_books, 0, "write {n}");
        assert_eq!(t.books().await.len(), 1);
        assert_eq!(t.write_state("wb/crash.pdf").await, Some(("written".into(), None)), "write {n}");
        let row = t.st.store.library_file("nc1", "wb/crash.pdf").await.unwrap().unwrap();
        assert_eq!(row.etag, Some(format!("\"w{n}\"")));
        assert_eq!(row.sha256.as_deref(), Some(sha(&doc).as_str()), "the original's hash is kept");
    }
    // Still written to, with the adopted ETag.
    t.stroke(&book, &key, 3).await;
    t.settle().await;
    assert_eq!(t.puts().len(), 3);
    assert_eq!(t.write_state("wb/crash.pdf").await, Some(("written".into(), None)));
    assert_eq!(annotations(&t.file("wb/crash.pdf")), ["libreboox:s1", "libreboox:s2", "libreboox:s3"]);
}

#[tokio::test]
async fn late_copy_written() {
    let doc = pdf("late");
    let key = key_of(&doc);
    let t = setup(&[("wb/a.pdf", doc.clone())], vec![wb("w", "wb")]).await;
    let book = t.book("wb/a.pdf").await;
    t.stroke(&book, &key, 1).await;
    t.settle().await;
    assert_eq!(t.puts(), ["wb/a.pdf"]);
    // A copy of the original appears later in the write-back folder.
    t.set_file("wb/b.pdf", doc.clone(), "b0");
    assert_eq!(pass(&t.st).await.new_books, 0);
    t.advance(60);
    tick(&t.st).await;
    assert_eq!(t.puts(), ["wb/a.pdf", "wb/b.pdf"]);
    assert_eq!(annotations(&t.file("wb/b.pdf")), ["libreboox:s1"]);
    t.advance(60);
    tick(&t.st).await;
    assert_eq!(t.puts().len(), 2);
}

#[tokio::test]
async fn stat_pending_foreign_edit_not_adopted() {
    let doc = pdf("foreign");
    let key = key_of(&doc);
    let t = setup(&[("wb/f.pdf", doc.clone())], vec![wb("w", "wb")]).await;
    let book = t.book("wb/f.pdf").await;
    {
        let mut d = t.dav.lock().unwrap();
        d.put_no_etag = true;
        d.stat_fails = true;
    }
    t.stroke(&book, &key, 1).await;
    t.settle().await;
    assert_eq!(t.puts().len(), 1);
    assert_eq!(t.write_state("wb/f.pdf").await, Some(("error".into(), Some(STAT_PENDING.into()))));
    // A collaborator edits the file before libreboox can read its state.
    let theirs = pdf("foreign, their edit");
    t.set_file("wb/f.pdf", theirs.clone(), "f1");
    t.dav.lock().unwrap().stat_fails = false;
    t.advance(60);
    tick(&t.st).await;
    let r = pass(&t.st).await;
    assert_eq!(r.new_books, 1, "their file is a new book");
    assert_eq!(t.write_state("wb/f.pdf").await, Some(("conflict".into(), Some(CHANGED.into()))));
    t.stroke(&book, &key, 2).await;
    t.settle().await;
    t.advance(60);
    tick(&t.st).await;
    assert_eq!(t.puts().len(), 1, "their edit is never overwritten");
    assert_eq!(t.file("wb/f.pdf"), theirs);
}

#[tokio::test]
async fn put_etag_differs_from_listing_adopted() {
    let doc = pdf("forms");
    let key = key_of(&doc);
    let t = setup(&[("wb/forms.pdf", doc.clone())], vec![wb("w", "wb")]).await;
    let book = t.book("wb/forms.pdf").await;
    t.dav.lock().unwrap().put_etag_other_form = true;
    t.stroke(&book, &key, 1).await;
    t.settle().await;
    assert_eq!(t.puts().len(), 1);
    let r = pass(&t.st).await;
    assert_eq!(r.new_books, 0);
    assert_eq!(t.books().await.len(), 1);
    assert_eq!(t.write_state("wb/forms.pdf").await, Some(("written".into(), None)));
    let row = t.st.store.library_file("nc1", "wb/forms.pdf").await.unwrap().unwrap();
    assert_eq!((row.etag.as_deref(), row.sha256.as_deref()), (Some("\"w1\""), Some(sha(&doc).as_str())));
    // Written again with the listing's ETag.
    t.stroke(&book, &key, 2).await;
    t.settle().await;
    assert_eq!(t.puts().len(), 2);
    assert_eq!(t.write_state("wb/forms.pdf").await, Some(("written".into(), None)));
    assert_eq!(annotations(&t.file("wb/forms.pdf")), ["libreboox:s1", "libreboox:s2"]);
}

#[tokio::test]
async fn weak_etag_never_written() {
    let doc = pdf("weak");
    let key = key_of(&doc);
    let t = setup_with(&[("wb/weak.pdf", doc.clone())], vec![wb("w", "wb")], |d| d.weak_etag = true).await;
    let book = t.book("wb/weak.pdf").await;
    t.stroke(&book, &key, 1).await;
    t.settle().await;
    t.advance(QUIET_SECS);
    tick(&t.st).await;
    assert!(t.puts().is_empty());
    assert_eq!(t.write_state("wb/weak.pdf").await, Some(("error".into(), Some(NO_ETAG.into()))));
    assert!(NO_ETAG.contains("no usable ETag"));
}

#[tokio::test]
async fn forbidden_not_retried_until_new_ink() {
    let doc = pdf("forbidden");
    let key = key_of(&doc);
    let t = setup(&[("wb/no.pdf", doc.clone())], vec![wb("w", "wb")]).await;
    let book = t.book("wb/no.pdf").await;
    t.dav.lock().unwrap().put_status = Some(403);
    t.stroke(&book, &key, 1).await;
    t.settle().await;
    assert_eq!(t.puts().len(), 1);
    assert_eq!(t.write_state("wb/no.pdf").await, Some(("error".into(), Some(FORBIDDEN.into()))));
    // Not tried again with the same ink, however long it waits, even once writing would work.
    for _ in 0..3 {
        t.advance(3600);
        tick(&t.st).await;
    }
    t.dav.lock().unwrap().put_status = None;
    t.advance(3600);
    tick(&t.st).await;
    assert_eq!(t.puts().len(), 1);

    // New ink is tried.
    t.stroke(&book, &key, 2).await;
    t.settle().await;
    assert_eq!(t.puts().len(), 2);
    assert_eq!(annotations(&t.file("wb/no.pdf")), ["libreboox:s1", "libreboox:s2"]);
    assert_eq!(t.write_state("wb/no.pdf").await, Some(("written".into(), None)));
}

#[tokio::test]
async fn put_error_backs_off() {
    let doc = pdf("backoff");
    let key = key_of(&doc);
    let t = setup(&[("wb/b.pdf", doc.clone())], vec![wb("w", "wb")]).await;
    let book = t.book("wb/b.pdf").await;
    t.dav.lock().unwrap().put_status = Some(507);
    t.stroke(&book, &key, 1).await;
    t.settle().await;
    assert_eq!(t.puts().len(), 1);
    assert_eq!(t.write_state("wb/b.pdf").await.unwrap().0, "error");

    // Tried again after 1, 5 and 15 minutes, then every hour; ticked every minute.
    let mut at = Vec::new();
    for minute in 1..=150 {
        t.advance(60);
        let before = t.puts().len();
        tick(&t.st).await;
        if t.puts().len() > before {
            at.push(minute);
        }
    }
    assert_eq!(at, [1, 6, 21, 81, 141]);

    // New ink is tried at once (after its quiet time), not at the next hour.
    t.dav.lock().unwrap().put_status = None;
    t.stroke(&book, &key, 2).await;
    t.settle().await;
    assert_eq!(t.puts().len(), 7, "the first upload, five retries, then the new ink");
    assert_eq!(annotations(&t.file("wb/b.pdf")), ["libreboox:s1", "libreboox:s2"]);
    assert_eq!(t.write_state("wb/b.pdf").await, Some(("written".into(), None)));
}

/// A PUT that failed (nothing landed) is settled by its unchanged ETag even while the tablet keeps
/// drawing, so the quiet time never comes.
#[tokio::test]
async fn pending_resolved_while_ink_changes() {
    let doc = pdf("busy");
    let key = key_of(&doc);
    let t = setup(&[("wb/busy.pdf", doc.clone())], vec![wb("w", "wb")]).await;
    let book = t.book("wb/busy.pdf").await;
    t.dav.lock().unwrap().put_status = Some(507);
    t.stroke(&book, &key, 1).await;
    t.settle().await;
    assert_eq!(t.puts().len(), 1);
    let w = t.st.store.library_write("nc1", "wb/busy.pdf").await.unwrap().unwrap();
    assert!(w.pending_sha256.is_some());
    // New ink every minute: never quiet.
    t.stroke(&book, &key, 2).await;
    t.advance(60);
    tick(&t.st).await;
    let w = t.st.store.library_write("nc1", "wb/busy.pdf").await.unwrap().unwrap();
    assert_eq!((w.state.as_str(), w.error.as_deref()), ("error", Some(UNFINISHED)));
    assert!(w.pending_sha256.is_none(), "the PUT never landed");
    assert_eq!(t.puts().len(), 1, "nothing is written before the ink is quiet");
}

/// A PUT answered without an ETag: a PROPFIND whose size is not the upload's is not trusted; the
/// mirror's download settles it.
#[tokio::test]
async fn put_without_etag_stat_size_must_match() {
    let doc = pdf("size");
    let key = key_of(&doc);
    let t = setup(&[("wb/size.pdf", doc.clone())], vec![wb("w", "wb")]).await;
    let book = t.book("wb/size.pdf").await;
    {
        let mut d = t.dav.lock().unwrap();
        d.put_no_etag = true;
        d.stat_wrong_size = true;
    }
    t.stroke(&book, &key, 1).await;
    t.settle().await;
    assert_eq!(t.puts().len(), 1);
    assert_eq!(t.write_state("wb/size.pdf").await, Some(("error".into(), Some(STAT_PENDING.into()))));
    assert_eq!(pass(&t.st).await.new_books, 0);
    assert_eq!(t.write_state("wb/size.pdf").await, Some(("written".into(), None)));
    let row = t.st.store.library_file("nc1", "wb/size.pdf").await.unwrap().unwrap();
    assert_eq!(row.size, t.file("wb/size.pdf").len() as i64);

    // With the right size the PROPFIND is taken at once.
    t.dav.lock().unwrap().stat_wrong_size = false;
    t.stroke(&book, &key, 2).await;
    t.settle().await;
    assert_eq!(t.puts().len(), 2);
    assert_eq!(t.write_state("wb/size.pdf").await, Some(("written".into(), None)));
}

/// The mirror recognises libreboox's last landed write after a later drawing failed: the copy
/// keeps its failure (it was never written at the failed ink).
#[tokio::test]
async fn adopting_last_write_keeps_failure() {
    let doc = pdf("keepfail");
    let key = key_of(&doc);
    let t = setup(&[("wb/k.pdf", doc.clone())], vec![wb("w", "wb")]).await;
    let book = t.book("wb/k.pdf").await;
    t.stroke(&book, &key, 1).await;
    t.settle().await;
    assert_eq!(t.write_state("wb/k.pdf").await, Some(("written".into(), None)));
    let mut b = t.st.ai.books();
    b.extract.exe = Some("/nonexistent/libreboox".into());
    t.st.ai.set_books(b);
    t.stroke(&book, &key, 2).await;
    t.settle().await;
    assert_eq!(t.write_state("wb/k.pdf").await, Some(("error".into(), Some(FAILED.into()))));
    let failed = t.st.store.library_write("nc1", "wb/k.pdf").await.unwrap().unwrap();
    // The server gives the same bytes a new ETag.
    let bytes = t.file("wb/k.pdf");
    t.set_file("wb/k.pdf", bytes, "k9");
    assert_eq!(pass(&t.st).await.new_books, 0);
    let w = t.st.store.library_write("nc1", "wb/k.pdf").await.unwrap().unwrap();
    assert_eq!((w.state.as_str(), w.error.as_deref()), ("error", Some(FAILED)));
    assert_eq!(w.written_sig, failed.written_sig);
    let row = t.st.store.library_file("nc1", "wb/k.pdf").await.unwrap().unwrap();
    assert_eq!(row.etag.as_deref(), Some("\"k9\""));
}

/// A PUT answered 2xx whose result could not be read, and whose ETag still has not changed after
/// a whole library interval: it did not land, and the copy is written again.
#[tokio::test]
async fn stat_pending_unchanged_etag_falls_back() {
    let doc = pdf("lost");
    let key = key_of(&doc);
    let t = setup(&[("wb/lost.pdf", doc.clone())], vec![wb("w", "wb")]).await;
    let book = t.book("wb/lost.pdf").await;
    {
        let mut d = t.dav.lock().unwrap();
        d.put_status = Some(204);
        d.stat_fails = true;
    }
    t.stroke(&book, &key, 1).await;
    t.settle().await;
    assert_eq!(t.puts().len(), 1);
    assert_eq!(t.write_state("wb/lost.pdf").await, Some(("error".into(), Some(STAT_PENDING.into()))));
    {
        let mut d = t.dav.lock().unwrap();
        d.put_status = None;
        d.stat_fails = false;
    }
    // Within the library interval (30 minutes) the copy waits for the mirror.
    for _ in 0..28 {
        t.advance(60);
        tick(&t.st).await;
    }
    assert_eq!(t.puts().len(), 1);
    assert_eq!(pass(&t.st).await.new_books, 0, "the listing shows no change");
    for _ in 0..3 {
        t.advance(60);
        tick(&t.st).await;
    }
    assert_eq!(t.puts().len(), 2, "written again");
    assert_eq!(t.write_state("wb/lost.pdf").await, Some(("written".into(), None)));
    assert_eq!(annotations(&t.file("wb/lost.pdf")), ["libreboox:s1"]);
}
