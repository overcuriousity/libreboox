//! Integrations, Library: the WebDAV folders whose books the mirror (`crate::library`) copies into
//! the tablet's library, how often it looks, and what it has done. Same pattern as the accounts:
//! most changes answer the whole `#integrations` section; a listed folder's mode and subfolders
//! answer the folder list (`#library-dirs`) and the status out of band, so the picker keeps its
//! state; "Check now" and the status poll answer only the `#library-status` fragment.

use askama::Template;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderName, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use oc_kit::OcError;
use oc_kit::ui::{Html, HxAttrs, Notice, TypedConfirm};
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
        .route("/integrations/library/picker", get(picker))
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

/// The interval form as it is shown again after a refusal, and the picker when it is not at its
/// start.
#[derive(Default)]
pub(super) struct LibraryDraft {
    minutes: Option<String>,
    picker: Option<Html>,
}

pub(super) struct DirRow {
    pub(super) id: String,
    pub(super) label: String,
    pub(super) path: Html,
    pub(super) subfolders: bool,
    pub(super) write_back: bool,
    /// Its last check ([`DirStateView`]).
    pub(super) state: Html,
    /// The dialog that removes it with its books, after its name is typed (INT-02).
    pub(super) purge: TypedConfirm,
}

/// The listed folders (`#library-dirs`).
#[derive(Template)]
#[template(path = "library_dirs.html")]
struct DirsView {
    dirs: Vec<DirRow>,
    /// Without an account the folders wait for one.
    has_accounts: bool,
}

/// A folder's last check, inside its card (`#lib-dir-state-{id}`). The status answers bring it
/// along out of band, so a check shows in the card without redrawing the list.
#[derive(Template)]
#[template(path = "library_dir_state.html")]
struct DirStateView {
    id: String,
    oob: bool,
    /// "Checked …" or "Not checked yet".
    checked: String,
    /// A neutral note (a limit, unreadable subfolders).
    note: Option<String>,
    error: Option<String>,
}

/// Where the status fragment goes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    /// Inside the page or the Integrations section.
    Page,
    /// The answer to Check now and the poll: the folder cards' lines come along out of band.
    Answer,
    /// Out of band beside the folder list, which carries the lines itself.
    Oob,
}

/// What the Library section needs: the folder list, the picker and the status fragments.
pub(super) struct LibraryView {
    pub(super) dirs: Html,
    pub(super) picker: Html,
    pub(super) minutes: String,
    pub(super) status: Html,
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
    /// Sent along with another fragment (`hx-swap-oob`).
    oob: bool,
    checking: bool,
    /// A folder's books are still being removed.
    removing: bool,
    /// Why the removal cannot finish now.
    waiting: Option<String>,
    writes: Vec<WriteLine>,
    books: Vec<BookLine>,
    skipped: Vec<String>,
}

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

