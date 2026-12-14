#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Books without WebDAV: uploads published exactly as the mirror publishes a book, the searchable
//! books catalog, Remove (with Undo) and Hide, against a fake WebDAV server and the fake Sync
//! Gateway.

#[path = "../src/gateway/fake.rs"]
mod fake;

use std::collections::BTreeMap;
use std::io::Write;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::Request;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use fake::FakeGateway;
use libreboox::app::AppState;
use libreboox::boox::oss;
use libreboox::library::book::{commit_doc, message_doc, metadata_doc, native_key};
use libreboox::library::catalog::{self, Source};
use libreboox::library::mirror::{Existing, MAX_BOOK, NewBook};
use libreboox::library::pass;
use libreboox::library::removal::run_removals;
use libreboox::library::upload::{UploadError, upload};
use libreboox::settings::{LibraryDir, NextcloudAccount};
use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use serde_json::Value;

const ROOT: &str = "/remote.php/dav/files/ann/";
const HOST: &str = "libreboox.test";
const NOW: i64 = 1_800_000_000;

// ---- A WebDAV server holding a tree of files (PROPFIND depth 1 and GET only) ----

type Shared = Arc<Mutex<BTreeMap<String, Vec<u8>>>>;

fn enc(path: &str) -> String {
    path.split('/').map(|s| utf8_percent_encode(s, NON_ALPHANUMERIC).to_string()).collect::<Vec<_>>().join("/")
}

