#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Removing a library folder together with its books: the tablet's Library records, the blobs and
//! the journal rows go; nothing is sent to WebDAV. Against a fake WebDAV server and the fake Sync
//! Gateway.

#[path = "../src/gateway/fake.rs"]
mod fake;

use std::collections::BTreeMap;
use std::io::Write;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use fake::FakeGateway;
use libreboox::app::AppState;
use libreboox::boox::oss;
use libreboox::library::book::{native_key, removal_commit_doc, removal_message_doc};
use libreboox::library::pass;
use libreboox::library::removal::run_removals;
use libreboox::settings::{LibraryDir, NextcloudAccount};
use libreboox::store::library::{BookRow, RemovalRow};
use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use serde_json::{Value, json};

const ROOT: &str = "/remote.php/dav/files/ann/";
const HOST: &str = "libreboox.test";
const NOW: i64 = 1_800_000_000;

// ---- A WebDAV server that logs every request ----

#[derive(Default)]
struct Dav {
    files: BTreeMap<String, (Vec<u8>, String)>,
    /// "METHOD path" of every request.
    log: Vec<String>,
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
    for (k, (bytes, etag)) in files {
        body.push_str(&resp(
            format!("{ROOT}{}", enc(k)),
            format!(
                "<d:resourcetype/><d:getcontentlength>{}</d:getcontentlength><d:getetag>&quot;{etag}&quot;</d:getetag>",
                bytes.len()
            ),
        ));
    }
    let xml = format!(r#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:">{body}</d:multistatus>"#);
    (StatusCode::MULTI_STATUS, xml).into_response()
}

async fn dav_handler(dav: Shared, req: Request) -> Response {
    let path = percent_decode_str(req.uri().path()).decode_utf8().unwrap().into_owned();
    let Some(rel) = path.strip_prefix(ROOT) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mut d = dav.lock().unwrap();
    d.log.push(format!("{} {rel}", req.method()));
    match req.method().as_str() {
        "PROPFIND" => propfind(&d, rel),
        "GET" => match d.files.get(rel) {
            Some((b, _)) => (StatusCode::OK, b.clone()).into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        },
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

async fn dav_server(files: &[(&str, Vec<u8>)]) -> (Shared, String) {
    let mut d = Dav::default();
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
    clock: Arc<AtomicI64>,
    dir: tempfile::TempDir,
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
    st.store = st.store.clone().with_clock({
        let clock = clock.clone();
        Arc::new(move || clock.load(Ordering::SeqCst))
    });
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
    T { st, gw, dav, clock, dir: d }
}

impl T {
    fn uid(&self) -> String {
        self.st.store.uid().to_owned()
    }

    async fn book(&self, name: &str) -> Option<BookRow> {
        self.st.store.recent_books(100).await.unwrap().into_iter().find(|b| b.name == name)
    }

    fn puts(&self) -> Vec<String> {
        self.gw.calls().into_iter().filter(|c| c.starts_with("PUT ")).collect()
    }

    fn clear(&self) {
        self.dav.lock().unwrap().log.clear();
        self.gw.state.lock().unwrap().calls.clear();
    }

    fn dav_log(&self) -> Vec<String> {
        self.dav.lock().unwrap().log.clone()
    }

    fn doc(&self, id: &str) -> Value {
        let mut d = self.gw.doc(id).unwrap_or_else(|| panic!("no document {id}"));
        d.as_object_mut().unwrap().remove("_rev");
        d
    }

    /// What the remove route does with `books=remove`: the folder leaves the settings, and one
    /// removal is queued.
    async fn remove_with_books(&self, id: &str) {
        let d = self.st.settings.current().library.dirs.iter().find(|d| d.id == id).cloned().unwrap();
        self.st.settings.update(&self.st.store, |i| i.library.dirs.retain(|x| x.id != id)).await.unwrap();
        let row = RemovalRow {
            id: d.id,
            account: d.account,
            path: d.path,
            subfolders: d.subfolders,
            requested_at: self.st.store.now() * 1000,
        };
        self.st.store.insert_removal(&row).await.unwrap();
    }

    async fn store_blob(&self, key: &str, bytes: &[u8]) {
        let tmp = oss::tmp_path(&self.st);
        std::fs::write(&tmp, bytes).unwrap();
        oss::store_own_file(&self.st, key, &tmp, "application/octet-stream").await.unwrap();
    }

    async fn blobs(&self, book: &str) -> Vec<String> {
        let prefix = format!("{}/reader/{book}/", self.uid());
        oss::list_prefix(&self.st, &prefix, 1000).await.unwrap().into_iter().map(|o| o.key).collect()
    }

    fn lang(&self) -> Value {
        libreboox::boox::cluster::cluster(&self.st.cfg, &self.uid(), &self.st.store.bucket())["lang"].clone()
    }
}

// ---- Tests ----

#[tokio::test]
async fn remove_books_unpublishes_and_deletes() {
    let files = [("a/one.epub", epub("one")), ("a/sub/deep.epub", epub("deep")), ("b/two.epub", epub("two"))];
    let t = setup(&files, vec![dir("da", "a", true), dir("db", "b", false)]).await;
    pass(&t.st).await;
    let (uid, one, deep, two) = (
        t.uid(),
        t.book("one.epub").await.unwrap(),
        t.book("deep.epub").await.unwrap(),
        t.book("two.epub").await.unwrap(),
    );
    // Handwriting and a thumbnail of the book.
    let id = one.book_id.clone();
    t.store_blob(&format!("{uid}/reader/{id}/shape/s1.zip"), b"shape").await;
    t.store_blob(&format!("{uid}/reader/{id}/thumbnail/t.png"), b"thumb").await;
    assert_eq!(t.blobs(&id).await.len(), 3);

    t.remove_with_books("da").await;
    let requested = NOW * 1000;
    t.clock.fetch_add(100, Ordering::SeqCst);
    let at = (NOW + 100) * 1000;
    t.clear();
    let r = run_removals(&t.st).await.unwrap();
    assert_eq!(r.errors, 0, "{r:?}");
    assert_eq!(r.books_removed, 2, "{r:?}");

    for b in [&one, &deep] {
        let meta = t.doc(&format!("{uid}#{}", b.book_id));
        assert_eq!(meta["status"], 1);
        assert_eq!(meta["updatedAt"], at);
        assert_eq!(meta["librebooxBook"], b.book_id.as_str());
        // The commit and MESSAGE come from the request's time: a retry writes the same ones.
        let (cid, commit) = removal_commit_doc(&uid, &b.book_id, requested);
        assert_eq!(t.doc(&cid), commit);
        let (mid, msg) = removal_message_doc(&uid, &b.book_id, &t.lang(), requested);
        assert_eq!(t.doc(&mid), msg);
        assert!(t.blobs(&b.book_id).await.is_empty(), "no blob under reader/<book>/ remains");
        assert!(t.st.store.book_by_sha(&b.sha256).await.unwrap().is_none());
    }
    assert_eq!(t.puts().len(), 6, "{:?}", t.puts());
    for p in ["a/one.epub", "a/sub/deep.epub"] {
        assert!(t.st.store.library_file("nc1", p).await.unwrap().is_none(), "{p}");
    }
    assert!(t.st.store.removals().await.unwrap().is_empty());
    assert!(t.dav_log().is_empty(), "nothing goes to WebDAV: {:?}", t.dav_log());

    // The other folder's book is untouched.
    assert_eq!(t.doc(&format!("{uid}#{}", two.book_id))["status"], 0);
    assert_eq!(t.blobs(&two.book_id).await, [native_key(&uid, &two.book_id, "epub")]);
    assert!(t.st.store.library_file("nc1", "b/two.epub").await.unwrap().is_some());

    // Nothing is left to do.
    t.clear();
    assert_eq!(run_removals(&t.st).await.unwrap(), Default::default());
    assert!(t.gw.calls().is_empty());
}

#[tokio::test]
async fn shared_book_kept() {
    let files = [("a/one.epub", epub("one")), ("b/copy.epub", epub("one"))];
    let t = setup(&files, vec![dir("da", "a", false), dir("db", "b", false)]).await;
    pass(&t.st).await;
    let (uid, one) = (t.uid(), t.book("one.epub").await.unwrap());
    t.remove_with_books("da").await;
    t.clear();
    let r = run_removals(&t.st).await.unwrap();
    assert_eq!((r.books_removed, r.books_kept, r.errors), (0, 1, 0), "{r:?}");
    assert!(t.puts().is_empty());
    assert_eq!(t.doc(&format!("{uid}#{}", one.book_id))["status"], 0);
    assert_eq!(t.blobs(&one.book_id).await, [native_key(&uid, &one.book_id, "epub")]);
    assert!(t.st.store.book_by_sha(&one.sha256).await.unwrap().is_some());
    assert!(t.st.store.library_file("nc1", "a/one.epub").await.unwrap().is_none(), "the folder's row goes");
    assert!(t.st.store.library_file("nc1", "b/copy.epub").await.unwrap().is_some());
    assert!(t.st.store.removals().await.unwrap().is_empty());
    assert!(t.dav_log().is_empty());
}

#[tokio::test]
async fn foreign_metadata_untouched() {
    let t = setup(&[("a/one.epub", epub("one"))], vec![dir("da", "a", false)]).await;
    t.gw.set_fail(true);
    pass(&t.st).await;
    t.gw.set_fail(false);
    let (uid, one) = (t.uid(), t.book("one.epub").await.unwrap());
    let id = format!("{uid}#{}", one.book_id);
    t.st.gateway.put_doc(&id, &json!({"name": "theirs", "status": 0})).await.unwrap();
    let before = t.gw.doc(&id).unwrap();
    t.remove_with_books("da").await;
    t.clear();
    let r = run_removals(&t.st).await.unwrap();
    assert_eq!(r.errors, 0, "{r:?}");
    assert!(t.puts().is_empty(), "{:?}", t.puts());
    assert_eq!(t.gw.doc(&id).unwrap(), before);
    // Removed here only: the record stays as it is, libreboox's copy and journal go.
    assert_eq!((r.books_removed, r.books_kept, r.books_foreign), (1, 0, 1), "{r:?}");
    assert!(t.blobs(&one.book_id).await.is_empty());
    assert!(t.st.store.book_by_sha(&one.sha256).await.unwrap().is_none());
    assert!(t.st.store.library_file("nc1", "a/one.epub").await.unwrap().is_none());
    assert!(t.st.store.removals().await.unwrap().is_empty());
}

#[tokio::test]
async fn gateway_down_retried() {
    let t = setup(&[("a/one.epub", epub("one"))], vec![dir("da", "a", false)]).await;
    pass(&t.st).await;
    let (uid, one) = (t.uid(), t.book("one.epub").await.unwrap());
    t.remove_with_books("da").await;
    t.gw.set_fail(true);
    let r = run_removals(&t.st).await.unwrap();
    assert!(r.errors > 0, "{r:?}");
    assert_eq!(r.waiting, Some(libreboox::library::removal::WAIT_GATEWAY));
    assert_eq!(t.st.store.removals().await.unwrap().len(), 1, "the removal stays");
    assert!(t.st.store.book_by_sha(&one.sha256).await.unwrap().is_some());
    assert_eq!(t.blobs(&one.book_id).await.len(), 1);
    t.gw.set_fail(false);
    let r = run_removals(&t.st).await.unwrap();
    assert_eq!((r.books_removed, r.errors, r.waiting), (1, 0, None), "{r:?}");
    assert_eq!(t.doc(&format!("{uid}#{}", one.book_id))["status"], 1);
    assert!(t.blobs(&one.book_id).await.is_empty());
    assert!(t.st.store.book_by_sha(&one.sha256).await.unwrap().is_none());
    assert!(t.st.store.removals().await.unwrap().is_empty());
}

#[tokio::test]
async fn readd_gives_new_book() {
    let t = setup(&[("a/one.epub", epub("one"))], vec![dir("da", "a", false)]).await;
    pass(&t.st).await;
    let old = t.book("one.epub").await.unwrap();
    t.remove_with_books("da").await;
    run_removals(&t.st).await.unwrap();
    t.st.settings.update(&t.st.store, |i| i.library.dirs.push(dir("da2", "a", false))).await.unwrap();
    let r = pass(&t.st).await;
    assert_eq!(r.new_books, 1, "{r:?}");
    let new = t.book("one.epub").await.unwrap();
    assert_ne!(new.book_id, old.book_id);
    assert_eq!(new.sha256, old.sha256);
    assert_eq!(new.state, "published");
    assert_eq!(t.doc(&format!("{}#{}", t.uid(), new.book_id))["status"], 0);
    assert_eq!(t.doc(&format!("{}#{}", t.uid(), old.book_id))["status"], 1);
}

/// Task 6's migration (…05) ran on existing installations before this one (…04) existed: the
/// earlier version is still applied when the store opens.
#[tokio::test]
async fn removal_migration_applies_after_later_one() {
    let t = setup(&[], vec![]).await;
    let db = t.dir.path().join("data/libreboox.sqlite");
    drop(t.st);
    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", db.display())).await.unwrap();
    sqlx::query("DROP TABLE library_removal").execute(&pool).await.unwrap();
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version = 20261213000004").execute(&pool).await.unwrap();
    pool.close().await;
    let store = libreboox::store::Store::open(&t.dir.path().join("data")).await.unwrap();
    assert!(store.removals().await.unwrap().is_empty());
}

/// A deeper folder listed on its own inside the removed one keeps its books (and their rows).
#[tokio::test]
async fn listed_subfolder_of_removed_parent_kept() {
    let files = [("a/one.epub", epub("one")), ("a/sub/deep.epub", epub("deep"))];
    let t = setup(&files, vec![dir("da", "a", true), dir("ds", "a/sub", false)]).await;
    pass(&t.st).await;
    let (one, deep) = (t.book("one.epub").await.unwrap(), t.book("deep.epub").await.unwrap());
    t.remove_with_books("da").await;
    let r = run_removals(&t.st).await.unwrap();
    assert_eq!((r.books_removed, r.books_kept, r.errors), (1, 1, 0), "{r:?}");
    assert!(t.st.store.book_by_sha(&one.sha256).await.unwrap().is_none());
    assert!(t.st.store.book_by_sha(&deep.sha256).await.unwrap().is_some());
    assert!(t.st.store.library_file("nc1", "a/sub/deep.epub").await.unwrap().is_some());
    assert_eq!(t.doc(&format!("{}#{}", t.uid(), deep.book_id))["status"], 0);
}

/// Removing a child folder while its parent (with subfolders) stays listed keeps the books.
#[tokio::test]
async fn removed_child_of_listed_parent_kept() {
    let files = [("a/one.epub", epub("one")), ("a/sub/deep.epub", epub("deep"))];
    let t = setup(&files, vec![dir("da", "a", true), dir("ds", "a/sub", false)]).await;
    pass(&t.st).await;
    let deep = t.book("deep.epub").await.unwrap();
    t.remove_with_books("ds").await;
    t.clear();
    let r = run_removals(&t.st).await.unwrap();
    assert_eq!((r.books_removed, r.books_kept, r.errors), (0, 1, 0), "{r:?}");
    assert!(t.puts().is_empty());
    assert!(t.st.store.book_by_sha(&deep.sha256).await.unwrap().is_some());
    assert!(t.st.store.library_file("nc1", "a/sub/deep.epub").await.unwrap().is_some());
}

/// The folder added again before the removal ran: everything stays.
#[tokio::test]
async fn readded_before_removal_keeps_all() {
    let files = [("a/one.epub", epub("one")), ("a/two.epub", epub("two"))];
    let t = setup(&files, vec![dir("da", "a", false)]).await;
    pass(&t.st).await;
    let one = t.book("one.epub").await.unwrap();
    t.remove_with_books("da").await;
    t.st.settings.update(&t.st.store, |i| i.library.dirs.push(dir("da2", "a", false))).await.unwrap();
    t.clear();
    let r = run_removals(&t.st).await.unwrap();
    assert_eq!((r.books_removed, r.books_kept, r.errors), (0, 2, 0), "{r:?}");
    assert!(t.puts().is_empty());
    assert!(t.st.store.book_by_sha(&one.sha256).await.unwrap().is_some());
    for p in ["a/one.epub", "a/two.epub"] {
        assert!(t.st.store.library_file("nc1", p).await.unwrap().is_some(), "{p}");
    }
    assert!(t.st.store.removals().await.unwrap().is_empty());
}

/// `delete_own_prefix` deletes only below its own uid, and a folder prefix never matches a
/// longer name.
#[tokio::test]
async fn delete_own_prefix_bounds() {
    let t = setup(&[], vec![]).await;
    let uid = t.uid();
    t.store_blob(&format!("{uid}/reader/abc/x"), b"1").await;
    t.store_blob(&format!("{uid}/reader/abcd/y"), b"2").await;
    assert!(oss::delete_own_prefix(&t.st, "someone-else/reader/abc/").await.is_err());
    assert!(oss::delete_own_prefix(&t.st, &format!("{uid}/reader/abc")).await.is_err(), "not a folder");
    assert_eq!(oss::delete_own_prefix(&t.st, &format!("{uid}/reader/abc/")).await.unwrap(), 1);
    assert!(t.blobs("abc").await.is_empty());
    assert_eq!(t.blobs("abcd").await, [format!("{uid}/reader/abcd/y")]);
}

#[tokio::test]
async fn a_folder_removed_with_its_books_takes_an_uploaded_book_too() {
    let bytes = epub("both");
    let t = setup(&[("a/both.epub", bytes.clone())], vec![dir("da", "a", false)]).await;
    let up = libreboox::library::upload::upload(
        &t.st,
        "Both.epub",
        futures_util::stream::iter([Ok::<_, std::io::Error>(axum::body::Bytes::from(bytes))]),
    )
    .await
    .unwrap();
    assert!(matches!(up, libreboox::library::mirror::NewBook::Added(_)));
    pass(&t.st).await;
    t.remove_with_books("da").await;
    let r = run_removals(&t.st).await.unwrap();
    assert_eq!(r.books_removed, 1, "folder wins: {r:?}");
    assert!(t.book("Both.epub").await.is_none());
}

#[tokio::test]
async fn books_of_a_folder_removed_with_its_books_kept_survive_a_later_parent_removal() {
    let files = [("a/sub/kept.epub", epub("kept")), ("a/other.epub", epub("other"))];
    let t = setup(&files, vec![dir("da", "a", false), dir("ds", "a/sub", false)]).await;
    pass(&t.st).await;
    // "Remove folder, keep books" on a/sub.
    let sub = t.st.settings.current().library.dirs.iter().find(|d| d.id == "ds").cloned().unwrap();
    t.st.settings.update(&t.st.store, |i| i.library.dirs.retain(|d| d.id != "ds")).await.unwrap();
    assert_eq!(libreboox::library::removal::keep_folder(&t.st, &sub).await.unwrap().kept(), 1);
    assert!(t.st.store.library_file("nc1", "a/sub/kept.epub").await.unwrap().is_none(), "its rows go");
    let kept = t.book("kept.epub").await.unwrap();
    assert!(t.st.store.book_flags(&kept.book_id).await.unwrap().unwrap().uploaded, "kept as if uploaded");
    // Now the parent goes with its books, with Include subfolders on.
    t.st.settings.update(&t.st.store, |i| i.library.dirs[0].subfolders = true).await.unwrap();
    t.remove_with_books("da").await;
    let r = run_removals(&t.st).await.unwrap();
    assert_eq!(r.books_removed, 1, "{r:?}");
    assert!(t.book("kept.epub").await.is_some(), "the kept book stays");
    assert!(t.book("other.epub").await.is_none());
}

#[tokio::test]
async fn undo_of_remove_folder_keep_books_puts_the_folder_its_rows_and_sources_back() {
    let files = [("a/kept.epub", epub("kept")), ("b/other.epub", epub("other"))];
    let t = setup(&files, vec![dir("da", "a", false), dir("db", "b", false)]).await;
    pass(&t.st).await;
    let a = t.st.settings.current().library.dirs[0].clone();
    let before = t.st.store.library_file("nc1", "a/kept.epub").await.unwrap().unwrap();
    t.st.settings.update(&t.st.store, |i| i.library.dirs.retain(|d| d.id != "da")).await.unwrap();
    let kept = libreboox::library::removal::keep_folder(&t.st, &a).await.unwrap();
    assert_eq!(kept.kept(), 1);
    libreboox::library::removal::undo_keep_folder(&t.st, &kept, 0).await.unwrap();
    let ids: Vec<String> = t.st.settings.current().library.dirs.iter().map(|d| d.id.clone()).collect();
    assert_eq!(ids, ["da", "db"], "back in its place");
    assert_eq!(t.st.store.library_file("nc1", "a/kept.epub").await.unwrap(), Some(before));
    let book = t.book("kept.epub").await.unwrap();
    assert!(!t.st.store.book_flags(&book.book_id).await.unwrap().unwrap().uploaded, "a folder's book again");
    // Removed with its books now, it goes like any folder's book.
    t.remove_with_books("da").await;
    assert_eq!(run_removals(&t.st).await.unwrap().books_removed, 1);
    assert!(t.book("kept.epub").await.is_none());
}

// ---- One Delete (owner, 2026-12-14) ----

impl T {
    /// The owner's Delete of `book`, run once its Undo window is over.
    async fn delete(&self, book: &str) -> libreboox::library::removal::RemovalReport {
        self.st.store.request_book_removal(book, self.st.store.now() * 1000).await.unwrap();
        self.clock.fetch_add(60, Ordering::SeqCst);
        run_removals(&self.st).await.unwrap()
    }
}

#[tokio::test]
async fn delete_of_a_webdav_book_lists_it_under_deleted() {
    let t = setup(&[("a/one.epub", epub("one"))], vec![dir("da", "a", false)]).await;
    pass(&t.st).await;
    let (uid, one) = (t.uid(), t.book("one.epub").await.unwrap());
    let r = t.delete(&one.book_id).await;
    assert_eq!((r.books_removed, r.errors), (1, 0), "{r:?}");
    assert_eq!(t.doc(&format!("{uid}#{}", one.book_id))["status"], 1);
    assert!(t.blobs(&one.book_id).await.is_empty());
    assert!(t.st.store.book_by_id(&one.book_id).await.unwrap().is_none());
    assert!(t.st.store.is_hidden(&one.sha256).await.unwrap(), "listed under Deleted");
    // The next check does not bring it back (it reads the file once to learn its hash); the check
    // after that does not even download it.
    pass(&t.st).await;
    assert!(t.book("one.epub").await.is_none());
    t.clear();
    pass(&t.st).await;
    assert!(t.book("one.epub").await.is_none());
    assert!(t.dav_log().iter().all(|l| !l.starts_with("GET")), "{:?}", t.dav_log());
}

#[tokio::test]
async fn delete_of_a_book_no_folder_holds_leaves_nothing() {
    let t = setup(&[("a/one.epub", epub("one"))], vec![dir("da", "a", false)]).await;
    pass(&t.st).await;
    let one = t.book("one.epub").await.unwrap();
    // The folder is no longer listed and the book was kept (as an upload would be).
    t.st.settings.update(&t.st.store, |i| i.library.dirs.clear()).await.unwrap();
    t.st.store.set_uploaded(&one.book_id, true).await.unwrap();
    let r = t.delete(&one.book_id).await;
    assert_eq!((r.books_removed, r.errors), (1, 0), "{r:?}");
    assert!(t.blobs(&one.book_id).await.is_empty());
    assert!(t.st.store.book_by_id(&one.book_id).await.unwrap().is_none());
    assert!(!t.st.store.is_hidden(&one.sha256).await.unwrap(), "nothing to remember");
}

#[tokio::test]
async fn deleted_bytes_in_two_folders_stay_deleted() {
    let files = [("a/one.epub", epub("one")), ("b/copy.epub", epub("one"))];
    let t = setup(&files, vec![dir("da", "a", false), dir("db", "b", false)]).await;
    pass(&t.st).await;
    let one = t.st.store.recent_books(10).await.unwrap().remove(0);
    let r = t.delete(&one.book_id).await;
    assert_eq!((r.books_removed, r.books_kept, r.errors), (1, 0, 0), "{r:?}");
    pass(&t.st).await;
    assert!(t.st.store.recent_books(10).await.unwrap().is_empty(), "neither copy comes back");
}

#[tokio::test]
async fn publish_again_downloads_from_webdav() {
    let t = setup(&[("a/one.epub", epub("one"))], vec![dir("da", "a", false)]).await;
    pass(&t.st).await;
    let one = t.book("one.epub").await.unwrap();
    t.delete(&one.book_id).await;
    assert!(t.st.store.unhide(&one.sha256).await.unwrap());
    t.clear();
    pass(&t.st).await;
    let again = t.book("one.epub").await.expect("published again");
    assert_ne!(again.book_id, one.book_id, "a new book");
    assert!(t.dav_log().contains(&"GET a/one.epub".to_owned()), "{:?}", t.dav_log());
}

#[tokio::test]
async fn publish_again_when_the_file_is_gone_publishes_nothing() {
    let t = setup(&[("a/one.epub", epub("one")), ("a/two.epub", epub("two"))], vec![dir("da", "a", false)]).await;
    pass(&t.st).await;
    let one = t.book("one.epub").await.unwrap();
    t.delete(&one.book_id).await;
    t.dav.lock().unwrap().files.remove("a/one.epub");
    assert!(t.st.store.unhide(&one.sha256).await.unwrap());
    pass(&t.st).await;
    assert!(t.book("one.epub").await.is_none());
    assert!(!t.st.store.is_hidden(&one.sha256).await.unwrap());
}

#[tokio::test]
async fn remove_book_skips_a_record_already_deleted() {
    let t = setup(&[("a/one.epub", epub("one"))], vec![dir("da", "a", false)]).await;
    pass(&t.st).await;
    let (uid, one) = (t.uid(), t.book("one.epub").await.unwrap());
    let id = format!("{uid}#{}", one.book_id);
    let mut doc = t.gw.doc(&id).unwrap();
    doc["status"] = json!(1);
    t.st.gateway.put_doc(&id, &doc).await.unwrap();
    t.clear();
    let r = t.delete(&one.book_id).await;
    assert_eq!((r.books_removed, r.errors), (1, 0), "{r:?}");
    assert!(t.puts().is_empty(), "no record, commit or MESSAGE written: {:?}", t.puts());
    assert!(t.blobs(&one.book_id).await.is_empty());
    assert!(t.st.store.book_by_id(&one.book_id).await.unwrap().is_none());
}

// ---- The tablet's trash (owner, 2026-12-15) ----
// Löschen on the tablet moves a book to the Library's trash (`status` 1): libreboox keeps it, so a
// restore there works. Delete permanently there deletes the record: then libreboox deletes it too.

impl T {
    /// The tablet moves `book` to its trash (`status` 1, marker kept), or with `gone` deletes the
    /// record for good; then libreboox reads the feed.
    async fn tablet_deletes(&self, book: &str, gone: bool) {
        let id = format!("{}#{book}", self.uid());
        let doc = if gone {
            json!({"_deleted": true, "dbId": format!("{}-READER_LIBRARY", self.uid())})
        } else {
            let mut d = self.gw.doc(&id).unwrap();
            d.as_object_mut().unwrap().remove("_rev");
            d["status"] = json!(1);
            d
        };
        self.gw.put_raw(&id, doc);
        libreboox::library::tablet_books::sync(&self.st).await.unwrap();
    }

    /// The tablet restores `book` from its trash (`status` 0 again).
    async fn tablet_restores(&self, book: &str) {
        let id = format!("{}#{book}", self.uid());
        let mut d = self.gw.doc(&id).unwrap();
        d.as_object_mut().unwrap().remove("_rev");
        d["status"] = json!(0);
        self.gw.put_raw(&id, d);
        libreboox::library::tablet_books::sync(&self.st).await.unwrap();
    }

    /// The state the books list shows for `name`.
    async fn listed_state(&self, name: &str) -> Option<String> {
        let (rows, _) = libreboox::library::catalog::page(&self.st, "", 1, false).await.unwrap();
        rows.into_iter().find(|r| r.name == name).map(|r| r.state)
    }
}

#[tokio::test]
async fn a_book_in_the_tablets_trash_is_kept() {
    let t = setup(&[("a/one.epub", epub("one"))], vec![dir("da", "a", false)]).await;
    pass(&t.st).await;
    let one = t.book("one.epub").await.unwrap();
    let blobs = t.blobs(&one.book_id).await;
    t.tablet_deletes(&one.book_id, false).await;
    t.clear();
    assert_eq!(run_removals(&t.st).await.unwrap(), Default::default());
    assert!(t.puts().is_empty(), "{:?}", t.puts());
    assert_eq!(t.blobs(&one.book_id).await, blobs, "its file and handwriting stay");
    assert!(t.st.store.book_by_id(&one.book_id).await.unwrap().is_some());
    assert_eq!(t.listed_state("one.epub").await.as_deref(), Some("In the tablet's trash"));
    assert_eq!(libreboox::library::catalog::summary(&t.st).await.unwrap().in_tablet_trash, 1);
    // A check does not publish it again or forget the mark.
    pass(&t.st).await;
    assert_eq!(t.book("one.epub").await.unwrap().book_id, one.book_id);
    assert_eq!(t.listed_state("one.epub").await.as_deref(), Some("In the tablet's trash"));

    t.tablet_restores(&one.book_id).await;
    assert_eq!(t.listed_state("one.epub").await.as_deref(), Some("In library"));
    assert_eq!(libreboox::library::catalog::summary(&t.st).await.unwrap().in_tablet_trash, 0);
    assert_eq!(run_removals(&t.st).await.unwrap(), Default::default());
    assert_eq!(t.blobs(&one.book_id).await, blobs);
}

#[tokio::test]
async fn a_book_deleted_for_good_on_the_tablet_is_deleted_here() {
    let t = setup(&[("a/one.epub", epub("one"))], vec![dir("da", "a", false)]).await;
    pass(&t.st).await;
    let one = t.book("one.epub").await.unwrap();
    t.tablet_deletes(&one.book_id, false).await;
    t.tablet_deletes(&one.book_id, true).await;
    t.clear();
    let r = run_removals(&t.st).await.unwrap();
    assert_eq!((r.books_removed, r.errors), (1, 0), "{r:?}");
    assert!(t.puts().is_empty(), "the record is already deleted: {:?}", t.puts());
    assert!(t.blobs(&one.book_id).await.is_empty());
    assert!(t.st.store.book_by_id(&one.book_id).await.unwrap().is_none());
    assert!(t.st.store.is_hidden(&one.sha256).await.unwrap(), "a folder holds it: listed under Deleted");
    pass(&t.st).await;
    assert!(t.book("one.epub").await.is_none());
}

#[tokio::test]
async fn a_record_deleted_on_the_tablet_is_deleted_here() {
    let t = setup(&[("a/one.epub", epub("one"))], vec![dir("da", "a", false)]).await;
    pass(&t.st).await;
    let one = t.book("one.epub").await.unwrap();
    // No folder holds it any more: it goes for good.
    t.st.settings.update(&t.st.store, |i| i.library.dirs.clear()).await.unwrap();
    t.tablet_deletes(&one.book_id, true).await;
    let r = run_removals(&t.st).await.unwrap();
    assert_eq!((r.books_removed, r.errors), (1, 0), "{r:?}");
    assert!(t.blobs(&one.book_id).await.is_empty());
    assert!(t.st.store.book_by_id(&one.book_id).await.unwrap().is_none());
    assert!(!t.st.store.is_hidden(&one.sha256).await.unwrap());
}

#[tokio::test]
async fn our_own_removal_write_queues_nothing() {
    let t = setup(&[("a/one.epub", epub("one"))], vec![dir("da", "a", false)]).await;
    pass(&t.st).await;
    let one = t.book("one.epub").await.unwrap();
    t.delete(&one.book_id).await;
    // The feed now carries libreboox's own status 1.
    libreboox::library::tablet_books::sync(&t.st).await.unwrap();
    assert_eq!(t.st.store.book_removal_count().await.unwrap(), 0);
    assert_eq!(run_removals(&t.st).await.unwrap(), Default::default());
}

#[tokio::test]
async fn tablet_delete_during_an_owner_undo_window() {
    let t = setup(&[("a/one.epub", epub("one"))], vec![dir("da", "a", false)]).await;
    pass(&t.st).await;
    let one = t.book("one.epub").await.unwrap();
    // The owner deletes; within the Undo window the tablet deletes it for good.
    t.st.store.request_book_removal(&one.book_id, t.st.store.now() * 1000).await.unwrap();
    t.tablet_deletes(&one.book_id, false).await;
    t.tablet_deletes(&one.book_id, true).await;
    assert_eq!(t.st.store.book_removal_count().await.unwrap(), 1);
    // The owner's Undo cannot bring back what the tablet deleted.
    assert!(!t.st.store.cancel_book_removal(&one.book_id).await.unwrap());
    let r = run_removals(&t.st).await.unwrap();
    assert_eq!((r.books_removed, r.errors), (1, 0), "{r:?}");
    assert!(t.blobs(&one.book_id).await.is_empty());
}

#[tokio::test]
async fn the_tablets_trash_leaves_an_owner_undo_alone() {
    let t = setup(&[("a/one.epub", epub("one"))], vec![dir("da", "a", false)]).await;
    pass(&t.st).await;
    let one = t.book("one.epub").await.unwrap();
    t.st.store.request_book_removal(&one.book_id, t.st.store.now() * 1000).await.unwrap();
    t.tablet_deletes(&one.book_id, false).await;
    assert!(t.st.store.cancel_book_removal(&one.book_id).await.unwrap(), "Undo still works");
    assert_eq!(run_removals(&t.st).await.unwrap(), Default::default());
    assert!(t.st.store.book_by_id(&one.book_id).await.unwrap().is_some());
}

#[tokio::test]
async fn the_owners_delete_of_a_book_in_the_tablets_trash() {
    let t = setup(&[("a/one.epub", epub("one"))], vec![dir("da", "a", false)]).await;
    pass(&t.st).await;
    let one = t.book("one.epub").await.unwrap();
    t.tablet_deletes(&one.book_id, false).await;
    t.clear();
    let r = t.delete(&one.book_id).await;
    assert_eq!((r.books_removed, r.errors), (1, 0), "{r:?}");
    assert!(t.puts().is_empty(), "the tablet set status 1 already: {:?}", t.puts());
    assert!(t.blobs(&one.book_id).await.is_empty());
    assert!(t.st.store.book_by_id(&one.book_id).await.unwrap().is_none());
}

#[tokio::test]
async fn a_tablet_upload_in_the_tablets_trash_is_kept_until_deleted_for_good() {
    let t = setup(&[], vec![]).await;
    let uid = t.uid();
    let book = "0123456789abcdef0123456789abcdef";
    t.store_blob(&native_key(&uid, book, "epub"), &epub("tab")).await;
    t.store_blob(&format!("{uid}/reader/{book}/shape/s1.zip"), b"shape").await;
    let mut rec = libreboox::library::book::metadata_doc(&uid, book, "Tablet.epub", "epub", 5, "fp", 1);
    rec.as_object_mut().unwrap().remove(libreboox::library::book::MARKER);
    t.gw.put_raw(&format!("{uid}#{book}"), rec);
    libreboox::library::tablet_books::sync(&t.st).await.unwrap();
    assert!(t.st.store.tablet_book(book).await.unwrap().is_some());
    let blobs = t.blobs(book).await;

    t.tablet_deletes(book, false).await;
    assert!(t.st.store.tablet_book(book).await.unwrap().is_some());
    assert_eq!(t.blobs(book).await, blobs, "kept while in the tablet's trash");
    assert_eq!(t.listed_state("Tablet.epub").await.as_deref(), Some("In the tablet's trash"));
    t.tablet_restores(book).await;
    assert_eq!(t.listed_state("Tablet.epub").await.as_deref(), Some("In library"));

    t.tablet_deletes(book, false).await;
    t.tablet_deletes(book, true).await;
    assert!(t.st.store.tablet_book(book).await.unwrap().is_none());
    assert!(t.blobs(book).await.is_empty(), "its objects are deleted too");
}

#[tokio::test]
async fn the_tablets_trash_changes_the_books_signature() {
    let t = setup(&[("a/one.epub", epub("one"))], vec![dir("da", "a", false)]).await;
    pass(&t.st).await;
    let one = t.book("one.epub").await.unwrap();
    let before = t.st.store.books_signature().await.unwrap();
    t.tablet_deletes(&one.book_id, false).await;
    let trashed = t.st.store.books_signature().await.unwrap();
    assert_ne!(trashed, before);
    t.tablet_restores(&one.book_id).await;
    assert_ne!(t.st.store.books_signature().await.unwrap(), trashed);
}

#[tokio::test]
async fn books_deleted_on_the_tablet_before_the_update_are_deleted() {
    let mut t = setup(&[("a/one.epub", epub("one"))], vec![dir("da", "a", false)]).await;
    pass(&t.st).await;
    let one = t.book("one.epub").await.unwrap();
    // The state 2026.12.14 left: the book marked deleted on the tablet, its copy kept.
    let db = t.dir.path().join("data/libreboox.sqlite");
    let cfg = t.st.cfg.clone();
    drop(t.st);
    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", db.display())).await.unwrap();
    for q in [
        "ALTER TABLE library_book ADD COLUMN tablet_deleted_at INTEGER",
        "ALTER TABLE library_book_removal DROP COLUMN tablet",
        "ALTER TABLE library_book_removal ADD COLUMN hide INTEGER NOT NULL DEFAULT 0",
        "DELETE FROM _sqlx_migrations WHERE version IN (20261215100003, 20261216000001)",
    ] {
        sqlx::query(q).execute(&pool).await.unwrap();
    }
    sqlx::query("UPDATE library_book SET tablet_deleted_at = 1 WHERE book_id = ?")
        .bind(&one.book_id)
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    t.st = AppState::open((*cfg).clone()).await.unwrap();
    let clock = t.clock.clone();
    t.st.store = t.st.store.clone().with_clock(Arc::new(move || clock.load(Ordering::SeqCst)));
    let r = run_removals(&t.st).await.unwrap();
    assert_eq!((r.books_removed, r.errors), (1, 0), "{r:?}");
    assert!(t.blobs(&one.book_id).await.is_empty());
    assert!(t.st.store.is_hidden(&one.sha256).await.unwrap());
}

#[tokio::test]
async fn a_marked_book_with_a_waiting_owner_delete_is_deleted_without_undo() {
    let mut t = setup(&[("a/one.epub", epub("one"))], vec![dir("da", "a", false)]).await;
    pass(&t.st).await;
    let one = t.book("one.epub").await.unwrap();
    // The state 2026.12.14 left: marked deleted on the tablet, and the owner's Delete waiting.
    let db = t.dir.path().join("data/libreboox.sqlite");
    let cfg = t.st.cfg.clone();
    drop(t.st);
    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", db.display())).await.unwrap();
    for q in [
        "ALTER TABLE library_book ADD COLUMN tablet_deleted_at INTEGER",
        "ALTER TABLE library_book_removal DROP COLUMN tablet",
        "ALTER TABLE library_book_removal ADD COLUMN hide INTEGER NOT NULL DEFAULT 0",
        "DELETE FROM _sqlx_migrations WHERE version IN (20261215100003, 20261216000001)",
    ] {
        sqlx::query(q).execute(&pool).await.unwrap();
    }
    sqlx::query("UPDATE library_book SET tablet_deleted_at = 1 WHERE book_id = ?")
        .bind(&one.book_id)
        .execute(&pool)
        .await
        .unwrap();
    // The owner's Delete (2026.12.14: a Hide) still waited in its Undo window.
    sqlx::query("INSERT INTO library_book_removal (book_id, requested_at, hide, undo_until) VALUES (?, 1, 1, ?)")
        .bind(&one.book_id)
        .bind(i64::MAX)
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    t.st = AppState::open((*cfg).clone()).await.unwrap();
    let clock = t.clock.clone();
    t.st.store = t.st.store.clone().with_clock(Arc::new(move || clock.load(Ordering::SeqCst)));
    assert!(!t.st.store.cancel_book_removal(&one.book_id).await.unwrap(), "the tablet's Delete has no Undo");
    let r = run_removals(&t.st).await.unwrap();
    assert_eq!((r.books_removed, r.errors), (1, 0), "{r:?}");
    assert!(t.blobs(&one.book_id).await.is_empty());
    assert!(t.st.store.is_hidden(&one.sha256).await.unwrap());
}

/// A Delete whose record write went through but whose commit write failed: the feed reads
/// libreboox's own `status` 1, and the retry still writes the commit and MESSAGE.
#[tokio::test]
async fn a_retry_after_the_record_write_still_writes_commit_and_message() {
    let t = setup(&[("a/one.epub", epub("one"))], vec![dir("da", "a", false)]).await;
    pass(&t.st).await;
    let (uid, one) = (t.uid(), t.book("one.epub").await.unwrap());
    let requested = t.st.store.now() * 1000;
    t.st.store.request_book_removal(&one.book_id, requested).await.unwrap();
    t.clock.fetch_add(60, Ordering::SeqCst);
    // What the first attempt left: the record written by libreboox, no commit, no MESSAGE.
    let id = format!("{uid}#{}", one.book_id);
    t.gw.set_fail(true);
    let r = run_removals(&t.st).await.unwrap();
    t.gw.set_fail(false);
    assert_eq!(r.books_removed, 0, "{r:?}");
    let mut d = t.gw.doc(&id).unwrap();
    d.as_object_mut().unwrap().remove("_rev");
    d["status"] = json!(1);
    d["librebooxRemoved"] = json!(requested);
    t.gw.put_raw(&id, d);
    libreboox::library::tablet_books::sync(&t.st).await.unwrap();

    let r = run_removals(&t.st).await.unwrap();
    assert_eq!((r.books_removed, r.errors), (1, 0), "{r:?}");
    let (cid, commit) = removal_commit_doc(&uid, &one.book_id, requested);
    assert_eq!(t.doc(&cid), commit);
    let (mid, msg) = removal_message_doc(&uid, &one.book_id, &t.lang(), requested);
    assert_eq!(t.doc(&mid), msg);
}

/// The tablet taking over a waiting Delete changes what the list shows (no Undo), so the books
/// signature changes and an open list reloads.
#[tokio::test]
async fn a_tablet_takeover_changes_the_books_signature() {
    let t = setup(&[("a/one.epub", epub("one"))], vec![dir("da", "a", false)]).await;
    pass(&t.st).await;
    let one = t.book("one.epub").await.unwrap();
    t.st.store.request_book_removal(&one.book_id, t.st.store.now() * 1000).await.unwrap();
    let before = t.st.store.books_signature().await.unwrap();
    t.st.store.request_tablet_deletion(&one.book_id, t.st.store.now() * 1000).await.unwrap();
    assert_ne!(t.st.store.books_signature().await.unwrap(), before);
}

#[tokio::test]
async fn an_owner_delete_runs_once_its_undo_window_ended() {
    let t = setup(&[("a/one.epub", epub("one"))], vec![dir("da", "a", false)]).await;
    pass(&t.st).await;
    let (uid, one) = (t.uid(), t.book("one.epub").await.unwrap());
    t.st.store.request_book_removal(&one.book_id, t.st.store.now() * 1000).await.unwrap();
    t.st.library.removals_due(&t.st);
    // The window ends (the store's clock) before the run is due (6.5 s of real time); no tick runs.
    t.clock.fetch_add(7, Ordering::SeqCst);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while t.st.store.book_by_id(&one.book_id).await.unwrap().is_some() {
        assert!(std::time::Instant::now() < deadline, "the Delete did not run");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(t.doc(&format!("{uid}#{}", one.book_id))["status"], 1);
    assert!(t.blobs(&one.book_id).await.is_empty());
}

#[tokio::test]
async fn delete_of_a_book_whose_record_is_not_ours_removes_it_here_only() {
    let t = setup(&[("a/one.epub", epub("one"))], vec![dir("da", "a", false)]).await;
    t.gw.set_fail(true);
    pass(&t.st).await;
    t.gw.set_fail(false);
    let (uid, one) = (t.uid(), t.book("one.epub").await.unwrap());
    let id = format!("{uid}#{}", one.book_id);
    t.st.gateway.put_doc(&id, &json!({"name": "theirs", "status": 0})).await.unwrap();
    let before = t.gw.doc(&id).unwrap();
    t.clear();
    let r = t.delete(&one.book_id).await;
    assert_eq!((r.books_removed, r.books_foreign, r.errors), (1, 1, 0), "{r:?}");
    assert!(t.puts().is_empty(), "{:?}", t.puts());
    assert_eq!(t.gw.doc(&id).unwrap(), before);
    assert!(t.blobs(&one.book_id).await.is_empty());
    assert!(t.st.store.book_by_id(&one.book_id).await.unwrap().is_none());
    // Listed under Deleted, so no check publishes the bytes again.
    assert!(t.st.store.is_hidden(&one.sha256).await.unwrap());
}
