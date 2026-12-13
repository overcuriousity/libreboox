//! Integrations → Library, Import from WebDAV: the WebDAV folders whose books the mirror
//! (`crate::library`) copies into the tablet's library, how often it looks, and what it has done.
//! Same pattern as the accounts: most changes answer the whole page (`#integrations`); a listed
//! folder's subfolders answer the folder list (`#library-dirs`) and the status out of band, so the
//! picker keeps its state; "Check now" and the status poll answer only the `#library-status`
//! fragment. The books list is `super::books`.

use askama::Template;
use axum::body::Bytes;
use axum::extract::{Path, State};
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
use crate::settings::{Integrations, LibraryDir, normalize_dir_path};
use crate::store::library::RemovalRow;
use crate::webdav::WebdavError;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/integrations/library/browse", get(picker))
        .route("/integrations/library/picker", get(picker))
        .route("/integrations/library/picker/account", post(picker_account))
        .route("/integrations/library/dirs/batch", post(batch))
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

impl LibraryDraft {
    /// The interval dialog shows a refused value.
    fn interval_refused(&self) -> bool {
        self.minutes.is_some()
    }
}

pub(super) struct DirRow {
    pub(super) id: String,
    /// The folder's last path segment, or the account's label for its root.
    pub(super) name: String,
    pub(super) label: String,
    pub(super) path: Html,
    pub(super) subfolders: bool,
    pub(super) books: i64,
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

/// What the Library page needs: the books list, the folder list, the picker, the account form and
/// the status fragments.
pub(super) struct LibraryView {
    pub(super) books: Html,
    pub(super) dirs: Html,
    pub(super) picker: Html,
    /// The picker dialog opens with the page (after an account was added, or a batch refused).
    pub(super) picker_open: bool,
    pub(super) account_form: Html,
    pub(super) minutes: String,
    /// The interval dialog is shown open (its value was refused).
    pub(super) interval_open: bool,
    pub(super) status: Html,
}

#[derive(Template)]
#[template(path = "library_status.html")]
struct StatusView {
    /// Sent along with another fragment (`hx-swap-oob`).
    oob: bool,
    checking: bool,
    /// "Checked …" or "Not checked yet".
    checked: String,
    minutes: u32,
    /// A folder's books are still being removed.
    removing: bool,
    /// Why the removal cannot finish now.
    waiting: Option<String>,
}

/// The form that adds a WebDAV account, in the page's `lib-account` dialog.
#[derive(Template)]
#[template(path = "library_account.html")]
pub(super) struct AccountFormView {
    form: AddDraft,
    form_url: Html,
    errors: Vec<(&'static str, String)>,
}

impl AccountFormView {
    pub(super) fn new(form: Option<AddDraft>, errors: Vec<(&'static str, String)>) -> Self {
        let form = form.unwrap_or_default();
        Self { form_url: addr(&form.url), form, errors }
    }

    fn err(&self, name: &str) -> Option<Html> {
        self.errors.iter().find(|(n, _)| *n == name).map(|(_, m)| Html::from(Notice::danger(m.clone())))
    }
}

fn path_html(path: &str) -> Html {
    addr(&format!("/{path}"))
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

/// Today's one-line summary of the WebDAV files that are not books (shown under the books list).
pub(super) async fn skipped(st: &AppState) -> Result<Vec<String>, Error> {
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
    Ok(skipped)
}

/// The status fragment: the last check, the interval, Check now, waiting removals. `checking`
/// forces the "Checking" state (a pass was just asked for).
async fn status_html(st: &AppState, checking: bool, part: Part) -> Result<Html, Error> {
    let integ = st.settings.current();
    let listed = |id: &str| integ.library.dirs.iter().any(|d| d.id == id);
    let last =
        st.store.dir_statuses().await?.into_iter().filter(|s| listed(&s.dir_id)).filter_map(|s| s.checked_at).max();
    let removing = !st.store.removals().await?.is_empty();
    let status = Html::render(&StatusView {
        oob: part == Part::Oob,
        checking: checking || st.library.checking(),
        checked: last.map_or_else(|| "Not checked yet".to_owned(), |ms| format!("Checked {}", utc(ms / 1000))),
        minutes: integ.library.poll_minutes,
        removing,
        waiting: removing.then(|| st.library.removal_wait()).flatten(),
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
                name: purge_name(&x.path, &label),
                books: 0,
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
                state: state.unwrap_or_else(|| Html::raw("")),
            }
        })
        .collect::<Vec<DirRow>>();
    let mut dirs = dirs;
    for d in &mut dirs {
        if let Some(x) = integ.library.dirs.iter().find(|x| x.id == d.id) {
            d.books = st.store.folder_book_count(&x.account, &x.path).await?;
        }
    }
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
        books: super::books::list_html(st, &super::books::ListQuery::default()).await?,
        dirs: dirs_html(st, &integ).await?,
        interval_open: d.interval_refused(),
        picker_open: d.picker.is_some() || !refused.is_empty(),
        picker: d.picker.unwrap_or_else(|| Html::render(&PickerView::start(&integ, refused))),
        account_form: Html::render(&AccountFormView::new(None, vec![])),
        minutes: d.minutes.unwrap_or_else(|| integ.library.poll_minutes.to_string()),
        status: status_html(st, false, Part::Page).await?,
    })
}

// ---- The folder picker ----

/// One folder row of the picker: the current folder ("This folder") or one subfolder.
struct PickRow {
    /// The `sel[]` value (`account` LF `path`), escaped for an attribute.
    value: Html,
    name: Html,
    /// Opens this folder; `None` for the "This folder" row.
    open: Option<String>,
    listed: bool,
    checked: bool,
}

/// One step of the folder path: the account's root, then each folder.
struct Crumb {
    name: Html,
    href: String,
}

/// A ticked folder in the tray, and the request that unticks it.
struct Chip {
    label: String,
    drop: String,
}

struct Browse {
    account: String,
    path: Html,
    crumbs: Vec<Crumb>,
    rows: Vec<PickRow>,
    /// Ticks made at other levels or accounts, carried as hidden `sel[]` inputs.
    carried: Vec<Html>,
    error: Option<Html>,
}

#[derive(Template)]
#[template(path = "library_picker.html")]
struct PickerView {
    /// Accounts to browse (id, label, shown now).
    accounts: Vec<(String, String, bool)>,
    browse: Option<Browse>,
    chips: Vec<Chip>,
    subfolders: bool,
    errors: Vec<(&'static str, String)>,
}

impl PickerView {
    /// The picker before it browses: the account choice (and a refused batch's message).
    fn start(integ: &Integrations, errors: Vec<(&'static str, String)>) -> Self {
        Self {
            accounts: integ
                .nextcloud
                .iter()
                .enumerate()
                .map(|(i, a)| (a.id.clone(), a.label.clone(), i == 0))
                .collect(),
            browse: None,
            chips: vec![],
            subfolders: false,
            errors,
        }
    }

    fn err(&self, name: &str) -> Option<Html> {
        self.errors.iter().find(|(n, _)| *n == name).map(|(_, m)| Html::from(Notice::danger(m.clone())))
    }
}

/// A ticked folder: account id and normalized path.
#[derive(Clone, PartialEq, Eq)]
struct Sel {
    account: String,
    path: String,
}

impl Sel {
    /// From a `sel[]` value: account, a line feed, the path.
    fn parse(v: &str) -> Result<Self, Error> {
        let (account, path) = v.split_once('\n').ok_or_else(|| bad_request("Not a folder choice."))?;
        Ok(Self { account: account.to_owned(), path: checked_path(path)? })
    }

