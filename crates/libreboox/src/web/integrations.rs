//! Integrations: the overview (`/integrations`, one line per area: Library, Notes (no page),
//! Templates, AI, Tablet) and the Library page (`/integrations/library`): WebDAV accounts and the library folders.
//! Accounts are added in one place, the Library picker's form (`library::picker_account`); the
//! WebDAV section lists them and opens that form. Templates, AI and Tablet have their own modules.
//!
//! App passwords are written to the secret table and never rendered, logged or echoed back.
//! Account state (working, failing) lives in memory only, so it reads "Not tested" after a restart.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use askama::Template;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use oc_kit::OcError;
use oc_kit::ui::{Button, Html, HxAttrs, Icon, IconSize, Notice};
use rand::RngExt;
use serde::Deserialize;
use url::Url;

use super::{Ctx, everyday, when};
use crate::app::AppState;
use crate::error::Error;
use crate::settings::{Field, NextcloudAccount};
use crate::webdav::{Webdav, secret_id};

mod books;
pub use books::{MAX_BATCH as BOOK_BATCH, UPLOAD as BOOK_UPLOAD};
mod library;
mod notes;

pub fn routes() -> Router<AppState> {
    Router::new()
        .merge(library::routes())
        .route("/integrations", get(overview))
        .route("/integrations/library", get(page))
        .merge(books::routes())
        .route("/integrations/webdav/password", post(replace_password))
        .route("/integrations/webdav/{id}/test", post(test))
        .route("/integrations/webdav/{id}/remove", post(remove))
        .route("/integrations/webdav/{id}/restore", post(restore))
}

/// The last result of a check against one account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Health {
    Working {
        at: i64,
    },
    /// `why` is a `WebdavError` message (or the missing-password sentence): never a secret.
    Failing {
        at: i64,
        why: String,
    },
}

struct Removed {
    account: NextcloudAccount,
    index: usize,
    /// Tells this removal's expiry apart from an earlier one of the same account.
    seq: u64,
}

struct Inner {
    undo: Duration,
    health: Mutex<HashMap<String, Health>>,
    removed: tokio::sync::Mutex<(u64, HashMap<String, Removed>)>,
}

/// Account state and removals still inside their Undo window. Cheap to clone.
#[derive(Clone)]
pub struct Accounts(Arc<Inner>);

impl Default for Accounts {
    fn default() -> Self {
        Self::new(Self::UNDO)
    }
}

impl Accounts {
    /// How long a removed account can be restored; its app password is deleted afterwards.
    pub const UNDO: Duration = Duration::from_secs(10);

    pub fn new(undo: Duration) -> Self {
        Self(Arc::new(Inner {
            undo,
            health: Mutex::new(HashMap::new()),
            removed: tokio::sync::Mutex::new((0, HashMap::new())),
        }))
    }

    pub fn health(&self, id: &str) -> Option<Health> {
        self.0.health.lock().unwrap_or_else(PoisonError::into_inner).get(id).cloned()
    }

    /// Records a check's outcome at `at` (Unix seconds).
    pub fn record(&self, id: &str, at: i64, outcome: Result<(), String>) {
        let h = match outcome {
            Ok(()) => Health::Working { at },
            Err(why) => Health::Failing { at, why },
        };
        self.0.health.lock().unwrap_or_else(PoisonError::into_inner).insert(id.to_owned(), h);
    }

    fn forget(&self, id: &str) {
        self.0.health.lock().unwrap_or_else(PoisonError::into_inner).remove(id);
    }
}

pub(crate) const NO_PASSWORD: &str = "No password is stored. Replace it.";
const USED_FOR_LIBRARY: &str = "This account is used by a library folder. Remove the folder first.";
const TOO_LATE: &str = "Undo is no longer possible. Add the account again.";

