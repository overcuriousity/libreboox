//! The owner's web UI: devices, integrations, the request record, status and the account. Every page sits behind
//! sign-in and uses the everyday profile.

mod account;
mod ai;
mod backup;
mod blocklist;
mod devices;
mod integrations;
mod requests;
mod send;
mod setup;
mod sharing;
mod status;
mod tablet;
mod tablet_apps;
mod templates;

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

pub use backup::UPLOAD as RESTORE_UPLOAD;
pub(crate) use integrations::NO_PASSWORD;
pub use integrations::{Accounts, BOOK_BATCH, BOOK_UPLOAD, Health};
pub use send::UPLOAD as SEND_UPLOAD;
pub use templates::MAX_BATCH as TEMPLATE_BATCH;

/// The one account's name on first start; Account can change it.
pub const OWNER: &str = "owner";

/// Where sign-in lands and the logo points.
pub const HOME: &str = "/integrations";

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

/// The one account, whatever its name: the first one created that is not disabled.
pub async fn owner(pool: &SqlitePool) -> Result<User, Error> {
    let id: Option<i64> = sqlx::query_scalar("SELECT id FROM oc_users WHERE disabled_at IS NULL ORDER BY id LIMIT 1")
        .fetch_optional(pool)
        .await
        .map_err(oc_kit::OcError::from)?;
    let id = id.ok_or(oc_kit::OcError::NotFound)?;
    Ok(users::by_id(pool, id).await?.ok_or(oc_kit::OcError::NotFound)?)
}

/// Gives the owner a new password, for a lost one; returns the account's name and the password.
pub async fn reset_owner_password(pool: &SqlitePool) -> Result<(String, String), Error> {
    let user = owner(pool).await?;
    let pw = password::generate(20);
    users::set_password(pool, user.id, &pw).await?;
    Ok((user.username, pw))
}

/// [`reset_owner_password`], then removes the first-password file, whose password no longer works.
pub async fn reset_owner_password_in(pool: &SqlitePool, data_dir: &Path) -> Result<(String, String), Error> {
    let r = reset_owner_password(pool).await?;
    remove_initial_password(data_dir);
    Ok(r)
}

/// Removes [`INITIAL_PASSWORD_FILE`] once its password no longer works.
pub(crate) fn remove_initial_password(data_dir: &Path) {
    match std::fs::remove_file(data_dir.join(INITIAL_PASSWORD_FILE)) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!("Could not remove {INITIAL_PASSWORD_FILE}: {e}"),
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(home))
        .merge(devices::routes())
        .merge(integrations::routes())
        .merge(ai::routes())
        .merge(tablet::routes())
        .merge(tablet_apps::routes())
        .merge(templates::routes())
        .merge(sharing::routes())
        .merge(send::routes())
        .merge(setup::routes())
        .merge(blocklist::routes())
        .merge(requests::routes())
        .merge(status::routes())
        .merge(backup::routes())
        .merge(account::routes())
}

/// Signed out, the extractor sends the browser to sign in first.
async fn home(_ctx: Ctx) -> Redirect {
    Redirect::to(HOME)
}

/// Everything a signed-in page needs to render its shell.
pub(crate) struct Ctx {
    pub user: User,
    pub prefs: Prefs,
    pub source: PrefsSource,
    /// AI capture's state: while it is on, every page announces it.
    pub capture: crate::ai::capture::State,
}

impl FromRequestParts<AppState> for Ctx {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, Self::Rejection> {
        let CurrentUser(user) =
            CurrentUser::from_request_parts(parts, st).await.map_err(IntoResponse::into_response)?;
        let PagePrefs(prefs, source) =
            PagePrefs::from_request_parts(parts, st).await.map_err(IntoResponse::into_response)?;
        let capture = st.ai.capture.state((st.store.clock)());
        Ok(Ctx { user, prefs, source, capture })
    }
}

/// The kit's vocabulary has no tablet or pulse icon; these are the nearest meanings.
const NAV: [(&str, Icon, &str); 6] = [
    ("/integrations", Icon::Link, "Integrations"),
    ("/devices", Icon::Notes, "Devices"),
    ("/requests", Icon::Timeline, "Requests"),
    ("/status", Icon::Info, "Status"),
    ("/backup", Icon::Archive, "Backup"),
    ("/account", Icon::Account, "Account"),
];

fn tabs(current: &str) -> Vec<Tab> {
    NAV.iter().map(|(href, icon, label)| Tab::new(*href, *icon, *label, *href == current)).collect()
}

pub(crate) fn everyday(ctx: &Ctx, current: &str, title: &str, body: Html) -> Page {
    let mut top = TopBar::new(BRANDING, HOME, ctx.prefs, Some(ctx.user.clone()));
    top.nav = tabs(current);
    let banner = ai::banner(ctx.capture, false);
    let mut page =
        Page::new(title, Profile::Everyday, top, Html::join([banner, body, Html::raw(crate::app::FOOTER)]), ctx.source);
    page.tabbar = Some(TabBar { items: tabs(current) });
    page.head = Html::raw(crate::app::icon_link());
    let assets = crate::app::assets().0;
    page.extra_css.push(assets.url("owner.css"));
    page.extra_js.push(assets.url("owner.js"));
    page
}

/// Unix seconds as `YYYY-MM-DD HH:MM` (UTC); "Never" for none.
pub(crate) fn when(secs: Option<i64>) -> String {
    secs.and_then(|s| OffsetDateTime::from_unix_timestamp(s).ok()).map_or_else(|| "Never".into(), oc_kit::ui::date)
}

/// Escaped text whose `quoted` parts (config keys, environment variables) become `<code>`.
fn code_spans(s: &str) -> Html {
    let mut out = String::new();
    for (i, part) in s.split('`').enumerate() {
        if i % 2 == 1 {
            out.push_str(&format!("<code class=\"oc-mono\">{}</code>", integrations::addr(part)));
        } else {
            out.push_str(&integrations::addr(part).to_string());
        }
    }
    Html::raw(out)
}

#[cfg(test)]
mod tests {
    use super::code_spans;

    #[test]
    fn quoted_parts_become_code() {
        assert_eq!(
            code_spans("Files under config `data_dir` (env `A<B`).").to_string(),
            "Files under config <code class=\"oc-mono\">data_dir</code> (env <code class=\"oc-mono\">A&#60;B</code>)."
        );
        assert_eq!(code_spans("Integrations → Library.").to_string(), "Integrations → Library.");
    }
}