fn propfind(files: &BTreeMap<String, Vec<u8>>, dir: &str) -> Response {
    let prefix = if dir.is_empty() { String::new() } else { format!("{}/", dir.trim_end_matches('/')) };
    let mut body = String::new();
    let resp = |href: String, props: String| {
        format!(
            "<d:response><d:href>{href}</d:href><d:propstat><d:prop>{props}</d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"
        )
    };
    body.push_str(&resp(format!("{ROOT}{}", enc(&prefix)), "<d:resourcetype><d:collection/></d:resourcetype>".into()));
    let mut any = false;
    for (k, bytes) in files {
        let Some(rest) = k.strip_prefix(&prefix) else { continue };
        if rest.contains('/') {
            continue;
        }
        any = true;
        let etag = hex::encode(&<sha2::Sha256 as sha2::Digest>::digest(bytes)[..8]);
        body.push_str(&resp(
            format!("{ROOT}{}", enc(k)),
            format!(
                "<d:resourcetype/><d:getcontentlength>{}</d:getcontentlength><d:getetag>&quot;{etag}&quot;</d:getetag>",
                bytes.len()
            ),
        ));
    }
    if !any {
        return StatusCode::NOT_FOUND.into_response();
    }
    let xml = format!(r#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:">{body}</d:multistatus>"#);
    (StatusCode::MULTI_STATUS, xml).into_response()
}

async fn dav_handler(dav: Shared, req: Request) -> Response {
    let want = format!("Basic {}", base64::Engine::encode(&base64::engine::general_purpose::STANDARD, "ann:app-pw"));
    if req.headers().get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) != Some(want.as_str()) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let path = percent_decode_str(req.uri().path()).decode_utf8().unwrap().into_owned();
    let Some(rel) = path.strip_prefix(ROOT) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let files = dav.lock().unwrap();
    match req.method().as_str() {
        "PROPFIND" => propfind(&files, rel),
        "GET" => match files.get(rel) {
            Some(b) => (StatusCode::OK, b.clone()).into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        },
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

async fn dav_server(files: &[(&str, Vec<u8>)]) -> (Shared, String) {
    let dav: Shared = Arc::new(Mutex::new(files.iter().map(|(n, b)| ((*n).to_owned(), b.clone())).collect()));
    let app = axum::Router::new().fallback({
        let dav = dav.clone();
        move |req: Request| dav_handler(dav.clone(), req)
    });
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (dav, format!("http://{addr}{ROOT}"))
}

/// A minimal valid EPUB; `tag` makes the bytes differ.
fn epub(tag: &str) -> Vec<u8> {
    let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let o = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    z.start_file("mimetype", o).unwrap();
    z.write_all(b"application/epub+zip").unwrap();
    z.start_file("content.txt", o).unwrap();
    z.write_all(tag.repeat(200).as_bytes()).unwrap();
    z.finish().unwrap().into_inner()
}

/// An EPUB-named zip without the `mimetype` entry.
fn not_epub() -> Vec<u8> {
    let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let o = zip::write::SimpleFileOptions::default();
    z.start_file("content.txt", o).unwrap();
    z.write_all(b"just text").unwrap();
    z.finish().unwrap().into_inner()
}

fn pdf(tag: &str) -> Vec<u8> {
    format!("%PDF-1.4\n1 0 obj << /Type /Catalog >> endobj\n% {}\n%%EOF\n", tag.repeat(50)).into_bytes()
}

// ---- The app ----

struct T {
    st: AppState,
    gw: FakeGateway,
    clock: Arc<AtomicI64>,
    _dir: tempfile::TempDir,
}

fn dir(id: &str, path: &str) -> LibraryDir {
    LibraryDir { id: id.into(), account: "nc1".into(), path: path.into(), subfolders: false }
}

async fn setup(files: &[(&str, Vec<u8>)], dirs: Vec<LibraryDir>) -> T {
    let gw = FakeGateway::start("neocloud").await;
    let (_dav, url) = dav_server(files).await;
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("libreboox.toml");
    let toml = format!(
        "public_url = \"https://{HOST}\"\ndata_dir = {:?}\n[app.gateway]\npublic_url = \"http://127.0.0.1:4984\"\nadmin_url = \"{}\"\n",
        d.path().join("data"),
        gw.url
    );
    std::fs::write(&path, toml).unwrap();
    let mut st = AppState::open(libreboox::config::load(&path).unwrap()).await.unwrap();
    let clock = Arc::new(AtomicI64::new(NOW));
    let c = clock.clone();
    st.store = st.store.clone().with_clock(Arc::new(move || c.load(Ordering::SeqCst)));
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
    T { st, gw, clock, _dir: d }
}

fn body(bytes: Vec<u8>) -> impl futures_util::Stream<Item = Result<Bytes, std::io::Error>> {
    futures_util::stream::iter(bytes.chunks(64 * 1024).map(|c| Ok(Bytes::copy_from_slice(c))).collect::<Vec<_>>())
}

impl T {
    fn uid(&self) -> String {
        self.st.store.uid().to_owned()
    }

    fn doc(&self, id: &str) -> Value {
        let mut d = self.gw.doc(id).unwrap_or_else(|| panic!("no document {id}"));
        d.as_object_mut().unwrap().remove("_rev");
        d
    }

    fn lang(&self) -> Value {
        libreboox::boox::cluster::cluster(&self.st.cfg, &self.uid(), &self.st.store.bucket())["lang"].clone()
    }

    async fn put(&self, name: &str, bytes: Vec<u8>) -> Result<NewBook, UploadError> {
        upload(&self.st, name, body(bytes)).await
    }

    async fn added(&self, name: &str, bytes: Vec<u8>) -> libreboox::store::library::BookRow {
        match self.put(name, bytes).await.unwrap() {
            NewBook::Added(b) => *b,
            other => panic!("{name}: {other:?}"),
        }
    }

    async fn blobs(&self, book: &str) -> Vec<String> {
        let prefix = format!("{}/reader/{book}/", self.uid());
        oss::list_prefix(&self.st, &prefix, 1000).await.unwrap().into_iter().map(|o| o.key).collect()
    }

    fn leftovers(&self) -> usize {
        std::fs::read_dir(self._dir.path().join("data/blobs/tmp")).map(|rd| rd.count()).unwrap_or(0)
    }

    /// Moves the store's clock on by `secs`.
    fn later(&self, secs: i64) {
        self.clock.fetch_add(secs, Ordering::SeqCst);
    }

    async fn rows(&self, query: &str) -> Vec<catalog::CatalogRow> {
        catalog::page(&self.st, query, 1, false).await.unwrap().0
    }
}

// ---- Tests ----

#[tokio::test]
async fn uploaded_epub_is_published_like_a_mirrored_book() {
    let t = setup(&[], vec![]).await;
    let bytes = epub("neuro");
    let b = t.added("Neuromancer.epub", bytes.clone()).await;
    let (uid, id) = (t.uid(), b.book_id.clone());
    assert_eq!(b.name, "Neuromancer.epub");
    let key = native_key(&uid, &id, "epub");
    assert_eq!(oss::read_key(&t.st, &key, 1 << 30).await.unwrap().unwrap(), bytes);
    let book = t.st.store.book_by_sha(&b.sha256).await.unwrap().unwrap();
    assert_eq!(book.state, "published");
    let at = book.published_at.unwrap();
    let size = bytes.len() as u64;
    let meta = t.doc(&format!("{uid}#{id}"));
    assert_eq!(meta, metadata_doc(&uid, &id, "Neuromancer.epub", "epub", size, &book.fingerprint, at));
    let (cid, commit) = commit_doc(&uid, &id, at);
    assert_eq!(t.doc(&cid), commit);
    let (mid, msg) = message_doc(&uid, &id, &t.lang(), at);
    assert_eq!(t.doc(&mid), msg);
    let rows = t.rows("").await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].source, Source::Upload);
    assert_eq!(rows[0].title, "Neuromancer");
    assert_eq!(rows[0].state, "In library");
    assert_eq!(t.leftovers(), 0);
    // A PDF too.
    let p = t.added("Paper.pdf", pdf("paper")).await;
    assert_eq!(p.ext, "pdf");
}

