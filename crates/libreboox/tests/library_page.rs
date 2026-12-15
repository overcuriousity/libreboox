#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Integrations → Library through the finished app: the books list (search, paging, upload,
//! Delete, Download) first, then the optional WebDAV import with its edit dialogs.

mod support;

use std::io::Write;

use axum::http::{StatusCode, header};
use libreboox::store::library::{BookRow, TabletBook};
use support::owner::{Owner, text, unescape};

const PAGE: &str = "/integrations/library";
const BOOKS: &str = "/integrations/library/books";
const UPLOAD: &str = "/integrations/library/books/upload";

fn epub(tag: &str) -> Vec<u8> {
    let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let o = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    z.start_file("mimetype", o).unwrap();
    z.write_all(b"application/epub+zip").unwrap();
    z.start_file("content.txt", o).unwrap();
    z.write_all(tag.repeat(200).as_bytes()).unwrap();
    z.finish().unwrap().into_inner()
}

/// A WebDAV book as the mirror journals it (no file needed for the list).
fn webdav_book(id: &str, name: &str, at: i64) -> BookRow {
    BookRow {
        book_id: id.into(),
        sha256: format!("{id:0>64}"),
        fingerprint: format!("fp-{id}"),
        size: 1234,
        ext: "epub".into(),
        name: name.into(),
        account: "nc1".into(),
        path: format!("Books/{name}"),
        state: "published".into(),
        error: None,
        published_at: Some(at),
        created_at: at,
        updated_at: at,
    }
}

/// Journals a WebDAV book held by a file of the listed folder `Books` of account `nc1`.
async fn add_webdav(o: &Owner, id: &str, name: &str, at: i64) {
    if !o.st.settings.current().library.dirs.iter().any(|d| d.id == "dbooks") {
        let acc = libreboox::settings::NextcloudAccount {
            id: "nc1".into(),
            label: "Home".into(),
            url: "https://dav.example/remote.php/dav/files/ann/".parse().unwrap(),
            user: "ann".into(),
        };
        o.st.settings
            .update(&o.st.store, |i| {
                i.nextcloud.push(acc);
                i.library.dirs.push(libreboox::settings::LibraryDir {
                    id: "dbooks".into(),
                    account: "nc1".into(),
                    path: "Books".into(),
                    subfolders: false,
                });
            })
            .await
            .unwrap();
    }
    let b = webdav_book(id, name, at);
    o.st.store.insert_book(&b).await.unwrap();
    let f = libreboox::store::library::FileRow {
        account: "nc1".into(),
        path: b.path.clone(),
        size: b.size,
        etag: None,
        modified: None,
        sha256: Some(b.sha256.clone()),
        note: None,
        seen_at: at,
    };
    o.st.store.upsert_library_file(&f).await.unwrap();
}

/// One `<li>` of the books list holding `name`.
fn row<'a>(html: &'a str, name: &str) -> &'a str {
    let at = html.find(name).unwrap_or_else(|| panic!("{name}: {html}"));
    let start = html[..at].rfind("<li").unwrap();
    let end = at + html[at..].find("</li>").unwrap();
    &html[start..end]
}

#[tokio::test]
async fn library_page_order_books_then_import() {
    let d = tempfile::tempdir().unwrap();
    let o = Owner::new(d.path(), true).await;
    let page = o.page(PAGE).await;
    let books = page.find(">Books</h2>").unwrap_or_else(|| panic!("{page}"));
    let import = page.find(">Import from WebDAV</h2>").unwrap_or_else(|| panic!("{page}"));
    assert!(books < import, "{page}");
    assert!(page.contains("Upload books"), "{page}");
    assert!(page.contains("hx-get=\"/integrations/library/books\""), "the search asks the server: {page}");
    assert!(page.contains("input changed delay:300ms, search"), "{page}");
    assert!(page.contains("accept=\".epub,.pdf"), "{page}");
    assert!(page.contains("No books yet."), "{page}");
}