/// The input a refused value belongs to, and what the owner should do.
pub(super) fn field_message(field: Field) -> (&'static str, &'static str) {
    match field {
        Field::NextcloudUrl => ("url", "Use an http or https address."),
        Field::NextcloudHttp => ("url", "Use https. Plain http is accepted only for an address on your own network."),
        Field::NextcloudDuplicate => ("url", "This WebDAV account is added already."),
        // Refused on the AI page only (`web::ai`).
        Field::AiEndpoint
        | Field::AiEndpointId
        | Field::AiEndpointName
        | Field::AiEndpointHttp
        | Field::AiEndpointDuplicate
        | Field::AiEndpointNameTaken
        | Field::AiEndpointInUse
        | Field::AiModel
        | Field::AiPrompt
        | Field::OcrLanguage => ("ai", "Check the AI settings."),
        Field::LibraryDir => {
            ("library-dir", "Choose a WebDAV account and a folder that is not listed yet. Use no \".\" or \"..\" part.")
        }
        Field::LibraryInterval => ("library-interval", "Enter 5 to 1440 minutes."),
        Field::FilterEntry => ("filter", "Use host names such as ads.example.com, at most 500."),
        Field::BitvaultUrl => ("url", "Use the https address of a bitvault."),
    }
}

/// Escaped text for an element or attribute. The colon is an entity too: owner-entered addresses
/// are shown as data, never as links, and `oc-check` reads a literal `https://` as a link.
pub(super) fn addr(s: &str) -> Html {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&#38;"),
            '<' => o.push_str("&#60;"),
            '>' => o.push_str("&#62;"),
            '"' => o.push_str("&#34;"),
            '\'' => o.push_str("&#39;"),
            ':' => o.push_str("&#58;"),
            c => o.push(c),
        }
    }
    Html::raw(o)
}

pub(super) fn badge(kind: &str, icon: Icon, word: &str) -> Html {
    Html::raw(format!(
        "<span class=\"oc-status oc-status--{kind}\">{}<span>{word}</span></span>",
        icon.sized(IconSize::Row)
    ))
}

pub(super) fn utc(at: i64) -> String {
    format!("{} UTC", when(Some(at)))
}

struct Row {
    id: String,
    label: String,
    url: Html,
    user: String,
    status: Html,
    detail: Option<String>,
    /// Why the new password was refused.
    password_error: Option<Html>,
    /// Why Remove was refused (a folder uses the account); shown in its dialog.
    remove_error: Option<Html>,
}

