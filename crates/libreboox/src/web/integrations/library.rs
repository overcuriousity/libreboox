//! Integrations, Library: the WebDAV folders whose books the mirror (`crate::library`) copies into
//! the tablet's library, how often it looks, and what it has done. Same pattern as the accounts:
//! every change answers the whole `#integrations` section; "Check now" and the status poll answer
//! only the `#library-status` fragment.

use askama::Template;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use oc_kit::OcError;
use oc_kit::ui::{Html, Notice};
use serde::Deserialize;

use super::{AddDraft, AddForm, Ctx, Draft, Error, addr, answer, client, create_account, done, new_id, not_found, utc};
use crate::app::AppState;
use crate::library::mirror::is_note;
use crate::library::writeback;
use crate::settings::{Integrations, LibraryDir, LibraryMode, dir_of, normalize_dir_path};
use crate::store::library::{InkNote, RemovalRow, WriteRow};
use crate::webdav::WebdavError;

/// What the owner is told when a folder is switched to write-back.
const WRITE_BACK_HINT: &str = "The PDFs in this folder get your handwriting as annotations. Others with access see it.";

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/integrations/library/browse", get(browse))
        .route("/integrations/library/mode-hint", get(mode_hint))
        .route("/integrations/library/picker/account", post(picker_account))
        .route("/integrations/library/dirs/batch", post(batch))
        .route("/integrations/library/dirs/{id}/mode", post(mode))
        .route("/integrations/library/dirs/{id}/subfolders", post(subfolders))
        .route("/integrations/library/dirs/{id}/remove", post(remove))
        .route("/integrations/library/interval", post(interval))
        .route("/integrations/library/check", post(check))
        .route("/integrations/library/status", get(status))
}

/// The interval form as it is shown again after a refusal.
#[derive(Default)]
pub(super) struct LibraryDraft {
    minutes: Option<String>,
}

pub(super) struct DirRow {
    pub(super) id: String,
    pub(super) label: String,
    pub(super) path: Html,
    pub(super) subfolders: bool,
    pub(super) write_back: bool,
}

/// What the Library section needs besides the status fragment.
pub(super) struct LibraryView {
    pub(super) dirs: Vec<DirRow>,
    pub(super) picker: Html,
    pub(super) minutes: String,
    pub(super) status: Html,
}

struct StatusLine {
    /// "Read only" or "Annotations go into the file".
    mode: &'static str,
    folder: String,
    path: Html,
    checked: String,
    /// A neutral note (a limit, unreadable subfolders).
    note: Option<String>,
    error: Option<String>,
}

/// One copy written back, as the owner reads it.
struct WriteLine {
    name: String,
    text: String,
    /// Shown as a problem (the write failed); everything else is neutral.
    danger: bool,
    /// What was left out of the book (a neutral note).
    note: Option<String>,
}

struct BookLine {
    name: String,
    state: String,
}

#[derive(Template)]
#[template(path = "library_status.html")]
struct StatusView {
    checking: bool,
    /// A folder's books are still being removed.
    removing: bool,
    /// The removal cannot finish now (Sync Gateway is not answering).
    waiting: bool,
    writes: Vec<WriteLine>,
    lines: Vec<StatusLine>,
    books: Vec<BookLine>,
    skipped: Vec<String>,
}

const READ_ONLY_WORDS: &str = "Read only";
const WRITE_BACK_WORDS: &str = "Annotations go into the file";

/// The left-out counts as one neutral sentence; `None` when nothing was left out.
fn left_out(n: &InkNote) -> Option<String> {
    let parts: Vec<String> =
        [(n.side_notes, "on side notes"), (n.other, "typed text or shape"), (n.unplaced, "not on a page")]
            .into_iter()
            .filter(|(n, _)| *n > 0)
            .map(|(n, what)| format!("{n} {what}"))
            .collect();
    (!parts.is_empty()).then(|| format!("Not drawn: {}.", parts.join(", ")))
}