    fn value(&self) -> String {
        format!("{}\n{}", self.account, self.path)
    }

    /// The value escaped for an attribute (the line feed as `&#10;`).
    fn attr(&self) -> Html {
        Html::raw(format!("{}&#10;{}", addr(&self.account), addr(&self.path)))
    }
}

fn enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

/// The picker request for the folder `to`; the form brings account and ticks along.
fn to_href(path: &str) -> String {
    format!("{PICKER}?to={}", enc(path))
}

const PICKER: &str = "/integrations/library/picker";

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

/// The picker open at `path` of one account, with the ticks `sel`. A listing that fails is shown
/// inside it.
async fn browse_view(
    st: &AppState,
    account_id: &str,
    raw_path: &str,
    sel: Vec<Sel>,
    subfolders: bool,
) -> Result<PickerView, Error> {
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
    let here = |p: &str| Sel { account: a.id.clone(), path: p.to_owned() };
    let row = |p: &str, name: &str, open: Option<String>| {
        let s = here(p);
        PickRow { value: s.attr(), checked: sel.contains(&s), name: addr(name), open, listed: listed(p) }
    };
    let mut rows = vec![row(&path, "This folder", None)];
    rows.extend(names.iter().map(|p| row(p, &leaf(p), Some(to_href(p)))));
    let shown: Vec<Sel> = std::iter::once(path.clone()).chain(names.iter().cloned()).map(|p| here(&p)).collect();
    let carried = sel.iter().filter(|s| !shown.contains(s)).map(Sel::attr).collect();
    let mut crumbs = vec![Crumb { name: addr(&a.label), href: to_href("") }];
    let mut at = String::new();
    for seg in path.split('/').filter(|s| !s.is_empty()) {
        if !at.is_empty() {
            at.push('/');
        }
        at.push_str(seg);
        crumbs.push(Crumb { name: addr(seg), href: to_href(&at) });
    }
    let several = sel.iter().any(|s| s.account != a.id);
    let label = |id: &str| integ.nextcloud.iter().find(|x| x.id == id).map_or(id, |x| x.label.as_str()).to_owned();
    let chips = sel
        .iter()
        .map(|s| Chip {
            label: if several { format!("{} · /{}", label(&s.account), s.path) } else { format!("/{}", s.path) },
            drop: format!("{PICKER}?drop={}", enc(&s.value())),
        })
        .collect();
    Ok(PickerView {
        accounts: integ.nextcloud.iter().map(|x| (x.id.clone(), x.label.clone(), x.id == a.id)).collect(),
        browse: Some(Browse { account: a.id.clone(), path: addr(&path), crumbs, rows, carried, error }),
        chips,
        subfolders,
        errors: vec![],
    })
}

/// The picker: `account` and `path` (or `to`, the folder to open), the ticks `sel[]` less `drop`,
/// and Include subfolders. Without an account given, the first one's root.
async fn picker(State(st): State<AppState>, _ctx: Ctx, uri: axum::http::Uri) -> Result<Response, Error> {
    let (mut account, mut path, mut to, mut drop) = (None, String::new(), None, None);
    let (mut sel, mut subfolders) = (Vec::<Sel>::new(), false);
    for (k, v) in url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes()) {
        match k.as_ref() {
            "account" => account = Some(v.into_owned()),
            "path" => path = v.into_owned(),
            "to" => to = Some(v.into_owned()),
            "drop" => drop = Some(v.into_owned()),
            "sel[]" => {
                let s = Sel::parse(&v)?;
                if !sel.contains(&s) {
                    sel.push(s);
                }
            }
            "subfolders" => subfolders = v == "on",
            _ => {}
        }
    }
    if let Some(d) = drop {
        let d = Sel::parse(&d)?;
        sel.retain(|s| *s != d);
    }
    let integ = st.settings.current();
    let Some(account) = account.or_else(|| integ.nextcloud.first().map(|a| a.id.clone())) else {
        return Ok(Html::render(&PickerView::start(&integ, vec![])).into_response());
    };
    let path = to.unwrap_or(path);
    Ok(Html::render(&browse_view(&st, &account, &path, sel, subfolders).await?).into_response())
}

/// Adds a WebDAV account (the page's only way to add one) and answers the whole page, with the
/// picker open at the new account's root. A refusal answers the form again (422, so its dialog
/// stays open).
async fn picker_account(State(st): State<AppState>, _ctx: Ctx, Form(f): Form<AddForm>) -> Result<Response, Error> {
    match create_account(&st, f).await? {
        Ok(a) => {
            let picker = Html::render(&browse_view(&st, &a.id, "", vec![], false).await?);
            let d =
                Draft { library: LibraryDraft { picker: Some(picker), ..LibraryDraft::default() }, ..Draft::default() };
            Ok(whole_section(answer(&st, d, vec![done(format!("Added '{}'", a.label))]).await?))
        }
        Err(d) => Ok((StatusCode::UNPROCESSABLE_ENTITY, Html::render(&AccountFormView::new(Some(d.add), d.errors)))
            .into_response()),
    }
}

/// Sends an answer of the whole section to `#integrations`, whatever the request targeted.
fn whole_section(mut res: Response) -> Response {
    let h = res.headers_mut();
    h.insert(HeaderName::from_static("hx-retarget"), axum::http::HeaderValue::from_static("#integrations"));
    h.insert(HeaderName::from_static("hx-reswap"), axum::http::HeaderValue::from_static("outerHTML"));
    res
}

/// Adds the ticked folders (`sel[]`: account, a line feed, the path), each with Include subfolders
/// as `subfolders` says.
async fn batch(State(st): State<AppState>, _ctx: Ctx, body: Bytes) -> Result<Response, Error> {
    let (mut sel, mut subfolders) = (Vec::<Sel>::new(), false);
    for (k, v) in url::form_urlencoded::parse(&body) {
        match k.as_ref() {
            "sel[]" => {
                let s = Sel::parse(&v)?;
                if !sel.contains(&s) {
                    sel.push(s);
                }
            }
            "subfolders" => subfolders = v == "on",
            _ => {}
        }
    }
    for s in &sel {
        super::account(&st, &s.account)?;
    }
    let mut wanted: Vec<LibraryDir> = sel
        .into_iter()
        .map(|s| LibraryDir { id: String::new(), account: s.account, path: s.path, subfolders })
        .collect();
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

/// The folder list, and the status out of band.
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

/// Runs a pass now.
async fn check(State(st): State<AppState>, _ctx: Ctx) -> Result<Response, Error> {
    st.library.check_now();
    Ok(status_html(&st, true, Part::Answer).await?.into_response())
}

/// The status poll. Once the check is over, the books list is asked to reload (`lb-books`).
async fn status(State(st): State<AppState>, _ctx: Ctx) -> Result<Response, Error> {
    let mut res = status_html(&st, false, Part::Answer).await?.into_response();
    if !st.library.checking() {
        res.headers_mut()
            .insert(HeaderName::from_static("hx-trigger"), axum::http::HeaderValue::from_static("lb-books"));
    }
    Ok(res)
}
