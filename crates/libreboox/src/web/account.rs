//! The owner's account: username, password, appearance and passkeys.
//!
//! Both changes need the current password. A password change signs out every other session (all
//! sessions are the owner's) and keeps this one, and deletes the first-password file.

use askama::Template;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use oc_kit::auth::passkeys;
use oc_kit::identity::users;
use oc_kit::security::rate_limit;
use oc_kit::ui::{Html, HxAttrs, Notice, PasskeyList, Select};
use serde::Deserialize;

use super::{Ctx, everyday};
use crate::app::AppState;
use crate::config::APP;
use crate::error::Error;

/// The shortest password the owner may choose (a reset generates 20 characters).
pub const MIN_PASSWORD: usize = 12;
const MAX_PASSWORD: usize = 256;
const MAX_NAME: usize = 64;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/account", get(page))
        // Each change checks the current password, so both are limited like sign-in.
        .route("/account/name", post(change_name).layer(rate_limit(10, 5)))
        .route("/account/password", post(change_password).layer(rate_limit(10, 5)))
}

#[derive(Template)]
#[template(path = "account.html")]
struct AccountPage {
    notice: Option<Notice>,
    username: String,
    local: bool,
    min_password: usize,
    theme: Select,
    density: Select,
    passkeys: Html,
    errors: Vec<(&'static str, String)>,
}

impl AccountPage {
    fn err(&self, name: &str) -> Option<Html> {
        self.errors.iter().find(|(n, _)| *n == name).map(|(_, m)| Html::from(Notice::danger(m.clone())))
    }
}

fn options(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs.iter().map(|(v, t)| ((*v).to_owned(), (*t).to_owned())).collect()
}

#[derive(Deserialize)]
struct Done {
    changed: Option<String>,
}

async fn page(State(st): State<AppState>, ctx: Ctx, Query(q): Query<Done>) -> Result<Response, Error> {
    let notice = match q.changed.as_deref() {
        Some("name") => Some(Notice::success("Username changed.")),
        Some("password") => Some(Notice::success("Password changed. Other browsers are signed out.")),
        _ => None,
    };
    let username = ctx.user.username.clone();
    render(&st, &ctx, notice, username, Vec::new()).await
}

async fn render(
    st: &AppState,
    ctx: &Ctx,
    notice: Option<Notice>,
    username: String,
    errors: Vec<(&'static str, String)>,
) -> Result<Response, Error> {
    let theme = Select {
        name: "theme".into(),
        label: "Theme".into(),
        options: options(&[("system", "Follow the system"), ("light", "Light"), ("dark", "Dark")]),
        selected: ctx.prefs.theme.as_str().into(),
        attrs: HxAttrs::new().with("data-oc-pref-select", "theme"),
    };
    let density = Select {
        name: "density".into(),
        label: "Text size".into(),
        options: options(&[("default", "Default"), ("compact", "Compact")]),
        selected: ctx.prefs.density.as_str().into(),
        attrs: HxAttrs::new().with("data-oc-pref-select", "density"),
    };
    let passkeys = Html::from(PasskeyList {
        passkeys: passkeys::list_items(st.store.pool(), ctx.user.id).await?,
        enabled: st.auth.webauthn.is_some(),
    });
    let body = Html::render(&AccountPage {
        notice,
        username,
        local: st.auth.cfg.local,
        min_password: MIN_PASSWORD,
        theme,
        density,
        passkeys,
        errors,
    });
    Ok(everyday(ctx, "/account", "Account", body).into_response())
}

/// Letters, digits and `.`, `_`, `-`, `@`, at most 64 characters; `None` when that holds.
pub fn name_problem(name: &str) -> Option<String> {
    if name.is_empty() {
        return Some("Enter a username.".into());
    }
    if name.chars().count() > MAX_NAME {
        return Some(format!("Use at most {MAX_NAME} characters."));
    }
    if !name.chars().all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | '@')) {
        return Some("Use letters, digits, '.', '_', '-' or '@' only.".into());
    }
    None
}

const WRONG: &str = "The current password is wrong.";

async fn current_ok(st: &AppState, ctx: &Ctx, current: &str) -> Result<bool, Error> {
    Ok(users::verify_password(st.store.pool(), &ctx.user.username, current).await?.is_some())
}

#[derive(Deserialize)]
struct NameForm {
    username: String,
    current: String,
}

async fn change_name(State(st): State<AppState>, ctx: Ctx, Form(f): Form<NameForm>) -> Result<Response, Error> {
    let name = f.username.trim().to_owned();
    let mut errors = Vec::new();
    if let Some(p) = name_problem(&name) {
        errors.push(("username", p));
    }
    if !current_ok(&st, &ctx, &f.current).await? {
        errors.push(("name-current", WRONG.into()));
    }
    if !errors.is_empty() {
        return render(&st, &ctx, None, name, errors).await;
    }
    // The top bar shows the display name; it follows the username.
    sqlx::query("UPDATE oc_users SET username = ?, display_name = ? WHERE id = ?")
        .bind(&name)
        .bind(&name)
        .bind(ctx.user.id)
        .execute(st.store.pool())
        .await
        .map_err(oc_kit::OcError::from)?;
    Ok(Redirect::to("/account?changed=name").into_response())
}

#[derive(Deserialize)]
struct PasswordForm {
    current: String,
    new: String,
    repeat: String,
}

/// `None` when the owner's new password is acceptable.
pub fn password_problem(new: &str, repeat: &str) -> Option<String> {
    let n = new.chars().count();
    if n < MIN_PASSWORD {
        return Some(format!("Use at least {MIN_PASSWORD} characters."));
    }
    if n > MAX_PASSWORD {
        return Some(format!("Use at most {MAX_PASSWORD} characters."));
    }
    if new != repeat {
        return Some("The two new passwords differ.".into());
    }
    None
}

async fn change_password(
    State(st): State<AppState>,
    ctx: Ctx,
    headers: HeaderMap,
    Form(f): Form<PasswordForm>,
) -> Result<Response, Error> {
    let mut errors = Vec::new();
    if !current_ok(&st, &ctx, &f.current).await? {
        errors.push(("password-current", WRONG.into()));
    }
    if let Some(p) = password_problem(&f.new, &f.repeat) {
        errors.push(("new", p));
    }
    if !errors.is_empty() {
        return render(&st, &ctx, None, ctx.user.username.clone(), errors).await;
    }
    users::set_password(st.store.pool(), ctx.user.id, &f.new).await?;
    sign_out_others(&st, &headers).await?;
    super::remove_initial_password(&st.cfg.data_dir);
    Ok(Redirect::to("/account?changed=password").into_response())
}

/// Deletes every session but the one this request carries. Every session is the owner's.
async fn sign_out_others(st: &AppState, headers: &HeaderMap) -> Result<(), Error> {
    let name = if st.auth.dep.secure_context { format!("__Host-{APP}-session") } else { format!("{APP}-session") };
    let this = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|c| c.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.to_owned())
        .unwrap_or_default();
    sqlx::query("DELETE FROM oc_sessions WHERE id != ?")
        .bind(this)
        .execute(st.store.pool())
        .await
        .map_err(oc_kit::OcError::from)?;
    Ok(())
}