/// What the forms hold when they are rendered again after a refusal (never a password).
#[derive(Default)]
struct Draft {
    library: library::LibraryDraft,
    /// The account whose new password was refused.
    password_refused: Option<String>,
    /// The account whose Remove was refused.
    remove_refused: Option<String>,
    /// Input name → message.
    errors: Vec<(&'static str, String)>,
}

/// The account form's values, shown again after a refusal (never the password).
#[derive(Default)]
struct AddDraft {
    label: String,
    url: String,
    user: String,
}

impl Draft {
    fn refused(mut self, e: Error) -> Result<Self, Error> {
        match e {
            Error::Invalid { field, .. } => {
                let (name, msg) = field_message(field);
                self.errors.push((name, msg.into()));
                Ok(self)
            }
            e => Err(e),
        }
    }
}

#[derive(Template)]
#[template(path = "library_page.html")]
struct View {
    accounts: Vec<Row>,
    lib: library::LibraryView,
    errors: Vec<(&'static str, String)>,
}

impl View {
    fn err(&self, name: &str) -> Option<Html> {
        self.errors.iter().find(|(n, _)| *n == name).map(|(_, m)| Html::from(Notice::danger(m.clone())))
    }
}

async fn view(st: &AppState, d: Draft) -> Result<View, Error> {
    let integ = st.settings.current();
    let password_error = |id: &str| {
        (d.password_refused.as_deref() == Some(id)).then(|| Html::from(Notice::danger("Enter the password.")))
    };
    let accounts = integ
        .nextcloud
        .iter()
        .map(|a| {
            let (status, detail) = match st.accounts.health(&a.id) {
                None => (badge("none", Icon::Info, "Not tested"), None),
                Some(Health::Working { at }) => (badge("success", Icon::Success, "Working"), Some(utc(at))),
                Some(Health::Failing { at, why }) => {
                    (badge("danger", Icon::Danger, "Failing"), Some(format!("{why} {}", utc(at))))
                }
            };
            Row {
                id: a.id.clone(),
                label: a.label.clone(),
                url: addr(a.url.as_str()),
                user: a.user.clone(),
                status,
                detail,
                password_error: password_error(&a.id),
                remove_error: (d.remove_refused.as_deref() == Some(a.id.as_str()))
                    .then(|| Html::from(Notice::danger(USED_FOR_LIBRARY))),
            }
        })
        .collect::<Vec<_>>();
    let library = library::view(st, d.library, &d.errors).await?;
    Ok(View { lib: library, accounts, errors: d.errors })
}

/// The whole section, plus any out-of-band notices.
async fn answer(st: &AppState, d: Draft, notices: Vec<Notice>) -> Result<Response, Error> {
    let mut parts = vec![Html::render(&view(st, d).await?)];
    parts.extend(notices.into_iter().map(Notice::oob));
    Ok(Html::join(parts).into_response())
}

pub(super) fn done(text: String) -> Notice {
    Notice::success(text).autohide(oc_kit::trash::UNDO_MS)
}

fn not_found() -> Error {
    Error::Kit(OcError::NotFound)
}

fn account(st: &AppState, id: &str) -> Result<NextcloudAccount, Error> {
    st.settings.current().nextcloud.iter().find(|a| a.id == id).cloned().ok_or_else(not_found)
}

/// A client with the stored app password, or the sentence saying why there is none.
async fn client(st: &AppState, a: &NextcloudAccount) -> Result<Result<Webdav, String>, Error> {
    let Some(pw) = st.store.secret(&secret_id(&a.id)).await? else {
        return Ok(Err(NO_PASSWORD.into()));
    };
    Ok(Webdav::new(a, &pw).map_err(|e| e.to_string()))
}

async fn page(State(st): State<AppState>, ctx: Ctx) -> Result<Response, Error> {
    let body = Html::render(&view(&st, Draft::default()).await?);
    Ok(everyday(&ctx, "/integrations", "Library", body).into_response())
}

/// One row of the overview: an area, its page and one status line.
struct Area {
    title: &'static str,
    /// Empty for an area without a page (Notes).
    href: &'static str,
    /// A status badge before the line (AI).
    badge: Option<Html>,
    line: String,
    /// The line is a problem (shown with a warning dot).
    warning: bool,
}

#[derive(Template)]
#[template(path = "integrations.html")]
struct Overview {
    areas: Vec<Area>,
}

/// The overview's Library line: the book count, with WebDAV folders their number and the last
/// check; a problem (an account failing, a folder's error, removals waiting) instead as a warning.
async fn library_line(st: &AppState) -> Result<(String, bool), Error> {
    let integ = st.settings.current();
    let books = st.store.catalog_count("%").await?;
    let failing = integ.nextcloud.iter().find_map(|a| match st.accounts.health(&a.id) {
        Some(Health::Failing { why, .. }) => Some(format!("{}: {why}", a.label)),
        _ => None,
    });
    let statuses = st.store.dir_statuses().await?;
    let listed = |id: &str| integ.library.dirs.iter().any(|d| d.id == id);
    let folder_error = statuses
        .iter()
        .filter(|s| listed(&s.dir_id))
        .find_map(|s| s.error.clone().filter(|e| !crate::library::mirror::is_note(e)));
    let waiting = if st.store.removals().await?.is_empty() && st.store.book_removal_count().await? == 0 {
        None
    } else {
        st.library.removal_wait().map(|why| format!("Waiting to remove books. {why}"))
    };
    if let Some(problem) = failing.or(folder_error).or(waiting) {
        return Ok((problem, true));
    }
    let mut line = if books == 1 { "1 book".to_owned() } else { format!("{books} books") };
    if !integ.library.dirs.is_empty() {
        let n = integ.library.dirs.len();
        line.push_str(&if n == 1 { " · 1 WebDAV folder".to_owned() } else { format!(" · {n} WebDAV folders") });
        if let Some(ms) = statuses.iter().filter(|s| listed(&s.dir_id)).filter_map(|s| s.checked_at).max() {
            line.push_str(&format!(" · checked {} UTC", hh_mm(ms / 1000)));
        }
    }
    Ok((line, false))
}

/// `HH:MM` of a Unix time, UTC.
fn hh_mm(secs: i64) -> String {
    time::OffsetDateTime::from_unix_timestamp(secs)
        .map_or_else(|_| "--:--".into(), |t| format!("{:02}:{:02}", t.hour(), t.minute()))
}

/// The overview's Tablet line.
async fn tablet_line(st: &AppState) -> String {
    let companion = match st.companion_apk.status().await.ready() {
        Some(i) if !i.version_name.is_empty() => format!("companion {}", i.version_name),
        Some(i) => format!("companion ({})", i.version_code),
        None => "companion not bundled".into(),
    };
    format!("{companion} · block list")
}

async fn overview(State(st): State<AppState>, ctx: Ctx) -> Result<Response, Error> {
    let (library, warning) = library_line(&st).await?;
    let (notes, notes_warning) = notes::line(&st).await?;
    let line = |title, href, line| Area { title, href, badge: None, line, warning: false };
    let areas = vec![
        Area { warning, ..line("Library", "/integrations/library", library) },
        Area { warning: notes_warning, ..line("Notes", "", notes) },
        line("Templates", "/integrations/templates", super::templates::summary(&st).await?),
        Area { badge: Some(super::ai::state_badge(&st)), ..line("AI", "/integrations/ai", String::new()) },
        line("Send to tablet", "/integrations/send", super::send::summary(&st).await?),
        line("Sharing", "/integrations/sharing", super::sharing::summary(&st)),
        line("Tablet", "/integrations/tablet", tablet_line(&st).await),
    ];
    let body = Html::render(&Overview { areas });
    Ok(everyday(&ctx, "/integrations", "Integrations", body).into_response())
}

#[derive(Deserialize)]
struct AddForm {
    label: String,
    url: String,
    user: String,
    password: String,
}

fn new_id() -> String {
    let mut b = [0u8; 8];
    rand::rng().fill(&mut b);
    hex::encode(b)
}

/// The address as the form shows it again after a refusal: user info (a second copy of the
/// credentials) removed, whether or not the address parses.
pub(super) fn without_userinfo(s: &str) -> String {
    let s = s.trim();
    if let Ok(mut u) = Url::parse(s)
        && u.has_host()
    {
        let _ = u.set_username("");
        let _ = u.set_password(None);
        return u.to_string();
    }
    let (scheme, rest) = s.split_once("://").map_or(("", s), |(a, b)| (a, b));
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, path) = rest.split_at(end);
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    if scheme.is_empty() { format!("{host}{path}") } else { format!("{scheme}://{host}{path}") }
}

/// A refused account form: what it is shown with again (never the password) and why.
struct Refused {
    add: AddDraft,
    /// Input name → message.
    errors: Vec<(&'static str, String)>,
}

/// Validates the form, stores the app password and the account. A refusal comes back as the draft
/// the form is shown with again (never the password).
async fn create_account(st: &AppState, f: AddForm) -> Result<Result<NextcloudAccount, Refused>, Error> {
    let (label, user) = (f.label.trim().to_owned(), f.user.trim().to_owned());
    let mut d = Refused {
        add: AddDraft { label: label.clone(), url: without_userinfo(&f.url), user: user.clone() },
        errors: vec![],
    };
    if label.is_empty() {
        d.errors.push(("label", "Enter a label.".into()));
    }
    if user.is_empty() {
        d.errors.push(("user", "Enter the user name.".into()));
    }
    if f.password.is_empty() {
        d.errors.push(("password", "Enter the password.".into()));
    }
    let url = Url::parse(f.url.trim()).ok();
    if url.is_none() {
        let (name, msg) = field_message(Field::NextcloudUrl);
        d.errors.push((name, msg.into()));
    }
    let Some(mut url) = url.filter(|_| d.errors.is_empty()) else {
        return Ok(Err(d));
    };
    // User info in the address would be a second, visible copy of the credentials.
    let _ = url.set_username("");
    let _ = url.set_password(None);
    let account = NextcloudAccount { id: new_id(), label, url, user };
    let secret = secret_id(&account.id);
    st.store.set_secret(&secret, &f.password).await?;
    let pushed = account.clone();
    if let Err(e) = st.settings.update(&st.store, move |i| i.nextcloud.push(pushed)).await {
        st.store.delete_secret(&secret).await?;
        let Error::Invalid { field, .. } = e else {
            return Err(e);
        };
        let (name, msg) = field_message(field);
        d.errors.push((name, msg.into()));
        return Ok(Err(d));
    }
    Ok(Ok(account))
}

#[derive(Deserialize)]
struct PasswordForm {
    id: String,
    password: String,
}

async fn replace_password(
    State(st): State<AppState>,
    _ctx: Ctx,
    Form(f): Form<PasswordForm>,
) -> Result<Response, Error> {
    let a = account(&st, &f.id)?;
    if f.password.is_empty() {
        return answer(&st, Draft { password_refused: Some(a.id), ..Draft::default() }, vec![]).await;
    }
    st.store.set_secret(&secret_id(&a.id), &f.password).await?;
    st.accounts.forget(&a.id);
    answer(&st, Draft::default(), vec![done(format!("Replaced the password of '{}'", a.label))]).await
}

async fn test(State(st): State<AppState>, _ctx: Ctx, Path(id): Path<String>) -> Result<Response, Error> {
    let a = account(&st, &id)?;
    let outcome = match client(&st, &a).await? {
        Ok(dav) => dav.check().await.map_err(|e| e.to_string()),
        Err(why) => Err(why),
    };
    let notice = match &outcome {
        Ok(()) => done(format!("'{}' works.", a.label)),
        Err(why) => Notice::danger(format!("'{}' failed: {why}", a.label)),
    };
    st.accounts.record(&id, (st.store.clock)(), outcome);
    answer(&st, Draft::default(), vec![notice]).await
}

async fn remove(State(st): State<AppState>, _ctx: Ctx, Path(id): Path<String>) -> Result<Response, Error> {
    let integ = st.settings.current();
    let index = integ.nextcloud.iter().position(|a| a.id == id).ok_or_else(not_found)?;
    let a = integ.nextcloud[index].clone();
    let mut removed = st.accounts.0.removed.lock().await;
    match st.settings.update(&st.store, |i| i.nextcloud.retain(|x| x.id != id)).await {
        Ok(()) => {}
        // A library folder uses it.
        Err(Error::Invalid { field: Field::LibraryDir, .. }) => {
            return answer(&st, Draft { remove_refused: Some(id), ..Draft::default() }, vec![]).await;
        }
        Err(e) => return Err(e),
    }
    removed.0 += 1;
    let seq = removed.0;
    removed.1.insert(id.clone(), Removed { account: a.clone(), index, seq });
    drop(removed);
    st.accounts.forget(&id);
    let (accounts, store, key) = (st.accounts.clone(), st.store.clone(), id.clone());
    tokio::spawn(async move {
        tokio::time::sleep(accounts.0.undo).await;
        let mut removed = accounts.0.removed.lock().await;
        if removed.1.get(&key).is_some_and(|r| r.seq == seq) {
            removed.1.remove(&key);
            if let Err(e) = store.delete_secret(&secret_id(&key)).await {
                tracing::warn!("Could not delete a removed account's app password: {e}");
            }
        }
    });
    let undo = Button::default("Undo")
        .attrs(HxAttrs::post(format!("/integrations/webdav/{id}/restore")).target("#integrations").swap("outerHTML"));
    let notice = Notice::success(format!("Removed '{}'", a.label)).action(undo).autohide(oc_kit::trash::UNDO_MS);
    answer(&st, Draft::default(), vec![notice]).await
}

async fn restore(State(st): State<AppState>, _ctx: Ctx, Path(id): Path<String>) -> Result<Response, Error> {
    let mut removed = st.accounts.0.removed.lock().await;
    let Some(r) = removed.1.remove(&id) else {
        drop(removed);
        if st.settings.current().nextcloud.iter().any(|a| a.id == id) {
            return answer(&st, Draft::default(), vec![]).await;
        }
        return answer(&st, Draft::default(), vec![Notice::danger(TOO_LATE)]).await;
    };
    let back = r.account.clone();
    let at = r.index;
    let result = st
        .settings
        .update(&st.store, move |i| {
            if !i.nextcloud.iter().any(|a| a.id == back.id) {
                let at = at.min(i.nextcloud.len());
                i.nextcloud.insert(at, back);
            }
        })
        .await;
    if let Err(e) = result {
        removed.1.insert(id, r);
        return Err(e);
    }
    answer(&st, Draft::default(), vec![]).await
}
