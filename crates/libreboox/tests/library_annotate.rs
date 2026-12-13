#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Write-back drawing through the limited child `libreboox annotate`: a synthetic PDF and strokes
//! (the repository is public; nothing comes from a real tablet).

use std::path::Path;
use std::time::Duration;

use libreboox::app::AppState;
use libreboox::library::annotate::{AnnotateReport, annotate, page_key};
use libreboox::library::ink::{Stroke, TinyPoint};
use lopdf::{Document, Object, Stream, dictionary};

async fn state(dir: &Path) -> AppState {
    let path = dir.join("libreboox.toml");
    let toml = format!(
        "public_url = \"https://libreboox.test\"\ndata_dir = {:?}\n[app.gateway]\npublic_url = \"http://127.0.0.1:4984\"\nadmin_url = \"http://127.0.0.1:9\"\n",
        dir.join("data")
    );
    std::fs::write(&path, toml).unwrap();
    let st = AppState::open(libreboox::config::load(&path).unwrap()).await.unwrap();
    let mut b = st.ai.books();
    b.extract.exe = Some(env!("CARGO_BIN_EXE_libreboox").into());
    st.ai.set_books(b);
    st
}

/// A one-page PDF; returns the page's key.
fn pdf(path: &Path) -> String {
    let mut doc = Document::with_version("1.7");
    let pages_id = doc.new_object_id();
    let content = doc.add_object(Stream::new(dictionary! {}, b"0 0 m 100 100 l S".to_vec()));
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
    doc.save(path).unwrap();
    page_key(&format!("pdf-{}-{}", page.0, page.1))
}

fn strokes(key: &str) -> Vec<Stroke> {
    vec![Stroke {
        id: "synthetic-1".into(),
        page_key: key.into(),
        color_argb: -16_777_216,
        thickness: 2.0,
        shape_type: 2,
        points: vec![
            TinyPoint { x: 10.0, y: 10.0, pressure: 2000.0 },
            TinyPoint { x: 40.0, y: 30.0, pressure: 2000.0 },
        ],
    }]
}

fn tmp_files(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir.join("data/blobs/tmp"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

#[tokio::test]
async fn child_draws_into_tmp() {
    let d = tempfile::tempdir().unwrap();
    let st = state(d.path()).await;
    let book = d.path().join("book.pdf");
    let key = pdf(&book);
    let (out, report) = annotate(&st, &book, &strokes(&key)).await.unwrap();
    assert_eq!(report, AnnotateReport { pages: 1, strokes: 1, unplaced: 0 });
    assert!(out.starts_with(d.path().join("data/blobs/tmp")));
    let doc = Document::load(&out).unwrap();
    let page = *doc.get_pages().get(&1).unwrap();
    assert_eq!(doc.get_page_annotations(page).unwrap().len(), 1);
    // Only the output is left in tmp: the strokes file is gone.
    assert_eq!(tmp_files(d.path()), [out.file_name().unwrap().to_string_lossy().into_owned()]);
}

#[tokio::test]
async fn child_limits_and_failure() {
    let d = tempfile::tempdir().unwrap();
    let st = state(d.path()).await;
    let garbage = d.path().join("garbage.pdf");
    std::fs::write(&garbage, b"%PDF-1.7\n1 0 obj << /Type /Catalog >> garbage").unwrap();
    let e = annotate(&st, &garbage, &strokes("1")).await.unwrap_err();
    assert_eq!(e.to_string(), "could not draw on this PDF");
    assert!(tmp_files(d.path()).is_empty(), "{:?}", tmp_files(d.path()));

    // A child that outlives the runner's limit is killed; nothing is left behind either.
    let book = d.path().join("book.pdf");
    let key = pdf(&book);
    let mut b = st.ai.books();
    b.extract.limit = Duration::from_millis(1);
    st.ai.set_books(b);
    let e = annotate(&st, &book, &strokes(&key)).await.unwrap_err();
    assert_eq!(e.to_string(), "could not draw on this PDF");
    assert!(tmp_files(d.path()).is_empty(), "{:?}", tmp_files(d.path()));
}