#[tokio::test]
async fn no_account_shows_one_line_import() {
    let d = tempfile::tempdir().unwrap();
    let o = Owner::new(d.path(), true).await;
    let page = o.page(PAGE).await;
    let import = &page[page.find(">Import from WebDAV</h2>").unwrap()..];
    assert!(import.contains("Import books from a WebDAV server"), "{import}");
    assert!(import.contains(">Add account<"), "{import}");
    assert!(!import.contains(">Folders<") && !import.contains("Check now"), "collapsed: {import}");
    // The account form waits in a dialog.
    assert!(import.contains("<dialog id=\"lib-account\""), "{import}");
}

#[tokio::test]
async fn books_search_fragment_filters() {
    let d = tempfile::tempdir().unwrap();
    let o = Owner::new(d.path(), true).await;
    let names = ["100% Kotlin.epub", "a_b.epub", "Cixin Liu – Der dunkle Wald.epub", "axb.epub"];
    for (i, n) in names.iter().enumerate() {
        add_webdav(&o, &format!("b{i}"), n, 1_000 + i as i64).await;
    }
    let html = unescape(&text(o.get(&format!("{BOOKS}?q=%25")).await).await);
    assert!(html.contains("id=\"library-books\""), "{html}");
    assert!(html.contains("100% Kotlin") && !html.contains("a_b"), "{html}");
    let html = unescape(&text(o.get(&format!("{BOOKS}?q=LIU")).await).await);
    assert!(html.contains("Cixin Liu") && !html.contains("Kotlin"), "{html}");
    let html = text(o.get(&format!("{BOOKS}?q=_")).await).await;
    assert!(html.contains("a_b") && !html.contains("axb"), "{html}");
    // Paging: 50 a page.
    for i in 0..60 {
        add_webdav(&o, &format!("p{i}"), &format!("Paged {i:02}.epub"), 2_000 + i).await;
    }
    let html = text(o.get(&format!("{BOOKS}?q=Paged")).await).await;
    assert_eq!(html.matches("<li").count(), 50, "{html}");
    assert!(html.contains("60 books"), "{html}");
    assert!(html.contains("page=2"), "a next page: {html}");
    let html = text(o.get(&format!("{BOOKS}?q=Paged&page=2")).await).await;
    assert_eq!(html.matches("<li").count(), 10, "{html}");
}

#[tokio::test]
async fn upload_route_reports_each_file() {
    let d = tempfile::tempdir().unwrap();
    let o = Owner::new(d.path(), true).await;
    let bytes = epub("up");
    let res = o.upload(UPLOAD, &[("Snow Crash.epub", &bytes), ("notes.txt", b"hello")]).await;
    assert_eq!(res.status(), StatusCode::OK);
    let html = unescape(&text(res).await);
    assert!(html.contains("Uploaded 1 book."), "{html}");
    assert!(html.contains("notes.txt: Not an EPUB or PDF file."), "{html}");
    assert!(html.contains("id=\"library-books\"") && html.contains("Snow Crash"), "{html}");
    // The same bytes again: named after the book that has them.
    let html = unescape(&text(o.upload(UPLOAD, &[("Copy.epub", &bytes)]).await).await);
    assert!(html.contains("Copy.epub: Already in the library as 'Snow Crash.epub'."), "{html}");
    // Download gives libreboox's copy.
    let book = o.st.store.book_by_sha(&hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&bytes))).await.unwrap();
    let id = book.unwrap().book_id;
    let (status, headers, body) = o.fetch(&format!("{BOOKS}/{id}/file")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, bytes);
    assert!(headers[header::CONTENT_DISPOSITION].to_str().unwrap().starts_with("attachment"), "{headers:?}");
}