#[tokio::test]
async fn duplicate_upload_names_existing_book() {
    let bytes = epub("same");
    let t = setup(&[("Books/Mirrored.epub", bytes.clone())], vec![dir("d1", "Books")]).await;
    pass(&t.st).await;
    assert_eq!(t.rows("").await.len(), 1);
    match t.put("Other name.epub", bytes).await.unwrap() {
        NewBook::Duplicate { existing_name, .. } => assert_eq!(existing_name, "Mirrored.epub"),
        other => panic!("{other:?}"),
    }
    let rows = t.rows("").await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].source, Source::Webdav { folder: "Books".into(), more: 0, uploaded: true });
    assert_eq!(t.leftovers(), 0);
}

#[tokio::test]
async fn oversize_and_invalid_leave_nothing() {
    let t = setup(&[], vec![]).await;
    let mut big = b"%PDF-1.4\n".to_vec();
    big.resize(usize::try_from(MAX_BOOK).unwrap() + 1, b'x');
    assert!(matches!(t.put("Big.pdf", big).await, Err(UploadError::TooLarge)));
    assert!(matches!(t.put("Book.mobi", epub("m")).await, Err(UploadError::NotEpubOrPdf)));
    assert!(matches!(t.put(".hidden.epub", epub("h")).await, Err(UploadError::BadName)));
    assert!(matches!(t.put("Broken.epub", not_epub()).await.unwrap(), NewBook::Invalid));
    assert!(t.rows("").await.is_empty());
    assert!(oss::list_prefix(&t.st, &format!("{}/", t.uid()), 10).await.unwrap().is_empty());
    assert_eq!(t.leftovers(), 0);
    assert!(t.gw.calls().iter().all(|c| !c.starts_with("PUT ")), "{:?}", t.gw.calls());
}

