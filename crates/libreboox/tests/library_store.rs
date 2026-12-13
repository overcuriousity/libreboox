#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The library journal: books, remote files and directory status.

use libreboox::store::Store;
use libreboox::store::library::{BookRow, FileRow};

fn book(n: u8, state: &str) -> BookRow {
    BookRow {
        book_id: format!("{n:032x}"),
        sha256: format!("{n:064x}"),
        fingerprint: format!("{n:032x}"),
        size: 10,
        ext: "epub".into(),
        name: format!("b{n}.epub"),
        account: "acc".into(),
        path: format!("b{n}.epub"),
        state: state.into(),
        error: None,
        published_at: None,
        created_at: i64::from(n),
        updated_at: i64::from(n),
    }
}

#[tokio::test]
async fn library_book_roundtrip() {
    let d = tempfile::tempdir().unwrap();
    let store = Store::open(d.path()).await.unwrap();
    for (n, s) in [(1, "stored"), (2, "record"), (3, "commit"), (4, "published"), (5, "blocked")] {
        store.insert_book(&book(n, s)).await.unwrap();
    }
    // The same bytes never get a second row, whatever the book id.
    let mut dup = book(9, "stored");
    dup.sha256 = book(1, "stored").sha256;
    assert!(store.insert_book(&dup).await.is_err());

    let open: Vec<_> = store.unpublished_books().await.unwrap().into_iter().map(|b| b.state).collect();
    assert_eq!(open, ["stored", "record", "commit"]);
    assert_eq!(store.book_by_sha(&book(2, "").sha256).await.unwrap().unwrap().book_id, book(2, "").book_id);
    assert_eq!(store.book_by_fingerprint(&book(3, "").fingerprint).await.unwrap().unwrap().state, "commit");
    assert!(store.book_by_sha("nope").await.unwrap().is_none());
    let recent = store.recent_books(2).await.unwrap();
    assert_eq!(recent.iter().map(|b| b.created_at).collect::<Vec<_>>(), [5, 4]);

    // published_at is fixed at the first attempt.
    let id = book(1, "").book_id;
    store.set_book_state(&id, "record", None, Some(1000)).await.unwrap();
    store.set_book_state(&id, "blocked", Some("identity_in_use"), Some(2000)).await.unwrap();
    let b = store.book_by_sha(&book(1, "").sha256).await.unwrap().unwrap();
    assert_eq!(
        (b.state.as_str(), b.error.as_deref(), b.published_at),
        ("blocked", Some("identity_in_use"), Some(1000))
    );
    assert_eq!(store.unpublished_books().await.unwrap().len(), 2);
}

#[tokio::test]
async fn library_files_and_dir_status() {
    let d = tempfile::tempdir().unwrap();
    let store = Store::open(d.path()).await.unwrap();
    assert!(store.library_file("acc", "a.pdf").await.unwrap().is_none());
    let mut f = FileRow {
        account: "acc".into(),
        path: "a.pdf".into(),
        size: 5,
        etag: Some("e1".into()),
        modified: Some(7),
        sha256: None,
        note: Some("too_large".into()),
        seen_at: 1,
    };
    store.upsert_library_file(&f).await.unwrap();
    assert_eq!(store.library_file("acc", "a.pdf").await.unwrap().unwrap(), f);
    f.etag = Some("e2".into());
    f.sha256 = Some("ab".into());
    f.note = None;
    store.upsert_library_file(&f).await.unwrap();
    assert_eq!(store.library_file("acc", "a.pdf").await.unwrap().unwrap(), f);

    store.set_dir_status("d1", 10, Some("down")).await.unwrap();
    store.set_dir_status("d1", 20, None).await.unwrap();
    store.set_dir_status("d2", 5, None).await.unwrap();
    let s = store.dir_statuses().await.unwrap();
    assert_eq!(s.len(), 2);
    assert_eq!((s[0].dir_id.as_str(), s[0].checked_at, s[0].error.clone()), ("d1", Some(20), None));
}

fn file(account: &str, path: &str, sha: Option<&str>) -> FileRow {
    FileRow {
        account: account.into(),
        path: path.into(),
        size: 10,
        etag: Some("e".into()),
        modified: None,
        sha256: sha.map(Into::into),
        note: None,
        seen_at: 1,
    }
}

#[tokio::test]
async fn checkpoint_roundtrip() {
    let d = tempfile::tempdir().unwrap();
    let store = Store::open(d.path()).await.unwrap();
    assert_eq!(store.checkpoint("reader").await.unwrap(), None);
    store.set_checkpoint("reader", "12").await.unwrap();
    store.set_checkpoint("reader", "34").await.unwrap();
    store.set_checkpoint("other", "1").await.unwrap();
    assert_eq!(store.checkpoint("reader").await.unwrap().as_deref(), Some("34"));
    assert_eq!(store.checkpoint("other").await.unwrap().as_deref(), Some("1"));
}

#[tokio::test]
async fn copies_of_lists_every_file_with_the_books_bytes() {
    let d = tempfile::tempdir().unwrap();
    let store = Store::open(d.path()).await.unwrap();
    let b = book(1, "published");
    store.insert_book(&b).await.unwrap();
    store.insert_book(&book(2, "published")).await.unwrap();
    // Every file with the book's bytes is a copy, in any folder; others are not.
    for f in [
        file("acc", "z/b1.pdf", Some(&b.sha256)),
        file("acc", "b1.pdf", Some(&b.sha256)),
        file("other", "copy.pdf", Some(&b.sha256)),
        file("acc", "b2.pdf", Some(&book(2, "").sha256)),
        file("acc", "big.pdf", None),
    ] {
        store.upsert_library_file(&f).await.unwrap();
    }
    let copies = store.copies_of(&b.book_id).await.unwrap();
    let paths: Vec<_> = copies.iter().map(|f| (f.account.as_str(), f.path.as_str())).collect();
    assert_eq!(paths, [("acc", "b1.pdf"), ("acc", "z/b1.pdf"), ("other", "copy.pdf")]);
    assert_eq!(copies[0], file("acc", "b1.pdf", Some(&b.sha256)));
    assert!(store.copies_of("nope").await.unwrap().is_empty());
}
