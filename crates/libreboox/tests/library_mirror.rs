#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The library mirror: WebDAV directories into the blob store and the native library records,
//! against a fake WebDAV server and the fake Sync Gateway.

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
use libreboox::library::book::{commit_doc, fingerprint, message_doc, metadata_doc, native_key};
use libreboox::library::mirror::LIMIT_NOTE;
use libreboox::library::removal::run_removals;
use libreboox::library::{PassReport, pass};
use libreboox::settings::{LibraryDir, NextcloudAccount};
use libreboox::store::library::BookRow;
use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use serde_json::{Value, json};

const ROOT: &str = "/remote.php/dav/files/ann/";
const HOST: &str = "libreboox.test";
const NOW: i64 = 1_800_000_000;

// ---- A WebDAV server holding a tree of files ----

#[derive(Default)]
struct Dav {
    /// path below the root -> (bytes, etag, listed size override)
    files: BTreeMap<String, (Vec<u8>, String, Option<u64>)>,
    /// Paths below these prefixes answer 401.
    deny: Vec<String>,
    gets: Vec<String>,
    /// While set, each GET is logged, then waits for a permit before it answers.
    gate: Option<Arc<tokio::sync::Semaphore>>,
}

type Shared = Arc<Mutex<Dav>>;

fn enc(path: &str) -> String {
    path.split('/').map(|s| utf8_percent_encode(s, NON_ALPHANUMERIC).to_string()).collect::<Vec<_>>().join("/")
}