#[tokio::test]
async fn search_is_literal_substring() {
    let t = setup(&[], vec![]).await;
    t.added("100% Kotlin.pdf", pdf("kotlin")).await;
    t.added("a_b.epub", epub("ab")).await;
    t.added("Cixin Liu – Der dunkle Wald.epub", epub("liu")).await;
    t.added("100 Kotlin.pdf", pdf("plain")).await;
    t.added("axb.epub", epub("axb")).await;
    let names = |rows: Vec<catalog::CatalogRow>| rows.into_iter().map(|r| r.name).collect::<Vec<_>>();
    assert_eq!(names(t.rows("%").await), ["100% Kotlin.pdf"]);
    assert_eq!(names(t.rows("_").await), ["a_b.epub"]);
    assert_eq!(names(t.rows("liu").await), ["Cixin Liu – Der dunkle Wald.epub"]);
    assert_eq!(names(t.rows("LIU").await), ["Cixin Liu – Der dunkle Wald.epub"]);
    assert_eq!(names(t.rows("\\").await), Vec::<String>::new());
    assert_eq!(t.rows("  ").await.len(), 5, "blank is no filter");
    for i in 0..115 {
        t.added(&format!("Book {i:03}.pdf"), pdf(&format!("b{i}"))).await;
    }
    let (rows, total) = catalog::page(&t.st, "", 1, false).await.unwrap();
    assert_eq!((rows.len(), total), (50, 120));
    let (rows, total) = catalog::page(&t.st, "", 3, false).await.unwrap();
    assert_eq!((rows.len(), total), (20, 120));
    let (rows, total) = catalog::page(&t.st, "Book 1", 1, false).await.unwrap();
    assert_eq!((rows.len(), total), (15, 15));
}

#[tokio::test]
async fn remove_with_undo_then_final() {
    let t = setup(&[], vec![]).await;
    let b = t.added("Gone.epub", epub("gone")).await;
    let (uid, id) = (t.uid(), b.book_id.clone());
    let now = t.st.store.now() * 1000;
    t.st.store.request_book_removal(&id, false, now).await.unwrap();
    assert_eq!(t.rows("").await[0].state, "Deleting…");
    assert!(t.st.store.cancel_book_removal(&id).await.unwrap());
    assert!(!t.st.store.cancel_book_removal(&id).await.unwrap());
    assert_eq!(t.rows("").await[0].state, "In library");
    // Requested again: nothing happens inside the Undo window, then the book goes.
    let requested = t.st.store.now() * 1000;
    t.st.store.request_book_removal(&id, false, requested).await.unwrap();
    run_removals(&t.st).await.unwrap();
    assert_eq!(t.doc(&format!("{uid}#{id}"))["status"], 0);
    t.later(7);
    let r = run_removals(&t.st).await.unwrap();
    assert_eq!(r.books_removed, 1, "{r:?}");
    let meta = t.doc(&format!("{uid}#{id}"));
    assert_eq!(meta["status"], 1);
    let (cid, commit) = libreboox::library::book::removal_commit_doc(&uid, &id, requested);
    assert_eq!(t.doc(&cid), commit);
    let (mid, msg) = libreboox::library::book::removal_message_doc(&uid, &id, &t.lang(), requested);
    assert_eq!(t.doc(&mid), msg);
    assert!(t.blobs(&id).await.is_empty());
    assert!(t.rows("").await.is_empty());
    assert!(!t.st.store.cancel_book_removal(&id).await.unwrap());
}

