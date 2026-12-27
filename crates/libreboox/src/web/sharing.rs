//! Integrations → Sharing: where the QR codes point that NeoReader shows for a shared file. With a
//! bitvault set they open a paste there ([`crate::bitvault`]), otherwise a link of libreboox's own
//! ([`crate::boox::share`]).

use askama::Template;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Form, Router};
use oc_kit::ui::{Html, Notice};
use serde::Deserialize;
use url::Url;

use super::integrations::without_userinfo;
use super::{Ctx, everyday};
use crate::app::AppState;
use crate::bitvault::{self, BitvaultError};
use crate::error::Error;
use crate::settings::{BITVAULT_PASSWORD, Field};

const PAGE: &str = "/integrations/sharing";

pub fn routes() -> Router<AppState> {
    Router::new().route(PAGE, get(page).post(save))
}

/// The Integrations overview's line.
pub fn summary(st: &AppState) -> String {
    match st.settings.current().share.bitvault.as_ref().and_then(Url::host_str) {
        Some(host) => format!("QR codes open bitvault at {host}"),
        None => "QR codes open libreboox links".to_owned(),
    }
}

#[derive(Template)]
#[template(path = "sharing.html")]
struct View {
    /// The address stored, or the one just refused.
    url: String,
    has_password: bool,
    notice: Option<Html>,
}

/// `refused`: the address as typed, shown again. `notice` stands under the address.
async fn section(st: &AppState, refused: Option<String>, notice: Option<Notice>) -> Result<Html, Error> {
    let stored = st.settings.current().share.bitvault.as_ref().map(ToString::to_string).unwrap_or_default();
    let (url, notice) = (refused.unwrap_or(stored), notice.map(Html::from));
    let has_password = st.store.secret(BITVAULT_PASSWORD).await?.is_some();
    Ok(Html::render(&View { url, has_password, notice }))
}

async fn page(State(st): State<AppState>, ctx: Ctx) -> Result<Response, Error> {
    Ok(everyday(&ctx, "/integrations", "Sharing", section(&st, None, None).await?).into_response())
}

#[derive(Deserialize)]
struct SaveForm {
    #[serde(default)]
    url: String,
    #[serde(default)]
    password: String,
}

/// The same server: http and https with their own ports count as one.
fn same_server(a: &Url, b: &Url) -> bool {
    a.host() == b.host() && a.port() == b.port()
}

/// An empty address turns bitvault off; any other is corrected first ([`bitvault::find`]). An empty
/// password keeps the stored one, unless the address changed: a password never goes to a server it
/// was not entered for.
async fn save(State(st): State<AppState>, _ctx: Ctx, Form(f): Form<SaveForm>) -> Result<Response, Error> {
    let typed = without_userinfo(&f.url);
    let refuse = |why: String| section(&st, Some(typed.clone()), Some(Notice::danger(why)));
    if typed.is_empty() {
        st.settings.update(&st.store, |i| i.share.bitvault = None).await?;
        st.store.delete_secret(BITVAULT_PASSWORD).await?;
        let notice = Notice::success("Saved. QR codes open libreboox links.");
        return Ok(Html::join([section(&st, None, None).await?, notice.oob()]).into_response());
    }
    let candidates = bitvault::candidates(&typed);
    if candidates.iter().any(|u| !matches!(u.scheme(), "http" | "https")) {
        return Ok(refuse("The bitvault address must be http or https.".into()).await?.into_response());
    }
    let Some(found) = bitvault::find(candidates).await else {
        let why = "This is not an address. Enter the one that opens your bitvault in a browser.";
        return Ok(refuse(why.into()).await?.into_response());
    };
    let old = st.settings.current().share.bitvault.clone();
    let next = found.url.clone();
    match st.settings.update(&st.store, move |i| i.share.bitvault = Some(next)).await {
        Ok(()) => {}
        Err(Error::Invalid { field: Field::BitvaultUrl, msg }) => return Ok(refuse(msg).await?.into_response()),
        Err(e) => return Err(e),
    }
    if !f.password.is_empty() {
        st.store.set_secret(BITVAULT_PASSWORD, &f.password).await?;
    } else if !old.is_some_and(|o| same_server(&o, &found.url)) {
        st.store.delete_secret(BITVAULT_PASSWORD).await?;
    }
    let checked = match found.checked {
        Ok(true) if st.store.secret(BITVAULT_PASSWORD).await?.is_none() => Err(BitvaultError::PasswordMissing),
        c => c,
    };
    Ok(match checked {
        Ok(_) => {
            let notice = Notice::success(format!("Saved. bitvault answered at {}", found.url));
            Html::join([section(&st, None, None).await?, notice.oob()])
        }
        // Stays on the page: it says what to correct.
        Err(e) => {
            let notice = Notice::warning(format!("Saved, but sharing will not work yet. {e}"));
            section(&st, None, Some(notice)).await?
        }
    }
    .into_response())
}