/// How one copy written back reads. `now` in Unix ms: a copy waiting to be tried again says when.
fn write_line(w: &WriteRow, note: Option<&InkNote>, now: i64) -> WriteLine {
    let (text, danger) = match w.state.as_str() {
        writeback::WRITTEN => (
            w.written_at.map_or_else(|| "Written back".to_owned(), |ms| format!("Written back {}", utc(ms / 1000))),
            false,
        ),
        writeback::CONFLICT => (writeback::CHANGED.to_owned(), false),
        writeback::WRITING => ("Writing…".to_owned(), false),
        _ => match w.error.as_deref() {
            Some(writeback::STAT_PENDING) => (writeback::STAT_PENDING.to_owned(), false),
            Some(e) => match w.retry_at.filter(|t| *t > now) {
                Some(t) => (format!("Could not write: {e} Next try {}.", utc(t / 1000)), true),
                None => (format!("Could not write: {e}"), true),
            },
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

/// Each listed folder's last check, by folder id.
async fn dir_states(st: &AppState, integ: &Integrations, oob: bool) -> Result<Vec<(String, Html)>, Error> {
    let stored = st.store.dir_statuses().await?;
    Ok(integ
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
            let checked = s
                .and_then(|s| s.checked_at)
                .map_or_else(|| "Not checked yet".to_owned(), |ms| format!("Checked {}", utc(ms / 1000)));
            (d.id.clone(), Html::render(&DirStateView { id: d.id.clone(), oob, checked, note, error }))
        })
        .collect())
}

/// The status fragment. `checking` forces the "Checking" state (a pass was just asked for).
async fn status_html(st: &AppState, checking: bool, part: Part) -> Result<Html, Error> {
    let integ = st.settings.current();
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
    let now = st.store.now().saturating_mul(1000);
    let writes = st
        .store
        .library_writes()
        .await?
        .iter()
        .filter(|w| dir_of(&integ.library, &w.account, &w.path).is_some_and(|d| d.mode == LibraryMode::WriteBack))
        .map(|w| write_line(w, notes.iter().find(|(b, _)| *b == w.book_id).map(|(_, n)| n), now))
        .collect();
    let status = Html::render(&StatusView {
        oob: part == Part::Oob,
        checking: checking || st.library.checking(),
        removing,
        waiting: removing.then(|| st.library.removal_wait()).flatten(),
        writes,
        books,
        skipped,
    });
    if part != Part::Answer {
        return Ok(status);
    }
    let states = dir_states(st, &integ, true).await?;
    Ok(Html::join(std::iter::once(status).chain(states.into_iter().map(|(_, h)| h))))
}

/// What is typed to remove a folder with its books: its last path segment, or the account's label
/// for the account's root.
fn purge_name(path: &str, label: &str) -> String {
    path.rsplit('/').find(|p| !p.is_empty()).unwrap_or(label).to_owned()
}

/// The listed folders as their fragment.
async fn dirs_html(st: &AppState, integ: &Integrations) -> Result<Html, Error> {
    let mut states = dir_states(st, integ, false).await?;
    let dirs = integ
        .library
        .dirs
        .iter()
        .map(|x| {
            let label = integ
                .nextcloud
                .iter()
                .find(|a| a.id == x.account)
                .map_or_else(|| x.account.clone(), |a| a.label.clone());
            let state = states.iter().position(|(id, _)| *id == x.id).map(|i| states.swap_remove(i).1);
            DirRow {
                id: x.id.clone(),
                purge: TypedConfirm {
                    id: format!("lib-purge-{}", x.id),
                    title: "Remove folder and its books".into(),
                    text: "Its books disappear from the tablet's Library and their annotations are deleted. \
                           This cannot be undone. Nothing is deleted on the WebDAV server."
                        .into(),
                    name_to_type: purge_name(&x.path, &label),
                    action_label: "Remove folder and its books".into(),
                    post: HxAttrs::post(format!("/integrations/library/dirs/{}/remove", x.id))
                        .vals(r#"{"books":"remove"}"#)
                        .target(format!("#lib-purge-{}-error", x.id))
                        .swap("innerHTML"),
                },
                label,
                path: path_html(&x.path),
                subfolders: x.subfolders,
                write_back: x.mode == LibraryMode::WriteBack,
                state: state.unwrap_or_else(|| Html::raw("")),
            }
        })
        .collect();
    Ok(Html::render(&DirsView { dirs, has_accounts: !integ.nextcloud.is_empty() }))
}

/// The Library section. A folder the settings refused (`errors`, input `library-dir`) is reported
/// in the picker.
pub(super) async fn view(
    st: &AppState,
    d: LibraryDraft,
    errors: &[(&'static str, String)],
) -> Result<LibraryView, Error> {
    let integ = st.settings.current();
    let refused: Vec<_> = errors.iter().filter(|(n, _)| *n == "library-dir").cloned().collect();
    Ok(LibraryView {
        dirs: dirs_html(st, &integ).await?,
        picker: d.picker.unwrap_or_else(|| Html::render(&PickerView::start(&integ, None, refused, false))),
        minutes: d.minutes.unwrap_or_else(|| integ.library.poll_minutes.to_string()),
        status: status_html(st, false, Part::Page).await?,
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
    /// The inline account form's values.
    form: AddDraft,
    form_url: Html,
    /// The account form is open: no account yet, the form was refused, or the owner asked for it.
    form_open: bool,
    /// The account form's first field takes the focus (the owner asked for the form).
    focus: bool,
    errors: Vec<(&'static str, String)>,
}

impl PickerView {
    /// The picker at its start: account choice, and the account form. `focus` opens the form and
    /// puts the cursor in it.
    fn start(integ: &Integrations, form: Option<AddDraft>, errors: Vec<(&'static str, String)>, focus: bool) -> Self {
        let form = form.unwrap_or_default();
        let form_open = focus || integ.nextcloud.is_empty() || errors.iter().any(|(n, _)| *n != "library-dir");
        Self {
            accounts: integ.nextcloud.iter().map(|a| (a.id.clone(), a.label.clone())).collect(),
            browse: None,
            form_url: addr(&form.url),
            form,
            form_open,
            focus,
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
    let mut rows =
        vec![PickRow { index: 0, path: addr(&path), name: addr("This folder"), open: None, listed: listed(&path) }];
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
        form_open: false,
        focus: false,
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

#[derive(Deserialize)]
struct PickerQuery {
    /// Opens the account form, as the WebDAV section's Add account does.
    #[serde(default)]
    new: Option<String>,
}

/// The picker at its start, as Cancel leaves a browse and Add account opens the account form.
async fn picker(State(st): State<AppState>, _ctx: Ctx, Query(q): Query<PickerQuery>) -> Html {
    Html::render(&PickerView::start(&st.settings.current(), None, vec![], q.new.is_some()))
}

/// Adds a WebDAV account (the page's only way to add one) and answers the whole section, with the
/// picker open at the new account's root. A refusal answers the picker with the form.
async fn picker_account(State(st): State<AppState>, _ctx: Ctx, Form(f): Form<AddForm>) -> Result<Response, Error> {
    match create_account(&st, f).await? {
        Ok(a) => {
            let picker = Html::render(&browse_view(&st, &a.id, "").await?);
            let d =
                Draft { library: LibraryDraft { picker: Some(picker), ..LibraryDraft::default() }, ..Draft::default() };
            Ok(whole_section(answer(&st, d, vec![done(format!("Added '{}'", a.label))]).await?))
        }
        Err(d) => {
            Ok(Html::render(&PickerView::start(&st.settings.current(), Some(d.add), d.errors, false)).into_response())
        }
    }
}

/// Sends an answer of the whole section to `#integrations`, whatever the request targeted.
fn whole_section(mut res: Response) -> Response {
    let h = res.headers_mut();
    h.insert(HeaderName::from_static("hx-retarget"), axum::http::HeaderValue::from_static("#integrations"));
    h.insert(HeaderName::from_static("hx-reswap"), axum::http::HeaderValue::from_static("outerHTML"));
    res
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
    dirs_answer(&st).await
}

/// The folder list, and the status out of band (it shows each folder's mode).
async fn dirs_answer(st: &AppState) -> Result<Response, Error> {
    let status = status_html(st, false, Part::Oob).await?;
    Ok(Html::join([dirs_html(st, &st.settings.current()).await?, status]).into_response())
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
    dirs_answer(&st).await
}

#[derive(Deserialize, Default)]
struct RemoveForm {
    /// `keep` (also when missing) or `remove`.
    #[serde(default)]
    books: Option<String>,
    /// With `remove`: the folder's name as typed in the dialog (INT-02).
    #[serde(default)]
    name: String,
}

/// Removes a folder. With `books=remove` (and its name typed) its books are queued for removal
/// (`library::removal`, run by the mirror's minute tick); the folder leaves the settings first, so
/// the removal never sees it still listed.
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
    let label = integ.nextcloud.iter().find(|a| a.id == dir.account).map_or(dir.account.as_str(), |a| a.label.as_str());
    let name = purge_name(&dir.path, label);
    if with_books && f.name != name {
        let notice = Notice::danger(format!("Type {name} to confirm."));
        return Ok((StatusCode::UNPROCESSABLE_ENTITY, Html::from(notice)).into_response());
    }
    st.settings.update(&st.store, |i| i.library.dirs.retain(|d| d.id != id)).await?;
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
    // The dialog with the typed name posts to its error line; the folder is gone, so the section
    // is answered.
    Ok(whole_section(answer(&st, Draft::default(), vec![done(text)]).await?))
}

#[derive(Deserialize)]
struct IntervalForm {
    #[serde(default)]
    minutes: String,
}

async fn interval(State(st): State<AppState>, _ctx: Ctx, Form(f): Form<IntervalForm>) -> Result<Response, Error> {
    let draft = |minutes: String| Draft {
        library: LibraryDraft { minutes: Some(minutes), ..LibraryDraft::default() },
        ..Draft::default()
    };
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

/// Runs a pass now. Copies waiting after a failed or refused write are tried at the next minute too.
async fn check(State(st): State<AppState>, _ctx: Ctx) -> Result<Response, Error> {
    st.store.retry_writes_now(None).await?;
    st.library.check_now();
    Ok(status_html(&st, true, Part::Answer).await?.into_response())
}

async fn status(State(st): State<AppState>, _ctx: Ctx) -> Result<Response, Error> {
    Ok(status_html(&st, false, Part::Answer).await?.into_response())
}