#[tokio::test]
async fn hidden_book_never_republished() {
    let bytes = epub("hide");
    let files = [("A/Hide me.epub", bytes.clone()), ("B/Same bytes.epub", bytes.clone())];
    let t = setup(&files, vec![dir("da", "A")]).await;
    pass(&t.st).await;
    let b =
        t.st.store.book_by_sha(&hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&bytes))).await.unwrap().unwrap();
    t.st.store.request_book_removal(&b.book_id, true, t.st.store.now() * 1000).await.unwrap();
    t.later(7);
    assert_eq!(run_removals(&t.st).await.unwrap().books_removed, 1);
    let hidden = catalog::page(&t.st, "", 1, true).await.unwrap().0;
    assert_eq!(hidden.len(), 1);
    assert_eq!(hidden[0].name, "Hide me.epub");
    assert_eq!(hidden[0].book_id, b.sha256, "a hidden row is keyed by its hash");
    // Neither the same folder nor another one publishes those bytes again.
    t.st.settings.update(&t.st.store, |i| i.library.dirs.push(dir("db", "B"))).await.unwrap();
    let r = pass(&t.st).await;
    assert_eq!(r.new_books, 0, "{r:?}");
    assert!(t.rows("").await.is_empty());
    // Shown again: the next pass publishes it as a new book.
    assert!(t.st.store.unhide(&b.sha256).await.unwrap());
    assert!(catalog::page(&t.st, "", 1, true).await.unwrap().0.is_empty());
    let r = pass(&t.st).await;
    assert_eq!(r.new_books, 1, "{r:?}");
    let again = t.st.store.book_by_sha(&b.sha256).await.unwrap().unwrap();
    assert_ne!(again.book_id, b.book_id);
    assert_eq!(again.state, "published");
}

#[tokio::test]
async fn search_folds_case_beyond_ascii() {
    let t = setup(&[], vec![]).await;
    t.added("Über die Freiheit.epub", epub("ueber")).await;
    t.added("Ärger im Paradies.pdf", pdf("aerger")).await;
    let names = |rows: Vec<catalog::CatalogRow>| rows.into_iter().map(|r| r.name).collect::<Vec<_>>();
    assert_eq!(names(t.rows("über").await), ["Über die Freiheit.epub"]);
    assert_eq!(names(t.rows("ÄRGER").await), ["Ärger im Paradies.pdf"]);
    // Hidden names too.
    let b = t.st.store.book_by_sha(&hex::encode(<sha2::Sha256 as sha2::Digest>::digest(epub("ueber")))).await.unwrap();
    t.st.store.hide(&b.unwrap().sha256, "Österreich.epub", 1).await.unwrap();
    assert_eq!(catalog::page(&t.st, "öster", 1, true).await.unwrap().1, 1);
}

#[tokio::test]
async fn undo_works_until_the_minute_tick_takes_the_removal() {
    let t = setup(&[], vec![]).await;
    let b = t.added("Late.epub", epub("late")).await;
    t.st.store.request_book_removal(&b.book_id, false, t.st.store.now() * 1000).await.unwrap();
    t.later(7);
    // The notice's Undo pauses while hovered: past the window, Undo still works until the tick.
    assert!(t.st.store.cancel_book_removal(&b.book_id).await.unwrap());
    t.st.store.request_book_removal(&b.book_id, false, t.st.store.now() * 1000).await.unwrap();
    t.later(7);
    t.gw.set_fail(true);
    let r = run_removals(&t.st).await.unwrap();
    assert_eq!(r.waiting, Some(libreboox::library::removal::WAIT_GATEWAY));
    // The tick has started it: Undo must not report success.
    assert!(!t.st.store.cancel_book_removal(&b.book_id).await.unwrap());
    t.gw.set_fail(false);
    assert_eq!(run_removals(&t.st).await.unwrap().books_removed, 1);
}

