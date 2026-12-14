//! Integrations → Library, Books: the summary on the page (`#lib-summary`: counts and **Browse
//! books**), uploads, and the books dialog (`lib-books`) with the list (`#library-books`: search, 50
//! a page, the hidden books), Download, Remove and Hide with Undo, Publish again for a book the
//! tablet deleted, and showing a hidden book again.
//!
//! Every change answers the list fragment, with the current search, page and view when the
//! request carries them (`hx-include` of the search form and `#lib-state`), the summary and its
//! notices out of band. Remove and Hide check on the server what holds the book.

use askama::Template;
use axum::body::Body;
use axum::extract::multipart::MultipartRejection;
use axum::extract::{DefaultBodyLimit, Multipart, Path, Query, State};
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use oc_kit::trash::undo_notice;
use oc_kit::ui::{Html, HxAttrs, Notice};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Deserialize;
use tokio_util::io::ReaderStream;

use super::{Ctx, Error, done, not_found};
use crate::app::AppState;
use crate::boox::oss;
use crate::library::book::native_key;
use crate::library::catalog::{self, CatalogRow, PAGE_SIZE, Source};
use crate::library::mirror::{Existing, NewBook, republish as republish_book};
use crate::library::removal::listed_holders;
use crate::library::upload::upload;

const BOOKS: &str = "/integrations/library/books";
/// The upload route, for the body limit (`app::build`).
pub const UPLOAD: &str = "/integrations/library/books/upload";
/// The largest upload request: many books of at most 512 MiB each.
pub const MAX_BATCH: usize = 8 * 1024 * 1024 * 1024;

/// What a `filename*` value may carry unencoded (RFC 8187 attr-char).
const ATTR: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'!')
    .remove(b'#')
    .remove(b'$')
    .remove(b'&')
    .remove(b'+')
    .remove(b'-')
    .remove(b'.')
    .remove(b'^')
    .remove(b'_')
    .remove(b'`')
    .remove(b'|')
    .remove(b'~');

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(BOOKS, get(list))
        .route(UPLOAD, post(upload_books).layer(DefaultBodyLimit::disable()))
        .route("/integrations/library/books/{id}/file", get(file))
        .route("/integrations/library/books/{id}/remove", post(remove))
        .route("/integrations/library/books/{id}/hide", post(hide))
        .route("/integrations/library/books/{id}/undo", post(undo))
        .route("/integrations/library/books/{id}/republish", post(republish))
        .route("/integrations/library/hidden/{sha}/show", post(show))
}

/// The list's search, page and view, from the query or the posted search form.
#[derive(Deserialize, Default, Clone)]
pub(super) struct ListQuery {
    #[serde(default)]
    q: String,
    #[serde(default)]
    page: Option<u32>,
    /// `1`: the hidden books.
    #[serde(default)]
    hidden: Option<String>,
}

impl ListQuery {
    fn hidden(&self) -> bool {
        self.hidden.as_deref() == Some("1")
    }
}

struct Action {
    label: &'static str,
    post: String,
    /// Hide asks first, in this dialog (its id), what it takes away.
    confirm: Option<String>,
}

impl Action {
    fn new(label: &'static str, post: String) -> Self {
        Self { label, post, confirm: None }
    }
}

struct Row {
    title: String,
    /// File name and size.
    facts: String,
    /// "Uploaded here", "From the tablet", "WebDAV · Books +1"; empty for a hidden book.
    source: String,
    /// The state where it is not "In library".
    state: Option<String>,
    download: Option<String>,
    actions: Vec<Action>,
}

#[derive(Template)]
#[template(path = "library_books.html")]
struct ListView {
    rows: Vec<Row>,
    hidden: bool,
    hidden_count: u64,
    /// The page shown, posted back by every action so its answer stays there.
    page: u32,
    /// "12 books", "3 books match", "2 hidden books".
    count: String,
    empty: &'static str,
    prev: Option<String>,
    next: Option<String>,
}

/// The counts above the upload, and the button that opens the books dialog.
#[derive(Template)]
#[template(path = "library_books_summary.html")]
struct SummaryView {
    oob: bool,
    line: String,
    browse: bool,
}

