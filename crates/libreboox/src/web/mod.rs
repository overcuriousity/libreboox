//! The owner's web UI: devices, integrations, the request record, status and the account. Every page sits behind
//! sign-in and uses the everyday profile.

mod account;
mod devices;
mod integrations;
mod requests;
mod setup;
mod status;
mod tablet_apps;

use axum::Router;
use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use oc_kit::auth::CurrentUser;
use oc_kit::identity::{User, password, users};
use oc_kit::prefs::{PagePrefs, Prefs, PrefsSource};
use oc_kit::ui::{Html, Icon, Page, Profile, Tab, TabBar, TopBar};
use std::path::{Path, PathBuf};

use sqlx::SqlitePool;
use time::OffsetDateTime;

use crate::app::{AppState, BRANDING};
use crate::error::Error;

pub(crate) use integrations::NO_PASSWORD;
pub use integrations::{Accounts, Health};
pub use tablet_apps::UPLOAD_PREFIX as APK_UPLOAD_PREFIX;

/// The one account, created on first start.
pub const OWNER: &str = "owner";

/// Creates the owner with a fresh password when no account exists yet, and returns that password
/// so the caller can print it once.
pub async fn ensure_owner(pool: &SqlitePool) -> Result<Option<String>, Error> {
    if users::count(pool).await? > 0 {
        return Ok(None);
    }
    let pw = password::generate(20);
    users::create(pool, OWNER, "Owner", true, Some(&pw), OffsetDateTime::now_utc()).await?;
    Ok(Some(pw))
}

/// The file in the data directory that holds the first password, readable by libreboox's user only.
pub const INITIAL_PASSWORD_FILE: &str = "initial-owner-password";

/// On first start, creates the owner and writes its password to [`INITIAL_PASSWORD_FILE`] (mode 0600)
/// instead of the log, where the journal would keep it. The file is written before the account exists,
/// so a failed write leaves no owner whose password nobody knows. An existing file is never
/// overwritten. Returns the file's path when it created the owner.
pub async fn ensure_owner_to_file(pool: &SqlitePool, data_dir: &Path) -> Result<Option<PathBuf>, Error> {
    if users::count(pool).await? > 0 {
        return Ok(None);
    }
    let path = data_dir.join(INITIAL_PASSWORD_FILE);
    let pw = password::generate(20);
    write_private(&path, &pw).map_err(|e| {
        Error::Config(format!(
            "Cannot write the first password to {}: {e}. Remove a leftover file there and start again.",
            path.display()
        ))
    })?;
    if let Err(e) = users::create(pool, OWNER, "Owner", true, Some(&pw), OffsetDateTime::now_utc()).await {
        let _ = std::fs::remove_file(&path);
        return Err(e.into());
    }
    Ok(Some(path))
}

fn write_private(path: &Path, pw: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
    f.write_all(pw.as_bytes())?;
    f.write_all(b"\n")?;
    f.sync_all()
}

/// Gives the owner a new password and returns it, for a lost first-run password.
pub async fn reset_owner_password(pool: &SqlitePool) -> Result<String, Error> {
    let user = users::by_username(pool, OWNER).await?.ok_or(oc_kit::OcError::NotFound)?;
    let pw = password::generate(20);
    users::set_password(pool, user.id, &pw).await?;
    Ok(pw)
}

/// [`reset_owner_password`], then removes the first-password file, whose password no longer works.
pub async fn reset_owner_password_in(pool: &SqlitePool, data_dir: &Path) -> Result<String, Error> {
    let pw = reset_owner_password(pool).await?;
    match std::fs::remove_file(data_dir.join(INITIAL_PASSWORD_FILE)) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!("Could not remove {INITIAL_PASSWORD_FILE}: {e}"),
    }
    Ok(pw)
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(home))
        .merge(devices::routes())
        .merge(integrations::routes())
        .merge(tablet_apps::routes())
        .merge(setup::routes())
        .merge(requests::routes())
        .merge(status::routes())
        .merge(account::routes())
}

/// Signed out, the extractor sends the browser to sign in first.
async fn home(_ctx: Ctx) -> Redirect {
    Redirect::to("/devices")
}

/// Everything a signed-in page needs to render its shell.
pub(crate) struct Ctx {
    pub user: User,
    pub prefs: Prefs,
    pub source: PrefsSource,
}

impl FromRequestParts<AppState> for Ctx {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, Self::Rejection> {
        let CurrentUser(user) =
            CurrentUser::from_request_parts(parts, st).await.map_err(IntoResponse::into_response)?;
        let PagePrefs(prefs, source) =
            PagePrefs::from_request_parts(parts, st).await.map_err(IntoResponse::into_response)?;
        Ok(Ctx { user, prefs, source })
    }
}

/// The kit's vocabulary has no tablet or pulse icon; these are the nearest meanings.
const NAV: [(&str, Icon, &str); 5] = [
    ("/devices", Icon::Notes, "Devices"),
    ("/integrations", Icon::Link, "Integrations"),
    ("/requests", Icon::Timeline, "Requests"),
    ("/status", Icon::Info, "Status"),
    ("/account", Icon::Account, "Account"),
];

fn tabs(current: &str) -> Vec<Tab> {
    NAV.iter().map(|(href, icon, label)| Tab::new(*href, *icon, *label, *href == current)).collect()
}

pub(crate) fn everyday(ctx: &Ctx, current: &str, title: &str, body: Html) -> Page {
    let mut top = TopBar::new(BRANDING, "/devices", ctx.prefs, Some(ctx.user.clone()));
    top.nav = tabs(current);
    let mut page =
        Page::new(title, Profile::Everyday, top, Html::join([body, Html::raw(crate::app::FOOTER)]), ctx.source);
    page.tabbar = Some(TabBar { items: tabs(current) });
    page
}

/// Unix seconds as `YYYY-MM-DD HH:MM` (UTC); "Never" for none.
pub(crate) fn when(secs: Option<i64>) -> String {
    secs.and_then(|s| OffsetDateTime::from_unix_timestamp(s).ok()).map_or_else(|| "Never".into(), oc_kit::ui::date)
}