#[tokio::test]
async fn uploading_bytes_being_removed_says_so() {
    let t = setup(&[], vec![]).await;
    let b = t.added("Leaving.epub", epub("leaving")).await;
    t.st.store.request_book_removal(&b.book_id, false, t.st.store.now() * 1000).await.unwrap();
    match t.put("Again.epub", epub("leaving")).await.unwrap() {
        NewBook::Duplicate { existing: Existing::Book { removing, .. }, .. } => assert!(removing),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn deleting_an_upload_a_listed_folder_holds_deletes_it() {
    let bytes = epub("both");
    let t = setup(&[("Books/Both.epub", bytes.clone())], vec![dir("d1", "Books")]).await;
    let b = t.added("Both.epub", bytes).await;
    pass(&t.st).await;
    assert!(t.st.store.book_flags(&b.book_id).await.unwrap().unwrap().uploaded);
    t.st.store.request_book_removal(&b.book_id, false, t.st.store.now() * 1000).await.unwrap();
    t.later(7);
    let r = run_removals(&t.st).await.unwrap();
    assert_eq!((r.books_removed, r.books_kept), (1, 0), "{r:?}");
    assert!(t.st.store.book_by_id(&b.book_id).await.unwrap().is_none());
    assert_eq!(t.doc(&format!("{}#{}", t.uid(), b.book_id))["status"], 1);
    assert!(t.st.store.is_hidden(&b.sha256).await.unwrap(), "the folder would bring it back: listed under Deleted");
}

#[tokio::test]
async fn bytes_the_tablet_uploaded_are_a_duplicate() {
    let t = setup(&[], vec![]).await;
    let bytes = epub("tablet");
    let (uid, id) = (t.uid(), "tb1".to_owned());
    let key = libreboox::library::book::native_key(&uid, &id, "epub");
    let tmp = oss::tmp_path(&t.st);
    std::fs::write(&tmp, &bytes).unwrap();
    oss::store_own_file(&t.st, &key, &tmp, "application/epub+zip").await.unwrap();
    let rec = serde_json::json!({"name": "From tablet.epub", "type": "epub", "status": 0, "user": uid,
        "dbId": format!("{uid}-READER_LIBRARY"), "createdAt": 1, "updatedAt": 1});
    t.gw.put_raw(&format!("{uid}#{id}"), rec.clone());
    t.gw.put_raw(&format!("{uid}#tb2"), rec);
    let key2 = libreboox::library::book::native_key(&uid, "tb2", "epub");
    let tmp = oss::tmp_path(&t.st);
    std::fs::write(&tmp, &bytes).unwrap();
    oss::store_own_file(&t.st, &key2, &tmp, "application/epub+zip").await.unwrap();
    libreboox::library::tablet_books::sync(&t.st).await.unwrap();
    // Two tablets uploaded the same book: listed once.
    assert_eq!(t.rows("").await.len(), 1);
    match t.put("Mine.epub", bytes).await.unwrap() {
        NewBook::Duplicate { existing: Existing::Tablet, existing_name } => {
            assert_eq!(existing_name, "From tablet.epub")
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(t.rows("").await.len(), 1);
}

#[tokio::test]
async fn uploading_hidden_bytes_shows_them_again() {
    let bytes = epub("hidden-upload");
    let t = setup(&[("A/Hidden.epub", bytes.clone())], vec![dir("da", "A")]).await;
    pass(&t.st).await;
    let sha = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&bytes));
    let b = t.st.store.book_by_sha(&sha).await.unwrap().unwrap();
    t.st.store.request_book_removal(&b.book_id, true, t.st.store.now() * 1000).await.unwrap();
    t.later(7);
    run_removals(&t.st).await.unwrap();
    assert!(t.st.store.is_hidden(&sha).await.unwrap());
    t.added("Hidden.epub", bytes).await;
    assert!(!t.st.store.is_hidden(&sha).await.unwrap(), "the owner chose it: no longer hidden");
    assert!(catalog::page(&t.st, "", 1, true).await.unwrap().0.is_empty());
}

#[tokio::test]
async fn two_adds_of_the_same_bytes_at_once_give_one_book() {
    let t = setup(&[], vec![]).await;
    let (a, b) = tokio::join!(t.put("One.epub", epub("twice")), t.put("Two.epub", epub("twice")));
    let added = [a.unwrap(), b.unwrap()].into_iter().filter(|r| matches!(r, NewBook::Added(_))).count();
    assert_eq!(added, 1);
    assert_eq!(t.rows("").await.len(), 1);
    assert_eq!(t.leftovers(), 0);
}