#[tokio::test]
async fn delete_buttons_by_source() {
    let d = tempfile::tempdir().unwrap();
    let o = Owner::new(d.path(), true).await;
    o.upload(UPLOAD, &[("Uploaded.epub", &epub("u"))]).await;
    add_webdav(&o, "w1", "Mirrored.epub", 5).await;
    o.st.store
        .upsert_tablet_book(&TabletBook {
            doc_id: "x#t1".into(),
            book_id: "t1".into(),
            name: "Tablet.epub".into(),
            size: 9,
            ext: "epub".into(),
            oss_key: "k".into(),
            created_at: 6,
            updated_at: 6,
            stored: true,
            hash_tag: None,
            trash_at: None,
        })
        .await
        .unwrap();
    let html = text(o.get(BOOKS).await).await;
    let up = row(&html, "Uploaded.epub");
    assert!(up.contains("Uploaded here") && up.contains(">Delete<"), "{up}");
    let dav = row(&html, "Mirrored.epub");
    assert!(dav.contains("WebDAV · Books") && dav.contains(">Delete<"), "{dav}");
    let tab = row(&html, "Tablet.epub");
    assert!(tab.contains("From the tablet") && !tab.contains(">Delete<"), "{tab}");
    for r in [up, dav, tab] {
        assert!(r.contains(">Download<"), "{r}");
        assert!(!r.contains("Hide") && !r.contains(">Remove<"), "{r}");
    }
    assert!(!html.contains("<dialog"), "Delete asks nothing; Undo covers it: {html}");

    // Delete: the row goes at once, the notice has Undo; Undo puts the row back.
    let html = unescape(&text(o.post(&format!("{BOOKS}/w1/delete"), "").await).await);
    assert!(html.contains("Deleted 'Mirrored'") && html.contains("Undo"), "{html}");
    assert!(html.contains("/integrations/library/books/w1/undo"), "{html}");
    assert!(!html.contains("Mirrored.epub") && html.contains("2 books"), "{html}");
    let html = text(o.post(&format!("{BOOKS}/w1/undo"), "").await).await;
    assert!(row(&html, "Mirrored.epub").contains(">Delete<"), "{html}");
    // A tablet book cannot be deleted here; an unknown book is not found.
    assert_eq!(o.post(&format!("{BOOKS}/t1/delete"), "").await.status(), StatusCode::NOT_FOUND);
    assert_eq!(o.post(&format!("{BOOKS}/nope/delete"), "").await.status(), StatusCode::NOT_FOUND);
    // Hide and Remove are gone.
    for old in ["hide", "remove"] {
        assert!(!o.post(&format!("{BOOKS}/w1/{old}"), "").await.status().is_success(), "{old}");
    }

    // Deleted (n): a deleted book can be published again from WebDAV.
    o.st.store.hide(&"f".repeat(64), "Gone.epub", 7).await.unwrap();
    let html = text(o.get(BOOKS).await).await;
    assert!(html.contains("Deleted (1)") && !html.contains("Hidden"), "{html}");
    let html = text(o.get(&format!("{BOOKS}?hidden=1")).await).await;
    let gone = row(&html, "Gone.epub");
    let publish = format!("/integrations/library/deleted/{}/publish", "f".repeat(64));
    assert!(gone.contains(&publish) && gone.contains(">Publish again<"), "{gone}");
    let html = unescape(&text(o.post(&publish, "").await).await);
    assert!(html.contains("Checking now; it comes back as a new book if a listed folder still has it."), "{html}");
    assert!(!html.contains("Gone.epub"), "{html}");
    assert!(!o.st.store.is_hidden(&"f".repeat(64)).await.unwrap());
    assert_eq!(o.post(&publish, "").await.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn books_routes_require_sign_in() {
    let d = tempfile::tempdir().unwrap();
    let o = Owner::new(d.path(), false).await;
    assert_ne!(o.get(BOOKS).await.status(), StatusCode::OK);
    assert_ne!(o.get(&format!("{BOOKS}/x/file")).await.status(), StatusCode::OK);
    for uri in [UPLOAD, "/integrations/library/books/x/delete", "/integrations/library/deleted/x/publish"] {
        assert_ne!(o.post(uri, "").await.status(), StatusCode::OK, "{uri}");
    }
}

#[tokio::test]
async fn actions_keep_the_page_and_view() {
    let d = tempfile::tempdir().unwrap();
    let o = Owner::new(d.path(), true).await;
    for i in 0..60 {
        add_webdav(&o, &format!("p{i}"), &format!("Paged {i:02}.epub"), 2_000 + i).await;
    }
    let html = text(o.get(&format!("{BOOKS}?page=2")).await).await;
    assert!(html.contains("name=\"page\" value=\"2\""), "the list says where it is: {html}");
    assert!(html.contains("hx-include=\"#lib-search, #lib-state\""), "{html}");
    // Delete a book on page 2 (the oldest ones): the answer stays on page 2.
    let html = text(o.post(&format!("{BOOKS}/p0/delete"), "q=&page=2&hidden=0").await).await;
    assert!(html.contains("name=\"page\" value=\"2\""), "{html}");
    assert!(html.contains("Paged 00"), "{html}");
    // Past the last page: the last page.
    let html = text(o.get(&format!("{BOOKS}?page=9")).await).await;
    assert!(html.contains("name=\"page\" value=\"2\""), "{html}");
}

#[tokio::test]
async fn the_books_list_is_a_dialog_and_the_page_keeps_a_summary() {
    let d = tempfile::tempdir().unwrap();
    let o = Owner::new(d.path(), true).await;
    o.upload(UPLOAD, &[("Uploaded.epub", &epub("u"))]).await;
    o.st.store.hide(&"f".repeat(64), "Gone.epub", 7).await.unwrap();
    let page = o.page(PAGE).await;
    let summary = &page[page.find("id=\"lib-summary\"").unwrap()..];
    let summary = &summary[..summary.find("</div>").unwrap()];
    assert!(summary.contains("1 book · 1 deleted") && summary.contains(">Browse books<"), "{summary}");
    let dialog = &page[page.find("<dialog id=\"lib-books\"").expect(&page)..];
    let dialog = &dialog[..dialog.find("</dialog>\n").unwrap()];
    assert!(dialog.contains("id=\"lib-search\"") && dialog.contains("id=\"library-books\""), "{dialog}");
    assert!(dialog.contains("Uploaded.epub"), "{dialog}");
    // The upload answers into the dialog's list with its search and view.
    let upload = &page[page.find("class=\"lb-drop\"").unwrap()..];
    assert!(upload.contains("hx-target=\"#library-books\"") && upload.contains("#lib-search, #lib-view"), "{upload}");
    // Actions answer with the summary out of band.
    let html = text(o.post(&format!("{BOOKS}/nope/undo"), "").await).await;
    assert!(html.contains("id=\"lib-summary\"") && html.contains("hx-swap-oob=\"true\""), "{html}");
}

#[tokio::test]
async fn delete_takes_any_book_at_once_with_undo() {
    let d = tempfile::tempdir().unwrap();
    let o = Owner::new(d.path(), true).await;
    add_webdav(&o, "w1", "Mirrored.epub", 5).await;
    o.st.store.set_uploaded("w1", true).await.unwrap();
    o.upload(UPLOAD, &[("Uploaded.epub", &epub("u"))]).await;
    let up = o.st.store.recent_books(10).await.unwrap().into_iter().find(|b| b.name == "Uploaded.epub").unwrap();
    // A book a folder holds (uploaded too) and an upload: both leave the list at once and are
    // deleted after the Undo window.
    for id in ["w1", up.book_id.as_str()] {
        let html = text(o.post(&format!("{BOOKS}/{id}/delete"), "").await).await;
        assert!(html.contains(&format!("{BOOKS}/{id}/undo")), "{html}");
    }
    assert_eq!(o.st.store.book_removal_count().await.unwrap(), 2);
    let html = text(o.get(BOOKS).await).await;
    assert!(!html.contains("Uploaded.epub") && !html.contains("Mirrored.epub"), "{html}");
    assert!(!html.contains("Deleting"), "{html}");
}

/// A book the tablet moved to its trash stays listed, says so, and the Books line counts it.
#[tokio::test]
async fn books_in_the_tablets_trash_are_shown() {
    let d = tempfile::tempdir().unwrap();
    let o = Owner::new(d.path(), true).await;
    o.st.store
        .upsert_tablet_book(&TabletBook {
            doc_id: "x#t1".into(),
            book_id: "t1".into(),
            name: "Trashed.epub".into(),
            size: 9,
            ext: "epub".into(),
            oss_key: "k".into(),
            created_at: 6,
            updated_at: 6,
            stored: true,
            hash_tag: None,
            trash_at: Some(7),
        })
        .await
        .unwrap();
    let html = text(o.get(BOOKS).await).await;
    let r = row(&html, "Trashed.epub");
    assert!(r.contains("From the tablet · In the tablet&#39;s trash"), "{r}");
    let page = text(o.get(PAGE).await).await;
    assert!(page.contains("1 in the tablet&#39;s trash"), "{page}");
}