/// How one copy written back reads.
fn write_line(w: &WriteRow, note: Option<&InkNote>) -> WriteLine {
    let (text, danger) = match w.state.as_str() {
        writeback::WRITTEN => (
            w.written_at.map_or_else(|| "Written back".to_owned(), |ms| format!("Written back {}", utc(ms / 1000))),
            false,
        ),
        writeback::CONFLICT => (writeback::CHANGED.to_owned(), false),
        writeback::WRITING => ("Writing…".to_owned(), false),
        _ => match w.error.as_deref() {
            Some(writeback::STAT_PENDING) => (writeback::STAT_PENDING.to_owned(), false),
            Some(e) => (format!("Could not write: {e}"), true),
            None => ("Could not write.".to_owned(), true),
        },
    };
    WriteLine {
        name: w.path.rsplit('/').next().unwrap_or(&w.path).to_owned(),
        text,
        danger,
        note: note.and_then(left_out),
    }
}

fn path_html(path: &str) -> Html {
    addr(&format!("/{path}"))
}

fn state_words(state: &str) -> &'static str {
    match state {
        "published" => "In library",
        "blocked" => "Not added: record already used on the tablet",
        _ => "Waiting",
    }
}

fn reason(note: &str) -> Option<&'static str> {
    match note {
        "too_large" => Some("too large"),
        "invalid" => Some("not a valid EPUB/PDF"),
        "fingerprint_taken" => Some("same fingerprint as another book"),
        _ => None,
    }
}

/// The status fragment. `checking` forces the "Checking" state (a pass was just asked for).
async fn status_html(st: &AppState, checking: bool) -> Result<Html, Error> {
    let integ = st.settings.current();
    let stored = st.store.dir_statuses().await?;
    let lines = integ
        .library
        .dirs
        .iter()
        .map(|d| {
            let s = stored.iter().find(|s| s.dir_id == d.id);
            let (note, error) = match s.and_then(|s| s.error.clone()) {
                Some(e) if is_note(&e) => (Some(e), None),
                Some(e) => (None, Some(e)),
                None => (None, None),
            };
            StatusLine {
                mode: if d.mode == LibraryMode::WriteBack { WRITE_BACK_WORDS } else { READ_ONLY_WORDS },
                folder: integ
                    .nextcloud
                    .iter()
                    .find(|a| a.id == d.account)
                    .map_or_else(String::new, |a| a.label.clone()),
                path: path_html(&d.path),
                checked: s.and_then(|s| s.checked_at).map_or_else(|| "Not checked yet".to_owned(), |ms| utc(ms / 1000)),
                note,
                error,
            }
        })
        .collect();
    let books = st
        .store
        .recent_books(20)
        .await?
        .into_iter()
        .map(|b| BookLine { name: b.name, state: state_words(&b.state).to_owned() })
        .collect();
    let mut skipped: Vec<String> = st
        .store
        .skipped_counts()
        .await?
        .into_iter()
        .filter_map(|(note, n)| reason(&note).map(|r| format!("{n} {r}")))
        .collect();
    let duplicates = st.store.duplicate_count().await?;
    if duplicates > 0 {
        skipped.push(format!("{duplicates} same content as another book"));
    }
    let blocked = st.store.blocked_count().await?;
    if blocked > 0 {
        skipped.push(format!("{blocked} record already used on the tablet"));
    }
    let removing = !st.store.removals().await?.is_empty();
    let notes = st.store.ink_notes().await?;
    let writes = st
        .store
        .library_writes()
        .await?
        .iter()
        .filter(|w| dir_of(&integ.library, &w.account, &w.path).is_some_and(|d| d.mode == LibraryMode::WriteBack))
        .map(|w| write_line(w, notes.iter().find(|(b, _)| *b == w.book_id).map(|(_, n)| n)))
        .collect();
    Ok(Html::render(&StatusView {
        checking: checking || st.library.pass_running(),
        removing,
        waiting: removing && st.library.removal_blocked(),
        writes,
        lines,
        books,
        skipped,
    }))
}

pub(super) async fn view(st: &AppState, d: LibraryDraft) -> Result<LibraryView, Error> {
    let integ = st.settings.current();
    let dirs = integ
        .library
        .dirs
        .iter()
        .map(|x| DirRow {
            id: x.id.clone(),
            label: integ
                .nextcloud
                .iter()
                .find(|a| a.id == x.account)
                .map_or_else(|| x.account.clone(), |a| a.label.clone()),
            path: path_html(&x.path),
            subfolders: x.subfolders,
            write_back: x.mode == LibraryMode::WriteBack,
        })
        .collect();
    Ok(LibraryView {
        dirs,
        picker: Html::render(&PickerView::start(&integ, None, vec![])),
        minutes: d.minutes.unwrap_or_else(|| integ.library.poll_minutes.to_string()),
        status: status_html(st, false).await?,
    })
}

