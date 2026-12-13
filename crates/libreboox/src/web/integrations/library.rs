//! Integrations, Library: the WebDAV folders whose books the mirror (`crate::library`) copies into
//! the tablet's library, how often it looks, and what it has done. Same pattern as the accounts:
//! every change answers the whole `#integrations` section; "Check now" and the status poll answer
//! only the `#library-status` fragment.

use askama::Template;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use oc_kit::ui::{Html, Select};
use serde::Deserialize;

use super::{Ctx, Draft, Error, addr, answer, done, new_id, not_found, select, utc};
use crate::app::AppState;
use crate::library::mirror::is_note;
use crate::settings::{LibraryDir, LibraryMode, normalize_dir_path};

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/integrations/library/dirs", post(add))
        .route("/integrations/library/dirs/{id}/subfolders", post(subfolders))
        .route("/integrations/library/dirs/{id}/remove", post(remove))
        .route("/integrations/library/interval", post(interval))
        .route("/integrations/library/check", post(check))
        .route("/integrations/library/status", get(status))
}

/// The folder and interval forms as they are shown again after a refusal.
#[derive(Default)]
pub(super) struct LibraryDraft {
    account: String,
    path: String,
    subfolders: bool,
    minutes: Option<String>,
}

pub(super) struct DirRow {
    pub(super) id: String,
    pub(super) label: String,
    pub(super) path: Html,
    pub(super) subfolders: bool,
}

/// What the Library section needs besides the status fragment.
pub(super) struct LibraryView {
    pub(super) dirs: Vec<DirRow>,
    pub(super) add_account: Option<Select>,
    pub(super) add_path: Html,
    pub(super) add_subfolders: bool,
    pub(super) minutes: String,
    pub(super) status: Html,
}

struct StatusLine {
    folder: String,
    path: Html,
    checked: String,
    /// A neutral note (a limit, unreadable subfolders).
    note: Option<String>,
    error: Option<String>,
}

struct BookLine {
    name: String,
    state: String,
}

#[derive(Template)]
#[template(path = "library_status.html")]
struct StatusView {
    checking: bool,
    lines: Vec<StatusLine>,
    books: Vec<BookLine>,
    skipped: Vec<String>,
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
    Ok(Html::render(&StatusView { checking: checking || st.library.running(), lines, books, skipped }))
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
        })
        .collect();
    let options: Vec<(String, String)> = integ.nextcloud.iter().map(|a| (a.id.clone(), a.label.clone())).collect();
    Ok(LibraryView {
        dirs,
        add_account: (!options.is_empty()).then(|| select("account", "WebDAV account", options, &d.account)),
        add_path: addr(&d.path),
        add_subfolders: d.subfolders,
        minutes: d.minutes.unwrap_or_else(|| integ.library.poll_minutes.to_string()),
        status: status_html(st, false).await?,
    })
}

#[derive(Deserialize)]
struct AddForm {
    #[serde(default)]
    account: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    subfolders: Option<String>,
}

async fn add(State(st): State<AppState>, _ctx: Ctx, Form(f): Form<AddForm>) -> Result<Response, Error> {
    let path = normalize_dir_path(&f.path);
    let subfolders = f.subfolders.is_some();
    let dir = LibraryDir {
        id: String::new(),
        account: f.account.clone(),
        path: path.clone(),
        subfolders,
        mode: LibraryMode::default(),
    };
    let draft = LibraryDraft { account: f.account, path, subfolders, minutes: None };
    let result = st
        .settings
        .update(&st.store, move |i| {
            let mut id = new_id();
            while i.library.dirs.iter().any(|d| d.id == id) {
                id = new_id();
            }
            i.library.dirs.push(LibraryDir { id, ..dir });
        })
        .await;
    match result {
        Ok(()) => answer(&st, Draft::default(), vec![done("Added.".into())]).await,
        Err(e) => {
            let d = Draft { library: draft, ..Draft::default() }.refused(e)?;
            answer(&st, d, vec![]).await
        }
    }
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

async fn remove(State(st): State<AppState>, _ctx: Ctx, Path(id): Path<String>) -> Result<Response, Error> {
    let integ = st.settings.current();
    let dir = integ.library.dirs.iter().find(|d| d.id == id).cloned().ok_or_else(not_found)?;
    st.settings.update(&st.store, |i| i.library.dirs.retain(|d| d.id != id)).await?;
    let label = integ.nextcloud.iter().find(|a| a.id == dir.account).map_or(dir.account.as_str(), |a| a.label.as_str());
    let text = format!("Removed '{label} · /{}'. Books already in the library stay there.", dir.path);
    answer(&st, Draft::default(), vec![done(text)]).await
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

async fn check(State(st): State<AppState>, _ctx: Ctx) -> Result<Response, Error> {
    st.library.check_now();
    Ok(status_html(&st, true).await?.into_response())
}

async fn status(State(st): State<AppState>, _ctx: Ctx) -> Result<Response, Error> {
    Ok(status_html(&st, false).await?.into_response())
}