fn source_words(s: &Source) -> String {
    match s {
        Source::Upload => "Uploaded here".into(),
        Source::Tablet => "From the tablet".into(),
        Source::Webdav { folder, more, uploaded } => {
            let more = if *more > 0 { format!(" +{more}") } else { String::new() };
            let up = if *uploaded { "Uploaded here · " } else { "" };
            format!("{up}WebDAV · {folder}{more}")
        }
        Source::Kept { folder } if folder.is_empty() => "Kept from WebDAV".into(),
        Source::Kept { folder } => format!("Kept from WebDAV · {folder}"),
    }
}

/// `1.2 MiB`, `340 KiB`, `12 B`.
pub(super) fn size_words(bytes: i64) -> String {
    #[allow(clippy::cast_precision_loss)]
    let b = bytes.max(0) as f64;
    if b >= 1024.0 * 1024.0 {
        format!("{:.1} MiB", b / 1024.0 / 1024.0)
    } else if b >= 1024.0 {
        format!("{:.0} KiB", b / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn row(r: CatalogRow, hidden: bool) -> Row {
    if hidden {
        return Row {
            actions: vec![Action::new("Show", format!("/integrations/library/hidden/{}/show", r.book_id))],
            title: r.title,
            facts: r.name,
            source: String::new(),
            state: None,
            download: None,
        };
    }
    let mut actions = Vec::new();
    if r.removing {
        if r.undoable {
            actions.push(Action::new("Undo", format!("{BOOKS}/{}/undo", r.book_id)));
        }
    } else {
        if r.tablet_deleted {
            actions.push(Action::new("Publish again", format!("{BOOKS}/{}/republish", r.book_id)));
        }
        match r.source {
            Source::Webdav { .. } => actions.push(Action {
                label: "Hide…",
                post: format!("{BOOKS}/{}/hide", r.book_id),
                confirm: Some(format!("lib-hide-{}", r.book_id)),
            }),
            Source::Upload | Source::Kept { .. } => {
                actions.push(Action::new("Remove", format!("{BOOKS}/{}/remove", r.book_id)));
            }
            Source::Tablet => {}
        }
    }
    Row {
        facts: format!("{} · {}", r.name, size_words(r.size)),
        source: source_words(&r.source),
        state: (r.state != "In library").then_some(r.state),
        download: Some(format!("{BOOKS}/{}/file", r.book_id)),
        actions,
        title: r.title,
    }
}

/// The summary above the upload (`#lib-summary`).
pub(super) async fn summary_html(st: &AppState, oob: bool) -> Result<Html, Error> {
    let s = catalog::summary(st).await?;
    let mut line = match s.books {
        0 => "No books yet. Upload EPUB or PDF files, or import them from a WebDAV server below.".to_owned(),
        1 => "1 book".to_owned(),
        n => format!("{n} books"),
    };
    if s.from_tablet > 0 {
        line.push_str(&format!(" · {} from the tablet", s.from_tablet));
    }
    if s.tablet_deleted > 0 {
        line.push_str(&format!(" · {} deleted on the tablet", s.tablet_deleted));
    }
    if s.hidden > 0 {
        line.push_str(&format!(" · {} hidden", s.hidden));
    }
    Ok(Html::render(&SummaryView { oob, line, browse: s.books > 0 || s.hidden > 0 }))
}

/// The list fragment for `q`.
pub(super) async fn list_html(st: &AppState, q: &ListQuery) -> Result<Html, Error> {
    let hidden = q.hidden();
    let mut page = q.page.unwrap_or(1).max(1);
    let (mut rows, total) = catalog::page(st, &q.q, page, hidden).await?;
    // Past the end (the last book of the last page was removed): the last page.
    let last = u32::try_from(total.div_ceil(u64::from(PAGE_SIZE)).max(1)).unwrap_or(u32::MAX);
    if page > last {
        page = last;
        rows = catalog::page(st, &q.q, page, hidden).await?.0;
    }
    let hidden_count = if hidden { total } else { catalog::page(st, "", 1, true).await?.1 };
    let searching = !q.q.trim().is_empty();
    let count = match (hidden, searching) {
        (true, _) => format!("{total} hidden books"),
        (false, true) => format!("{total} books match"),
        (false, false) => format!("{total} books"),
    };
    let href = |p: u32| {
        let mut h = format!("{BOOKS}?page={p}");
        if hidden {
            h.push_str("&hidden=1");
        }
        h
    };
    let pages = total.div_ceil(u64::from(PAGE_SIZE)).max(1);
    let empty = match (hidden, searching) {
        (true, _) => "No hidden books.",
        (false, true) => "No book matches.",
        (false, false) => "No books yet. Upload EPUB or PDF files, or import them from a WebDAV server.",
    };
    Ok(Html::render(&ListView {
        rows: rows.into_iter().map(|r| row(r, hidden)).collect(),
        hidden,
        hidden_count,
        page,
        count,
        empty,
        prev: (page > 1).then(|| href(page - 1)),
        next: (u64::from(page) < pages).then(|| href(page + 1)),
    }))
}

async fn answer(st: &AppState, q: &ListQuery, notices: Vec<Notice>) -> Result<Response, Error> {
    let mut parts = vec![list_html(st, q).await?, summary_html(st, true).await?];
    parts.extend(notices.into_iter().map(Notice::oob));
    Ok(Html::join(parts).into_response())
}

async fn list(State(st): State<AppState>, _ctx: Ctx, Query(q): Query<ListQuery>) -> Result<Response, Error> {
    answer(&st, &q, vec![]).await
}

async fn upload_books(
    State(st): State<AppState>,
    _ctx: Ctx,
    mp: Result<Multipart, MultipartRejection>,
) -> Result<Response, Error> {
    let mut q = ListQuery::default();
    let Ok(mut mp) = mp else {
        return answer(&st, &q, vec![Notice::danger("The upload could not be read.")]).await;
    };
    let (mut added, mut notices) = (0usize, vec![]);
    loop {
        let field = match mp.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(_) => {
                notices.push(Notice::danger("The upload broke off."));
                break;
            }
        };
        // The search and the view of the books dialog come along, so its list keeps them.
        match field.name() {
            Some("q") => {
                q.q = field.text().await.unwrap_or_default();
                continue;
            }
            Some("hidden") => {
                q.hidden = Some(field.text().await.unwrap_or_default());
                continue;
            }
            Some("file") => {}
            _ => continue,
        }
        let name = field.file_name().unwrap_or("").to_owned();
        if name.is_empty() {
            continue;
        }
        let shown = name.rsplit(['/', '\\']).next().unwrap_or(&name).to_owned();
        let refused = |why: String| Notice::danger(format!("{shown}: {why}"));
        match upload(&st, &name, field).await {
            Ok(NewBook::Added(_)) => added += 1,
            Ok(NewBook::Duplicate { existing_name, existing }) => {
                notices.push(refused(duplicate_words(&existing_name, &existing)));
            }
            Ok(NewBook::Invalid) => notices.push(refused("Not a valid EPUB or PDF file.".into())),
            Ok(NewBook::FingerprintTaken { existing_name }) => {
                notices.push(refused(format!("The tablet would take it for '{existing_name}'.")));
            }
            Err(e) => notices.push(refused(e.to_string())),
        }
    }
    match added {
        0 => {}
        1 => notices.insert(0, Notice::success("Uploaded 1 book.")),
        n => notices.insert(0, Notice::success(format!("Uploaded {n} books."))),
    }
    answer(&st, &q, notices).await
}

/// Why an upload of bytes that are a book already adds nothing, and what to do instead.
fn duplicate_words(name: &str, existing: &Existing) -> String {
    match existing {
        Existing::Book { removing: true, .. } => {
            format!(
                "Already in the library as '{name}', which is being removed. Undo that in Browse books, or upload again in a minute."
            )
        }
        Existing::Book { tablet_deleted: true, .. } => {
            format!(
                "Already in the library as '{name}', deleted on the tablet. Publish again in Browse books brings it back."
            )
        }
        Existing::Book { .. } => format!("Already in the library as '{name}'."),
        Existing::Tablet => format!("Already in the library as '{name}', from the tablet."),
    }
}

fn content_type(ext: &str) -> &'static str {
    if ext.eq_ignore_ascii_case("pdf") { "application/pdf" } else { "application/epub+zip" }
}

/// libreboox's copy of a book (a journalled one or one the tablet uploaded), as an attachment.
async fn file(State(st): State<AppState>, _ctx: Ctx, Path(id): Path<String>) -> Result<Response, Error> {
    let (name, ext, key) = if let Some(b) = st.store.book_by_id(&id).await? {
        let key = native_key(st.store.uid(), &b.book_id, &b.ext);
        (b.name, b.ext, key)
    } else if let Some(t) = st.store.tablet_book(&id).await? {
        (t.name, t.ext, t.oss_key)
    } else {
        return Err(not_found());
    };
    let Some((f, len, _)) = oss::open_own(&st, &key).await? else {
        return Err(not_found());
    };
    let mut res = Response::new(Body::from_stream(ReaderStream::new(f)));
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type(&ext)));
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename*=UTF-8''{}", utf8_percent_encode(&name, ATTR)))
    {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(res)
}