// ---- The folder picker ----

/// One folder row of the picker.
struct PickRow {
    index: usize,
    /// Relative to the account root; the value the batch form sends back.
    path: Html,
    name: Html,
    /// Opens this folder; `None` for the "This folder" row.
    open: Option<String>,
    listed: bool,
}

struct Browse {
    account: String,
    label: String,
    path: Html,
    up: Option<String>,
    rows: Vec<PickRow>,
    error: Option<Html>,
}

#[derive(Template)]
#[template(path = "library_picker.html")]
struct PickerView {
    /// Accounts to browse (id, label); the first is preselected.
    accounts: Vec<(String, String)>,
    browse: Option<Browse>,
    /// Shows the inline account form (open when it holds an error).
    form: AddDraft,
    form_url: Html,
    errors: Vec<(&'static str, String)>,
}

impl PickerView {
    fn start(integ: &Integrations, form: Option<AddDraft>, errors: Vec<(&'static str, String)>) -> Self {
        let form = form.unwrap_or_default();
        Self {
            accounts: integ.nextcloud.iter().map(|a| (a.id.clone(), a.label.clone())).collect(),
            browse: None,
            form_url: addr(&form.url),
            form,
            errors,
        }
    }

    fn err(&self, name: &str) -> Option<Html> {
        self.errors.iter().find(|(n, _)| *n == name).map(|(_, m)| Html::from(Notice::danger(m.clone())))
    }
}

fn bad_request(msg: &str) -> Error {
    Error::Kit(OcError::BadRequest(msg.to_owned()))
}

/// A folder path from a request: no `.` or `..` part, no address, no control characters.
fn checked_path(raw: &str) -> Result<String, Error> {
    let bad = raw.contains("://")
        || raw.contains('\\')
        || raw.chars().any(char::is_control)
        || raw.len() > 1024
        || raw.split('/').any(|seg| seg == "." || seg == "..");
    if bad { Err(bad_request("Not a folder path.")) } else { Ok(normalize_dir_path(raw)) }
}

fn browse_href(account: &str, path: &str) -> String {
    let enc = |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
    format!("/integrations/library/browse?account={}&path={}", enc(account), enc(path))
}

/// The picker open at `path` of one account. A listing that fails is shown inside it.
async fn browse_view(st: &AppState, account_id: &str, raw_path: &str) -> Result<PickerView, Error> {
    let path = checked_path(raw_path)?;
    let a = super::account(st, account_id)?;
    let integ = st.settings.current();
    let listed = |p: &str| integ.library.dirs.iter().any(|d| d.account == a.id && d.path == p);
    let outcome = match client(st, &a).await? {
        Ok(dav) => dav.list_entries(&path).await.map(|(_, dirs)| dirs).map_err(|e: WebdavError| e.to_string()),
        Err(why) => Err(why),
    };
    let (mut names, error) = match outcome {
        Ok(dirs) => {
            st.accounts.record(&a.id, (st.store.clock)(), Ok(()));
            (dirs, None)
        }
        Err(why) => (vec![], Some(Html::from(Notice::danger(why)))),
    };
    let leaf = |p: &str| p.rsplit('/').next().unwrap_or(p).to_owned();
    names.retain(|p| !leaf(p).starts_with('.'));
    names.sort_by_cached_key(|p| (leaf(p).to_lowercase(), leaf(p)));
    let mut rows = vec![PickRow {
        index: 0,
        path: addr(&path),
        name: addr(if path.is_empty() { "This folder (everything)" } else { "This folder" }),
        open: None,
        listed: listed(&path),
    }];
    rows.extend(names.iter().enumerate().map(|(i, p)| PickRow {
        index: i + 1,
        path: addr(p),
        name: addr(&leaf(p)),
        open: Some(browse_href(&a.id, p)),
        listed: listed(p),
    }));
    let up = (!path.is_empty()).then(|| browse_href(&a.id, path.rsplit_once('/').map_or("", |(p, _)| p)));
    Ok(PickerView {
        accounts: vec![],
        browse: Some(Browse { account: a.id, label: a.label, path: addr(&format!("/{path}")), up, rows, error }),
        form: AddDraft::default(),
        form_url: Html::raw(String::new()),
        errors: vec![],
    })
}

#[derive(Deserialize)]
struct BrowseQuery {
    #[serde(default)]
    account: String,
    #[serde(default)]
    path: String,
}

async fn browse(State(st): State<AppState>, _ctx: Ctx, Query(q): Query<BrowseQuery>) -> Result<Response, Error> {
    Ok(Html::render(&browse_view(&st, &q.account, &q.path).await?).into_response())
}

/// Adds a WebDAV account from the picker and opens the picker at its root.
async fn picker_account(State(st): State<AppState>, _ctx: Ctx, Form(f): Form<AddForm>) -> Result<Response, Error> {
    match create_account(&st, f).await? {
        Ok(a) => Ok(Html::render(&browse_view(&st, &a.id, "").await?).into_response()),
        Err(d) => Ok(Html::render(&PickerView::start(&st.settings.current(), Some(d.add), d.errors)).into_response()),
    }
}

/// The hint under a row's mode select, as the select changes.
async fn mode_hint(_ctx: Ctx, Query(q): Query<Vec<(String, String)>>) -> Html {
    let write_back = q.iter().any(|(k, v)| k == "mode[]" && v == "write_back");
    Html::raw(if write_back { WRITE_BACK_HINT.to_owned() } else { String::new() })
}

fn parse_mode(s: &str) -> Result<LibraryMode, Error> {
    match s {
        "read_only" => Ok(LibraryMode::ReadOnly),
        "write_back" => Ok(LibraryMode::WriteBack),
        _ => Err(bad_request("Unknown mode.")),
    }
}

/// The ticked rows: `path[]` and `mode[]` hold every row, `pick[]` and `subfolders[]` the row
/// numbers that are ticked.
async fn batch(State(st): State<AppState>, _ctx: Ctx, body: Bytes) -> Result<Response, Error> {
    let (mut account, mut paths, mut modes) = (String::new(), vec![], vec![]);
    let (mut pick, mut subs) = (vec![], vec![]);
    let index = |v: &str| v.parse::<usize>().map_err(|_| bad_request("Not a row number."));
    for (k, v) in url::form_urlencoded::parse(&body) {
        match k.as_ref() {
            "account" => account = v.into_owned(),
            "path[]" => paths.push(v.into_owned()),
            "mode[]" => modes.push(v.into_owned()),
            "pick[]" => pick.push(index(&v)?),
            "subfolders[]" => subs.push(index(&v)?),
            _ => {}
        }
    }
    super::account(&st, &account)?;
    let mut wanted: Vec<LibraryDir> = vec![];
    for i in pick {
        let raw = paths.get(i).ok_or_else(|| bad_request("Not a row number."))?;
        let path = checked_path(raw)?;
        let mode = parse_mode(modes.get(i).map_or("read_only", String::as_str))?;
        if !wanted.iter().any(|d| d.path == path) {
            wanted.push(LibraryDir {
                id: String::new(),
                account: account.clone(),
                path,
                subfolders: subs.contains(&i),
                mode,
            });
        }
    }
    if wanted.is_empty() {
        return answer(&st, Draft::default(), vec![Notice::warning("Tick at least one folder.")]).await;
    }
    let fresh =
        |i: &Integrations, d: &LibraryDir| !i.library.dirs.iter().any(|o| o.account == d.account && o.path == d.path);
    wanted.retain(|d| fresh(&st.settings.current(), d));
    let count = wanted.len();
    if count == 0 {
        return answer(&st, Draft::default(), vec![Notice::info("Already listed.")]).await;
    }
    let result = st
        .settings
        .update(&st.store, move |i| {
            for d in wanted {
                if !fresh(i, &d) {
                    continue;
                }
                let mut id = new_id();
                while i.library.dirs.iter().any(|o| o.id == id) {
                    id = new_id();
                }
                i.library.dirs.push(LibraryDir { id, ..d });
            }
        })
        .await;
    match result {
        Ok(()) => {
            let text = if count == 1 { "Added 1 folder.".to_owned() } else { format!("Added {count} folders.") };
            answer(&st, Draft::default(), vec![done(text)]).await
        }
        Err(e) => {
            let d = Draft::default().refused(e)?;
            answer(&st, d, vec![]).await
        }
    }
}

#[derive(Deserialize, Default)]
struct ModeForm {
    #[serde(default)]
    mode: String,
}

async fn mode(
    State(st): State<AppState>,
    _ctx: Ctx,
    Path(id): Path<String>,
    Form(f): Form<ModeForm>,
) -> Result<Response, Error> {
    if !st.settings.current().library.dirs.iter().any(|d| d.id == id) {
        return Err(not_found());
    }
    let mode = parse_mode(&f.mode)?;
    st.settings
        .update(&st.store, |i| {
            if let Some(d) = i.library.dirs.iter_mut().find(|d| d.id == id) {
                d.mode = mode;
            }
        })
        .await?;
    answer(&st, Draft::default(), vec![]).await
}

#[derive(Deserialize, Default)]
struct ToggleForm {
    #[serde(default)]
    subfolders: Option<String>,
}

async fn subfolders(
    State(st): State<AppState>,
    _ctx: Ctx,
    Path(id): Path<String>,
    Form(f): Form<ToggleForm>,
) -> Result<Response, Error> {
    if !st.settings.current().library.dirs.iter().any(|d| d.id == id) {
        return Err(not_found());
    }
    let on = f.subfolders.is_some();
    st.settings
        .update(&st.store, |i| {
            if let Some(d) = i.library.dirs.iter_mut().find(|d| d.id == id) {
                d.subfolders = on;
            }
        })
        .await?;
    answer(&st, Draft::default(), vec![]).await
}

#[derive(Deserialize, Default)]
struct RemoveForm {
    /// `keep` (also when missing) or `remove`.
    #[serde(default)]
    books: Option<String>,
}

/// Removes a folder. With `books=remove` its books are queued for removal (`library::removal`, run
/// by the mirror's minute tick); the folder leaves the settings first, so the removal never sees it
/// still listed.
async fn remove(
    State(st): State<AppState>,
    _ctx: Ctx,
    Path(id): Path<String>,
    Form(f): Form<RemoveForm>,
) -> Result<Response, Error> {
    let with_books = match f.books.as_deref() {
        None | Some("keep") => false,
        Some("remove") => true,
        Some(_) => return Err(bad_request("Unknown choice.")),
    };
    let integ = st.settings.current();
    let dir = integ.library.dirs.iter().find(|d| d.id == id).cloned().ok_or_else(not_found)?;
    st.settings.update(&st.store, |i| i.library.dirs.retain(|d| d.id != id)).await?;
    let label = integ.nextcloud.iter().find(|a| a.id == dir.account).map_or(dir.account.as_str(), |a| a.label.as_str());
    let text = if with_books {
        let row = RemovalRow {
            id: dir.id.clone(),
            account: dir.account.clone(),
            path: dir.path.clone(),
            subfolders: dir.subfolders,
            requested_at: st.store.now().saturating_mul(1000),
        };
        st.store.insert_removal(&row).await?;
        format!("Removed '{label} · /{}'. Its books leave the tablet's Library within a minute or two.", dir.path)
    } else {
        format!("Removed '{label} · /{}'. Books already in the library stay there.", dir.path)
    };
    answer(&st, Draft::default(), vec![done(text)]).await
}

#[derive(Deserialize)]
struct IntervalForm {
    #[serde(default)]
    minutes: String,
}

async fn interval(State(st): State<AppState>, _ctx: Ctx, Form(f): Form<IntervalForm>) -> Result<Response, Error> {
    let draft = |minutes: String| Draft { library: LibraryDraft { minutes: Some(minutes) }, ..Draft::default() };
    let text = f.minutes.trim().to_owned();
    // Anything that is not a number is out of range as well.
    let minutes = text.parse::<u32>().unwrap_or(0);
    match st.settings.update(&st.store, |i| i.library.poll_minutes = minutes).await {
        Ok(()) => {
            st.library.reschedule();
            answer(&st, Draft::default(), vec![done("Saved.".into())]).await
        }
        Err(e) => answer(&st, draft(text).refused(e)?, vec![]).await,
    }
}

async fn check(State(st): State<AppState>, _ctx: Ctx) -> Result<Response, Error> {
    st.library.check_now();
    Ok(status_html(&st, true).await?.into_response())
}

async fn status(State(st): State<AppState>, _ctx: Ctx) -> Result<Response, Error> {
    Ok(status_html(&st, false).await?.into_response())
}