fn propfind(d: &Dav, dir: &str) -> Response {
    let prefix = if dir.is_empty() { String::new() } else { format!("{}/", dir.trim_end_matches('/')) };
    let mut files = Vec::new();
    let mut folders = std::collections::BTreeSet::new();
    for (k, v) in &d.files {
        let Some(rest) = k.strip_prefix(&prefix) else { continue };
        match rest.split_once('/') {
            None => files.push((k, v)),
            Some((folder, _)) => {
                folders.insert(format!("{prefix}{folder}/"));
            }
        }
    }
    if files.is_empty() && folders.is_empty() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let resp = |href: String, props: String| {
        format!(
            "<d:response><d:href>{href}</d:href><d:propstat><d:prop>{props}</d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"
        )
    };
    let collection = "<d:resourcetype><d:collection/></d:resourcetype>".to_owned();
    let mut body = resp(format!("{ROOT}{}", enc(&prefix)), collection.clone());
    for f in folders {
        body.push_str(&resp(format!("{ROOT}{}", enc(&f)), collection.clone()));
    }
    for (k, (bytes, etag, size)) in files {
        let len = size.unwrap_or(bytes.len() as u64);
        body.push_str(&resp(
            format!("{ROOT}{}", enc(k)),
            format!(
                "<d:resourcetype/><d:getcontentlength>{len}</d:getcontentlength><d:getetag>&quot;{etag}&quot;</d:getetag>"
            ),
        ));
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
    let gate = {
        let mut d = dav.lock().unwrap();
        if d.deny.iter().any(|p| rel.starts_with(p.as_str())) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        if req.method().as_str() != "GET" {
            None
        } else {
            d.gets.push(rel.to_owned());
            d.gate.clone()
        }
    };
    if let Some(g) = gate {
        g.acquire().await.unwrap().forget();
    }
    let d = dav.lock().unwrap();
    match req.method().as_str() {
        "PROPFIND" => propfind(&d, rel),
        "GET" => match d.files.get(rel) {
            Some((b, _, _)) => (StatusCode::OK, b.clone()).into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        },
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

async fn dav_server(files: &[(&str, Vec<u8>)]) -> (Shared, String) {
    let mut d = Dav::default();
    for (i, (n, b)) in files.iter().enumerate() {
        d.files.insert((*n).to_owned(), (b.clone(), format!("e{i}"), None));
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

// ---- The app ----

struct T {
    st: AppState,
    gw: FakeGateway,
    dav: Shared,
    _dir: tempfile::TempDir,
}

fn dir(id: &str, path: &str, subfolders: bool) -> LibraryDir {
    LibraryDir { id: id.into(), account: "nc1".into(), path: path.into(), subfolders }
}

async fn setup(files: &[(&str, Vec<u8>)], dirs: Vec<LibraryDir>) -> T {
    let gw = FakeGateway::start("neocloud").await;
    let (dav, url) = dav_server(files).await;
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
    st.store = st.store.clone().with_clock(Arc::new(move || clock.load(Ordering::SeqCst)));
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
    T { st, gw, dav, _dir: d }
}

impl T {
    fn uid(&self) -> String {
        self.st.store.uid().to_owned()
    }

    async fn books(&self) -> Vec<BookRow> {
        let mut b = self.st.store.recent_books(100).await.unwrap();
        b.reverse();
        b
    }

    fn gets(&self) -> Vec<String> {
        self.dav.lock().unwrap().gets.clone()
    }

    fn puts(&self) -> Vec<String> {
        self.gw.calls().into_iter().filter(|c| c.starts_with("PUT ")).collect()
    }

    fn clear(&self) {
        self.dav.lock().unwrap().gets.clear();
        self.gw.state.lock().unwrap().calls.clear();
    }

    fn set_file(&self, path: &str, bytes: Vec<u8>, etag: &str, size: Option<u64>) {
        self.dav.lock().unwrap().files.insert(path.into(), (bytes, etag.into(), size));
    }

    /// From now on every GET waits for a permit; `permits` are given at once.
    fn gate(&self, permits: usize) -> Arc<tokio::sync::Semaphore> {
        let g = Arc::new(tokio::sync::Semaphore::new(permits));
        self.dav.lock().unwrap().gate = Some(g.clone());
        g
    }

    /// Waits until `n` GETs have arrived (the last one may still be held by the gate).
    async fn wait_gets(&self, n: usize) {
        for _ in 0..250 {
            if self.gets().len() >= n {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("only {:?} arrived", self.gets());
    }

    async fn blobs(&self, book: &str) -> Vec<String> {
        let prefix = format!("{}/reader/{book}/", self.uid());
        libreboox::boox::oss::list_prefix(&self.st, &prefix, 1000).await.unwrap().into_iter().map(|o| o.key).collect()
    }

    /// The document without its `_rev`.
    fn doc(&self, id: &str) -> Value {
        let mut d = self.gw.doc(id).unwrap_or_else(|| panic!("no document {id}"));
        d.as_object_mut().unwrap().remove("_rev");
        d
    }
}

fn fp(bytes: &[u8]) -> String {
    let f = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(f.path(), bytes).unwrap();
    fingerprint(f.path(), bytes.len() as u64).unwrap()
}

fn tree() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("a/one.epub", epub("one")),
        ("a/sub/two.epub", epub("two")),
        ("a/notes.txt", b"notes".to_vec()),
        ("b/copy.epub", epub("one")),
    ]
}

// ---- Tests ----

#[tokio::test]
async fn pass_publishes_direct_books_once() {
    let t = setup(&tree(), vec![dir("da", "a", false), dir("db", "b", false)]).await;
    let r = pass(&t.st).await;
    assert_eq!(r, PassReport { new_books: 1, skipped: 1, errors: 0 });
    let books = t.books().await;
    assert_eq!(books.len(), 1);
    let b = &books[0];
    assert_eq!((b.state.as_str(), b.name.as_str(), b.path.as_str()), ("published", "one.epub", "a/one.epub"));
    let at = NOW * 1000;
    assert_eq!(b.published_at, Some(at));
    assert_eq!(t.gets(), ["a/one.epub", "b/copy.epub"], "sub/ and .txt are not read");
    let copy = t.st.store.library_file("nc1", "b/copy.epub").await.unwrap().unwrap();
    assert_eq!(copy.sha256.as_deref(), Some(b.sha256.as_str()));
    assert!(t.st.store.library_file("nc1", "a/notes.txt").await.unwrap().is_none());

    let (uid, id, bytes) = (t.uid(), b.book_id.clone(), epub("one"));
    let path = format!("/storage/emulated/0/.ksync/{uid}/reader/{id}/book/{id}.epub");
    let meta = t.doc(&format!("{uid}#{id}"));
    assert_eq!(meta, metadata_doc(&uid, &id, "one.epub", "epub", bytes.len() as u64, &fp(&bytes), at));
    assert_eq!(meta["dbId"], format!("{uid}-READER_LIBRARY"));
    assert_eq!((meta["modeType"].clone(), meta["title"].clone()), (json!(4), json!("one")));
    assert_eq!((meta["size"].clone(), meta["location"].clone()), (json!(bytes.len()), json!(path)));
    assert_eq!(meta["librebooxBook"], id.as_str());
    let (cid, commit) = commit_doc(&uid, &id, at);
    assert_eq!(t.doc(&cid), commit);
    assert_eq!((commit["commitType"].clone(), commit["documentUniqueId"].clone()), (json!(4), json!(id)));
    let lang = libreboox::boox::cluster::cluster(&t.st.cfg, &uid, &t.st.store.bucket())["lang"].clone();
    let (mid, msg) = message_doc(&uid, &id, &lang, at);
    assert_eq!(t.doc(&mid), msg);
    assert_eq!((msg["msgType"].clone(), msg["dbId"].clone()), (json!(6), json!(format!("{uid}-MESSAGE"))));
    assert_eq!(t.puts().len(), 3);

    let url = format!("https://{HOST}/{}", native_key(&uid, &id, "epub"));
    let blob = libreboox::boox::oss::read_own(&t.st, &url, 1 << 30).await.unwrap().unwrap();
    assert_eq!(blob.bytes, bytes);
    assert_eq!(blob.content_type, "application/epub+zip");
    let tmp = t._dir.path().join("data/blobs/tmp");
    assert_eq!(std::fs::read_dir(tmp).unwrap().count(), 0, "no download is left behind");
    let st = t.st.store.dir_statuses().await.unwrap();
    assert!(st.iter().all(|s| s.error.is_none() && s.checked_at == Some(at)), "{st:?}");
}

#[tokio::test]
async fn second_pass_is_quiet() {
    let t = setup(&tree(), vec![dir("da", "a", false), dir("db", "b", false)]).await;
    pass(&t.st).await;
    t.clear();
    assert_eq!(pass(&t.st).await, PassReport::default());
    assert!(t.gets().is_empty());
    assert!(t.puts().is_empty());
    assert_eq!(t.books().await.len(), 1);
}

#[tokio::test]
async fn a_changed_file_replaces_its_book() {
    let t = setup(&tree(), vec![dir("da", "a", false)]).await;
    pass(&t.st).await;
    let old = t.books().await.remove(0);
    t.set_file("a/one.epub", epub("one, second edition"), "e9", None);
    let r = pass(&t.st).await;
    assert_eq!(r.new_books, 1);
    // The old book waits for the minute tick, which removes it: no source holds its bytes now.
    let r = run_removals(&t.st).await.unwrap();
    assert_eq!(r.books_removed, 1, "{r:?}");
    let books = t.books().await;
    assert_eq!(books.len(), 1);
    assert_ne!(books[0].book_id, old.book_id);
    assert_eq!(t.gw.doc(&format!("{}#{}", t.uid(), old.book_id)).unwrap()["status"], 1);
    assert!(t.blobs(&old.book_id).await.is_empty(), "its objects are gone");
}

#[tokio::test]
async fn a_changed_file_keeps_a_book_another_file_holds() {
    let t = setup(&tree(), vec![dir("da", "a", false), dir("db", "b", false)]).await;
    pass(&t.st).await;
    let old = t.books().await.remove(0);
    t.set_file("a/one.epub", epub("one, second edition"), "e9", None);
    pass(&t.st).await;
    let r = run_removals(&t.st).await.unwrap();
    assert_eq!((r.books_removed, r.books_kept), (0, 1), "b/copy.epub still holds it: {r:?}");
    assert!(t.st.store.book_by_id(&old.book_id).await.unwrap().is_some());
}

#[tokio::test]
async fn a_file_gone_upstream_removes_its_book_after_a_complete_listing() {
    let t = setup(&tree(), vec![dir("da", "a", true)]).await;
    pass(&t.st).await;
    assert_eq!(t.books().await.len(), 2);
    t.dav.lock().unwrap().files.remove("a/sub/two.epub");
    // A listing with an unreadable subfolder forgets nothing.
    t.set_file("a/locked/x.epub", epub("x"), "ex", None);
    t.dav.lock().unwrap().deny.push("a/locked".into());
    pass(&t.st).await;
    assert!(t.st.store.library_file("nc1", "a/sub/two.epub").await.unwrap().is_some());
    t.dav.lock().unwrap().deny.clear();
    pass(&t.st).await;
    assert!(t.st.store.library_file("nc1", "a/sub/two.epub").await.unwrap().is_none());
    let r = run_removals(&t.st).await.unwrap();
    assert_eq!(r.books_removed, 1, "{r:?}");
    let mut names: Vec<_> = t.books().await.into_iter().map(|b| b.name).collect();
    names.sort();
    assert_eq!(names, ["one.epub", "x.epub"]);
}

#[tokio::test]
async fn a_moved_file_is_not_downloaded_again_and_keeps_its_book() {
    let t = setup(&tree(), vec![dir("da", "a", true)]).await;
    pass(&t.st).await;
    let two = t.books().await.into_iter().find(|b| b.name == "two.epub").unwrap();
    let moved = t.dav.lock().unwrap().files.remove("a/sub/two.epub").unwrap();
    t.dav.lock().unwrap().files.insert("a/other/two.epub".into(), moved);
    t.clear();
    pass(&t.st).await;
    assert!(t.gets().is_empty(), "same size and ETag: {:?}", t.gets());
    let r = run_removals(&t.st).await.unwrap();
    assert_eq!(r.books_removed, 0, "{r:?}");
    assert!(t.st.store.book_by_id(&two.book_id).await.unwrap().is_some());
}

#[tokio::test]
async fn orphan_checks_wait_while_a_pass_runs() {
    let t = setup(&tree(), vec![dir("da", "a", false)]).await;
    pass(&t.st).await;
    let b = t.books().await.remove(0);
    t.st.store.request_orphan_check(&b.book_id, 0).await.unwrap();
    let gate = t.gate(0);
    t.set_file("a/new.epub", epub("new"), "en", None);
    // Forget the first pass's downloads, so the wait below sees this pass's first GET.
    t.clear();
    let st = t.st.clone();
    let running = tokio::spawn(async move { pass(&st).await });
    t.wait_gets(1).await;
    // A removal tick runs beside the pass (the work lock is per step), but leaves the check.
    let r = tokio::time::timeout(std::time::Duration::from_secs(5), run_removals(&t.st)).await.unwrap().unwrap();
    assert_eq!(r, Default::default());
    gate.add_permits(100);
    running.await.unwrap();
    let r = run_removals(&t.st).await.unwrap();
    assert_eq!(r.books_kept, 1, "a/one.epub still holds it: {r:?}");
}

#[tokio::test]
async fn a_record_without_the_marker_is_still_libreboox_s() {
    let t = setup(&tree(), vec![dir("da", "a", false)]).await;
    pass(&t.st).await;
    let b = t.books().await.remove(0);
    let id = format!("{}#{}", t.uid(), b.book_id);
    // The tablet rewrote the record without the field it does not know.
    let mut doc = t.gw.doc(&id).unwrap();
    doc.as_object_mut().unwrap().remove("librebooxBook");
    t.gw.put_raw(&id, doc);
    libreboox::library::tablet_books::sync(&t.st).await.unwrap();
    let (rows, total) = libreboox::library::catalog::page(&t.st, "", 1, false).await.unwrap();
    assert_eq!((rows.len(), total), (1, 1), "not listed twice: {rows:?}");
    t.st.store.request_book_removal(&b.book_id, true, 0).await.unwrap();
    let r = run_removals(&t.st).await.unwrap();
    assert_eq!(r.books_removed, 1, "Hide still works: {r:?}");
    assert_eq!(t.gw.doc(&id).unwrap()["status"], 1);
}

#[tokio::test]
async fn a_book_deleted_on_the_tablet_is_shown_and_published_again_on_request() {
    let t = setup(&tree(), vec![dir("da", "a", false)]).await;
    pass(&t.st).await;
    let b = t.books().await.remove(0);
    let id = format!("{}#{}", t.uid(), b.book_id);
    let mut doc = t.gw.doc(&id).unwrap();
    doc["status"] = json!(2);
    t.gw.put_raw(&id, doc);
    libreboox::library::tablet_books::sync(&t.st).await.unwrap();
    let rows = libreboox::library::catalog::page(&t.st, "", 1, false).await.unwrap().0;
    assert_eq!(rows[0].state, "Deleted on the tablet");
    assert!(rows[0].tablet_deleted);
    // The mirror does not bring it back on its own.
    t.clear();
    pass(&t.st).await;
    assert!(t.puts().is_empty(), "{:?}", t.puts());
    // Publish again: a new id, the bytes moved along, the old id's objects gone.
    let again = libreboox::library::mirror::republish(&t.st, &b.book_id).await.unwrap().unwrap();
    assert_ne!(again.book_id, b.book_id);
    assert_eq!(again.state, "published");
    assert_eq!(t.gw.doc(&format!("{}#{}", t.uid(), again.book_id)).unwrap()["status"], 0);
    assert!(t.blobs(&b.book_id).await.is_empty());
    assert_eq!(t.blobs(&again.book_id).await.len(), 1);
    assert!(!libreboox::library::catalog::page(&t.st, "", 1, false).await.unwrap().0[0].tablet_deleted);
}

#[tokio::test]
async fn an_object_of_an_interrupted_add_is_swept_and_nothing_else() {
    let t = setup(&tree(), vec![dir("da", "a", false)]).await;
    pass(&t.st).await;
    let uid = t.uid();
    let orphan = libreboox::library::book::native_key(&uid, "deadbeef", "epub");
    let tablet = libreboox::library::book::native_key(&uid, "tabletbook", "epub");
    for key in [&orphan, &tablet] {
        let tmp = libreboox::boox::oss::tmp_path(&t.st);
        std::fs::write(&tmp, b"x").unwrap();
        libreboox::boox::oss::store_own_file(&t.st, key, &tmp, "application/epub+zip").await.unwrap();
    }
    t.st.store.add_pending_blob(&orphan, "deadbeef", 0).await.unwrap();
    libreboox::library::mirror::sweep_pending(&t.st).await;
    assert!(t.blobs("deadbeef").await.is_empty());
    assert_eq!(t.blobs("tabletbook").await.len(), 1, "a key libreboox did not note stays");
    assert_eq!(t.blobs(&t.books().await[0].book_id).await.len(), 1);
}

#[tokio::test]
async fn resume_after_record() {
    let t = setup(&tree(), vec![dir("da", "a", false)]).await;
    t.gw.set_fail(true);
    let r = pass(&t.st).await;
    assert_eq!(r.new_books, 1);
    assert!(r.errors > 0, "an unavailable Gateway is reported");
    let b = t.books().await.remove(0);
    assert_eq!(b.state, "stored");
    t.st.store.set_book_state(&b.book_id, "record", None, None).await.unwrap();
    t.gw.set_fail(false);
    t.clear();
    assert_eq!(pass(&t.st).await, PassReport::default());
    let (uid, id) = (t.uid(), b.book_id.clone());
    let (cid, _) = commit_doc(&uid, &id, 0);
    let (mid, _) = message_doc(&uid, &id, &json!(null), 0);
    assert_eq!(t.puts(), [format!("PUT /neocloud/{cid}"), format!("PUT /neocloud/{mid}")]);
    assert!(t.gw.doc(&format!("{uid}#{id}")).is_none());
    let b = t.books().await.remove(0);
    assert_eq!(b.state, "published");
    assert_eq!(t.doc(&cid)["createdAt"], b.published_at.unwrap());
}

#[tokio::test]
async fn foreign_doc_blocks() {
    let t = setup(&tree(), vec![dir("da", "a", false)]).await;
    t.gw.set_fail(true);
    pass(&t.st).await;
    t.gw.set_fail(false);
    let b = t.books().await.remove(0);
    let id = format!("{}#{}", t.uid(), b.book_id);
    t.st.gateway.put_doc(&id, &json!({"name": "theirs"})).await.unwrap();
    let before = t.gw.doc(&id).unwrap();
    t.clear();
    let r = pass(&t.st).await;
    assert_eq!(r.errors, 1);
    assert!(t.puts().is_empty());
    assert_eq!(t.gw.doc(&id).unwrap(), before);
    let b = t.books().await.remove(0);
    assert_eq!((b.state.as_str(), b.error.as_deref()), ("blocked", Some("identity_in_use")));
    // A blocked book is not tried again.
    t.clear();
    assert_eq!(pass(&t.st).await, PassReport::default());
    assert!(t.gw.calls().is_empty());
}

#[tokio::test]
async fn webdav_error_isolated() {
    let t = setup(&tree(), vec![dir("db", "b", false), dir("da", "a", false)]).await;
    t.dav.lock().unwrap().deny.push("b".into());
    let r = pass(&t.st).await;
    assert_eq!((r.new_books, r.errors), (1, 1));
    assert_eq!(t.books().await[0].path, "a/one.epub");
    let st = t.st.store.dir_statuses().await.unwrap();
    let get = |id: &str| st.iter().find(|s| s.dir_id == id).unwrap().clone();
    assert_eq!(get("da").error, None);
    assert_eq!(get("db").error.as_deref(), Some("The WebDAV server refused the user name or password."));
}

#[tokio::test]
async fn subfolders_off_and_on() {
    let ten = (1..=10).map(|i| format!("d{i}")).collect::<Vec<_>>().join("/");
    let (ten_file, eleven_file) = (format!("a/{ten}/ten.epub"), format!("a/{ten}/d11/eleven.epub"));
    let mut files: Vec<(&str, Vec<u8>)> = tree();
    files.push(("a/.hidden/x.epub", epub("hidden")));
    files.push(("a/.dot.epub", epub("dot")));
    files.push((ten_file.as_str(), epub("ten")));
    files.push((eleven_file.as_str(), epub("eleven")));
    let t = setup(&files, vec![dir("da", "a", false)]).await;
    pass(&t.st).await;
    let names = |b: Vec<BookRow>| b.into_iter().map(|b| b.name).collect::<Vec<_>>();
    assert_eq!(names(t.books().await), ["one.epub"]);

    t.st.settings.update(&t.st.store, |i| i.library.dirs[0].subfolders = true).await.unwrap();
    let r = pass(&t.st).await;
    assert_eq!((r.new_books, r.errors), (2, 0));
    let mut got = names(t.books().await);
    got.sort();
    assert_eq!(got, ["one.epub", "ten.epub", "two.epub"]);
    assert!(t.books().await.iter().all(|b| b.state == "published"));
    let gets = t.gets();
    assert!(!gets.iter().any(|g| g.contains("hidden") || g.contains("eleven") || g.contains(".dot")), "{gets:?}");
    let st = t.st.store.dir_statuses().await.unwrap();
    assert_eq!(st[0].error.as_deref(), Some("Stopped at 10 levels of subfolders."));
    assert!(libreboox::library::mirror::is_note(LIMIT_NOTE), "a note written before still reads as one");
}

#[tokio::test]
async fn overlapping_dirs_once() {
    let t = setup(&tree(), vec![dir("da", "a", true), dir("ds", "a/sub", false)]).await;
    let r = pass(&t.st).await;
    assert_eq!(r, PassReport { new_books: 2, skipped: 0, errors: 0 });
    let two: Vec<_> = t.books().await.into_iter().filter(|b| b.name == "two.epub").collect();
    assert_eq!(two.len(), 1);
    assert_eq!(t.gets().iter().filter(|g| *g == "a/sub/two.epub").count(), 1);
}

#[tokio::test]
async fn size_changed_during_download_retried() {
    let t = setup(&tree(), vec![dir("da", "a", false)]).await;
    let bytes = epub("one");
    t.set_file("a/one.epub", bytes.clone(), "e0", Some(bytes.len() as u64 + 5));
    let r = pass(&t.st).await;
    assert_eq!(r, PassReport { new_books: 0, skipped: 1, errors: 0 });
    assert!(t.books().await.is_empty());
    assert!(t.st.store.library_file("nc1", "a/one.epub").await.unwrap().is_none());
    assert_eq!(std::fs::read_dir(t._dir.path().join("data/blobs/tmp")).unwrap().count(), 0);
    // Listed and served alike again: the next pass takes it.
    t.set_file("a/one.epub", bytes, "e1", None);
    assert_eq!(pass(&t.st).await.new_books, 1);
}

#[tokio::test]
async fn too_large_and_invalid_are_noted() {
    let mut files = tree();
    files.push(("a/big.pdf", b"%PDF-1.7".to_vec()));
    files.push(("a/bad.epub", b"not a zip".to_vec()));
    let t = setup(&files, vec![dir("da", "a", false)]).await;
    t.set_file("a/big.pdf", b"%PDF-1.7".to_vec(), "eb", Some(libreboox::library::mirror::MAX_BOOK + 1));
    let r = pass(&t.st).await;
    assert_eq!(r, PassReport { new_books: 1, skipped: 2, errors: 0 });
    let note = async |p: &str| t.st.store.library_file("nc1", p).await.unwrap().unwrap().note;
    assert_eq!(note("a/big.pdf").await.as_deref(), Some("too_large"));
    assert_eq!(note("a/bad.epub").await.as_deref(), Some("invalid"));
    assert!(!t.gets().iter().any(|g| g == "a/big.pdf"));
}

#[tokio::test]
async fn check_now_and_running() {
    let t = setup(&tree(), vec![dir("da", "a", false)]).await;
    assert!(!t.st.library.running());
    let st = t.st.clone();
    let task = tokio::spawn(libreboox::library::run(st));
    let start = std::time::Instant::now();
    while t.books().await.first().is_none_or(|b| b.state != "published") {
        assert!(start.elapsed() < std::time::Duration::from_secs(5), "the first pass did not run");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    t.set_file("a/new.epub", epub("new"), "en", None);
    t.st.library.check_now();
    while t.books().await.len() < 2 {
        assert!(start.elapsed() < std::time::Duration::from_secs(5), "check now did not run a pass");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    task.abort();
}

#[tokio::test]
async fn removed_dir_stops_running_pass() {
    let files = vec![("a/1.epub", epub("1")), ("a/2.epub", epub("2")), ("a/3.epub", epub("3"))];
    let t = setup(&files, vec![dir("da", "a", false)]).await;
    let gate = t.gate(0);
    let st = t.st.clone();
    let running = tokio::spawn(async move { pass(&st).await });
    t.wait_gets(1).await;
    t.st.settings.update(&t.st.store, |i| i.library.dirs.clear()).await.unwrap();
    gate.add_permits(100);
    let r = running.await.unwrap();
    assert_eq!(t.gets(), ["a/1.epub"], "no further download for a removed folder");
    // The book already being downloaded is still stored and published.
    assert_eq!(r.new_books, 1);
    assert_eq!(t.books().await[0].state, "published");
}

#[tokio::test]
async fn subfolders_off_stops_running_pass_below() {
    let files = vec![("a/1.epub", epub("1")), ("a/sub/2.epub", epub("2")), ("a/z.epub", epub("z"))];
    let t = setup(&files, vec![dir("da", "a", true)]).await;
    let gate = t.gate(0);
    let st = t.st.clone();
    let running = tokio::spawn(async move { pass(&st).await });
    t.wait_gets(1).await;
    t.st.settings.update(&t.st.store, |i| i.library.dirs[0].subfolders = false).await.unwrap();
    gate.add_permits(100);
    let r = running.await.unwrap();
    assert_eq!(t.gets(), ["a/1.epub", "a/z.epub"], "files directly in the folder are still read");
    assert_eq!(r.new_books, 2);
}

#[tokio::test]
async fn new_book_published_before_next_download() {
    let files = vec![("a/1.epub", epub("1")), ("a/2.epub", epub("2"))];
    let t = setup(&files, vec![dir("da", "a", false)]).await;
    let gate = t.gate(1);
    let st = t.st.clone();
    let running = tokio::spawn(async move { pass(&st).await });
    t.wait_gets(2).await;
    // The second download is held: the first book is already in the library.
    assert_eq!(t.puts().len(), 3, "{:?}", t.gw.calls());
    gate.add_permits(100);
    assert_eq!(running.await.unwrap(), PassReport { new_books: 2, skipped: 0, errors: 0 });
    assert_eq!(t.puts().len(), 6);
}

#[tokio::test]
async fn unknown_listed_size_accepted() {
    let mut files = tree();
    files.push(("a/empty.epub", Vec::new()));
    let t = setup(&files, vec![dir("da", "a", false)]).await;
    let bytes = epub("one");
    // A listing without a length reads as 0: unknown.
    t.set_file("a/one.epub", bytes.clone(), "e0", Some(0));
    t.set_file("a/empty.epub", Vec::new(), "ee", Some(0));
    let r = pass(&t.st).await;
    assert_eq!(r, PassReport { new_books: 1, skipped: 1, errors: 0 });
    let b = t.books().await.remove(0);
    assert_eq!((b.name.as_str(), b.size, b.state.as_str()), ("one.epub", bytes.len() as i64, "published"));
    assert_eq!(b.fingerprint, fp(&bytes));
    let meta = t.doc(&format!("{}#{}", t.uid(), b.book_id));
    assert_eq!(meta["size"], json!(bytes.len()));
    let note = t.st.store.library_file("nc1", "a/empty.epub").await.unwrap().unwrap().note;
    assert_eq!(note.as_deref(), Some("invalid"));
    // Unchanged listing: nothing is read again.
    t.clear();
    assert_eq!(pass(&t.st).await, PassReport::default());
    assert!(t.gets().is_empty());
}

#[tokio::test]
async fn store_failure_is_an_error_not_a_note() {
    let t = setup(&tree(), vec![dir("da", "a", false)]).await;
    // The download directory cannot be written to.
    let tmp = t._dir.path().join("data/blobs/tmp");
    std::fs::remove_dir_all(&tmp).unwrap();
    std::fs::write(&tmp, b"").unwrap();
    let r = pass(&t.st).await;
    assert_eq!((r.new_books, r.errors), (0, 1));
    let st = t.st.store.dir_statuses().await.unwrap();
    let e = st[0].error.clone().unwrap();
    assert_eq!(e, "1 book(s) could not be stored.");
    assert!(!libreboox::library::mirror::is_note(&e));
}