fn list_target(h: HxAttrs) -> HxAttrs {
    h.target("#library-books").swap("outerHTML").with("hx-include", "#lib-search, #lib-state")
}

/// Asks for a Remove (or Hide) of a journalled book; the minute tick runs it after the Undo
/// window. What holds the book is checked here: Hide is for a book a listed folder holds (it would
/// come back otherwise), Remove for one no listed folder holds; Remove of an uploaded book a
/// listed folder holds too only drops its upload.
async fn request(st: &AppState, id: &str, hide: bool, q: &ListQuery) -> Result<Response, Error> {
    let Some(b) = st.store.book_by_id(id).await? else {
        return Err(not_found());
    };
    let title = catalog::title(&b.name).to_owned();
    let in_folders = !listed_holders(st, id).await?.is_empty();
    if hide && !in_folders {
        let n = Notice::warning(format!("'{title}' is in no listed folder. Remove takes it out of the library."));
        return answer(st, q, vec![n]).await;
    }
    if !hide && in_folders {
        let folders = catalog::holder_folders(st, id).await?.join(", ");
        let uploaded = st.store.book_flags(id).await?.is_some_and(|f| f.uploaded);
        let n = if uploaded {
            st.store.set_uploaded(id, false).await?;
            done(format!(
                "Removed the upload of '{title}'. It stays in the library: WebDAV folder {folders} holds it. Hide takes it off the tablet."
            ))
        } else {
            Notice::warning(format!("WebDAV folder {folders} holds '{title}'. Hide takes it off the tablet."))
        };
        return answer(st, q, vec![n]).await;
    }
    st.store.request_book_removal(id, hide, st.store.now().saturating_mul(1000)).await?;
    let verb = if hide { "Hidden" } else { "Removed" };
    let undo = list_target(HxAttrs::post(format!("{BOOKS}/{id}/undo")));
    answer(st, q, vec![undo_notice(&format!("{verb} '{title}'"), undo)]).await
}

async fn remove(
    State(st): State<AppState>,
    _ctx: Ctx,
    Path(id): Path<String>,
    Form(q): Form<ListQuery>,
) -> Result<Response, Error> {
    request(&st, &id, false, &q).await
}

async fn hide(
    State(st): State<AppState>,
    _ctx: Ctx,
    Path(id): Path<String>,
    Form(q): Form<ListQuery>,
) -> Result<Response, Error> {
    request(&st, &id, true, &q).await
}

async fn undo(
    State(st): State<AppState>,
    _ctx: Ctx,
    Path(id): Path<String>,
    Form(q): Form<ListQuery>,
) -> Result<Response, Error> {
    if st.store.cancel_book_removal(&id).await? {
        answer(&st, &q, vec![]).await
    } else {
        answer(&st, &q, vec![Notice::warning("Undo is no longer possible.")]).await
    }
}

/// Publishes a book the tablet deleted again, as a new book.
async fn republish(
    State(st): State<AppState>,
    _ctx: Ctx,
    Path(id): Path<String>,
    Form(q): Form<ListQuery>,
) -> Result<Response, Error> {
    let Some(b) = st.store.book_by_id(&id).await? else {
        return Err(not_found());
    };
    let title = catalog::title(&b.name).to_owned();
    match republish_book(&st, &id).await? {
        Some(_) => answer(&st, &q, vec![done(format!("Published '{title}' again, as a new book."))]).await,
        None => answer(&st, &q, vec![Notice::warning(format!("'{title}' is not deleted on the tablet."))]).await,
    }
}

/// Shows a hidden book again: a check starts and publishes it as a new book.
async fn show(
    State(st): State<AppState>,
    _ctx: Ctx,
    Path(sha): Path<String>,
    Form(q): Form<ListQuery>,
) -> Result<Response, Error> {
    if !st.store.unhide(&sha).await? {
        return Err(not_found());
    }
    st.library.check_now();
    answer(&st, &q, vec![done("Shown again. Checking now; it comes back as a new book.".into())]).await
}
